// SPDX-License-Identifier: LGPL-2.1-or-later
//! Loudness (ITU-R BS.1770) in blocks of 100 ms, and true peaks.
//!
//! Apart from [`crate::native::ebur128`], which reproduces FFmpeg's meter bit
//! by bit, because the film mode needs the blocks themselves and the energy
//! of the front signal next to the loudness, and has no reference to match.

use super::DialogueSource;
use crate::av::ChannelLayout;
use fastloud_ffi as ff;

/// K-weighted mean energies of 100 ms.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Block {
    /// All channels with the weights of BS.1770 (no LFE, surrounds 1.41).
    pub loud: f64,
    /// All channels but the LFE, unweighted.
    pub all: f64,
    /// The centre channel, or the mid signal of left and right.
    pub front: f64,
    /// Highest sample of any channel (not K-weighted).
    pub peak: f64,
}

/// The result of a [`Meter`].
#[derive(Debug)]
pub(crate) struct Measured {
    pub blocks: Vec<Block>,
    pub block_secs: f64,
    /// dBTP
    pub true_peak: f64,
    /// Which signal [`Block::front`] is.
    pub front: DialogueSource,
}

/// Where [`Block::front`] comes from (channel indices).
enum Front {
    Centre(usize),
    Mid(usize, usize),
    None,
}

pub(crate) struct Meter {
    channels: usize,
    weights: Vec<f64>,
    lfe: Vec<bool>,
    front: Front,
    k: KWeight,
    /// Filter state of every channel, then of the mid signal.
    state: Vec<[f64; 4]>,
    mid: Vec<f64>,
    rate: f64,
    block: usize,
    /// Frames in the current block and their energy sums.
    pos: usize,
    sums: Vec<f64>,
    mid_sum: f64,
    peak: f64,
    blocks: Vec<Block>,
    tp: TruePeak,
}

impl Meter {
    pub fn new(layout: &ChannelLayout, rate: i32) -> Self {
        let channels = layout.nb_channels();
        let at: Vec<ff::AVChannel> = (0..channels as u32)
            .map(|i| unsafe { ff::av_channel_layout_channel_from_index(layout.as_ptr(), i) })
            .collect();
        let find = |c| at.iter().position(|&x| x == c);
        let front = match (
            find(ff::AV_CHAN_FRONT_CENTER),
            find(ff::AV_CHAN_FRONT_LEFT),
            find(ff::AV_CHAN_FRONT_RIGHT),
        ) {
            (Some(c), Some(_), Some(_)) => Front::Centre(c),
            (None, Some(l), Some(r)) => Front::Mid(l, r),
            _ => Front::None,
        };
        let lfe: Vec<bool> = at
            .iter()
            .map(|c| [ff::AV_CHAN_LOW_FREQUENCY, ff::AV_CHAN_LOW_FREQUENCY_2].contains(c))
            .collect();
        let surround = [
            ff::AV_CHAN_BACK_LEFT,
            ff::AV_CHAN_BACK_RIGHT,
            ff::AV_CHAN_BACK_CENTER,
            ff::AV_CHAN_SIDE_LEFT,
            ff::AV_CHAN_SIDE_RIGHT,
        ];
        let weights = at
            .iter()
            .zip(&lfe)
            .map(|(c, &lfe)| match (lfe, surround.contains(c)) {
                (true, _) => 0.0,
                (_, true) => 1.41,
                _ => 1.0,
            })
            .collect();
        Meter {
            channels,
            weights,
            lfe,
            front,
            k: KWeight::new(f64::from(rate)),
            state: vec![[0.0; 4]; channels + 1],
            mid: Vec::new(),
            rate: f64::from(rate),
            block: (rate as usize / 10).max(1),
            pos: 0,
            sums: vec![0.0; channels],
            mid_sum: 0.0,
            peak: 0.0,
            blocks: Vec::new(),
            tp: TruePeak::new(channels, rate),
        }
    }

    /// Measures interleaved samples.
    pub fn feed(&mut self, mut x: &[f64]) {
        self.tp.feed(x);
        while !x.is_empty() {
            let frames = (self.block - self.pos).min(x.len() / self.channels);
            let (now, rest) = x.split_at(frames * self.channels);
            self.k
                .energies(&mut self.state, now, self.channels, &mut self.sums);
            if let Front::Mid(l, r) = self.front {
                self.mid.clear();
                self.mid.extend(
                    now.chunks_exact(self.channels)
                        .map(|f| (f[l] + f[r]) * std::f64::consts::FRAC_1_SQRT_2),
                );
                let st = &mut self.state[self.channels..];
                self.k
                    .energies(st, &self.mid, 1, std::slice::from_mut(&mut self.mid_sum));
            }
            self.peak = self.peak.max(max_abs(now));
            self.pos += frames;
            if self.pos == self.block {
                self.end_block();
            }
            x = rest;
        }
    }

    fn end_block(&mut self) {
        let n = self.pos as f64;
        let of = |keep: &dyn Fn(usize) -> f64| -> f64 {
            self.sums
                .iter()
                .enumerate()
                .map(|(c, s)| s * keep(c))
                .sum::<f64>()
                / n
        };
        let loud = of(&|c| self.weights[c]);
        let all = of(&|c| f64::from(!self.lfe[c]));
        let front = match self.front {
            Front::Centre(c) => self.sums[c] / n,
            Front::Mid(..) => self.mid_sum / n,
            Front::None => 0.0,
        };
        self.blocks.push(Block {
            loud,
            all,
            front,
            peak: self.peak,
        });
        self.pos = 0;
        self.sums.fill(0.0);
        self.mid_sum = 0.0;
        self.peak = 0.0;
    }

    pub fn finish(mut self) -> Measured {
        if self.pos > 0 {
            self.end_block();
        }
        Measured {
            blocks: self.blocks,
            block_secs: self.block as f64 / self.rate,
            true_peak: 20.0 * self.tp.finish().log10(),
            front: match self.front {
                Front::Centre(_) => DialogueSource::Centre,
                Front::Mid(..) => DialogueSource::Mid,
                Front::None => DialogueSource::Programme,
            },
        }
    }
}

/// The K-weighting of BS.1770: a high shelf and a high pass. The standard
/// gives coefficients for 48 kHz; this is their analog form, as libebur128
/// derived it, for any rate.
struct KWeight {
    b: [f64; 3],
    a: [f64; 2],
    /// The numerator of the high pass is 1, -2, 1.
    h: [f64; 2],
}

impl KWeight {
    fn new(rate: f64) -> Self {
        let biquad = |f0: f64, q: f64| {
            let k = (std::f64::consts::PI * f0 / rate).tan();
            let a0 = 1.0 + k / q + k * k;
            let a = [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0];
            (k, a0, a)
        };
        let q = 0.7071752369554196;
        let (k, a0, a) = biquad(1681.974450955533, q);
        let vh = 10f64.powf(3.999843853973347 / 20.0);
        let vb = vh.powf(0.4996667741545416);
        let b = [
            (vh + vb * k / q + k * k) / a0,
            2.0 * (k * k - vh) / a0,
            (vh - vb * k / q + k * k) / a0,
        ];
        let (_, _, h) = biquad(38.13547087602444, 0.5003270373238773);
        KWeight { b, a, h }
    }

    /// Filters interleaved samples and adds the energy of every channel to
    /// `sums`. Groups of channels go through the SIMD lanes together.
    fn energies(&self, state: &mut [[f64; 4]], x: &[f64], channels: usize, sums: &mut [f64]) {
        let mut c = 0;
        while c < channels {
            let st = &mut state[c..];
            let e = &mut sums[c..];
            c += match channels - c {
                8.. => self.group::<8>(st, x, channels, c, e),
                6.. => self.group::<6>(st, x, channels, c, e),
                4.. => self.group::<4>(st, x, channels, c, e),
                2.. => self.group::<2>(st, x, channels, c, e),
                _ => self.group::<1>(st, x, channels, c, e),
            };
        }
    }

    fn group<const N: usize>(
        &self,
        state: &mut [[f64; 4]],
        x: &[f64],
        channels: usize,
        first: usize,
        sums: &mut [f64],
    ) -> usize {
        let mut s = [[0.0; N]; 4];
        for (i, st) in state.iter().take(N).enumerate() {
            for (k, v) in st.iter().enumerate() {
                s[k][i] = *v;
            }
        }
        let ([b0, b1, b2], [a1, a2], [h1, h2]) = (self.b, self.a, self.h);
        let mut sum = [0.0; N];
        for f in x.chunks_exact(channels) {
            let v: &[f64; N] = f[first..first + N].try_into().unwrap();
            for i in 0..N {
                let y = b0 * v[i] + s[0][i];
                s[0][i] = b1 * v[i] - a1 * y + s[1][i];
                s[1][i] = b2 * v[i] - a2 * y;
                let z = y + s[2][i];
                s[2][i] = s[3][i] - 2.0 * y - h1 * z;
                s[3][i] = y - h2 * z;
                sum[i] += z * z;
            }
        }
        for i in 0..N {
            sums[i] += sum[i];
            // what fades out must not end in (slow) denormal numbers
            state[i] = [0, 1, 2, 3].map(|k| if s[k][i].abs() < 1e-30 { 0.0 } else { s[k][i] });
        }
        N
    }
}

/// Largest absolute value.
pub(crate) fn max_abs(x: &[f64]) -> f64 {
    let mut m = [0.0f64; 8];
    let (chunks, rest) = x.as_chunks::<8>();
    for c in chunks {
        for (m, v) in m.iter_mut().zip(c) {
            let v = v.abs();
            *m = if v > *m { v } else { *m };
        }
    }
    let m = m.into_iter().fold(0.0, f64::max);
    rest.iter().fold(m, |m, v| m.max(v.abs()))
}

/// Frames that [`Interpolator::peak`] reads before and after its range.
pub(crate) const REACH: usize = 6;

/// Finds peaks between the samples: fourfold oversampling (less for high
/// sample rates) with a windowed sinc of 12 taps per phase, the size that
/// BS.1770 uses.
pub(crate) struct Interpolator {
    channels: usize,
    phases: Vec<[f64; 2 * REACH]>,
    /// Most that any phase can make out of samples up to 1.
    bound: f64,
    line: Vec<f64>,
}

impl Interpolator {
    pub fn new(channels: usize, rate: i32) -> Self {
        let factor = match rate {
            ..96_000 => 4,
            96_000..192_000 => 2,
            _ => 1,
        };
        let phases: Vec<[f64; 2 * REACH]> = (1..factor)
            .map(|p| {
                let mut h: [f64; 2 * REACH] = std::array::from_fn(|k| {
                    let d = k as f64 - (REACH - 1) as f64 - f64::from(p) / f64::from(factor);
                    let x = std::f64::consts::PI * d;
                    x.sin() / x * (0.5 + 0.5 * (x / REACH as f64).cos())
                });
                let sum: f64 = h.iter().sum();
                h.iter_mut().for_each(|v| *v /= sum);
                h
            })
            .collect();
        let bound = phases
            .iter()
            .map(|h| h.iter().map(|v| v.abs()).sum())
            .fold(1.0, f64::max);
        Interpolator {
            channels,
            phases,
            bound,
            line: Vec::new(),
        }
    }

    /// The true peak of the frames `a..b` of `x` over all channels, if it is
    /// above `floor`; else something that is not above it. Most of a film is
    /// far below the floor, which a look at the samples alone proves.
    pub fn peak(&mut self, x: &[f64], a: usize, b: usize, floor: f64) -> f64 {
        let ch = self.channels;
        let x = &x[(a - REACH) * ch..(b + REACH) * ch];
        let mut peak = max_abs(&x[REACH * ch..(REACH + b - a) * ch]);
        if max_abs(x) * self.bound <= floor {
            return peak;
        }
        for c in 0..ch {
            self.line.clear();
            self.line.extend(x[c..].iter().step_by(ch));
            if max_abs(&self.line) * self.bound <= floor.max(peak) {
                continue;
            }
            for w in self.line[1..].windows(2 * REACH).take(b - a) {
                for h in &self.phases {
                    let v: f64 = w.iter().zip(h).map(|(x, h)| x * h).sum();
                    peak = peak.max(v.abs());
                }
            }
        }
        peak
    }
}

/// The highest true peak of a stream.
struct TruePeak {
    channels: usize,
    ip: Interpolator,
    /// The last `2 * REACH` frames, then the new ones.
    buf: Vec<f64>,
    max: f64,
}

/// Frames that are looked at together.
const SEGMENT: usize = 64;

impl TruePeak {
    fn new(channels: usize, rate: i32) -> Self {
        TruePeak {
            channels,
            ip: Interpolator::new(channels, rate),
            buf: vec![0.0; 2 * REACH * channels],
            max: 0.0,
        }
    }

    fn feed(&mut self, x: &[f64]) {
        self.buf.extend_from_slice(x);
        let frames = self.buf.len() / self.channels;
        let mut a = REACH;
        while a < frames - REACH {
            let b = (a + SEGMENT).min(frames - REACH);
            self.max = self.max.max(self.ip.peak(&self.buf, a, b, self.max));
            a = b;
        }
        self.buf.drain(..self.buf.len() - 2 * REACH * self.channels);
    }

    fn finish(mut self) -> f64 {
        self.feed(&vec![0.0; REACH * self.channels]);
        self.max
    }
}
