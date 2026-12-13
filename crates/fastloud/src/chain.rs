// SPDX-License-Identifier: LGPL-2.1-or-later
//! The per-stream processing chain `conversion -> loudnorm -> conversion`,
//! provided by one of the backends:
//!
//! * [`Backend::Reference`]: FFmpeg's own loudnorm in a libavfilter graph
//!   ([`LoudnormGraph`]), the definition of correct output.
//! * [`Backend::Native`]: FastLoud's port (`crate::native`), bit-identical to
//!   the reference, with the conversions still done by libavfilter.

use crate::av::{Frame, Recv};
use crate::error::{Result, invalid};
use crate::graph::{LoudnormGraph, SinkFormat, SinkSpec};
use crate::params::LoudnormParams;
use crate::stats::LoudnormStats;
use fastloud_ffi as ff;
use serde::Serialize;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// libavfilter's loudnorm (FFmpeg itself).
    #[default]
    Reference,
    /// FastLoud's own engine (bit-identical port).
    Native,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Reference => "reference",
            Backend::Native => "native",
        }
    }
}

pub enum Chain {
    Reference(LoudnormGraph),
}

impl Chain {
    /// Builds the chain for frames shaped like `first`; with `stats_path`
    /// the loudnorm statistics are returned by [`Chain::finish`].
    pub fn new(
        backend: Backend,
        first: &Frame,
        time_base: ff::AVRational,
        params: &LoudnormParams,
        sink_spec: &SinkSpec,
        stats_path: Option<&Path>,
    ) -> Result<Self> {
        match backend {
            Backend::Reference => Ok(Chain::Reference(LoudnormGraph::new(
                first, time_base, params, sink_spec, stats_path,
            )?)),
            Backend::Native => invalid("the native backend is not available yet"),
        }
    }

    pub fn sink_format(&self) -> Result<SinkFormat> {
        match self {
            Chain::Reference(g) => g.sink_format(),
        }
    }

    /// Feeds a frame (takes its data), or signals EOF with `None`.
    pub fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
        match self {
            Chain::Reference(g) => g.push(frame),
        }
    }

    pub fn pull(&mut self, frame: &mut Frame) -> Result<Recv> {
        match self {
            Chain::Reference(g) => g.pull(frame),
        }
    }

    pub fn finish(self) -> Result<Option<LoudnormStats>> {
        match self {
            Chain::Reference(g) => g.finish(),
        }
    }
}
