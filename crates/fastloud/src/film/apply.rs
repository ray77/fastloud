// SPDX-License-Identifier: LGPL-2.1-or-later
//! Applies the gain of a [`FilmPlan`] and limits the true peaks.
//!
//! The limiter works in steps of 1 ms on all channels together. It looks
//! ahead: the gain goes down smoothly before a peak and comes back after it,
//! about 40 ms each. For every step the gain is an average of minima that all
//! include the step's own peak, so no peak gets through.

use super::FilmPlan;
use super::meter::{Interpolator, REACH};
use std::collections::VecDeque;
use std::sync::Arc;

/// A peak lowers the gain for this many steps before and after it ...
const HOLD: isize = 20;
/// ... and the gain is smoothed over this many to either side.
const EASE: isize = 18;

pub(crate) struct Apply {
    plan: Arc<FilmPlan>,
    channels: usize,
    rate: f64,
    step: usize,
    /// Highest allowed amplitude.
    ceiling: f64,
    ip: Interpolator,
    ease: Vec<f64>,
    /// Samples with the plan's gain that the limiter still needs; the first
    /// frame is frame `start - REACH` of the stream (`REACH` zeros lead in).
    buf: Vec<f64>,
    start: usize,
    frames_in: usize,
    frames_out: usize,
    /// Gain that keeps the peak of a step at the ceiling, from step
    /// `first_need` on; every step outside needs none.
    need: VecDeque<f64>,
    first_need: isize,
    /// Output is complete up to the middle of this step; the limiter's gain there.
    at: isize,
    gain: f64,
    // statistics
    lowest: f64,
    limited: u64,
    steps: u64,
}

impl Apply {
    pub fn new(plan: Arc<FilmPlan>, true_peak: f64, channels: usize, rate: i32) -> Self {
        let mut ease: Vec<f64> = (-EASE..=EASE)
            .map(|k| 0.5 + 0.5 * (std::f64::consts::PI * k as f64 / (EASE + 1) as f64).cos())
            .collect();
        let sum: f64 = ease.iter().sum();
        ease.iter_mut().for_each(|w| *w /= sum);
        Apply {
            plan,
            channels,
            rate: f64::from(rate),
            step: (rate as usize / 1000).max(1),
            ceiling: 10f64.powf(true_peak / 20.0),
            ip: Interpolator::new(channels, rate),
            ease,
            buf: vec![0.0; REACH * channels],
            start: 0,
            frames_in: 0,
            frames_out: 0,
            need: VecDeque::new(),
            first_need: 0,
            at: -1,
            gain: 1.0,
            lowest: 1.0,
            limited: 0,
            steps: 0,
        }
    }

    /// Takes interleaved samples; appends those that are done to `out`.
    pub fn feed(&mut self, x: &[f64], out: &mut Vec<f64>) {
        let from = self.buf.len();
        self.buf.extend_from_slice(x);
        let (ch, step) = (self.channels, self.step);
        let gain = |k: isize| {
            let secs = middle(k, step) as f64 / self.rate;
            10f64.powf(self.plan.at(secs) / 20.0)
        };
        let n = x.len() / ch;
        let mut pos = self.frames_in as isize;
        let end = pos + n as isize;
        let mut k = (pos - middle(0, step)).div_euclid(step as isize);
        let mut g0 = gain(k);
        let mut rest = &mut self.buf[from..];
        while pos < end {
            let g1 = gain(k + 1);
            let frames = (middle(k + 1, step).min(end) - pos) as usize;
            let (now, later) = rest.split_at_mut(frames * ch);
            ramp(now, ch, (pos - middle(k, step)) as usize, step, g0, g1);
            rest = later;
            pos += frames as isize;
            (k, g0) = (k + 1, g1);
        }
        self.frames_in += n;
        self.advance(false, out);
    }

    /// Appends the rest to `out`.
    pub fn finish(&mut self, out: &mut Vec<f64>) {
        let pad = self.step + REACH;
        self.buf.resize(self.buf.len() + pad * self.channels, 0.0);
        self.advance(true, out);
    }

    /// Most that the limiter took away (dB), and the share of the time in
    /// which it took away more than 0.5 dB.
    pub fn limiter(&self) -> (f64, f64) {
        (
            -20.0 * self.lowest.log10(),
            self.limited as f64 / self.steps.max(1) as f64,
        )
    }

    fn advance(&mut self, eof: bool, out: &mut Vec<f64>) {
        let (ch, step) = (self.channels, self.step);
        // frames of the stream in `buf`, the zeros behind its end included
        let end = self.start + self.buf.len() / ch - REACH;
        let mut k = self.first_need + self.need.len() as isize;
        while (k as usize + 1) * step + REACH <= end {
            let a = k as usize * step + REACH - self.start;
            let p = self.ip.peak(&self.buf, a, a + step, self.ceiling);
            self.need.push_back((self.ceiling / p).min(1.0));
            k += 1;
        }
        // The gain of a step depends on the needs HOLD + EASE steps around it.
        while self.frames_out < self.frames_in && (eof || self.at + 1 + HOLD + EASE < k) {
            if self.steps == 0 {
                self.gain = self.limit(self.at);
            }
            let next = self.limit(self.at + 1);
            let from = self.frames_out;
            let to = middle(self.at + 1, step).min(self.frames_in as isize) as usize;
            let a = from + REACH - self.start;
            let now = &mut self.buf[a * ch..(a + to - from) * ch];
            let phase = (from as isize - middle(self.at, step)) as usize;
            ramp(now, ch, phase, step, self.gain, next);
            out.extend_from_slice(now);
            self.frames_out = to;
            self.at += 1;
            self.gain = next;
            self.steps += 1;
            self.lowest = self.lowest.min(next);
            self.limited += u64::from(next < 0.944);
            while self.first_need < self.at - HOLD - EASE {
                self.need.pop_front();
                self.first_need += 1;
            }
        }
        // Output samples are limited in place, so the limiter's own look at
        // them must be over: it is, as it is far ahead.
        let keep = self.frames_out.min(k as usize * step);
        self.buf.drain(..(keep - self.start) * ch);
        self.start = keep;
    }

    /// The limiter's gain in the middle of step `k`.
    fn limit(&self, k: isize) -> f64 {
        let need = |i: isize| {
            let i = usize::try_from(i - self.first_need).ok();
            i.and_then(|i| self.need.get(i)).copied().unwrap_or(1.0)
        };
        let reach = HOLD + EASE;
        if (k - reach..=k + reach).all(|i| need(i) >= 1.0) {
            return 1.0;
        }
        let low = |i: isize| (i - HOLD..=i + HOLD).map(need).fold(1.0, f64::min);
        (k - EASE..).zip(&self.ease).map(|(i, w)| w * low(i)).sum()
    }
}

/// The frame in the middle of step `k`.
fn middle(k: isize, step: usize) -> isize {
    k * step as isize + step as isize / 2
}

/// Multiplies frames with a gain that goes from `g0` to `g1` in `step`
/// frames; the first frame is `phase` frames behind the start of that.
fn ramp(x: &mut [f64], channels: usize, phase: usize, step: usize, g0: f64, g1: f64) {
    if g0 == 1.0 && g1 == 1.0 {
        return;
    }
    let slope = (g1 - g0) / step as f64;
    for (i, f) in x.chunks_exact_mut(channels).enumerate() {
        let g = g0 + slope * (phase + i) as f64;
        f.iter_mut().for_each(|v| *v *= g);
    }
}
