// SPDX-License-Identifier: LGPL-2.1-or-later
//! Loudnorm statistics as printed by `print_format=json`.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};

/// The statistics block loudnorm prints in `uninit()`. All values are the
/// exact strings loudnorm formatted (`%.2f`), so they can be fed back into a
/// second pass without any re-formatting.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LoudnormStats {
    pub input_i: String,
    pub input_tp: String,
    pub input_lra: String,
    pub input_thresh: String,
    pub output_i: String,
    pub output_tp: String,
    pub output_lra: String,
    pub output_thresh: String,
    pub normalization_type: String,
    pub target_offset: String,
    /// What loudnorm's input meter produced (native backend, only when the
    /// run was asked to record it). Never part of the report; the pipeline
    /// moves it out of the statistics.
    #[serde(skip)]
    pub trace: Option<std::sync::Arc<crate::native::loudnorm::InTrace>>,
}

impl LoudnormStats {
    pub fn parse(json: &str) -> Result<Self> {
        serde_json::from_str(json).map_err(|e| Error::Stats(format!("{e}: {json:?}")))
    }

    pub fn is_linear(&self) -> bool {
        self.normalization_type == "linear"
    }

    /// Numeric view (NaN when loudnorm printed something unparsable).
    pub fn values(&self) -> StatsValues {
        let p = |s: &str| s.trim().parse::<f64>().unwrap_or(f64::NAN);
        StatsValues {
            input_i: p(&self.input_i),
            input_tp: p(&self.input_tp),
            input_lra: p(&self.input_lra),
            input_thresh: p(&self.input_thresh),
            output_i: p(&self.output_i),
            output_tp: p(&self.output_tp),
            output_lra: p(&self.output_lra),
            output_thresh: p(&self.output_thresh),
            target_offset: p(&self.target_offset),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StatsValues {
    pub input_i: f64,
    pub input_tp: f64,
    pub input_lra: f64,
    pub input_thresh: f64,
    pub output_i: f64,
    pub output_tp: f64,
    pub output_lra: f64,
    pub output_thresh: f64,
    pub target_offset: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_loudnorm_json() {
        let j = "{\n\t\"input_i\" : \"-25.86\",\n\t\"input_tp\" : \"0.11\",\n\t\"input_lra\" : \"16.40\",\n\t\"input_thresh\" : \"-37.06\",\n\t\"output_i\" : \"-16.50\",\n\t\"output_tp\" : \"-1.50\",\n\t\"output_lra\" : \"11.20\",\n\t\"output_thresh\" : \"-27.30\",\n\t\"normalization_type\" : \"dynamic\",\n\t\"target_offset\" : \"0.50\"\n}\n";
        let s = LoudnormStats::parse(j).unwrap();
        assert_eq!(s.input_i, "-25.86");
        assert!(!s.is_linear());
        assert_eq!(s.values().input_lra, 16.40);
    }

    #[test]
    fn handles_inf() {
        let j = r#"{"input_i":"-inf","input_tp":"-inf","input_lra":"0.00","input_thresh":"-70.00","output_i":"-inf","output_tp":"-inf","output_lra":"0.00","output_thresh":"-70.00","normalization_type":"dynamic","target_offset":"inf"}"#;
        let s = LoudnormStats::parse(j).unwrap();
        assert!(s.values().input_i.is_infinite());
        assert!(crate::params::Measured::from_stats(&s).is_none());
    }
}
