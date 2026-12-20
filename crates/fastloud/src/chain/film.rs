// SPDX-License-Identifier: LGPL-2.1-or-later
//! The chain of the film mode (`crate::film`, D32) with the interface of the
//! loudnorm chains: `conversion -> meter` in the first pass and
//! `conversion -> gain, limiter, meter -> conversion` in the second one.

use super::pipe::{Pipe, SendBox, Stage};
use super::{Conv, ConvStage, format_frame};
use crate::av::{ChannelLayout, Frame, FramePool, Recv};
use crate::error::Result;
use crate::film::apply::Apply;
use crate::film::meter::Meter;
use crate::film::{FilmParams, FilmPlan, Side, plan};
use crate::graph::{SinkFormat, SinkSpec};
use crate::stats::LoudnormStats;
use fastloud_ffi as ff;
use std::collections::VecDeque;
use std::sync::Arc;

pub struct FilmChain {
    pipe: Pipe,
    sink_format: SinkFormat,
}

impl FilmChain {
    /// Without `plan` the chain measures, and [`FilmChain::finish`] returns
    /// the plan in the statistics; with it the chain applies it.
    pub fn new(
        first: &Frame,
        time_base: ff::AVRational,
        params: &FilmParams,
        plan: Option<Arc<FilmPlan>>,
        sink_spec: &SinkSpec,
    ) -> Result<Self> {
        // Everything that changes the samples happens before the limiter.
        let up = Conv::new(
            first,
            time_base,
            &SinkSpec {
                sample_fmts: Some(vec![ff::AV_SAMPLE_FMT_DBL]),
                sample_rate: Some(sink_spec.sample_rate.unwrap_or(first.sample_rate())),
                ch_layout: sink_spec.downmix.clone(),
                downmix: None,
            },
            true,
        )?;
        let link = up.out_format().clone();
        let (layout, rate) = (link.ch_layout.clone(), link.sample_rate);
        let meter = Meter::new(&layout, rate);
        let mut stages: Vec<Box<dyn Stage>> = Vec::new();
        if !up.is_pass() {
            stages.push(Box::new(ConvStage(SendBox(up))));
        }
        let mut sink_format = link.clone();
        match plan {
            None => stages.push(Box::new(MeasureStage {
                meter,
                params: params.clone(),
            })),
            Some(plan) => {
                let proto = format_frame(ff::AV_SAMPLE_FMT_DBL, rate, &layout)?;
                let down = Conv::new(&proto, link.time_base, sink_spec, true)?;
                sink_format = down.out_format().clone();
                let channels = layout.nb_channels();
                stages.push(Box::new(SendBox(ApplyStage {
                    apply: Apply::new(plan.clone(), params.true_peak, channels, rate),
                    plan,
                    meter,
                    layout,
                    rate,
                    waiting: VecDeque::new(),
                    ready: Vec::new(),
                    pool: FramePool::new(),
                })));
                if !down.is_pass() {
                    stages.push(Box::new(ConvStage(SendBox(down))));
                }
            }
        }
        Ok(FilmChain {
            pipe: Pipe::new(stages)?,
            sink_format,
        })
    }

    pub fn sink_format(&self) -> Result<SinkFormat> {
        Ok(self.sink_format.clone())
    }

    pub fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
        self.pipe.push(frame)
    }

    pub fn pull(&mut self, frame: &mut Frame) -> Result<Recv> {
        self.pipe.pull(frame)
    }

    pub fn finish(self) -> Result<Option<LoudnormStats>> {
        self.pipe.finish()
    }
}

/// Measures and passes the frames on.
struct MeasureStage {
    meter: Meter,
    params: FilmParams,
}

impl Stage for MeasureStage {
    fn feed(&mut self, input: Option<Frame>, out: &mut Vec<Frame>) -> Result<()> {
        if let Some(f) = input {
            // SAFETY: the conversion in front delivers packed dbl
            self.meter.feed(unsafe { f.dbl_samples() });
            out.push(f);
        }
        Ok(())
    }

    fn finish(self: Box<Self>) -> Option<LoudnormStats> {
        Some(plan(&self.meter.finish(), &self.params))
    }
}

/// Applies a plan and measures the result. The frames keep their sizes and
/// timestamps, so sound and picture stay together whatever the input does.
struct ApplyStage {
    apply: Apply,
    plan: Arc<FilmPlan>,
    meter: Meter,
    layout: ChannelLayout,
    rate: i32,
    /// Timestamp and size of the frames that are in the limiter.
    waiting: VecDeque<(i64, usize)>,
    /// Samples that left it.
    ready: Vec<f64>,
    pool: FramePool,
}

impl Stage for SendBox<ApplyStage> {
    fn feed(&mut self, input: Option<Frame>, out: &mut Vec<Frame>) -> Result<()> {
        let s = &mut self.0;
        let before = s.ready.len();
        match input {
            Some(f) => {
                s.waiting.push_back((f.pts(), f.nb_samples()));
                // SAFETY: the conversion in front delivers packed dbl
                s.apply.feed(unsafe { f.dbl_samples() }, &mut s.ready);
            }
            None => s.apply.finish(&mut s.ready),
        }
        s.meter.feed(&s.ready[before..]);
        let channels = s.layout.nb_channels();
        let mut used = 0;
        while let Some(&(pts, n)) = s.waiting.front()
            && used + n * channels <= s.ready.len()
        {
            let mut f = s
                .pool
                .packed_audio(ff::AV_SAMPLE_FMT_DBL, s.rate, &s.layout, n)?;
            // SAFETY: a fresh frame of this format
            unsafe { f.dbl_samples_mut() }.copy_from_slice(&s.ready[used..used + n * channels]);
            f.set_pts(pts);
            out.push(f);
            used += n * channels;
            s.waiting.pop_front();
        }
        s.ready.drain(..used);
        Ok(())
    }

    fn finish(self: Box<Self>) -> Option<LoudnormStats> {
        let s = self.0;
        let m = s.meter.finish();
        let output = Side::new(&m.blocks, m.true_peak);
        Some(s.plan.limited(s.apply.limiter()).report(output))
    }
}
