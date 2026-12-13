// SPDX-License-Identifier: LGPL-2.1-or-later
//! The per-stream processing chain `conversion -> loudnorm -> conversion`,
//! provided by one of the backends:
//!
//! * [`Backend::Reference`]: FFmpeg's own loudnorm in a libavfilter graph
//!   ([`LoudnormGraph`]), the definition of correct output.
//! * [`Backend::Native`]: FastLoud's port (`crate::native`: loudnorm,
//!   ebur128 and the aresample/swresample conversions), bit-identical to the
//!   reference; conversions the port does not cover (integer sample formats,
//!   layout changes) fall back to libavfilter.
//! * [`Backend::NativeCRef`] (feature `cref`, diagnostics only): the native
//!   loudnorm on top of FFmpeg's compiled ebur128, conversions by
//!   libavfilter, to tell integration problems from port problems.
//!
//! The native chain reproduces the reference graph
//! `abuffer -> [aresample] -> loudnorm -> [aresample] -> aformat -> abuffersink`
//! as `convert graph -> native loudnorm -> convert graph`: the first graph
//! delivers exactly the frames libavfilter would queue on loudnorm's input
//! link (packed dbl at 192 kHz, or at the source rate in linear mode; same
//! time base), the second one converts loudnorm's output like the reference
//! graph's output side.

use crate::av::{ChannelLayout, Frame, Recv, sample_fmt_name};
use crate::error::{Result, check, invalid};
use crate::graph::{LoudnormGraph, SinkFormat, SinkSpec};
use crate::native::Ebur128Api;
use crate::native::loudnorm::{Loudnorm, input_sample_rate};
use crate::native::resample::{
    Config, InFrame, InSamples, OutFrame, OutSamples, Resampler, SampleFormat,
};
use crate::params::LoudnormParams;
use crate::stats::LoudnormStats;
use fastloud_ffi as ff;
use serde::Serialize;
use std::collections::VecDeque;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// libavfilter's loudnorm (FFmpeg itself).
    #[default]
    Reference,
    /// FastLoud's own engine (bit-identical port).
    Native,
    /// Native loudnorm with FFmpeg's compiled ebur128 (feature `cref`).
    #[serde(rename = "native-cref")]
    NativeCRef,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Reference => "reference",
            Backend::Native => "native",
            Backend::NativeCRef => "native-cref",
        }
    }
}

pub enum Chain {
    Reference(LoudnormGraph),
    Native(Box<NativeChain<crate::native::ebur128::Ebur128>>),
    #[cfg(feature = "cref")]
    NativeCRef(Box<NativeChain<crate::native::cref_impl::CRef>>),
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
            Backend::Native => Ok(Chain::Native(Box::new(NativeChain::new(
                first,
                time_base,
                params,
                sink_spec,
                stats_path.is_some(),
                true,
            )?))),
            #[cfg(feature = "cref")]
            Backend::NativeCRef => {
                if !fastloud_cref::AVAILABLE {
                    return invalid("native-cref: built without the FFmpeg reference objects");
                }
                Ok(Chain::NativeCRef(Box::new(NativeChain::new(
                    first,
                    time_base,
                    params,
                    sink_spec,
                    stats_path.is_some(),
                    false,
                )?)))
            }
            #[cfg(not(feature = "cref"))]
            Backend::NativeCRef => invalid("native-cref needs a build with the `cref` feature"),
        }
    }

    pub fn sink_format(&self) -> Result<SinkFormat> {
        match self {
            Chain::Reference(g) => g.sink_format(),
            Chain::Native(c) => c.sink_format(),
            #[cfg(feature = "cref")]
            Chain::NativeCRef(c) => c.sink_format(),
        }
    }

    /// Feeds a frame (takes its data), or signals EOF with `None`.
    pub fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
        match self {
            Chain::Reference(g) => g.push(frame),
            Chain::Native(c) => c.push(frame),
            #[cfg(feature = "cref")]
            Chain::NativeCRef(c) => c.push(frame),
        }
    }

    pub fn pull(&mut self, frame: &mut Frame) -> Result<Recv> {
        match self {
            Chain::Reference(g) => g.pull(frame),
            Chain::Native(c) => c.pull(frame),
            #[cfg(feature = "cref")]
            Chain::NativeCRef(c) => c.pull(frame),
        }
    }

    pub fn finish(self) -> Result<Option<LoudnormStats>> {
        match self {
            Chain::Reference(g) => g.finish(),
            Chain::Native(c) => Ok(c.finish()),
            #[cfg(feature = "cref")]
            Chain::NativeCRef(c) => Ok(c.finish()),
        }
    }
}

/// `convert -> native loudnorm -> convert` (see the module docs).
pub struct NativeChain<E: Ebur128Api> {
    up: Conv,
    ln: Loudnorm<E>,
    down: Conv,
    tmp: Frame,
    eof: bool,
}

impl<E: Ebur128Api> NativeChain<E> {
    /// `native_resample`: use the native aresample port where it applies
    /// (otherwise libavfilter converts).
    pub fn new(
        first: &Frame,
        time_base: ff::AVRational,
        params: &LoudnormParams,
        sink_spec: &SinkSpec,
        want_stats: bool,
        native_resample: bool,
    ) -> Result<Self> {
        // loudnorm's input link: packed dbl at the rate query_formats demands,
        // channel layout unchanged (loudnorm accepts any).
        let rate = input_sample_rate(params, first.sample_rate());
        let up = Conv::new(
            first,
            time_base,
            &SinkSpec {
                sample_fmts: Some(vec![ff::AV_SAMPLE_FMT_DBL]),
                sample_rate: Some(rate),
                ch_layout: None,
            },
            native_resample,
        )?;
        let link = up.out_format().clone();
        let ln = Loudnorm::new(
            params,
            want_stats,
            &link.ch_layout,
            link.sample_rate,
            link.time_base,
        )?;
        // loudnorm's output link has the input link's format and time base.
        let proto = format_frame(ff::AV_SAMPLE_FMT_DBL, link.sample_rate, &link.ch_layout)?;
        let down = Conv::new(&proto, link.time_base, sink_spec, native_resample)?;
        Ok(NativeChain {
            up,
            ln,
            down,
            tmp: Frame::new(),
            eof: false,
        })
    }

    pub fn sink_format(&self) -> Result<SinkFormat> {
        Ok(self.down.out_format().clone())
    }

    /// Feeds a frame (takes its data), or signals EOF with `None`.
    pub fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
        if self.eof {
            return invalid("native chain: input after EOF");
        }
        self.eof = frame.is_none();
        self.up.push(frame)?;
        loop {
            match self.up.pull(&mut self.tmp)? {
                Recv::Got => {
                    let r = self.ln.push(Some(&self.tmp));
                    self.tmp.unref();
                    r?;
                    self.drain_loudnorm()?;
                }
                Recv::Again => return Ok(()),
                Recv::Eof => {
                    self.ln.push(None)?;
                    self.drain_loudnorm()?;
                    return self.down.push(None);
                }
            }
        }
    }

    fn drain_loudnorm(&mut self) -> Result<()> {
        while let Some(mut f) = self.ln.pull() {
            self.down.push(Some(&mut f))?;
        }
        Ok(())
    }

    pub fn pull(&mut self, frame: &mut Frame) -> Result<Recv> {
        self.down.pull(frame)
    }

    /// loudnorm's statistics (if requested in [`NativeChain::new`]).
    pub fn finish(self) -> Option<LoudnormStats> {
        self.ln.finish()
    }
}

/// A single conversion step like the ones around loudnorm (public for the
/// benchmarks): native where the port applies and the backend is
/// [`Backend::Native`], libavfilter otherwise.
pub struct Converter(Conv);

impl Converter {
    pub fn new(
        backend: Backend,
        first: &Frame,
        time_base: ff::AVRational,
        spec: &SinkSpec,
    ) -> Result<Self> {
        Conv::new(first, time_base, spec, backend == Backend::Native).map(Converter)
    }

    /// Feeds a frame (takes its data), or signals EOF with `None`.
    pub fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
        self.0.push(frame)
    }

    pub fn pull(&mut self, frame: &mut Frame) -> Result<Recv> {
        self.0.pull(frame)
    }
}

/// One conversion step: what libavfilter's format negotiation inserts between
/// two links (an `aresample` with default options, or nothing).
enum Conv {
    /// Formats already match: libavfilter inserts no filter.
    Pass {
        out: SinkFormat,
        queue: VecDeque<Frame>,
        eof: bool,
    },
    /// The native aresample port.
    Native(Box<NativeConv>),
    /// libavfilter/libswresample (fallback, or by request).
    Graph {
        graph: LoudnormGraph,
        out: SinkFormat,
    },
}

struct NativeConv {
    rs: Resampler,
    in_fmt: SampleFormat,
    out: SinkFormat,
    ready: VecDeque<OutFrame>,
    buf: Vec<OutFrame>,
    eof: bool,
}

fn native_fmt(f: ff::AVSampleFormat) -> Option<SampleFormat> {
    match f {
        ff::AV_SAMPLE_FMT_FLT => Some(SampleFormat::Flt),
        ff::AV_SAMPLE_FMT_FLTP => Some(SampleFormat::Fltp),
        ff::AV_SAMPLE_FMT_DBL => Some(SampleFormat::Dbl),
        ff::AV_SAMPLE_FMT_DBLP => Some(SampleFormat::Dblp),
        _ => None,
    }
}

fn same_layout(a: &ChannelLayout, b: &ChannelLayout) -> bool {
    unsafe { ff::av_channel_layout_compare(a.as_ptr(), b.as_ptr()) == 0 }
}

impl Conv {
    /// The output format is always the one libavfilter negotiates for the
    /// same graph, so the native path can only differ in how, not in what,
    /// it converts.
    fn new(
        first: &Frame,
        time_base: ff::AVRational,
        spec: &SinkSpec,
        allow_native: bool,
    ) -> Result<Self> {
        let graph = LoudnormGraph::convert(first, time_base, spec)?;
        let out = graph.sink_format()?;
        let in_layout = unsafe { ChannelLayout::copy_from(&(*first.as_ptr()).ch_layout)? };
        let layout_kept = same_layout(&in_layout, &out.ch_layout);
        let what = format!(
            "{}@{} -> {}@{}",
            sample_fmt_name(first.format()),
            first.sample_rate(),
            sample_fmt_name(out.sample_fmt),
            out.sample_rate
        );
        if layout_kept && out.sample_fmt == first.format() && out.sample_rate == first.sample_rate()
        {
            log::debug!("conversion {what}: none");
            return Ok(Conv::Pass {
                out,
                queue: VecDeque::new(),
                eof: false,
            });
        }
        if allow_native
            && layout_kept
            && out.time_base.num == 1
            && out.time_base.den == out.sample_rate
            && let (Some(in_fmt), Some(out_fmt)) =
                (native_fmt(first.format()), native_fmt(out.sample_fmt))
            && let Ok(rs) = Resampler::new(Config {
                channels: in_layout.nb_channels(),
                in_fmt,
                in_rate: first.sample_rate(),
                out_fmt,
                out_rate: out.sample_rate,
                time_base: (time_base.num, time_base.den),
            })
        {
            log::debug!("conversion {what}: native");
            return Ok(Conv::Native(Box::new(NativeConv {
                rs,
                in_fmt,
                out,
                ready: VecDeque::new(),
                buf: Vec::new(),
                eof: false,
            })));
        }
        log::debug!("conversion {what}: libswresample");
        Ok(Conv::Graph { graph, out })
    }

    fn out_format(&self) -> &SinkFormat {
        match self {
            Conv::Pass { out, .. } | Conv::Graph { out, .. } => out,
            Conv::Native(n) => &n.out,
        }
    }

    /// Feeds a frame (takes its data), or signals EOF with `None`.
    fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
        match self {
            Conv::Graph { graph, .. } => graph.push(frame),
            Conv::Pass { queue, eof, .. } => {
                match frame {
                    Some(f) => queue.push_back(f.take()),
                    None => *eof = true,
                }
                Ok(())
            }
            Conv::Native(n) => {
                match frame {
                    Some(f) => {
                        n.push_frame(f)?;
                        f.unref();
                    }
                    None => {
                        n.rs.finish(&mut n.buf);
                        n.eof = true;
                    }
                }
                n.ready.extend(n.buf.drain(..));
                Ok(())
            }
        }
    }

    fn pull(&mut self, frame: &mut Frame) -> Result<Recv> {
        match self {
            Conv::Graph { graph, .. } => graph.pull(frame),
            Conv::Pass { queue, eof, .. } => match queue.pop_front() {
                Some(f) => {
                    *frame = f;
                    Ok(Recv::Got)
                }
                None if *eof => Ok(Recv::Eof),
                None => Ok(Recv::Again),
            },
            Conv::Native(n) => match n.ready.pop_front() {
                Some(o) => {
                    *frame = out_frame(o, &n.out)?;
                    Ok(Recv::Got)
                }
                None if n.eof => Ok(Recv::Eof),
                None => Ok(Recv::Again),
            },
        }
    }
}

impl NativeConv {
    fn push_frame(&mut self, f: &Frame) -> Result<()> {
        let ch = self.rs.config().channels;
        let nb = f.nb_samples();
        if f.format() != self.in_fmt_av()
            || f.channels() != ch
            || f.sample_rate() != self.rs.config().in_rate
        {
            return invalid("audio format changed mid-stream");
        }
        let pts = f.pts();
        // SAFETY: the frame holds `nb` samples of the checked format in
        // `extended_data` (one plane per channel, or one packed plane).
        unsafe {
            let ed = (*f.as_ptr()).extended_data;
            match self.in_fmt {
                SampleFormat::Fltp => {
                    let planes: Vec<&[f32]> = (0..ch)
                        .map(|c| std::slice::from_raw_parts(*ed.add(c) as *const f32, nb))
                        .collect();
                    self.rs.push(
                        &InFrame {
                            nb_samples: nb,
                            pts,
                            samples: InSamples::Fltp(&planes),
                        },
                        &mut self.buf,
                    );
                }
                SampleFormat::Dblp => {
                    let planes: Vec<&[f64]> = (0..ch)
                        .map(|c| std::slice::from_raw_parts(*ed.add(c) as *const f64, nb))
                        .collect();
                    self.rs.push(
                        &InFrame {
                            nb_samples: nb,
                            pts,
                            samples: InSamples::Dblp(&planes),
                        },
                        &mut self.buf,
                    );
                }
                SampleFormat::Flt => {
                    let s = std::slice::from_raw_parts(*ed as *const f32, nb * ch);
                    self.rs.push(
                        &InFrame {
                            nb_samples: nb,
                            pts,
                            samples: InSamples::Flt(s),
                        },
                        &mut self.buf,
                    );
                }
                SampleFormat::Dbl => {
                    let s = std::slice::from_raw_parts(*ed as *const f64, nb * ch);
                    self.rs.push(
                        &InFrame {
                            nb_samples: nb,
                            pts,
                            samples: InSamples::Dbl(s),
                        },
                        &mut self.buf,
                    );
                }
            }
        }
        Ok(())
    }

    fn in_fmt_av(&self) -> ff::AVSampleFormat {
        match self.in_fmt {
            SampleFormat::Flt => ff::AV_SAMPLE_FMT_FLT,
            SampleFormat::Fltp => ff::AV_SAMPLE_FMT_FLTP,
            SampleFormat::Dbl => ff::AV_SAMPLE_FMT_DBL,
            SampleFormat::Dblp => ff::AV_SAMPLE_FMT_DBLP,
        }
    }
}

/// An `AVFrame` (as the abuffersink would deliver it) from a native
/// resampler output frame.
fn out_frame(o: OutFrame, fmt: &SinkFormat) -> Result<Frame> {
    let mut f = format_frame(fmt.sample_fmt, fmt.sample_rate, &fmt.ch_layout)?;
    unsafe {
        let p = f.as_mut_ptr();
        (*p).nb_samples = o.nb_samples as i32;
        check(ff::av_frame_get_buffer(p, 0), || {
            "av_frame_get_buffer".into()
        })?;
        let ed = (*p).extended_data;
        fn copy<T: Copy>(dst: *mut u8, src: &[T]) {
            // SAFETY: the plane was allocated for at least `src.len()` values.
            unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut T, src.len()) }
        }
        match &o.samples {
            OutSamples::Fltp(planes) => {
                for (c, pl) in planes.iter().enumerate() {
                    copy(*ed.add(c), &pl[..o.nb_samples]);
                }
            }
            OutSamples::Dblp(planes) => {
                for (c, pl) in planes.iter().enumerate() {
                    copy(*ed.add(c), &pl[..o.nb_samples]);
                }
            }
            OutSamples::Flt(v) => copy(*ed, v),
            OutSamples::Dbl(v) => copy(*ed, v),
        }
    }
    f.set_pts(o.pts);
    f.set_duration(o.duration);
    f.set_time_base(fmt.time_base);
    Ok(f)
}

/// An empty frame that only describes a format (all `LoudnormGraph` needs to
/// set up its source).
fn format_frame(fmt: ff::AVSampleFormat, rate: i32, layout: &ChannelLayout) -> Result<Frame> {
    let mut f = Frame::new();
    unsafe {
        let p = f.as_mut_ptr();
        (*p).format = fmt;
        (*p).sample_rate = rate;
        check(
            ff::av_channel_layout_copy(&mut (*p).ch_layout, layout.as_ptr()),
            || "av_channel_layout_copy".into(),
        )?;
    }
    Ok(f)
}
