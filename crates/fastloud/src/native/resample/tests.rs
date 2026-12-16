// SPDX-License-Identifier: LGPL-2.1-or-later
//! Differential tests: the native port against the libavfilter graph
//! `abuffer -> (auto aresample) -> aformat -> abuffersink`
//! ([`LoudnormGraph::convert`]), which is the reference backend's conversion
//! stage. Every output frame is compared: `nb_samples`, `pts`, `duration`
//! and every sample bit.
//!
//! Inputs are generated deterministically per (channel, absolute sample
//! index), streamed frame by frame into both implementations, and compared
//! after every pushed frame, so a failure points at the first differing frame.

use super::*;
use crate::av::{Frame, Recv};
use crate::graph::{LoudnormGraph, SinkSpec};
use fastloud_ffi as ff;

/// The rates of the task (docs: R in {8000, ..., 192000}).
pub(super) const RATES: [i32; 12] = [
    8000, 11025, 16000, 22050, 24000, 32000, 44100, 48000, 88200, 96000, 176400, 192000,
];
const HI: i32 = 192_000;

// ------------------------------------------------------------- signals ---

fn splitmix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Uniform in [-1, 1).
fn noise(ch: usize, idx: u64, seed: u64) -> f64 {
    let r = splitmix(seed ^ ((ch as u64) << 48) ^ idx);
    (r >> 11) as f64 / (1u64 << 52) as f64 - 1.0
}

#[derive(Clone, Copy, Debug)]
enum Signal {
    Noise,
    /// Uniform noise scaled beyond full scale (no clipping anywhere).
    Hot,
    Sine(f64),
    Silence,
    /// +-1.0 square waves of different periods, and DC +1 / -1 runs.
    FullScale,
    /// Subnormal values (float and double) mixed with zeros.
    Denormal,
    /// Noise with NaN, +-Inf and -0.0 sprinkled in.
    Special,
    /// Single impulse and a step, otherwise silence.
    Impulse,
}

fn sample(sig: Signal, rate: i32, ch: usize, idx: u64, double: bool) -> f64 {
    match sig {
        Signal::Noise => 0.7 * noise(ch, idx, 1),
        Signal::Hot => 3.0 * noise(ch, idx, 2),
        Signal::Sine(f) => {
            0.5 * (2.0 * std::f64::consts::PI * f * idx as f64 / rate as f64 + ch as f64).sin()
        }
        Signal::Silence => 0.0,
        Signal::FullScale => {
            let period = 2 + 7 * (ch as u64 + 1);
            match (idx / 4000) % 3 {
                0 => {
                    if (idx / period).is_multiple_of(2) {
                        1.0
                    } else {
                        -1.0
                    }
                }
                1 => 1.0,
                _ => -1.0,
            }
        }
        Signal::Denormal => {
            let r = splitmix(idx ^ ((ch as u64) << 40) ^ 77);
            let tiny = if double {
                4.9e-324 * ((r & 0xFFFF) as f64 + 1.0)
            } else {
                1.4e-45 * ((r & 0xFFFF) as f64 + 1.0)
            };
            match r >> 62 {
                0 => 0.0,
                1 => tiny,
                2 => -tiny,
                _ => noise(ch, idx, 3) * if double { 1e-310 } else { 1e-40 },
            }
        }
        Signal::Special => {
            let r = splitmix(idx ^ ((ch as u64) << 40) ^ 99);
            match r % 997 {
                0 => f64::NAN,
                1 => f64::INFINITY,
                2 => f64::NEG_INFINITY,
                3 => -0.0,
                _ => 0.5 * noise(ch, idx, 4),
            }
        }
        Signal::Impulse => {
            if idx == 100 {
                1.0
            } else if (5000..5600).contains(&idx) {
                0.25
            } else {
                0.0
            }
        }
    }
}

// -------------------------------------------------------- AVFrame glue ---

fn av_fmt(f: SampleFormat) -> ff::AVSampleFormat {
    match f {
        SampleFormat::Flt => ff::AV_SAMPLE_FMT_FLT,
        SampleFormat::Fltp => ff::AV_SAMPLE_FMT_FLTP,
        SampleFormat::Dbl => ff::AV_SAMPLE_FMT_DBL,
        SampleFormat::Dblp => ff::AV_SAMPLE_FMT_DBLP,
    }
}

/// Allocates an audio frame and fills it with `fill(channel, i)`.
fn make_frame(
    fmt: SampleFormat,
    ch: usize,
    n: usize,
    rate: i32,
    pts: i64,
    mut fill: impl FnMut(usize, usize) -> f64,
) -> Frame {
    let mut f = Frame::new();
    unsafe {
        let p = f.as_mut_ptr();
        (*p).format = av_fmt(fmt);
        (*p).nb_samples = n as i32;
        (*p).sample_rate = rate;
        ff::av_channel_layout_default(&mut (*p).ch_layout, ch as i32);
        assert!(ff::av_frame_get_buffer(p, 0) >= 0);
        let ed = (*p).extended_data;
        for c in 0..ch {
            for i in 0..n {
                let v = fill(c, i);
                match fmt {
                    SampleFormat::Fltp => *(*ed.add(c) as *mut f32).add(i) = v as f32,
                    SampleFormat::Dblp => *(*ed.add(c) as *mut f64).add(i) = v,
                    SampleFormat::Flt => *(*ed as *mut f32).add(i * ch + c) = v as f32,
                    SampleFormat::Dbl => *(*ed as *mut f64).add(i * ch + c) = v,
                }
            }
        }
    }
    f.set_pts(pts);
    f
}

/// Runs `f` with the port's view of an AVFrame (borrowing its data).
fn with_in_frame<R>(fr: &Frame, fmt: SampleFormat, ch: usize, f: impl FnOnce(&InFrame) -> R) -> R {
    let n = fr.nb_samples();
    unsafe {
        let ed = (*fr.as_ptr()).extended_data;
        let samples_planar32 = || -> Vec<&[f32]> {
            (0..ch)
                .map(|c| std::slice::from_raw_parts(*ed.add(c) as *const f32, n))
                .collect()
        };
        let samples_planar64 = || -> Vec<&[f64]> {
            (0..ch)
                .map(|c| std::slice::from_raw_parts(*ed.add(c) as *const f64, n))
                .collect()
        };
        let (p32, p64);
        let samples = match fmt {
            SampleFormat::Fltp => {
                p32 = samples_planar32();
                InSamples::Fltp(&p32)
            }
            SampleFormat::Dblp => {
                p64 = samples_planar64();
                InSamples::Dblp(&p64)
            }
            SampleFormat::Flt => {
                InSamples::Flt(std::slice::from_raw_parts(*ed as *const f32, n * ch))
            }
            SampleFormat::Dbl => {
                InSamples::Dbl(std::slice::from_raw_parts(*ed as *const f64, n * ch))
            }
        };
        f(&InFrame {
            nb_samples: n,
            pts: fr.pts(),
            samples,
        })
    }
}

/// Reads a graph output frame.
fn read_out(fr: &Frame, fmt: SampleFormat, ch: usize) -> OutFrame {
    let n = fr.nb_samples();
    assert_eq!(fr.format(), av_fmt(fmt), "sink format");
    assert_eq!(fr.channels(), ch);
    unsafe {
        let ed = (*fr.as_ptr()).extended_data;
        let samples = match fmt {
            SampleFormat::Fltp => OutSamples::Fltp(
                (0..ch)
                    .map(|c| std::slice::from_raw_parts(*ed.add(c) as *const f32, n).to_vec())
                    .collect(),
            ),
            SampleFormat::Dblp => OutSamples::Dblp(
                (0..ch)
                    .map(|c| std::slice::from_raw_parts(*ed.add(c) as *const f64, n).to_vec())
                    .collect(),
            ),
            SampleFormat::Flt => {
                OutSamples::Flt(std::slice::from_raw_parts(*ed as *const f32, n * ch).to_vec())
            }
            SampleFormat::Dbl => {
                OutSamples::Dbl(std::slice::from_raw_parts(*ed as *const f64, n * ch).to_vec())
            }
        };
        OutFrame {
            nb_samples: n,
            pts: fr.pts(),
            duration: fr.duration(),
            samples,
        }
    }
}

fn bits(s: &OutSamples) -> Vec<u64> {
    match s {
        OutSamples::Fltp(p) => p.iter().flatten().map(|v| v.to_bits() as u64).collect(),
        OutSamples::Flt(p) => p.iter().map(|v| v.to_bits() as u64).collect(),
        OutSamples::Dblp(p) => p.iter().flatten().map(|v| v.to_bits()).collect(),
        OutSamples::Dbl(p) => p.iter().map(|v| v.to_bits()).collect(),
    }
}

fn describe(c: &Config) -> String {
    format!(
        "{:?}@{} -> {:?}@{} ch={} tb={}/{}",
        c.in_fmt, c.in_rate, c.out_fmt, c.out_rate, c.channels, c.time_base.0, c.time_base.1
    )
}

/// Compares reference and port frame lists (both fully drained).
fn compare(ctx: &str, cfg: &Config, reference: &[OutFrame], port: &[OutFrame], base: usize) {
    assert_eq!(
        reference.iter().map(|f| f.nb_samples).collect::<Vec<_>>(),
        port.iter().map(|f| f.nb_samples).collect::<Vec<_>>(),
        "{ctx} [{}]: frame sizes differ (frames from #{base})",
        describe(cfg)
    );
    for (i, (r, p)) in reference.iter().zip(port).enumerate() {
        let at = format!("{ctx} [{}] output frame #{}", describe(cfg), base + i);
        assert_eq!(r.pts, p.pts, "{at}: pts");
        assert_eq!(r.duration, p.duration, "{at}: duration");
        let (rb, pb) = (bits(&r.samples), bits(&p.samples));
        assert_eq!(rb.len(), pb.len(), "{at}: sample count");
        if let Some(k) = rb.iter().zip(&pb).position(|(a, b)| a != b) {
            panic!(
                "{at}: first differing value at element {k} of {} (n={}): reference {:#x}, port {:#x}",
                rb.len(),
                r.nb_samples,
                rb[k],
                pb[k]
            );
        }
    }
}

// ---------------------------------------------------------- the driver ---

#[derive(Clone, Copy, Debug)]
enum PtsMode {
    /// pts = running sample count in `1/in_rate`, starting at the value.
    Contiguous(i64),
    /// No timestamps at all.
    None,
    /// Gaps / overlaps in the timestamps (random jumps, some frames without).
    Jumpy,
}

struct Run<'a> {
    cfg: Config,
    ctx: &'a str,
    reference: LoudnormGraph,
    port: Resampler,
    ref_out: Vec<OutFrame>,
    port_out: Vec<OutFrame>,
    frames_cmp: usize,
    out_samples: usize,
    /// Keep the reference output frames (to chain a second stage on real data).
    keep: Option<Vec<Frame>>,
}

impl<'a> Run<'a> {
    fn new(ctx: &'a str, cfg: Config, first: &Frame) -> Run<'a> {
        #[cfg(target_arch = "x86_64")]
        kernel_families::limit_cpu_flags();
        let spec = SinkSpec {
            sample_fmts: Some(vec![av_fmt(cfg.out_fmt)]),
            sample_rate: Some(cfg.out_rate),
            ch_layout: None,
            downmix: None,
        };
        let reference = LoudnormGraph::convert(
            first,
            ff::av_make_q(cfg.time_base.0, cfg.time_base.1),
            &spec,
        )
        .expect("reference graph");
        let port = Resampler::new(cfg).expect("port");
        Run {
            cfg,
            ctx,
            reference,
            port,
            ref_out: vec![],
            port_out: vec![],
            frames_cmp: 0,
            out_samples: 0,
            keep: None,
        }
    }

    fn drain_ref(&mut self) {
        let mut out = Frame::new();
        loop {
            match self.reference.pull(&mut out).expect("pull") {
                Recv::Got => {
                    self.ref_out
                        .push(read_out(&out, self.cfg.out_fmt, self.cfg.channels));
                    match &mut self.keep {
                        Some(k) => k.push(out.take()),
                        None => out.unref(),
                    }
                }
                Recv::Again | Recv::Eof => return,
            }
        }
    }

    fn check(&mut self) {
        compare(
            self.ctx,
            &self.cfg,
            &self.ref_out,
            &self.port_out,
            self.frames_cmp,
        );
        self.frames_cmp += self.ref_out.len();
        self.out_samples += self.ref_out.iter().map(|f| f.nb_samples).sum::<usize>();
        self.ref_out.clear();
        self.port_out.clear();
    }

    fn push(&mut self, fr: &Frame) {
        self.reference.push_ref(fr).expect("push");
        self.drain_ref();
        let (fmt, ch) = (self.cfg.in_fmt, self.cfg.channels);
        let port = &mut self.port;
        let out = &mut self.port_out;
        with_in_frame(fr, fmt, ch, |f| port.push(f, out));
        self.check();
    }

    fn finish(mut self) -> usize {
        self.reference.push(None).expect("push eof");
        self.drain_ref();
        self.port.finish(&mut self.port_out);
        self.check();
        self.out_samples
    }
}

/// Frame sizes: cycles through `sizes` until `total` samples are produced.
fn run_stream(
    ctx: &str,
    cfg: Config,
    total: usize,
    sizes: &[usize],
    sig: Signal,
    pts_mode: PtsMode,
) -> usize {
    let double = matches!(cfg.in_fmt, SampleFormat::Dbl | SampleFormat::Dblp);
    let mut run: Option<Run> = None;
    let (mut pos, mut k) = (0usize, 0usize);
    let mut pts_f = match pts_mode {
        PtsMode::Contiguous(s) => s as f64,
        _ => 0.0,
    };
    let mut pts = pts_f as i64;
    let mut rng = 12345u64;
    while pos < total {
        let n = sizes[k % sizes.len()].min(total - pos).max(1);
        k += 1;
        let fpts = match pts_mode {
            PtsMode::Contiguous(_) => pts,
            PtsMode::None => AV_NOPTS_VALUE,
            PtsMode::Jumpy => {
                rng = splitmix(rng);
                match rng % 5 {
                    0 => AV_NOPTS_VALUE,
                    1 => pts + (rng >> 20) as i64 % 9000 - 4500,
                    _ => pts,
                }
            }
        };
        let base = pos as u64;
        let frame = make_frame(cfg.in_fmt, cfg.channels, n, cfg.in_rate, fpts, |c, i| {
            sample(sig, cfg.in_rate, c, base + i as u64, double)
        });
        run.get_or_insert_with(|| Run::new(ctx, cfg, &frame))
            .push(&frame);
        pos += n;
        // pts advances by the duration of the frame in the input time base
        pts_f += n as f64 * cfg.time_base.1 as f64 / (cfg.in_rate as f64 * cfg.time_base.0 as f64);
        pts = pts_f.round() as i64;
    }
    run.expect("at least one frame").finish()
}

// --------------------------------------------------------------- tests ---

fn up(r: i32, ch: usize) -> Config {
    Config::new(ch, SampleFormat::Fltp, r, SampleFormat::Dbl, HI)
}
fn down(r: i32, ch: usize) -> Config {
    Config::new(ch, SampleFormat::Dbl, HI, SampleFormat::Fltp, r)
}

const SIGNALS: [Signal; 8] = [
    Signal::Noise,
    Signal::Sine(997.0),
    Signal::Hot,
    Signal::FullScale,
    Signal::Silence,
    Signal::Denormal,
    Signal::Impulse,
    Signal::Special,
];

/// Frame size patterns: AC3 (1536), a few round ones, odd sizes, loudnorm's 19200 and a random list.
fn size_patterns() -> Vec<Vec<usize>> {
    let mut rng = 4242u64;
    let random: Vec<usize> = (0..97)
        .map(|_| {
            rng = splitmix(rng);
            1 + (rng % 5000) as usize
        })
        .collect();
    vec![
        vec![1536],
        vec![1024],
        vec![4096],
        vec![19200],
        vec![1, 7, 333, 1537, 99, 2049, 5, 31, 32, 33, 4000],
        random,
    ]
}

/// One direction of one rate: all channel counts, a 10 ms and a 1 s stream each.
fn matrix(r: i32, dir_up: bool) {
    let patterns = size_patterns();
    for (ci, &ch) in [1usize, 2, 6, 8].iter().enumerate() {
        let cfg = if dir_up { up(r, ch) } else { down(r, ch) };
        let in_rate = cfg.in_rate as usize;
        // 0.01 s: shorter than the filter at the start, flush mirrors everything
        let n = run_stream(
            "0.01s",
            cfg,
            in_rate / 100,
            &[1536],
            Signal::Noise,
            PtsMode::Contiguous(0),
        );
        assert!(n > 0 || r == HI, "no output at all for {}", describe(&cfg));
        // 1 s with rotating signals and frame sizes
        let k = ci + if dir_up { 0 } else { 3 } + (r as usize / 1000);
        let sig = SIGNALS[k % SIGNALS.len()];
        let sizes = &patterns[k % patterns.len()];
        let n = run_stream(
            "1s",
            cfg,
            in_rate,
            sizes,
            sig,
            PtsMode::Contiguous((k * 977) as i64),
        );
        assert!(n > 0);
    }
    // The fltp output of `down` hides most differences of the double kernel
    // (narrowing); exercise it with double output as well.
    if !dir_up && r != HI {
        for ch in [1usize, 2] {
            let cfg = Config::new(ch, SampleFormat::Dbl, HI, SampleFormat::Dbl, r);
            run_stream(
                "dbl-out",
                cfg,
                HI as usize / 3,
                &[19200, 4096, 77],
                Signal::Noise,
                PtsMode::Contiguous(0),
            );
            run_stream(
                "dbl-out",
                cfg,
                HI as usize / 5,
                &[1536],
                Signal::Sine(3000.0),
                PtsMode::Contiguous(0),
            );
        }
    }
}

macro_rules! rate_tests {
    ($($name:ident: $r:expr),* $(,)?) => {
        mod matrix_up { use super::*; $( #[test] fn $name() { matrix($r, true) } )* }
        mod matrix_down { use super::*; $( #[test] fn $name() { matrix($r, false) } )* }
    };
}
rate_tests! {
    r8000: 8000, r11025: 11025, r16000: 16000, r22050: 22050, r24000: 24000, r32000: 32000,
    r44100: 44100, r48000: 48000, r88200: 88200, r96000: 96000, r176400: 176400, r192000: 192000,
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Frame sizes for which `n_in * out_rate / in_rate` is an integer (and 10 ms
/// frames): `n_out = (int)(n_in * ratio + 32)` is decided by the last bit of
/// the fused multiply-add there.
#[test]
fn ratio_edge_sizes() {
    for &r in &RATES {
        for cfg in [up(r, 2), down(r, 2)] {
            let (ir, or) = (cfg.in_rate as usize, cfg.out_rate as usize);
            if ir == or {
                continue;
            }
            let unit = ir / gcd(ir, or);
            let mut sizes: Vec<usize> = (1..=12).map(|k| unit * k).collect();
            sizes.extend([ir / 100, ir / 100 * 2, ir / 50, ir / 200]);
            sizes.retain(|&n| n > 0 && n <= ir);
            for &n in &sizes {
                run_stream(
                    &format!("n_in={n}"),
                    cfg,
                    (n * 6).min(ir).max(n),
                    &[n],
                    Signal::Noise,
                    PtsMode::Contiguous(0),
                );
            }
            run_stream(
                "ratio mix",
                cfg,
                ir / 2,
                &sizes,
                Signal::Noise,
                PtsMode::Contiguous(0),
            );
        }
    }
}

#[test]
fn all_signals() {
    for r in [11025, 44100, 48000, 96000] {
        for sig in SIGNALS {
            for cfg in [up(r, 2), down(r, 2)] {
                run_stream(
                    &format!("{sig:?}"),
                    cfg,
                    cfg.in_rate as usize / 3,
                    &[1536, 777, 4096],
                    sig,
                    PtsMode::Contiguous(5),
                );
            }
        }
    }
}

#[test]
fn tiny_streams() {
    // streams shorter than / around the filter length, single frames
    let totals = [
        1usize, 2, 3, 15, 16, 17, 31, 32, 33, 34, 35, 64, 65, 66, 67, 68, 100, 129, 130, 131, 132,
        133, 134, 135, 136, 140, 197, 198, 199, 200, 260, 264, 265, 266, 270, 1000, 4097,
    ];
    for r in [48000, 44100, 22050, 8000] {
        for &t in &totals {
            for cfg in [up(r, 2), down(r, 2)] {
                run_stream(
                    &format!("total={t}"),
                    cfg,
                    t,
                    &[100_000],
                    Signal::Noise,
                    PtsMode::Contiguous(0),
                );
                run_stream(
                    &format!("total={t} 1-sample frames"),
                    cfg,
                    t.min(400),
                    &[1],
                    Signal::Sine(1000.0),
                    PtsMode::Contiguous(0),
                );
            }
        }
    }
}

#[test]
fn odd_frame_sizes() {
    for r in [48000, 44100, 22050, 176400] {
        for cfg in [up(r, 2), down(r, 3)] {
            let ir = cfg.in_rate as usize;
            for sizes in [
                &[1usize][..],
                &[2],
                &[3],
                &[31],
                &[32],
                &[33],
                &[131],
                &[132],
                &[133],
                &[1535],
                &[1537],
                &[1, 1, 1, 100000],
                &[ir * 2],
                &[ir],
                &[ir / 2 + 1, 1, 17],
            ] {
                let total = if sizes[0] == 1 { 3000 } else { ir / 2 };
                run_stream(
                    &format!("sizes={sizes:?}"),
                    cfg,
                    total,
                    sizes,
                    Signal::Noise,
                    PtsMode::Contiguous(0),
                );
            }
        }
    }
}

#[test]
fn timestamps() {
    for r in [48000, 44100, 8000, 192000] {
        for mut cfg in [up(r, 2), down(r, 2)] {
            for mode in [
                PtsMode::Contiguous(123456),
                PtsMode::Contiguous(-5000),
                PtsMode::None,
                PtsMode::Jumpy,
            ] {
                for tb in [
                    (1, cfg.in_rate),
                    (1, 1000),
                    (1, 90000),
                    (1001, 30000),
                    (1, 1_000_000),
                ] {
                    cfg.time_base = tb;
                    let total = cfg.in_rate as usize / 2;
                    run_stream(
                        &format!("{mode:?}"),
                        cfg,
                        total,
                        &[1536, 19200, 5],
                        Signal::Noise,
                        mode,
                    );
                }
            }
        }
    }
}

/// Linear mode: only the format conversion at rate R (no resampler, `full_convert`).
#[test]
fn format_only_all_rates() {
    for &r in &RATES {
        for ch in [1usize, 2, 6, 8] {
            for (a, b) in [
                (SampleFormat::Fltp, SampleFormat::Dbl),
                (SampleFormat::Dbl, SampleFormat::Fltp),
            ] {
                let cfg = Config::new(ch, a, r, b, r);
                let k = ch + r as usize;
                let sig = SIGNALS[k % SIGNALS.len()];
                let sizes = [1536usize, 1024, 4096, 19200, 333, 1];
                run_stream(
                    "format-only 0.2s",
                    cfg,
                    r as usize / 5,
                    &sizes[k % 6..],
                    sig,
                    PtsMode::Contiguous(0),
                );
                run_stream(
                    "format-only 0.01s",
                    cfg,
                    r as usize / 100,
                    &[1536],
                    Signal::Hot,
                    PtsMode::None,
                );
            }
        }
    }
}

#[test]
fn format_pairs() {
    use SampleFormat::*;
    for (ir, or) in [
        (48000, 192000),
        (192000, 44100),
        (44100, 44100),
        (11025, 192000),
        (96000, 48000),
        (48000, 32000),
    ] {
        for inf in [Fltp, Flt, Dblp, Dbl] {
            for outf in [Fltp, Flt, Dblp, Dbl] {
                if inf == outf && ir == or {
                    continue;
                }
                for ch in [1usize, 3] {
                    let cfg = Config::new(ch, inf, ir, outf, or);
                    run_stream(
                        "fmt",
                        cfg,
                        ir as usize / 5,
                        &[1536, 999],
                        Signal::Hot,
                        PtsMode::Contiguous(0),
                    );
                }
            }
        }
    }
}

/// Rates whose reduced ratio has more than 1024 phases (`resample_linear`), with
/// filter lengths that are not a multiple of 4 or 8: there the x86 kernels
/// multiply samples behind the filter window with a tap that is not zero.
#[test]
fn odd_rates_linear() {
    use SampleFormat::*;
    for (ir, or, fl) in [
        (96000, 48001, 66),
        (192000, 47441, 134),
        (192000, 44101, 144),
        (48000, 44101, 36),
        (37801, 192000, 32),
    ] {
        let c = filter::resample_init::<f64>(or, ir).unwrap();
        assert!(c.filter_length == fl && c.dst_incr_mod != 0, "{ir} -> {or}");
        for (inf, outf) in [(Fltp, Dbl), (Dbl, Dbl), (Dbl, Fltp)] {
            for ch in [1usize, 3] {
                for sizes in [&[1536usize, 777, 4096][..], &[1, 7, 9, 40, 333], &[19200]] {
                    run_stream(
                        &format!("linear sizes={sizes:?}"),
                        Config::new(ch, inf, ir, outf, or),
                        ir as usize / 2,
                        sizes,
                        Signal::Noise,
                        PtsMode::Contiguous(0),
                    );
                }
            }
        }
    }
}

/// FFmpeg picks the x86 kernels by CPU, and each family gives other bits. The
/// tests above cover the family of this machine; here they run again, in child
/// processes, with libavutil's CPU flags (seen by both sides) limited to the
/// lower ones.
#[cfg(target_arch = "x86_64")]
mod kernel_families {
    use super::super::x86::Isa;
    use super::ff;

    const VAR: &str = "FASTLOUD_TEST_KERNELS";

    /// Called before the first use of FFmpeg's resampler or the port's.
    pub(super) fn limit_cpu_flags() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let Ok(family) = std::env::var(VAR) else {
                return;
            };
            let above_avx = ff::AV_CPU_FLAG_XOP
                | ff::AV_CPU_FLAG_FMA4
                | ff::AV_CPU_FLAG_FMA3
                | ff::AV_CPU_FLAG_AVX2
                | ff::AV_CPU_FLAG_AVX512
                | ff::AV_CPU_FLAG_AVX512ICL;
            let (off, isa) = match family.as_str() {
                "avx" => (above_avx, Isa::Avx),
                "sse" => (above_avx | ff::AV_CPU_FLAG_AVX, Isa::Sse),
                f => panic!("{VAR}={f}"),
            };
            // SAFETY: only clears flags, before any other use in this process.
            unsafe { ff::av_force_cpu_flags(ff::av_get_cpu_flags() & !(off as i32)) };
            assert_eq!((Isa::select(true), Isa::select(false)), (isa, isa));
        });
    }

    #[test]
    fn lower_families_match() {
        for (family, isa) in [("avx", Isa::Avx), ("sse", Isa::Sse)] {
            if isa == Isa::select(true) || !isa.has_simd() {
                eprintln!("{family}: native family of this CPU or not available, skipping");
                continue;
            }
            let tests = [
                "matrix_",
                "all_signals",
                "format_pairs",
                "odd_",
                "tiny_streams",
                "real_audio_chain",
            ]
            .map(|t| format!("native::resample::tests::{t}"));
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(&tests)
                .env(VAR, family)
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{family} kernels:\n{log}");
            let passed = log.matches("... ok").count();
            assert!(passed >= 2 * super::RATES.len() + 5, "{family}:\n{log}");
        }
    }
}

fn long(cfg: Config, secs: usize) {
    let sizes: &[usize] = if cfg.in_rate == HI { &[19200] } else { &[1536] };
    let n = run_stream(
        "long",
        cfg,
        cfg.in_rate as usize * secs,
        sizes,
        Signal::Noise,
        PtsMode::Contiguous(0),
    );
    assert!(n > 0);
}
#[test]
fn long_48k_6ch_up() {
    long(up(48000, 6), 60);
}
#[test]
fn long_48k_6ch_down() {
    long(down(48000, 6), 60);
}
#[test]
fn long_44k1_2ch_up() {
    long(up(44100, 2), 60);
}
#[test]
fn long_44k1_2ch_down() {
    long(down(44100, 2), 60);
}
#[test]
fn long_11k025_2ch_up_linear() {
    long(up(11025, 2), 60);
}
#[test]
fn long_8k_1ch_down() {
    long(down(8000, 1), 60);
}

fn clip_path(name: &str) -> Option<std::path::PathBuf> {
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    here.ancestors()
        .map(|d| d.join("work/clips").join(name))
        .find(|p| p.exists())
}

/// Decodes the first `secs` seconds of the first audio stream.
fn decode_clip(path: &std::path::Path, secs: usize) -> Vec<Frame> {
    use crate::av::{CodecParams, Decoder, InputFile, Packet};
    let mut input = InputFile::open(path).unwrap();
    let si = (0..input.nb_streams())
        .find(|&i| input.stream_type(i) == ff::AVMEDIA_TYPE_AUDIO)
        .unwrap();
    input.discard_all_except(&[si]);
    let par = unsafe { CodecParams::copy_from((*input.stream(si)).codecpar).unwrap() };
    let tb = input.stream_time_base(si);
    let mut dec = Decoder::new(&par, tb).unwrap();
    let (mut pkt, mut fr) = (Packet::new(), Frame::new());
    let mut out = Vec::new();
    let mut total = 0usize;
    let limit = secs * par.sample_rate() as usize;
    'outer: while input.read(&mut pkt).unwrap() {
        if pkt.stream_index() != si {
            pkt.unref();
            continue;
        }
        dec.send(Some(&pkt));
        pkt.unref();
        while let Ok(Recv::Got) = dec.receive(&mut fr) {
            total += fr.nb_samples();
            out.push(fr.take());
            if total >= limit {
                break 'outer;
            }
        }
    }
    out
}

/// Real AC3 audio: decode -> up (R=48000) -> down, each stage against the graph.
#[test]
fn real_audio_chain() {
    for clip in ["testmovie3-120s.mkv", "testmovie1-120s.mkv"] {
        let Some(path) = clip_path(clip) else {
            eprintln!("clip {clip} not found, skipping");
            return;
        };
        let frames = decode_clip(&path, 30);
        assert!(!frames.is_empty());
        let (ch, rate) = (frames[0].channels(), frames[0].sample_rate());
        assert_eq!(frames[0].format(), ff::AV_SAMPLE_FMT_FLTP);
        // stage 1: fltp@R -> dbl@192000 (frames carry the decoder's pts in 1/R)
        let cfg = up(rate, ch);
        let mut run = Run::new(clip, cfg, &frames[0]);
        run.keep = Some(Vec::new());
        for f in &frames {
            run.push(f);
        }
        run.reference.push(None).unwrap();
        run.drain_ref();
        run.port.finish(&mut run.port_out);
        run.check();
        let upsampled = run.keep.take().unwrap();
        assert!(!upsampled.is_empty());
        // stage 2: dbl@192000 -> fltp@R on the real, upsampled audio (pts from stage 1, in 1/192000)
        let mut cfg2 = down(rate, ch);
        cfg2.time_base = (1, HI);
        let mut run2 = Run::new(clip, cfg2, &upsampled[0]);
        for f in &upsampled {
            run2.push(f);
        }
        let n = run2.finish();
        assert!(n > 29 * rate as usize, "{n}");
    }
}

// ---------------------------------------------- libavutil building blocks ---

unsafe extern "C" {
    fn av_bessel_i0(x: f64) -> f64;
}

#[test]
fn bessel_matches_libavutil() {
    let mut worst = 0u64;
    for k in 0..200_000u64 {
        let x = if k < 100_000 {
            9.0 * noise(0, k, 5).abs()
        } else {
            30.0 * noise(1, k, 6).abs()
        };
        let (a, b) = (filter::av_bessel_i0(x), unsafe { av_bessel_i0(x) });
        assert_eq!(a.to_bits(), b.to_bits(), "x = {x}");
        worst += 1;
    }
    assert!(worst > 0);
}

#[test]
fn reduce_and_rescale_match_libavutil() {
    let mut rng = 1u64;
    for _ in 0..200_000 {
        rng = splitmix(rng);
        let (a, b) = (
            (rng & 0xFFFFF) as i64 + 1,
            ((rng >> 24) & 0x3FFFFFF) as i64 + 1,
        );
        let max = [i32::MAX as i64, (i32::MAX / 2) as i64, 1024][(rng >> 60) as usize % 3];
        let (mut n, mut d) = (0i32, 0i32);
        let exact = unsafe { ff::av_reduce(&mut n, &mut d, a, b, max) };
        let (pn, pd, pe) = util::av_reduce(a, b, max);
        assert_eq!(
            (n as i64, d as i64, exact != 0),
            (pn, pd, pe),
            "reduce {a}/{b} max {max}"
        );

        rng = splitmix(rng);
        let x = (rng as i64) >> (rng % 40);
        let y = ((splitmix(rng) >> 20) as i64) & 0x7FFF_FFFF_FFFF;
        let z = ((splitmix(rng ^ 5) >> 40) as i64) + 1;
        for rnd in [ff::AV_ROUND_NEAR_INF, ff::AV_ROUND_UP] {
            let want = unsafe { ff::av_rescale_rnd(x, y >> (rng % 30), z, rnd) };
            assert_eq!(
                util::av_rescale_rnd(x, y >> (rng % 30), z, rnd),
                want,
                "rescale {x} {y} {z}"
            );
        }
    }
}

/// Mutation guard: the comparison must notice a one-ulp deviation.
#[test]
fn comparison_detects_one_ulp() {
    let cfg = up(48000, 1);
    let mut p = Resampler::new(cfg).unwrap();
    let mut out = Vec::new();
    let data: Vec<f32> = (0..4000).map(|i| (i as f32 * 0.01).sin()).collect();
    let planes = [&data[..]];
    p.push(
        &InFrame {
            nb_samples: 4000,
            pts: 0,
            samples: InSamples::Fltp(&planes),
        },
        &mut out,
    );
    let mut other = out.clone();
    if let OutSamples::Dbl(v) = &mut other[0].samples {
        v[100] = f64::from_bits(v[100].to_bits() + 1);
    }
    assert_ne!(bits(&out[0].samples), bits(&other[0].samples));
}

/// docs/loudnorm-algorithm.md §3.1/§3.2: derived parameters of the two stages (checked, and printed for all rates).
#[test]
fn derived_configuration() {
    use filter::resample_init;
    // stage 1: 48k -> 192k, FLTP
    let c = resample_init::<f32>(HI, 48000).unwrap();
    assert_eq!(
        (c.filter_length, c.filter_alloc, c.phase_count, c.factor),
        (32, 32, 4, 1.0)
    );
    assert_eq!(
        (
            c.src_incr,
            c.dst_incr,
            c.dst_incr_div,
            c.dst_incr_mod,
            c.index
        ),
        (1 << 20, 1 << 20, 1, 0, -60)
    );
    // phase 0 is an exact delta (centre tap 15 = 1.0, all other taps +-0)
    for (i, v) in c.filter_bank[..32].iter().enumerate() {
        assert_eq!(*v == 1.0, i == 15, "tap {i} = {v}");
        assert!(i == 15 || *v == 0.0);
    }
    // stage 2: 192k -> 48k, DBLP
    let d = resample_init::<f64>(48000, HI).unwrap();
    assert_eq!(
        (d.filter_length, d.filter_alloc, d.phase_count),
        (132, 136, 1)
    );
    assert_eq!(d.factor, 0.97 * 48000.0 / 192000.0);
    assert_eq!(d.index, -65);
    assert_eq!(
        (d.src_incr, d.dst_incr, d.dst_incr_div, d.dst_incr_mod),
        (1 << 18, 1 << 20, 4, 0)
    );

    println!(
        "{:>7} | {:^58} | {:^58}",
        "R", "up  R -> 192000 (FLTP)", "down 192000 -> R (DBLP)"
    );
    for &r in &RATES {
        let fmt = |c: Option<(i32, i32, i32, i32, i32, i32, bool)>| match c {
            None => "no resampler".to_string(),
            Some((fl, pc, si, di, dm, i0, lin)) => format!(
                "taps={fl:<4} phases={pc:<5} src/dst_incr={si}/{di} mod={dm:<7} index0={i0:<7} {}",
                if lin { "linear" } else { "common" }
            ),
        };
        let u = if r == HI {
            None
        } else {
            let c = resample_init::<f32>(HI, r).unwrap();
            Some((
                c.filter_length,
                c.phase_count,
                c.src_incr,
                c.dst_incr,
                c.dst_incr_mod,
                c.index,
                c.linear && c.dst_incr_mod != 0,
            ))
        };
        let dn = if r == HI {
            None
        } else {
            let c = resample_init::<f64>(r, HI).unwrap();
            Some((
                c.filter_length,
                c.phase_count,
                c.src_incr,
                c.dst_incr,
                c.dst_incr_mod,
                c.index,
                c.linear && c.dst_incr_mod != 0,
            ))
        };
        println!("{r:>7} | {} | {}", fmt(u), fmt(dn));
    }
}
