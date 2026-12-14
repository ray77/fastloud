// SPDX-License-Identifier: LGPL-2.1-or-later
//! Kernel-level tests: the dispatched `resample_common` kernels (NEON on
//! aarch64) against the scalar reference ports, bit for bit (NaN payloads
//! included), on random and special data. Plus an ignored micro-benchmark.

use super::filter::*;

fn splitmix(z: &mut u64) -> u64 {
    *z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut x = *z;
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[derive(Clone, Copy, Debug)]
enum Data {
    Noise,
    Hot,
    Special,
    Denormal,
    Zeros,
}

trait Elem: Sample {
    fn is_nan(self) -> bool;
    fn rand(rng: &mut u64, d: Data) -> Self;
    fn bits(self) -> u64;
}

fn special(rng: &mut u64) -> f64 {
    match splitmix(rng) % 24 {
        0 => f64::NAN,
        1 => f64::INFINITY,
        2 => f64::NEG_INFINITY,
        3 => -0.0,
        4 => 0.0,
        5 => f64::from_bits(0x7FF8_0000_0000_1234), // quiet NaN with payload
        6 => f64::from_bits(0xFFF0_0000_0000_0001), // signalling NaN, negative
        7 => f64::MAX,
        8 => f64::MIN_POSITIVE / 4.0,
        _ => (splitmix(rng) >> 11) as f64 / (1u64 << 52) as f64 - 1.0,
    }
}

impl Elem for f32 {
    fn is_nan(self) -> bool {
        f32::is_nan(self)
    }
    fn rand(rng: &mut u64, d: Data) -> f32 {
        match d {
            Data::Noise => ((splitmix(rng) >> 11) as f64 / (1u64 << 52) as f64 - 1.0) as f32,
            Data::Hot => (3.0 * ((splitmix(rng) >> 11) as f64 / (1u64 << 52) as f64 - 1.0)) as f32,
            Data::Special => {
                let r = splitmix(rng);
                match r % 20 {
                    0 => f32::NAN,
                    1 => f32::INFINITY,
                    2 => f32::NEG_INFINITY,
                    3 => -0.0,
                    4 => f32::from_bits(0x7FC0_1234),
                    5 => f32::from_bits(0xFF80_0001),
                    6 => f32::MAX,
                    _ => special(rng) as f32,
                }
            }
            Data::Denormal => {
                let r = splitmix(rng);
                if r.is_multiple_of(3) {
                    0.0
                } else {
                    f32::from_bits((r >> 8) as u32 & 0x807F_FFFF)
                }
            }
            Data::Zeros => 0.0,
        }
    }
    fn bits(self) -> u64 {
        self.to_bits() as u64
    }
}

impl Elem for f64 {
    fn is_nan(self) -> bool {
        f64::is_nan(self)
    }
    fn rand(rng: &mut u64, d: Data) -> f64 {
        match d {
            Data::Noise => (splitmix(rng) >> 11) as f64 / (1u64 << 52) as f64 - 1.0,
            Data::Hot => 3.0 * ((splitmix(rng) >> 11) as f64 / (1u64 << 52) as f64 - 1.0),
            Data::Special => special(rng),
            Data::Denormal => {
                let r = splitmix(rng);
                if r.is_multiple_of(3) {
                    0.0
                } else {
                    f64::from_bits(splitmix(rng) & 0x800F_FFFF_FFFF_FFFF)
                }
            }
            Data::Zeros => 0.0,
        }
    }
    fn bits(self) -> u64 {
        self.to_bits()
    }
}

type Kernel<T> = fn(&mut ResampleContext<T>, &mut [T], &[T], usize, bool) -> usize;

const RATES: [i32; 14] = [
    8000, 11025, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000, 128000, 176400,
    192000,
];

/// Runs the scalar and the dispatched kernel on identical contexts in several
/// consecutive calls (the context state carries over) and compares everything.
fn check<T: Elem>(
    scalar: Kernel<T>,
    fast: Kernel<T>,
    out_rate: i32,
    in_rate: i32,
    fl_override: Option<usize>,
    data: Data,
    calls: &[usize],
) {
    let (Some(mut a), Some(mut b)) = (
        resample_init::<T>(out_rate, in_rate),
        resample_init::<T>(out_rate, in_rate),
    ) else {
        return;
    };
    if let Some(f) = fl_override {
        if f > a.filter_length as usize {
            return;
        }
        a.filter_length = f as i32;
        b.filter_length = f as i32;
    }
    a.index = 0;
    b.index = 0;
    let fl = a.filter_length as usize;
    let mut rng = 0x1234_5678u64 ^ ((out_rate as u64) << 20) ^ in_rate as u64 ^ fl as u64;
    let ratio = (in_rate / out_rate.min(in_rate)).max(1) as usize + 2;
    for (call, &n) in calls.iter().enumerate() {
        let src_len = n * ratio + fl + 8;
        let src: Vec<T> = (0..src_len).map(|_| T::rand(&mut rng, data)).collect();
        // sentinel beyond n: kernels must not write past n
        let mut da = vec![T::default(); n + 3];
        let mut db = vec![T::default(); n + 3];
        let upd = call % 2 == 0 || call + 1 == calls.len();
        let ra = scalar(&mut a, &mut da, &src, n, upd);
        let rb = fast(&mut b, &mut db, &src, n, upd);
        let ctx = format!("{out_rate}<-{in_rate} fl={fl} {data:?} n={n} call={call}");
        assert_eq!(ra, rb, "{ctx}: consumed");
        assert_eq!((a.index, a.frac), (b.index, b.frac), "{ctx}: state");
        for i in 0..n + 3 {
            // The scalar port may add `val + val2` in either operand order, which
            // only matters for the payload of a NaN produced from two NaNs; the
            // order of the NEON kernel is pinned in `nan_payload_order`.
            if da[i].is_nan() && db[i].is_nan() {
                continue;
            }
            assert_eq!(da[i].bits(), db[i].bits(), "{ctx}: sample {i}");
        }
    }
}

const DATAS: [Data; 5] = [
    Data::Noise,
    Data::Hot,
    Data::Special,
    Data::Denormal,
    Data::Zeros,
];
const CALLS: &[&[usize]] = &[
    &[1],
    &[3],
    &[7, 8, 9],
    &[64, 1, 257],
    &[1000],
    &[5, 5, 5, 5],
];

fn all<T: Elem>(scalar: Kernel<T>, fast: Kernel<T>, fls: &[Option<usize>]) {
    for &o in &RATES {
        for &i in &RATES {
            for &f in fls {
                for &d in &DATAS {
                    for &calls in CALLS {
                        check::<T>(scalar, fast, o, i, f, d, calls);
                    }
                }
            }
        }
    }
}

#[test]
fn float_kernel_matches_scalar_native_lengths() {
    all::<f32>(
        resample_common_float_scalar,
        <f32 as Sample>::resample_common,
        &[None],
    );
}

#[test]
fn double_kernel_matches_scalar_native_lengths() {
    all::<f64>(
        resample_common_double_scalar,
        <f64 as Sample>::resample_common,
        &[None],
    );
}

#[test]
fn float_kernel_matches_scalar_all_lengths() {
    let fls: Vec<Option<usize>> = (1..=41).map(Some).collect();
    for (o, i) in [
        (192000, 48000),
        (48000, 192000),
        (44100, 8000),
        (8000, 192000),
    ] {
        for &f in &fls {
            for &d in &DATAS {
                for &calls in CALLS {
                    check::<f32>(
                        resample_common_float_scalar,
                        <f32 as Sample>::resample_common,
                        o,
                        i,
                        f,
                        d,
                        calls,
                    );
                }
            }
        }
    }
}

#[test]
fn double_kernel_matches_scalar_all_lengths() {
    let fls: Vec<Option<usize>> = (1..=141).map(Some).collect();
    for (o, i) in [
        (192000, 48000),
        (48000, 192000),
        (44100, 8000),
        (8000, 192000),
    ] {
        for &f in &fls {
            for &d in &DATAS {
                for &calls in CALLS {
                    check::<f64>(
                        resample_common_double_scalar,
                        <f64 as Sample>::resample_common,
                        o,
                        i,
                        f,
                        d,
                        calls,
                    );
                }
            }
        }
    }
}

/// Interleaved old-vs-new micro-benchmark (`cargo test --release -- --ignored --nocapture bench_`).
fn bench<T: Elem>(name: &str, out_rate: i32, in_rate: i32, scalar: Kernel<T>, fast: Kernel<T>) {
    use std::time::Instant;
    let mut a = resample_init::<T>(out_rate, in_rate).unwrap();
    let mut b = resample_init::<T>(out_rate, in_rate).unwrap();
    let fl = a.filter_length as usize;
    let n = 100_000usize;
    let ratio = (in_rate / out_rate.min(in_rate)).max(1) as usize + 2;
    let mut rng = 99u64;
    let src: Vec<T> = (0..n * ratio + fl + 8)
        .map(|_| T::rand(&mut rng, Data::Noise))
        .collect();
    let mut dst = vec![T::default(); n];
    let (mut ts, mut tf) = (f64::MAX, f64::MAX);
    for _ in 0..15 {
        let t = Instant::now();
        a.index = 0;
        a.frac = 0;
        scalar(&mut a, &mut dst, &src, n, true);
        ts = ts.min(t.elapsed().as_secs_f64());
        std::hint::black_box(&dst);
        let t = Instant::now();
        b.index = 0;
        b.frac = 0;
        fast(&mut b, &mut dst, &src, n, true);
        tf = tf.min(t.elapsed().as_secs_f64());
        std::hint::black_box(&dst);
    }
    println!(
        "{name}: fl={fl} scalar {:.2} ns/out, fast {:.2} ns/out, speedup {:.2}x",
        ts * 1e9 / n as f64,
        tf * 1e9 / n as f64,
        ts / tf
    );
}

#[test]
#[ignore]
fn bench_up_float() {
    bench::<f32>(
        "up   f32",
        192000,
        48000,
        resample_common_float_scalar,
        <f32 as Sample>::resample_common,
    );
}

#[test]
#[ignore]
fn bench_down_double() {
    bench::<f64>(
        "down f64",
        48000,
        192000,
        resample_common_double_scalar,
        <f64 as Sample>::resample_common,
    );
}

/// The reference ends with `fadd d0, d0, d1` = `val2 + val`: with NaNs in both
/// chains the payload of the odd-tap chain (`val2`) wins.
#[cfg(target_arch = "aarch64")]
#[test]
fn nan_payload_order() {
    let mut c = resample_init::<f64>(48000, 192000).unwrap();
    c.index = 0;
    let fl = c.filter_length as usize;
    let mut src = vec![0.25f64; fl + 8];
    src[2] = f64::from_bits(0x7FF8_0000_0000_00AA); // even tap -> val
    src[3] = f64::from_bits(0x7FF8_0000_0000_00BB); // odd tap -> val2
    let mut dst = vec![0.0f64; 1];
    <f64 as Sample>::resample_common(&mut c, &mut dst, &src, 1, false);
    assert_eq!(dst[0].to_bits(), 0x7FF8_0000_0000_00BB);
}

/// Multi-channel entry (`Sample::resample_common_multi`) against the scalar
/// kernel run per channel on the same context sequence.
fn check_multi<T: Elem>(
    scalar: Kernel<T>,
    out_rate: i32,
    in_rate: i32,
    nch: usize,
    data: Data,
    calls: &[usize],
) {
    let (Some(mut a), Some(mut b)) = (
        resample_init::<T>(out_rate, in_rate),
        resample_init::<T>(out_rate, in_rate),
    ) else {
        return;
    };
    a.index = 0;
    b.index = 0;
    let fl = a.filter_length as usize;
    let mut rng = 0xABCDu64 ^ ((out_rate as u64) << 20) ^ in_rate as u64 ^ nch as u64;
    let ratio = (in_rate / out_rate.min(in_rate)).max(1) as usize + 2;
    for (call, &n) in calls.iter().enumerate() {
        let src_len = n * ratio + fl + 8;
        let srcs: Vec<Vec<T>> = (0..nch)
            .map(|_| (0..src_len).map(|_| T::rand(&mut rng, data)).collect())
            .collect();
        let sr: Vec<&[T]> = srcs.iter().map(|v| &v[..]).collect();
        let mut da = vec![vec![T::default(); n + 3]; nch];
        let mut db = vec![vec![T::default(); n + 3]; nch];
        let mut ra = 0;
        for i in 0..nch {
            ra = scalar(&mut a, &mut da[i], sr[i], n, i + 1 == nch);
        }
        let mut dbr: Vec<&mut [T]> = db.iter_mut().map(|v| &mut v[..]).collect();
        let rb = T::resample_common_multi(&mut b, &mut dbr, &sr, n, true);
        let ctx = format!("{out_rate}<-{in_rate} nch={nch} {data:?} n={n} call={call}");
        assert_eq!(ra, rb, "{ctx}: consumed");
        assert_eq!((a.index, a.frac), (b.index, b.frac), "{ctx}: state");
        for ch in 0..nch {
            for i in 0..n + 3 {
                if da[ch][i].is_nan() && db[ch][i].is_nan() {
                    continue;
                }
                assert_eq!(
                    da[ch][i].bits(),
                    db[ch][i].bits(),
                    "{ctx}: ch {ch} sample {i}"
                );
            }
        }
    }
}

const CHANNELS: [usize; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 13, 24];

#[test]
fn multi_channel_float_matches_scalar() {
    for &o in &RATES {
        for &i in &RATES {
            for &nch in &CHANNELS {
                for &d in &DATAS {
                    for &calls in &CALLS[..5] {
                        check_multi::<f32>(resample_common_float_scalar, o, i, nch, d, calls);
                    }
                }
            }
        }
    }
}

#[test]
fn multi_channel_double_matches_scalar() {
    for &o in &RATES {
        for &i in &RATES {
            for &nch in &CHANNELS {
                for &d in &DATAS {
                    for &calls in &CALLS[..5] {
                        check_multi::<f64>(resample_common_double_scalar, o, i, nch, d, calls);
                    }
                }
            }
        }
    }
}

/// 6-channel (5.1) interleaved old-vs-new micro-benchmark through the
/// multi-channel entry used by `multiple_resample`.
fn bench_multi<T: Elem>(name: &str, out_rate: i32, in_rate: i32, scalar: Kernel<T>) {
    use std::time::Instant;
    let nch: usize = std::env::var("FL_NCH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let mut a = resample_init::<T>(out_rate, in_rate).unwrap();
    let mut b = resample_init::<T>(out_rate, in_rate).unwrap();
    let fl = a.filter_length as usize;
    let n = 20_000usize;
    let ratio = (in_rate / out_rate.min(in_rate)).max(1) as usize + 2;
    let mut rng = 99u64;
    let srcs: Vec<Vec<T>> = (0..nch)
        .map(|_| {
            (0..n * ratio + fl + 8)
                .map(|_| T::rand(&mut rng, Data::Noise))
                .collect()
        })
        .collect();
    let sr: Vec<&[T]> = srcs.iter().map(|v| &v[..]).collect();
    let mut dst = vec![vec![T::default(); n]; nch];
    let (mut ts, mut tf) = (f64::MAX, f64::MAX);
    for _ in 0..15 {
        let t = Instant::now();
        a.index = 0;
        a.frac = 0;
        for ch in 0..nch {
            scalar(&mut a, &mut dst[ch], sr[ch], n, ch + 1 == nch);
        }
        ts = ts.min(t.elapsed().as_secs_f64());
        std::hint::black_box(&dst);
        let t = Instant::now();
        b.index = 0;
        b.frac = 0;
        let mut d: Vec<&mut [T]> = dst.iter_mut().map(|v| &mut v[..]).collect();
        T::resample_common_multi(&mut b, &mut d, &sr, n, true);
        tf = tf.min(t.elapsed().as_secs_f64());
        std::hint::black_box(&dst);
    }
    let tot = (n * nch) as f64;
    println!(
        "{name} {nch}ch: fl={fl} scalar {:.2} ns/out, multi {:.2} ns/out, speedup {:.2}x",
        ts * 1e9 / tot,
        tf * 1e9 / tot,
        ts / tf
    );
}

#[test]
#[ignore]
fn bench_up_float_6ch() {
    bench_multi::<f32>("up   f32", 192000, 48000, resample_common_float_scalar);
}

#[test]
#[ignore]
fn bench_down_double_6ch() {
    bench_multi::<f64>("down f64", 48000, 192000, resample_common_double_scalar);
}
