// SPDX-License-Identifier: LGPL-2.1-or-later
use super::apply::Apply;
use super::meter::{Meter, max_abs};
use super::*;
use crate::av::ChannelLayout;
use crate::native::ebur128::Ebur128;
use crate::native::mode;

const RATE: i32 = 48_000;

/// Reproducible white noise between -1 and 1.
struct Noise(u64);
impl Noise {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 52) as f64 - 1.0
    }
}

fn measure(layout: &str, rate: i32, x: &[f64], chunk: usize) -> Measured {
    let layout = ChannelLayout::from_description(layout).unwrap();
    let mut m = Meter::new(&layout, rate);
    for c in x.chunks(chunk * layout.nb_channels()) {
        m.feed(c);
    }
    m.finish()
}

/// Seconds of sound: a level per channel, each with noise of its own; a
/// channel with the same `voice` as another one has the same noise.
fn scene(out: &mut Vec<f64>, rng: &mut Noise, secs: f64, levels: &[(usize, f64)]) {
    let voices = levels.iter().map(|l| l.0).max().unwrap() + 1;
    let mut v = vec![0.0; voices];
    for _ in 0..(secs * f64::from(RATE)) as usize {
        v.iter_mut().for_each(|v| *v = rng.next());
        out.extend(levels.iter().map(|&(voice, g)| v[voice] * g));
    }
}

/// 5.1 film: dialogue from the centre, a loud scene from everywhere, a quiet
/// one, dialogue again.
fn film() -> Vec<f64> {
    let (mut x, mut rng) = (Vec::new(), Noise(7));
    let mut scene = |secs, front: f64, centre: f64, back: f64| {
        let levels = [front, front, centre, front, back, back];
        let levels: Vec<_> = levels.into_iter().enumerate().collect();
        scene(&mut x, &mut rng, secs, &levels);
    };
    scene(30.0, 0.001, 0.05, 0.001);
    scene(20.0, 0.5, 0.4, 0.4);
    scene(30.0, 0.002, 0.004, 0.002);
    scene(30.0, 0.001, 0.05, 0.001);
    x
}

#[test]
fn meter_agrees_with_ebur128() {
    let mut x = film();
    // an odd rest behind the last full block
    x.truncate(x.len() - 6 * 1234);
    let m = measure("5.1(side)", RATE, &x, 1536);
    let mode = mode::I | mode::LRA | mode::S | mode::SAMPLE_PEAK;
    let mut r = Ebur128::new(6, RATE as u64, 3000, mode).unwrap();
    r.add_frames(&x, x.len() / 6);
    let (mut i, mut lra, mut threshold) = (0.0, 0.0, 0.0);
    r.loudness_global(&mut i);
    r.loudness_range(&mut lra);
    r.relative_threshold(&mut threshold);
    let e: Vec<f64> = m.blocks.iter().map(|b| b.loud).collect();
    let (own_i, own_threshold) = integrated(&e);
    // ebur128 sorts its blocks into a histogram with steps of 0.1 LU
    assert!((own_i - i).abs() < 0.05, "{own_i} {i}");
    assert!((own_threshold - threshold).abs() < 0.05);
    assert!((range(&e) - lra).abs() < 0.2, "{} {lra}", range(&e));
    let peak = m.blocks.iter().map(|b| b.peak).fold(0.0, f64::max);
    assert_eq!(peak, max_abs(&x));
}

#[test]
fn meter_reads_the_standard_tone() {
    // EBU Tech 3341, case 1: 1 kHz at -23 dBFS on both channels is -23 LUFS
    for rate in [44_100, 48_000, 96_000, 11_025] {
        let g = 10f64.powf(-23.0 / 20.0);
        let x: Vec<f64> = (0..rate * 20)
            .flat_map(|i| {
                let t = f64::from(i) / f64::from(rate);
                [g * (std::f64::consts::TAU * 1000.0 * t).sin(); 2]
            })
            .collect();
        let m = measure("stereo", rate, &x, 1024);
        let e: Vec<f64> = m.blocks.iter().map(|b| b.loud).collect();
        let (i, _) = integrated(&e);
        assert!((i + 23.0).abs() < 0.1, "{rate} Hz: {i}");
        assert!((m.true_peak + 23.0).abs() < 0.1, "{rate} Hz");
        // left and right are the same: everything is in the mid signal
        let b = m.blocks[50];
        assert!((b.front / b.all - 1.0).abs() < 1e-9);
    }
}

#[test]
fn true_peak_between_the_samples() {
    // a quarter of the sample rate, sampled 45 degrees beside its peaks:
    // the samples stay 3 dB below them
    let x: Vec<f64> = (0..4800)
        .map(|i| 0.5 * (std::f64::consts::FRAC_PI_2 * (f64::from(i) + 0.5)).sin())
        .collect();
    let m = measure("mono", RATE, &x, 100);
    let (tp, samples) = (m.true_peak, 20.0 * max_abs(&x).log10());
    assert!((samples + 9.03).abs() < 0.01);
    assert!((tp + 6.02).abs() < 0.3, "{tp}");
}

#[test]
fn meter_does_not_depend_on_frame_sizes() {
    let x = &film()[..6 * 48_000 * 35];
    let a = measure("5.1(side)", RATE, x, 1536);
    for chunk in [1, 479, 4800, 100_000] {
        let x = if chunk == 1 { &x[..6 * 20_000] } else { x };
        let b = measure("5.1(side)", RATE, x, chunk);
        for (a, b) in a.blocks.iter().zip(&b.blocks).take(x.len() / 6 / 4800) {
            assert!((a.loud / b.loud - 1.0).abs() < 1e-9);
            assert!((a.front / b.front - 1.0).abs() < 1e-9);
            assert_eq!(a.peak, b.peak);
        }
    }
}

/// Loudness of a scene alone.
fn loudness(layout: &str, levels: &[(usize, f64)]) -> f64 {
    let mut x = Vec::new();
    scene(&mut x, &mut Noise(99), 20.0, levels);
    let m = measure(layout, RATE, &x, 1536);
    integrated(&m.blocks.iter().map(|b| b.loud).collect::<Vec<_>>()).0
}

#[test]
fn dialogue_comes_from_the_centre() {
    let m = measure("5.1(side)", RATE, &film(), 1536);
    let r = plan(&m, &FilmParams::default());
    let f = &r.film.as_ref().unwrap().stats;
    assert_eq!(f.dialogue_source, DialogueSource::Centre);
    let quiet = 0.001;
    let want = loudness(
        "5.1(side)",
        &[
            (0, quiet),
            (1, quiet),
            (2, 0.05),
            (3, quiet),
            (4, quiet),
            (5, quiet),
        ],
    );
    let got = f.dialogue.unwrap();
    assert!((got - want).abs() < 0.3, "{got} {want}");
    assert!((f.gain - (-19.0 - got)).abs() < 1e-9);
    assert_eq!(r.normalization_type, "film");
}

#[test]
fn dialogue_without_a_centre_channel() {
    let (mut x, mut rng) = (Vec::new(), Noise(3));
    let speech = [(0, 0.05), (0, 0.05)];
    scene(&mut x, &mut rng, 30.0, &speech);
    scene(&mut x, &mut rng, 30.0, &[(0, 0.5), (1, 0.5)]);
    let m = measure("stereo", RATE, &x, 1152);
    let (l, source) = level(&m);
    assert_eq!(source, DialogueSource::Mid);
    let want = loudness("stereo", &speech);
    assert!((l.unwrap() - want).abs() < 0.3);

    // too little of it: the whole programme counts
    let (mut x, mut rng) = (Vec::new(), Noise(3));
    scene(&mut x, &mut rng, 4.0, &speech);
    scene(&mut x, &mut rng, 100.0, &[(0, 0.5), (1, 0.5)]);
    let m = measure("stereo", RATE, &x, 1152);
    let e: Vec<f64> = m.blocks.iter().map(|b| b.loud).collect();
    assert_eq!(
        level(&m),
        (Some(integrated(&e).0), DialogueSource::Programme)
    );

    // mono has no such parts by definition
    let x = &film()[..48_000 * 60];
    let (l, source) = level(&measure("mono", RATE, x, 1152));
    assert!(l.is_some());
    assert_eq!(source, DialogueSource::Programme);
}

fn level(m: &Measured) -> (Option<f64>, DialogueSource) {
    dialogue(&m.blocks, &around(&m.blocks, |b| b.loud), m.front)
}

#[test]
fn silence_stays_silence() {
    for frames in [0, 1, 100, 48_000 * 5] {
        let m = measure("stereo", RATE, &vec![0.0; 2 * frames], 1024);
        let r = plan(&m, &FilmParams::default());
        assert_eq!((r.input_i.as_str(), r.output_tp.as_str()), ("-inf", "-inf"));
        let p = r.film.unwrap();
        assert_eq!((p.stats.dialogue, p.stats.gain), (None, 0.0));
        assert_eq!(p.at(1.0), 0.0);
    }
}

#[test]
fn gain_moves_slowly_and_ahead_of_time() {
    // blocks: dialogue, 30 s at +15 LU, dialogue, 60 s at -12 LU, noise floor
    let d = -25.0;
    let mut s = vec![d; 600];
    s.extend(vec![d + 15.0; 300]);
    s.extend(vec![d; 600]);
    s.extend(vec![d - 12.0; 600]);
    s.extend(vec![d - 40.0; 300]);
    let (lift, cut) = moves(&s, d, 6.0);
    let total: Vec<f64> = lift.iter().zip(&cut).map(|(l, c)| l + c).collect();
    // dialogue stays where it is, 12 dB of the loud scene become 4
    assert!(total[300].abs() < 1e-9 && total[1200].abs() < 1e-9);
    assert!((total[750] + 8.0).abs() < 1e-6, "{}", total[750]);
    // halfway down when the loud scene starts, not after it
    assert!((total[600] + 4.0).abs() < 0.5, "{}", total[600]);
    // (12 - 2) * 0.6 = 6 dB up, which the noise behind it keeps
    assert!((total[1800] - 6.0).abs() < 0.01, "{}", total[1800]);
    assert!((total[2399] - 6.0).abs() < 1e-9);
    // never faster than 0.4 dB per 100 ms down or up
    let fastest = total.windows(2).map(|w| (w[1] - w[0]).abs());
    assert!(fastest.fold(0.0, f64::max) < 0.4);
    // without lift quiet scenes stay as they are
    let (lift, _) = moves(&s, d, 0.0);
    assert!(lift.iter().all(|&l| l == 0.0));
}

fn flat(db: f64) -> Arc<FilmPlan> {
    let m = measure("stereo", RATE, &[0.0; 9600 * 2], 1024);
    let r = plan(&m, &FilmParams::default());
    let mut p = Arc::into_inner(r.film.unwrap()).unwrap();
    p.curve.fill(db);
    Arc::new(p)
}

fn apply(plan: &Arc<FilmPlan>, tp: f64, rate: i32, x: &[f64], chunk: usize) -> (Vec<f64>, f64) {
    let mut a = Apply::new(plan.clone(), tp, 2, rate);
    let mut out = Vec::new();
    for c in x.chunks(chunk * 2) {
        a.feed(c, &mut out);
    }
    a.finish(&mut out);
    (out, a.limiter().0)
}

#[test]
fn quiet_sound_passes_the_limiter_unchanged() {
    let mut rng = Noise(1);
    for frames in [0usize, 1, 23, 24, 25, 48, 4_321, 100_000] {
        let x: Vec<f64> = (0..2 * frames).map(|_| rng.next() * 0.1).collect();
        for rate in [48_000, 44_100, 8_000, 192_000] {
            for chunk in [7, 1024] {
                assert!(
                    apply(&flat(0.0), -2.0, rate, &x, chunk).0 == x,
                    "{frames} {rate}"
                );
            }
        }
        let (y, _) = apply(&flat(6.0), -2.0, RATE, &x, 1024);
        let g = 10f64.powf(0.3);
        assert!(x.iter().zip(&y).all(|(x, y)| (x * g - y).abs() < 1e-12));
    }
}

#[test]
fn limiter_lets_no_peak_through() {
    let mut rng = Noise(5);
    for rate in [48_000, 44_100, 8_000, 192_000] {
        // low noise with bursts, the first and the last sample loud, too
        let frames = 60_007;
        let mut x: Vec<f64> = (0..2 * frames).map(|_| rng.next() * 0.05).collect();
        for at in [0, 1, 700, 20_000, 20_001, 30_000, frames - 1] {
            x[2 * at] = 2.5;
            x[2 * at + 1] = -1.9;
        }
        for i in 40_000..45_000 {
            x[2 * i] = rng.next() * 3.0;
        }
        let ceiling = 10f64.powf(-2.0 / 20.0);
        let (y, most) = apply(&flat(3.0), -2.0, rate, &x, 1536);
        assert_eq!(y.len(), x.len());
        assert!(
            max_abs(&y) <= ceiling * (1.0 + 1e-12),
            "{rate}: {}",
            max_abs(&y)
        );
        assert!(most > 10.0);
        let tp = measure("stereo", rate, &y, 1024).true_peak;
        assert!(tp < -1.95, "{rate}: {tp}");
        // far from the peaks nothing happens
        let i = 2 * 10_000;
        assert!((y[i] / x[i] - 10f64.powf(3.0 / 20.0)).abs() < 1e-9 || rate == 192_000);
        // frame sizes do not matter
        for chunk in [1, 333, 50_000] {
            assert!(
                apply(&flat(3.0), -2.0, rate, &x, chunk).0 == y,
                "{rate} {chunk}"
            );
        }
    }
}

#[test]
fn parameters_are_checked() {
    let d = FilmParams::default;
    assert!(d().validate().is_ok());
    for bad in [
        FilmParams {
            dialogue: -5.0,
            ..d()
        },
        FilmParams {
            dialogue: f64::NAN,
            ..d()
        },
        FilmParams {
            true_peak: 0.5,
            ..d()
        },
        FilmParams { lift: -1.0, ..d() },
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
}
