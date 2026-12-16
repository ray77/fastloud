// SPDX-License-Identifier: LGPL-2.1-or-later
//! Loudnorm parameters, mirroring the options of FFmpeg's `loudnorm` filter
//! (libavfilter/af_loudnorm.c). Defaults are the filter's defaults.

use crate::stats::LoudnormStats;
use serde::{Deserialize, Serialize};

/// Measured input values from a previous analysis pass, kept as the exact
/// strings loudnorm printed — the classic two-pass recipe feeds these strings
/// back verbatim, and FastLoud must do the same to stay bit-identical.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Measured {
    /// Integrated loudness, LUFS.
    pub i: String,
    /// Loudness range, LU.
    pub lra: String,
    /// True peak, dBTP.
    pub tp: String,
    /// Gating threshold, LUFS.
    pub thresh: String,
    /// `target_offset` of the analysis pass, used as `offset`.
    pub offset: String,
}

impl Measured {
    /// Builds pass-2 values from pass-1 statistics. Returns `None` when the
    /// statistics are not usable (e.g. `-inf` for digital silence), in which
    /// case loudnorm cannot run in linear mode anyway.
    pub fn from_stats(s: &LoudnormStats) -> Option<Self> {
        let all = [
            &s.input_i,
            &s.input_lra,
            &s.input_tp,
            &s.input_thresh,
            &s.target_offset,
        ];
        if all
            .iter()
            .any(|v| v.parse::<f64>().map_or(true, |x| !x.is_finite()))
        {
            return None;
        }
        Some(Measured {
            i: s.input_i.clone(),
            lra: s.input_lra.clone(),
            tp: s.input_tp.clone(),
            thresh: s.input_thresh.clone(),
            offset: s.target_offset.clone(),
        })
    }
}

/// What to normalize to. The defaults are those of FFmpeg's filter.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LoudnormParams {
    /// Integrated loudness target in LUFS (`I`, -70..-5, default -24).
    pub target_i: f64,
    /// Loudness range target in LU (`LRA`, 1..50, default 7).
    pub target_lra: f64,
    /// Maximum true peak in dBTP (`TP`, -9..0, default -2).
    pub target_tp: f64,
    /// Values from an analysis pass. Leave it `None` for
    /// [`normalize`](crate::normalize), which measures by itself.
    pub measured: Option<Measured>,
    /// Explicit `offset` (only used without `measured`).
    pub offset: Option<f64>,
    /// Normalize linearly if possible (`linear`, default true).
    pub linear: bool,
    /// Treat mono input as dual-mono (`dual_mono`, default false).
    pub dual_mono: bool,
}

impl Default for LoudnormParams {
    fn default() -> Self {
        LoudnormParams {
            target_i: -24.0,
            target_lra: 7.0,
            target_tp: -2.0,
            measured: None,
            offset: None,
            linear: true,
            dual_mono: false,
        }
    }
}

impl LoudnormParams {
    /// Checks the ranges; every function that takes parameters does this first.
    pub fn validate(&self) -> crate::Result<()> {
        let range = |name: &str, v: f64, lo: f64, hi: f64| {
            if !(lo..=hi).contains(&v) {
                crate::error::invalid(format!("{name} = {v} is out of range [{lo}, {hi}]"))
            } else {
                Ok(())
            }
        };
        range("integrated loudness target", self.target_i, -70.0, -5.0)?;
        range("loudness range target", self.target_lra, 1.0, 50.0)?;
        range("true peak target", self.target_tp, -9.0, 0.0)?;
        if let Some(o) = self.offset {
            range("offset", o, -99.0, 99.0)?;
        }
        Ok(())
    }

    /// The option list passed to the loudnorm filter, as `(name, value)`
    /// strings in the same textual form a user would type on the ffmpeg
    /// command line (Rust's float formatting is shortest-round-trip, so the
    /// parsed doubles are identical).
    pub fn filter_options(&self) -> Vec<(&'static str, String)> {
        let mut o = vec![
            ("I", self.target_i.to_string()),
            ("LRA", self.target_lra.to_string()),
            ("TP", self.target_tp.to_string()),
        ];
        if let Some(m) = &self.measured {
            o.push(("measured_I", m.i.clone()));
            o.push(("measured_LRA", m.lra.clone()));
            o.push(("measured_TP", m.tp.clone()));
            o.push(("measured_thresh", m.thresh.clone()));
            o.push(("offset", m.offset.clone()));
        } else if let Some(off) = self.offset {
            o.push(("offset", off.to_string()));
        }
        o.push(("linear", if self.linear { "true" } else { "false" }.into()));
        o.push((
            "dual_mono",
            if self.dual_mono { "true" } else { "false" }.into(),
        ));
        o
    }

    /// The equivalent `-af loudnorm=...` argument for the ffmpeg CLI
    /// (used to generate reference outputs).
    pub fn ffmpeg_filter_string(&self) -> String {
        let opts: Vec<String> = self
            .filter_options()
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        format!("loudnorm={}", opts.join(":"))
    }

    /// Whether loudnorm will run in linear mode (mirrors `init()` in
    /// af_loudnorm.c). Dynamic mode works at 192 kHz.
    pub fn expects_linear(&self) -> bool {
        let Some(m) = &self.measured else {
            return false;
        };
        if !self.linear {
            return false;
        }
        let p = |s: &str| s.parse::<f64>().unwrap_or(f64::NAN);
        let (mi, mlra, mtp, mth) = (p(&m.i), p(&m.lra), p(&m.tp), p(&m.thresh));
        let offset = self.target_i - mi;
        let offset_tp = mtp + offset;
        mtp != 99.0
            && mth != -70.0
            && mlra != 0.0
            && mi != 0.0
            && offset_tp <= self.target_tp
            && mlra <= self.target_lra
    }
}
