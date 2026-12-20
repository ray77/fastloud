// SPDX-License-Identifier: LGPL-2.1-or-later
//! Film mode: an alternative to loudnorm for films on loudspeakers
//! (docs/decisions.md D32).
//!
//! loudnorm follows the loudness of the last seconds with its gain, which is
//! audible as pumping when a quiet scene turns loud. The film mode gives the
//! whole film one gain that brings the dialogue to the target, and on top of
//! it only moves slowly: scenes well above the dialogue are turned down,
//! quiet ones lifted a little. The gain is computed from an analysis of the
//! whole film, so it is there before the loud scene begins. A true peak
//! limiter catches what remains.
//!
//! * [`meter`]: loudness per 100 ms and the share of the centre (pass 1)
//! * this file: the dialogue level and the gain over time, out of those
//! * [`apply`]: gain and limiter on the samples (pass 2)

pub(crate) mod apply;
pub(crate) mod meter;

use crate::error::{Result, invalid};
use crate::stats::LoudnormStats;
use meter::{Block, Measured};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// What the film mode ([`normalize_film`](crate::normalize_film)) aims at.
/// Write it with `..Default::default()`: fields may be added.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FilmParams {
    /// Loudness of the dialogue in LUFS (-40..-10, default -19). The default
    /// is about as loud as loudnorm with a target of -16 LUFS makes it.
    pub dialogue: f64,
    /// Maximum true peak in dBTP (-9..0, default -2).
    pub true_peak: f64,
    /// How much quiet scenes are lifted at most, in dB (0..20, default 6;
    /// 0 = not at all).
    pub lift: f64,
}

impl Default for FilmParams {
    fn default() -> Self {
        FilmParams {
            dialogue: -19.0,
            true_peak: -2.0,
            lift: 6.0,
        }
    }
}

impl FilmParams {
    /// Checks the ranges; [`normalize_film`](crate::normalize_film) does this first.
    pub fn validate(&self) -> Result<()> {
        for (name, v, lo, hi) in [
            ("dialogue loudness target", self.dialogue, -40.0, -10.0),
            ("true peak target", self.true_peak, -9.0, 0.0),
            ("lift of quiet scenes", self.lift, 0.0, 20.0),
        ] {
            if !(lo..=hi).contains(&v) {
                return invalid(format!("{name} = {v} is out of range [{lo}, {hi}]"));
            }
        }
        Ok(())
    }
}

/// What the dialogue loudness of a track was taken from.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum DialogueSource {
    /// Parts in which the centre channel carries nearly all of the sound.
    Centre,
    /// Without a centre channel: parts in which left and right are nearly
    /// the same.
    Mid,
    /// There are too few such parts (or the track is mono): the loudness of
    /// the whole programme.
    Programme,
}

/// What the film mode found and did for one audio stream.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[non_exhaustive]
pub struct FilmStats {
    /// Estimated loudness of the dialogue in the source, LUFS; `None` for
    /// silence (which stays as it is).
    pub dialogue: Option<f64>,
    /// What [`dialogue`](Self::dialogue) was taken from.
    pub dialogue_source: DialogueSource,
    /// The gain of the whole track, dB.
    pub gain: f64,
    /// Most that a quiet scene is lifted on top of `gain`, dB.
    pub max_lift: f64,
    /// Most that a loud scene is turned down against `gain`, dB (positive).
    pub max_cut: f64,
    /// Most that the peak limiter took away on top, dB (positive; only in
    /// the report of the second pass).
    pub limiter_max: Option<f64>,
    /// Share of the time in which the limiter took away more than 0.5 dB,
    /// 0 to 1 (only in the report of the second pass).
    pub limiter_share: Option<f64>,
}

/// What pass 1 leaves for pass 2: the gain over time.
#[derive(Debug, PartialEq)]
pub struct FilmPlan {
    /// Gain in dB for each block, at its middle.
    curve: Vec<f64>,
    /// Length of a block, seconds.
    block_secs: f64,
    /// Loudness of the source.
    input: Side,
    pub(crate) stats: FilmStats,
}

// Short-term loudness at block i: the 3 s from i - BEFORE to i + AFTER.
const BEFORE: usize = 14;
const AFTER: usize = 15;
/// Loudness below which nothing is taken for dialogue, LUFS.
const AUDIBLE: f64 = -60.0;
/// Share of the energy that the centre has during dialogue, and the mid
/// signal of left and right.
const CENTRE_SHARE: f64 = 0.8;
const MID_SHARE: f64 = 0.965;
/// Least share of the audible time, and least number of blocks, for an
/// estimate of the dialogue.
const MIN_SHARE: f64 = 0.05;
const MIN_BLOCKS: usize = 30;
/// Loud scenes: from this far above the dialogue (LU) only 1 dB of 3 remains.
const KNEE: f64 = 3.0;
const RATIO: f64 = 3.0;
/// Quiet scenes: from this far below the dialogue (LU) this share of the
/// distance is lifted; below `ROOM` (LU) it is background noise, which takes
/// over the lift of the scenes around it.
const QUIET: f64 = 2.0;
const QUIET_SHARE: f64 = 0.6;
const ROOM: f64 = 25.0;
/// How slowly the gain moves: standard deviation of the smoothing, in blocks.
const SMOOTH_LIFT: usize = 40;
const SMOOTH_CUT: usize = 10;

fn lufs(energy: f64) -> f64 {
    -0.691 + 10.0 * energy.log10()
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}

/// Mean over the 3 s around every block; at the ends over what is there.
fn around(blocks: &[Block], f: impl Fn(&Block) -> f64) -> Vec<f64> {
    let v: Vec<f64> = blocks.iter().map(f).collect();
    (0..v.len())
        .map(|i| mean(&v[i.saturating_sub(BEFORE)..(i + AFTER + 1).min(v.len())]))
        .collect()
}

/// What passes the two gates of BS.1770 and EBU Tech 3342 (absolute at
/// -70 LUFS, then `relative` to the mean), and the second threshold (LUFS).
fn gate(energies: &[f64], relative: f64) -> (Vec<f64>, f64) {
    let mut v: Vec<f64> = energies
        .iter()
        .copied()
        .filter(|&e| lufs(e) > -70.0)
        .collect();
    if v.is_empty() {
        return (v, -70.0);
    }
    let threshold = lufs(mean(&v)) + relative;
    v.retain(|&e| lufs(e) > threshold);
    (v, threshold)
}

/// Integrated loudness and threshold of a programme given in blocks of 100 ms.
fn integrated(energies: &[f64]) -> (f64, f64) {
    let w: Vec<f64> = energies.windows(4).map(mean).collect();
    let (v, threshold) = gate(&w, -10.0);
    if v.is_empty() {
        return (f64::NEG_INFINITY, threshold);
    }
    (lufs(mean(&v)), threshold)
}

/// Loudness range (EBU Tech 3342) of a programme given in blocks of 100 ms.
fn range(energies: &[f64]) -> f64 {
    let w: Vec<f64> = energies.windows(30).map(mean).collect();
    let (mut v, _) = gate(&w, -20.0);
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    let at = |p: f64| v[((v.len() - 1) as f64 * p + 0.5) as usize];
    lufs(at(0.95)) - lufs(at(0.10))
}

/// Estimates the loudness of the dialogue: of the parts in which the front
/// signal (centre or mid) carries nearly everything.
fn dialogue(blocks: &[Block], loud: &[f64], kind: DialogueSource) -> (Option<f64>, DialogueSource) {
    let audible = |i: &usize| lufs(loud[*i]) > AUDIBLE;
    let share = match kind {
        DialogueSource::Centre => CENTRE_SHARE,
        DialogueSource::Mid => MID_SHARE,
        DialogueSource::Programme => f64::INFINITY,
    };
    let front = around(blocks, |b| b.front);
    let all = around(blocks, |b| b.all);
    let time = (0..loud.len()).filter(audible).count();
    let speech: Vec<f64> = (0..loud.len())
        .filter(audible)
        .filter(|&i| front[i] > share * all[i])
        .map(|i| loud[i])
        .collect();
    if speech.len() >= MIN_BLOCKS && speech.len() as f64 >= MIN_SHARE * time as f64 {
        let (v, _) = gate(&speech, -10.0);
        return (Some(lufs(mean(&v))), kind);
    }
    let energies: Vec<f64> = blocks.iter().map(|b| b.loud).collect();
    let (i, _) = integrated(&energies);
    (i.is_finite().then_some(i), DialogueSource::Programme)
}

/// Smooths with a Gaussian of `sigma` blocks; the ends are continued.
fn smooth(v: &[f64], sigma: usize) -> Vec<f64> {
    let reach = 4 * sigma as isize;
    let mut w: Vec<f64> = (-reach..=reach)
        .map(|k| (-((k * k) as f64) / (2 * sigma * sigma) as f64).exp())
        .collect();
    let sum: f64 = w.iter().sum();
    w.iter_mut().for_each(|x| *x /= sum);
    let last = v.len() as isize - 1;
    (0..=last)
        .map(|i| {
            let at = |k: isize| v[(i + k).clamp(0, last) as usize];
            (-reach..=reach).zip(&w).map(|(k, w)| w * at(k)).sum()
        })
        .collect()
}

/// Fills the gaps of `v` with straight lines between their neighbours.
fn fill_gaps(v: &[Option<f64>]) -> Vec<f64> {
    let known: Vec<(usize, f64)> = (0..v.len()).filter_map(|i| Some((i, v[i]?))).collect();
    let (Some(&first), Some(&last)) = (known.first(), known.last()) else {
        return vec![0.0; v.len()];
    };
    let mut out = vec![first.1; v.len()];
    for w in known.windows(2) {
        let ((a, x), (b, y)) = (w[0], w[1]);
        for (i, o) in out[a..b].iter_mut().enumerate() {
            *o = x + (y - x) * i as f64 / (b - a) as f64;
        }
    }
    out[last.0..].fill(last.1);
    out
}

/// The slow gain changes on top of the fixed gain, in dB per block: the lift
/// of quiet scenes and the (negative) cut of loud ones. `s` is the short-term
/// loudness around every block, `dialogue` that of the dialogue.
fn moves(s: &[f64], dialogue: f64, max_lift: f64) -> (Vec<f64>, Vec<f64>) {
    let want: Vec<Option<f64>> = s
        .iter()
        .map(|&s| {
            let under = (dialogue - QUIET - s).max(0.0);
            (s >= dialogue - ROOM).then_some((under * QUIET_SHARE).min(max_lift))
        })
        .collect();
    let lift = smooth(&fill_gaps(&want), SMOOTH_LIFT);
    let over: Vec<f64> = s
        .iter()
        .zip(&lift)
        .map(|(s, l)| -(s + l - (dialogue + KNEE)).max(0.0) * (1.0 - 1.0 / RATIO))
        .collect();
    (lift, smooth(&over, SMOOTH_CUT))
}

/// Turns the measurements of pass 1 into the gain over time and a report. Its
/// output side is a forecast: the loudness with this gain, without limiter.
pub(crate) fn plan(m: &Measured, p: &FilmParams) -> LoudnormStats {
    let loud = around(&m.blocks, |b| b.loud);
    let (level, source) = dialogue(&m.blocks, &loud, m.front);
    let mut stats = FilmStats {
        dialogue: level,
        dialogue_source: source,
        gain: 0.0,
        max_lift: 0.0,
        max_cut: 0.0,
        limiter_max: None,
        limiter_share: None,
    };
    let mut curve = vec![0.0; m.blocks.len()];
    if let Some(level) = level {
        let s: Vec<f64> = loud.iter().map(|&e| lufs(e)).collect();
        let (lift, cut) = moves(&s, level, p.lift);
        stats.gain = p.dialogue - level;
        stats.max_lift = lift.iter().copied().fold(0.0, f64::max);
        stats.max_cut = cut.iter().copied().fold(0.0, |a, b| f64::max(a, -b));
        for (c, (l, d)) in curve.iter_mut().zip(lift.iter().zip(&cut)) {
            *c = stats.gain + l + d;
        }
    }
    let gained: Vec<Block> = m
        .blocks
        .iter()
        .zip(&curve)
        .map(|(b, g)| Block {
            loud: b.loud * 10f64.powf(g / 10.0),
            peak: b.peak * 10f64.powf(g / 20.0),
            ..*b
        })
        .collect();
    let peak = gained.iter().map(|b| b.peak).fold(0.0, f64::max);
    let input = Side::new(&m.blocks, m.true_peak);
    let output = Side::new(&gained, (20.0 * peak.log10()).min(p.true_peak));
    let plan = FilmPlan {
        curve,
        block_secs: m.block_secs,
        input,
        stats,
    };
    plan.report(output)
}

/// Loudness of the input or the output, formatted as loudnorm does it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Side {
    i: String,
    tp: String,
    lra: String,
    thresh: String,
}

impl Side {
    pub fn new(blocks: &[Block], true_peak: f64) -> Self {
        let e: Vec<f64> = blocks.iter().map(|b| b.loud).collect();
        let (i, threshold) = integrated(&e);
        Side {
            i: format!("{i:.2}"),
            tp: format!("{true_peak:.2}"),
            lra: format!("{:.2}", range(&e)),
            thresh: format!("{threshold:.2}"),
        }
    }
}

impl FilmPlan {
    /// The report of a pass in loudnorm's form, with the plan in it.
    pub(crate) fn report(self, output: Side) -> LoudnormStats {
        let input = self.input.clone();
        LoudnormStats {
            input_i: input.i,
            input_tp: input.tp,
            input_lra: input.lra,
            input_thresh: input.thresh,
            output_i: output.i,
            output_tp: output.tp,
            output_lra: output.lra,
            output_thresh: output.thresh,
            normalization_type: "film".into(),
            target_offset: "0.00".into(),
            trace: None,
            film: Some(Arc::new(self)),
        }
    }

    /// The same plan with what the limiter did: most that it took away (dB)
    /// and its share of the time.
    pub(crate) fn limited(&self, (max, share): (f64, f64)) -> Self {
        FilmPlan {
            curve: Vec::new(),
            input: self.input.clone(),
            stats: FilmStats {
                limiter_max: Some(max),
                limiter_share: Some(share),
                ..self.stats.clone()
            },
            ..*self
        }
    }

    /// Gain in dB at a time in seconds: straight lines between the middles of
    /// the blocks, constant before the first and after the last.
    fn at(&self, secs: f64) -> f64 {
        let Some(last) = self.curve.len().checked_sub(1) else {
            return 0.0;
        };
        let x = (secs / self.block_secs - 0.5).clamp(0.0, last as f64);
        let i = x as usize;
        let (a, b) = (self.curve[i], self.curve[(i + 1).min(last)]);
        a + (b - a) * (x - i as f64)
    }
}

#[cfg(test)]
mod tests;
