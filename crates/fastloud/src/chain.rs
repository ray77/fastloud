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

use crate::av::{ChannelLayout, Frame, FramePool, Recv, sample_fmt_name};
use crate::error::{Result, check, invalid};
use crate::graph::{LoudnormGraph, SinkFormat, SinkSpec};
use crate::native::Ebur128Api;
use crate::native::loudnorm::{InMeter, InTrace, Loudnorm, input_sample_rate};
use crate::native::resample::{
    Config, InFrame, InSamples, OutFrame, OutSamples, Resampler, SampleFormat,
};
use crate::params::LoudnormParams;
use crate::stats::LoudnormStats;
use fastloud_ffi as ff;
use pipe::{Pipe, SendBox, Stage};
use serde::Serialize;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

mod pipe;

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

/// What a native chain does with loudnorm's input-side measurements
/// (`r128_in`; docs/decisions.md D12).
#[derive(Clone, Debug, Default)]
pub enum InTraceMode {
    /// Measure as usual.
    #[default]
    Off,
    /// Measure as usual and hand the measures out with the statistics
    /// ([`LoudnormStats::trace`]).
    Record,
    /// Take the measures from an earlier run over the same input instead of
    /// measuring, if the trace fits this chain (see [`Chain::replaying`]).
    Replay(Arc<InTrace>),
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
        Self::new_traced(
            backend,
            first,
            time_base,
            params,
            sink_spec,
            stats_path,
            InTraceMode::Off,
        )
    }

    /// [`Chain::new`] with a choice for the input measurements. Only the
    /// native backends take part; for `reference` the mode has no effect
    /// (no trace is recorded, none replayed).
    pub fn new_traced(
        backend: Backend,
        first: &Frame,
        time_base: ff::AVRational,
        params: &LoudnormParams,
        sink_spec: &SinkSpec,
        stats_path: Option<&Path>,
        trace: InTraceMode,
    ) -> Result<Self> {
        match backend {
            Backend::Reference => Ok(Chain::Reference(LoudnormGraph::new(
                first, time_base, params, sink_spec, stats_path,
            )?)),
            Backend::Native => Ok(Chain::Native(Box::new(NativeChain::new_traced(
                first,
                time_base,
                params,
                sink_spec,
                stats_path.is_some(),
                true,
                threads_default(),
                trace,
            )?))),
            #[cfg(feature = "cref")]
            Backend::NativeCRef => {
                if !fastloud_cref::AVAILABLE {
                    return invalid("native-cref: built without the FFmpeg reference objects");
                }
                Ok(Chain::NativeCRef(Box::new(NativeChain::new_traced(
                    first,
                    time_base,
                    params,
                    sink_spec,
                    stats_path.is_some(),
                    false,
                    threads_default(),
                    trace,
                )?)))
            }
            #[cfg(not(feature = "cref"))]
            Backend::NativeCRef => invalid("native-cref needs a build with the `cref` feature"),
        }
    }

    /// Whether this chain takes loudnorm's input measures from a trace
    /// ([`InTraceMode::Replay`]) instead of measuring.
    pub fn replaying(&self) -> bool {
        match self {
            Chain::Reference(_) => false,
            Chain::Native(c) => c.replaying,
            #[cfg(feature = "cref")]
            Chain::NativeCRef(c) => c.replaying,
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
            Chain::Native(c) => c.finish(),
            #[cfg(feature = "cref")]
            Chain::NativeCRef(c) => c.finish(),
        }
    }
}

/// Whether the native chain runs its stages in threads: on unless the
/// environment says `FASTLOUD_THREADS=0`.
pub fn threads_default() -> bool {
    std::env::var("FASTLOUD_THREADS").map_or(true, |v| v != "0")
}

/// `convert -> native loudnorm -> convert` (see the module docs), either
/// serial (in the caller's thread) or as a pipeline of threads ([`pipe`]).
pub struct NativeChain<E: Ebur128Api> {
    mode: Mode<E>,
    sink_format: SinkFormat,
    replaying: bool,
}

enum Mode<E: Ebur128Api> {
    Serial(Box<Serial<E>>),
    Threaded(Pipe),
}

struct Serial<E: Ebur128Api> {
    up: Conv,
    ln: Loudnorm<E>,
    down: Conv,
    tmp: Frame,
    eof: bool,
}

impl<E: Ebur128Api + Send + 'static> NativeChain<E> {
    /// `native_resample`: use the native aresample port where it applies
    /// (otherwise libavfilter converts). `threads`: run up conversion,
    /// loudnorm and down conversion (and loudnorm's output-side meter) in
    /// separate threads; conversions that are no-ops cost no thread. The
    /// output is identical either way.
    pub fn new(
        first: &Frame,
        time_base: ff::AVRational,
        params: &LoudnormParams,
        sink_spec: &SinkSpec,
        want_stats: bool,
        native_resample: bool,
        threads: bool,
    ) -> Result<Self> {
        Self::new_traced(
            first,
            time_base,
            params,
            sink_spec,
            want_stats,
            native_resample,
            threads,
            InTraceMode::Off,
        )
    }

    /// [`NativeChain::new`] with a choice for loudnorm's input measures.
    /// With a replay that fits (same channels/layout/rate/`dual_mono`,
    /// dynamic start) the chain has no input meter at all; it is on the
    /// caller to feed the very input the trace was recorded from.
    #[allow(clippy::too_many_arguments)]
    pub fn new_traced(
        first: &Frame,
        time_base: ff::AVRational,
        params: &LoudnormParams,
        sink_spec: &SinkSpec,
        want_stats: bool,
        native_resample: bool,
        threads: bool,
        trace: InTraceMode,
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
        let mut ln = Loudnorm::new(
            params,
            want_stats,
            &link.ch_layout,
            link.sample_rate,
            link.time_base,
        )?;
        // loudnorm's output link has the input link's format and time base.
        let proto = format_frame(ff::AV_SAMPLE_FMT_DBL, link.sample_rate, &link.ch_layout)?;
        let down = Conv::new(&proto, link.time_base, sink_spec, native_resample)?;
        let sink_format = down.out_format().clone();
        let replaying = match &trace {
            InTraceMode::Off => false,
            InTraceMode::Record => {
                ln.record_in_trace()?;
                false
            }
            InTraceMode::Replay(t) => ln.replay_in_trace(t)?,
        };
        let mode = if threads {
            ln.enable_offload_out();
            let meter = if replaying {
                None
            } else {
                Some(ln.split_in_meter()?)
            };
            let mut stages: Vec<Box<dyn Stage>> = Vec::new();
            if !up.is_pass() {
                stages.push(Box::new(ConvStage(SendBox(up))));
            }
            if let Some(meter) = meter {
                stages.push(Box::new(InMeterStage {
                    meter,
                    held: std::collections::VecDeque::new(),
                }));
            }
            stages.push(Box::new(LoudnormStage(SendBox(ln))));
            if !down.is_pass() {
                stages.push(Box::new(ConvStage(SendBox(down))));
            }
            Mode::Threaded(Pipe::new(stages)?)
        } else {
            Mode::Serial(Box::new(Serial {
                up,
                ln,
                down,
                tmp: Frame::new(),
                eof: false,
            }))
        };
        Ok(NativeChain {
            mode,
            sink_format,
            replaying,
        })
    }

    pub fn sink_format(&self) -> Result<SinkFormat> {
        Ok(self.sink_format.clone())
    }

    /// Feeds a frame (takes its data), or signals EOF with `None`.
    pub fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
        match &mut self.mode {
            Mode::Serial(s) => s.push(frame),
            Mode::Threaded(p) => p.push(frame),
        }
    }

    /// With threads, `Again` also means "not ready yet"; after EOF was
    /// pushed this blocks until a frame or `Eof` is available.
    pub fn pull(&mut self, frame: &mut Frame) -> Result<Recv> {
        match &mut self.mode {
            Mode::Serial(s) => s.down.pull(frame),
            Mode::Threaded(p) => p.pull(frame),
        }
    }

    /// loudnorm's statistics (if requested in [`NativeChain::new`]); joins
    /// all threads.
    pub fn finish(self) -> Result<Option<LoudnormStats>> {
        match self.mode {
            Mode::Serial(s) => Ok(s.ln.finish()),
            Mode::Threaded(p) => p.finish(),
        }
    }
}

impl<E: Ebur128Api + Send + 'static> Serial<E> {
    fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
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
}

/// A conversion as a pipeline stage.
struct ConvStage(SendBox<Conv>);

impl Stage for ConvStage {
    fn feed(&mut self, input: Option<Frame>, out: &mut Vec<Frame>) -> Result<()> {
        let conv = &mut self.0.0;
        match input {
            Some(mut f) => conv.push(Some(&mut f))?,
            None => conv.push(None)?,
        }
        loop {
            let mut f = Frame::new();
            match conv.pull(&mut f)? {
                Recv::Got => out.push(f),
                Recv::Again | Recv::Eof => return Ok(()),
            }
        }
    }
}

/// loudnorm's input-side loudness meter, one stage ahead of the filter. It
/// forwards every frame unchanged, after the measures of all chunks that
/// frame completed were sent; with deferred queries that can be up to one
/// ring cycle (3 s) later, so frames wait in `held` (each with the number of
/// measures that must be out first).
struct InMeterStage<E: Ebur128Api> {
    meter: InMeter<E>,
    held: std::collections::VecDeque<(Frame, u64)>,
}

/// Output queue of the deferred input meter in samples: one 3 s ring cycle at
/// 192 kHz (what it releases at once) plus a quarter.
const DEFERRED_QUEUE_SAMPLES: usize = 720_000;

impl<E: Ebur128Api + Send + 'static> Stage for InMeterStage<E> {
    fn out_budget(&self) -> Option<usize> {
        self.meter.is_deferred().then_some(DEFERRED_QUEUE_SAMPLES)
    }

    fn feed(&mut self, input: Option<Frame>, out: &mut Vec<Frame>) -> Result<()> {
        self.meter.push(input.as_ref())?;
        if let Some(f) = input {
            self.held.push_back((f, self.meter.issued()));
        }
        while self
            .held
            .front()
            .is_some_and(|(_, need)| *need <= self.meter.sent())
        {
            out.push(self.held.pop_front().expect("checked").0);
        }
        Ok(())
    }
}

/// The native loudnorm as a pipeline stage; returns the statistics.
struct LoudnormStage<E: Ebur128Api>(SendBox<Loudnorm<E>>);

impl<E: Ebur128Api + Send + 'static> Stage for LoudnormStage<E> {
    fn feed(&mut self, input: Option<Frame>, out: &mut Vec<Frame>) -> Result<()> {
        let ln = &mut self.0.0;
        ln.push(input.as_ref())?;
        while let Some(f) = ln.pull() {
            out.push(f);
        }
        Ok(())
    }

    fn finish(self: Box<Self>) -> Option<LoudnormStats> {
        self.0.0.finish()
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
    /// Buffers of the packed output frames.
    pool: FramePool,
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
                pool: FramePool::new(),
            })));
        }
        log::debug!("conversion {what}: libswresample");
        Ok(Conv::Graph { graph, out })
    }

    fn is_pass(&self) -> bool {
        matches!(self, Conv::Pass { .. })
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
                    *frame = out_frame(&o, &n.out, &mut n.pool)?;
                    n.rs.recycle(o.samples);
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
/// The frame `abuffersink` would deliver for `o`; packed formats get a
/// pooled buffer (the large 192 kHz frames), planar ones a fresh one.
fn out_frame(o: &OutFrame, fmt: &SinkFormat, pool: &mut FramePool) -> Result<Frame> {
    let packed = matches!(o.samples, OutSamples::Flt(_) | OutSamples::Dbl(_));
    let mut f = if packed {
        pool.packed_audio(
            fmt.sample_fmt,
            fmt.sample_rate,
            &fmt.ch_layout,
            o.nb_samples,
        )?
    } else {
        format_frame(fmt.sample_fmt, fmt.sample_rate, &fmt.ch_layout)?
    };
    unsafe {
        let p = f.as_mut_ptr();
        if !packed {
            (*p).nb_samples = o.nb_samples as i32;
            check(ff::av_frame_get_buffer(p, 0), || {
                "av_frame_get_buffer".into()
            })?;
        }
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
            OutSamples::Flt(v) => copy(*ed, &v[..o.nb_samples * fmt.ch_layout.nb_channels()]),
            OutSamples::Dbl(v) => copy(*ed, &v[..o.nb_samples * fmt.ch_layout.nb_channels()]),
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

#[cfg(test)]
#[allow(clippy::type_complexity)]
mod tests {
    use super::*;
    use crate::native::ebur128::Ebur128;
    use crate::params::Measured;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Shape {
        Music,
        QuietThenLoud,
        Silence,
    }

    fn layout(ch: usize) -> ChannelLayout {
        let mut l = ff::AVChannelLayout::default();
        unsafe { ff::av_channel_layout_default(&mut l, ch as i32) };
        ChannelLayout(l)
    }

    /// Source frames in `fmt` (flt/fltp/dbl), `sizes` cycled, pts in 1/rate.
    fn source(
        fmt: ff::AVSampleFormat,
        rate: i32,
        ch: usize,
        secs: f64,
        shape: Shape,
        sizes: &[usize],
        seed: u64,
    ) -> Vec<Frame> {
        let total = (secs * rate as f64) as usize;
        let mut rng = Lcg(seed);
        let lay = layout(ch);
        let mut frames = Vec::new();
        let (mut pos, mut k) = (0usize, 0usize);
        while pos < total {
            let n = sizes[k % sizes.len()].min(total - pos);
            k += 1;
            let mut vals = Vec::with_capacity(n * ch); // interleaved
            for i in 0..n {
                let t = (pos + i) as f64 / rate as f64;
                let env = match shape {
                    Shape::Silence => 0.0,
                    Shape::Music => {
                        let burst = if (t % 4.0) < 0.5 { 2.0 } else { 1.0 };
                        (0.35 + 0.3 * (t * 0.37).sin()) * burst * (0.2 + 0.8 * (t / 6.0).min(1.0))
                    }
                    Shape::QuietThenLoud => {
                        if t < secs / 2.0 {
                            0.003
                        } else {
                            0.5
                        }
                    }
                };
                for c in 0..ch {
                    let f0 = 110.0 * (c as f64 + 1.0);
                    let tone = (2.0 * std::f64::consts::PI * f0 * t).sin();
                    vals.push(env * (0.6 * tone + 0.4 * rng.next()));
                }
            }
            let mut f = Frame::new();
            unsafe {
                let p = f.as_mut_ptr();
                (*p).format = fmt;
                (*p).nb_samples = n as i32;
                (*p).sample_rate = rate;
                ff::av_channel_layout_copy(&mut (*p).ch_layout, lay.as_ptr());
                assert!(ff::av_frame_get_buffer(p, 0) >= 0);
                let ed = (*p).extended_data;
                match fmt {
                    ff::AV_SAMPLE_FMT_DBL => {
                        std::ptr::copy_nonoverlapping(vals.as_ptr(), *ed as *mut f64, n * ch)
                    }
                    ff::AV_SAMPLE_FMT_FLT => {
                        for (i, v) in vals.iter().enumerate() {
                            *(*ed as *mut f32).add(i) = *v as f32;
                        }
                    }
                    ff::AV_SAMPLE_FMT_FLTP => {
                        for c in 0..ch {
                            for i in 0..n {
                                *(*ed.add(c) as *mut f32).add(i) = vals[i * ch + c] as f32;
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            }
            f.set_pts(pos as i64);
            f.set_duration(n as i64);
            f.set_time_base(ff::av_make_q(1, rate));
            frames.push(f);
            pos += n;
        }
        frames
    }

    struct Out {
        frames: Vec<(Vec<u8>, usize, i64, i64, (i32, i32))>,
        stats: Option<LoudnormStats>,
        eof_again: bool,
        replaying: bool,
    }

    fn run(
        frames: &[Frame],
        params: &LoudnormParams,
        spec: &SinkSpec,
        threads: bool,
        native_resample: bool,
        stats: bool,
    ) -> Result<Out> {
        run_traced(
            frames,
            params,
            spec,
            threads,
            native_resample,
            stats,
            InTraceMode::Off,
        )
    }

    fn run_traced(
        frames: &[Frame],
        params: &LoudnormParams,
        spec: &SinkSpec,
        threads: bool,
        native_resample: bool,
        stats: bool,
        trace: InTraceMode,
    ) -> Result<Out> {
        let tb = ff::av_make_q(1, frames[0].sample_rate());
        let mut c = NativeChain::<Ebur128>::new_traced(
            &frames[0],
            tb,
            params,
            spec,
            stats,
            native_resample,
            threads,
            trace,
        )?;
        let replaying = c.replaying;
        let mut out = Vec::new();
        let mut f = Frame::new();
        let mut grab = |c: &mut NativeChain<Ebur128>, out: &mut Vec<_>| -> Result<Recv> {
            loop {
                match c.pull(&mut f)? {
                    Recv::Got => {
                        let mut b = Vec::new();
                        f.append_packed_bytes(&mut b);
                        let t = f.time_base();
                        out.push((b, f.nb_samples(), f.pts(), f.duration(), (t.num, t.den)));
                        f.unref();
                    }
                    r => return Ok(r),
                }
            }
        };
        for fr in frames {
            let mut r = fr.new_ref()?;
            c.push(Some(&mut r))?;
            let _ = grab(&mut c, &mut out)?;
        }
        c.push(None)?;
        let r = grab(&mut c, &mut out)?;
        assert!(matches!(r, Recv::Eof), "pull after EOF must end in Eof");
        // Eof is sticky.
        let eof_again = matches!(c.pull(&mut f)?, Recv::Eof);
        Ok(Out {
            frames: out,
            stats: c.finish()?,
            eof_again,
            replaying,
        })
    }

    fn same(a: &Out, b: &Out, ctx: &str) {
        assert_eq!(a.frames.len(), b.frames.len(), "{ctx}: frame count");
        for (i, (x, y)) in a.frames.iter().zip(&b.frames).enumerate() {
            assert!(x == y, "{ctx}: frame {i} differs");
        }
        assert!(a.eof_again && b.eof_again, "{ctx}: sticky eof");
        assert_eq!(a.stats, b.stats, "{ctx}: stats");
    }

    fn sink(fmt: ff::AVSampleFormat, rate: i32) -> SinkSpec {
        SinkSpec {
            sample_fmts: Some(vec![fmt]),
            sample_rate: Some(rate),
            ch_layout: None,
        }
    }

    fn dynamic() -> LoudnormParams {
        LoudnormParams {
            target_i: -16.0,
            target_lra: 11.0,
            target_tp: -1.5,
            ..Default::default()
        }
    }

    fn linear() -> LoudnormParams {
        LoudnormParams {
            target_i: -24.0,
            target_lra: 25.0,
            target_tp: -2.0,
            measured: Some(Measured {
                i: "-30.00".into(),
                lra: "5.00".into(),
                tp: "-10.00".into(),
                thresh: "-40.00".into(),
                offset: "0.30".into(),
            }),
            ..Default::default()
        }
    }

    /// Second pass of a two-pass run that stays dynamic (measured values,
    /// but `linear=false`).
    fn two_pass_dynamic() -> LoudnormParams {
        LoudnormParams {
            linear: false,
            ..linear()
        }
    }

    fn dual_mono() -> LoudnormParams {
        LoudnormParams {
            dual_mono: true,
            ..dynamic()
        }
    }

    #[test]
    fn threaded_equals_serial() {
        let cases: Vec<(
            &str,
            ff::AVSampleFormat,
            i32,
            usize,
            f64,
            Shape,
            LoudnormParams,
            SinkSpec,
        )> = vec![
            (
                "dyn 48k flt st 12s",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                12.0,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "dyn 44.1k fltp 5.1 8s",
                ff::AV_SAMPLE_FMT_FLTP,
                44100,
                6,
                8.0,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLTP, 44100),
            ),
            (
                "dyn 96k mono quiet->loud",
                ff::AV_SAMPLE_FMT_FLT,
                96000,
                1,
                9.0,
                Shape::QuietThenLoud,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 96000),
            ),
            (
                "dyn analysis dbl@192k",
                ff::AV_SAMPLE_FMT_FLTP,
                48000,
                2,
                7.0,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_DBL, 192000),
            ),
            (
                "dyn 192k source (no up/down)",
                ff::AV_SAMPLE_FMT_DBL,
                192000,
                2,
                4.0,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_DBL, 192000),
            ),
            (
                "dyn 22.05k",
                ff::AV_SAMPLE_FMT_FLT,
                22050,
                2,
                6.0,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 22050),
            ),
            (
                "dyn short 1s",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                1.0,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "dyn 3.0s edge",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                3.0,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "dyn 3.1s edge",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                3.1,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "dyn 10 ms",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                0.01,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "dyn silence",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                6.0,
                Shape::Silence,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "lin 48k flt",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                10.0,
                Shape::Music,
                linear(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "lin 44.1k fltp 5.1",
                ff::AV_SAMPLE_FMT_FLTP,
                44100,
                6,
                6.0,
                Shape::Music,
                linear(),
                sink(ff::AV_SAMPLE_FMT_FLTP, 44100),
            ),
            (
                "lin short",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                1,
                0.5,
                Shape::Music,
                linear(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "2-pass dynamic 48k",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                11.0,
                Shape::Music,
                two_pass_dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "2-pass dynamic quiet->loud",
                ff::AV_SAMPLE_FMT_FLTP,
                44100,
                6,
                9.0,
                Shape::QuietThenLoud,
                two_pass_dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLTP, 44100),
            ),
            (
                "dyn mono dual_mono 8s",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                1,
                8.0,
                Shape::Music,
                dual_mono(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "dyn mono dual_mono short 2s (linear switch)",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                1,
                2.0,
                Shape::Music,
                dual_mono(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "dyn remainder chunk 7.37s",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                7.37,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "dyn 3.0s + 1 sample",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                3.0 + 1.0 / 48000.0,
                Shape::Music,
                dynamic(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
            (
                "lin remainder chunk (odd frames)",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                4.123,
                Shape::Music,
                linear(),
                sink(ff::AV_SAMPLE_FMT_FLT, 48000),
            ),
        ];
        let framings: [&[usize]; 3] = [&[1024], &[1152, 1, 4096, 333, 7000], &[48000]];
        for (i, (name, fmt, rate, ch, secs, shape, params, spec)) in cases.iter().enumerate() {
            let sizes = framings[i % framings.len()];
            let frames = source(*fmt, *rate, *ch, *secs, *shape, sizes, 7 + i as u64);
            for stats in [true, false] {
                let a = run(&frames, params, spec, false, true, stats).unwrap();
                let b = run(&frames, params, spec, true, true, stats).unwrap();
                same(&a, &b, &format!("{name} stats={stats}"));
                assert_eq!(a.stats.is_some(), stats);
            }
        }
    }

    #[test]
    fn threaded_equals_serial_libav_conversions() {
        // conversions by libavfilter (native_resample = false) in threads
        let frames = source(
            ff::AV_SAMPLE_FMT_FLT,
            44100,
            2,
            7.0,
            Shape::Music,
            &[1024],
            3,
        );
        let spec = sink(ff::AV_SAMPLE_FMT_FLT, 44100);
        for params in [dynamic(), linear()] {
            let a = run(&frames, &params, &spec, false, false, true).unwrap();
            let b = run(&frames, &params, &spec, true, false, true).unwrap();
            same(&a, &b, "libav conversions");
        }
    }

    #[test]
    fn eof_without_frames_and_early_drop() {
        let frames = source(
            ff::AV_SAMPLE_FMT_FLT,
            48000,
            2,
            5.0,
            Shape::Music,
            &[1024],
            1,
        );
        let tb = ff::av_make_q(1, 48000);
        let spec = sink(ff::AV_SAMPLE_FMT_FLT, 48000);
        for threads in [false, true] {
            // EOF right away
            let mut c =
                NativeChain::<Ebur128>::new(&frames[0], tb, &dynamic(), &spec, true, true, threads)
                    .unwrap();
            c.push(None).unwrap();
            let mut f = Frame::new();
            assert!(matches!(c.pull(&mut f).unwrap(), Recv::Eof));
            assert!(c.push(None).is_err(), "input after EOF is an error");
            drop(c.finish().unwrap());

            // dropped / finished without EOF, with frames in flight
            let mut c =
                NativeChain::<Ebur128>::new(&frames[0], tb, &dynamic(), &spec, true, true, threads)
                    .unwrap();
            for fr in frames.iter().take(100) {
                let mut r = fr.new_ref().unwrap();
                c.push(Some(&mut r)).unwrap();
            }
            drop(c);
            let mut c =
                NativeChain::<Ebur128>::new(&frames[0], tb, &dynamic(), &spec, true, true, threads)
                    .unwrap();
            for fr in frames.iter().take(100) {
                let mut r = fr.new_ref().unwrap();
                c.push(Some(&mut r)).unwrap();
            }
            c.finish().unwrap();
        }
    }

    #[test]
    fn stage_error_reaches_the_caller() {
        // A frame with a different format after the first: the up conversion
        // fails; the error must come out of push/pull, not hang.
        let a = source(
            ff::AV_SAMPLE_FMT_FLT,
            48000,
            2,
            2.0,
            Shape::Music,
            &[1024],
            1,
        );
        let b = source(
            ff::AV_SAMPLE_FMT_FLT,
            44100,
            2,
            1.0,
            Shape::Music,
            &[1024],
            1,
        );
        let tb = ff::av_make_q(1, 48000);
        let spec = sink(ff::AV_SAMPLE_FMT_FLT, 48000);
        for threads in [false, true] {
            let mut c =
                NativeChain::<Ebur128>::new(&a[0], tb, &dynamic(), &spec, true, true, threads)
                    .unwrap();
            let mut f = Frame::new();
            let mut failed = false;
            let mut r = a[0].new_ref().unwrap();
            c.push(Some(&mut r)).unwrap();
            let mut bad = b[0].new_ref().unwrap();
            failed |= c.push(Some(&mut bad)).is_err();
            for _ in 0..50 {
                if failed {
                    break;
                }
                failed |= c.pull(&mut f).is_err();
                let mut x = a[1].new_ref().unwrap();
                failed |= c.push(Some(&mut x)).is_err();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if threads {
                // the error may surface at EOF at the latest
                failed |= c.push(None).is_err();
                loop {
                    match c.pull(&mut f) {
                        Ok(Recv::Got) => {}
                        Ok(_) => break,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
            }
            assert!(failed, "threads={threads}: format change must be an error");
            let _ = c.finish();
        }
    }

    // ------------------------------------------------ measure replay (D12)

    /// Records pass 1 (`p1`) and returns its trace.
    fn record(
        frames: &[Frame],
        p1: &LoudnormParams,
        spec: &SinkSpec,
        threads: bool,
    ) -> Arc<InTrace> {
        let mut r = run_traced(frames, p1, spec, threads, true, true, InTraceMode::Record).unwrap();
        // Recording must not change anything else.
        let plain = run(frames, p1, spec, threads, true, true).unwrap();
        let t = r.stats.as_mut().unwrap().trace.take().expect("trace");
        assert!(plain.stats.as_ref().unwrap().trace.is_none());
        same(&plain, &r, "recording changes nothing");
        t
    }

    #[test]
    fn replay_equals_measuring() {
        let two = two_pass_dynamic;
        let two_dm = || LoudnormParams {
            dual_mono: true,
            ..two_pass_dynamic()
        };
        // (name, fmt, rate, channels, secs, shape, framing, pass 1, pass 2)
        let cases: Vec<(
            &str,
            ff::AVSampleFormat,
            i32,
            usize,
            f64,
            Shape,
            usize,
            _,
            _,
        )> = vec![
            (
                "stereo",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                12.0,
                Shape::Music,
                0,
                dynamic(),
                two(),
            ),
            (
                "mono dual_mono",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                1,
                8.0,
                Shape::Music,
                1,
                dual_mono(),
                two_dm(),
            ),
            (
                "remainder chunk",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                7.37,
                Shape::Music,
                1,
                dynamic(),
                two(),
            ),
            (
                "5.1 fltp 44.1k",
                ff::AV_SAMPLE_FMT_FLTP,
                44100,
                6,
                8.0,
                Shape::Music,
                2,
                dynamic(),
                two(),
            ),
            (
                "quiet->loud",
                ff::AV_SAMPLE_FMT_FLTP,
                44100,
                6,
                9.0,
                Shape::QuietThenLoud,
                0,
                dynamic(),
                two(),
            ),
            (
                "3.0s + 1 sample",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                3.0 + 1.0 / 48000.0,
                Shape::Music,
                1,
                dynamic(),
                two(),
            ),
            (
                "short mono (linear switch)",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                1,
                2.0,
                Shape::Music,
                1,
                dual_mono(),
                two_dm(),
            ),
            (
                "10 ms",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                0.01,
                Shape::Music,
                0,
                dynamic(),
                two(),
            ),
            (
                "silence",
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                2,
                6.0,
                Shape::Silence,
                0,
                dynamic(),
                two(),
            ),
        ];
        let framings: [&[usize]; 3] = [&[1024], &[1152, 1, 4096, 333, 7000], &[48000]];
        for (name, fmt, rate, ch, secs, shape, fr, p1, p2) in cases {
            let frames = source(fmt, rate, ch, secs, shape, framings[fr], 11);
            let spec = sink(fmt, rate);
            for threads in [false, true] {
                let ctx = format!("{name} threads={threads}");
                let t = record(&frames, &p1, &spec, threads);
                assert!(!t.is_empty(), "{ctx}: empty trace");
                let base = run(&frames, &p2, &spec, threads, true, true).unwrap();
                let rep = run_traced(
                    &frames,
                    &p2,
                    &spec,
                    threads,
                    true,
                    true,
                    InTraceMode::Replay(t),
                )
                .unwrap();
                assert!(rep.replaying && !base.replaying, "{ctx}: replay engaged");
                same(&base, &rep, &ctx);
            }
        }
    }

    #[test]
    fn replay_not_used_for_linear_or_other_key() {
        let frames = source(
            ff::AV_SAMPLE_FMT_FLT,
            48000,
            2,
            8.0,
            Shape::Music,
            &[1024],
            5,
        );
        let spec = sink(ff::AV_SAMPLE_FMT_FLT, 48000);
        let t = record(&frames, &dynamic(), &spec, true);
        for threads in [false, true] {
            // linear pass 2: no replay, same result as without
            let base = run(&frames, &linear(), &spec, threads, true, true).unwrap();
            let rep = run_traced(
                &frames,
                &linear(),
                &spec,
                threads,
                true,
                true,
                InTraceMode::Replay(t.clone()),
            )
            .unwrap();
            assert!(!rep.replaying, "linear pass 2 must not replay");
            same(&base, &rep, "linear");

            // other key: another channel count must not replay (the rate in
            // the key is loudnorm's 192 kHz link whatever the source; a
            // different source is caught by the frame hashes)
            let mono = source(
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                1,
                8.0,
                Shape::Music,
                &[1024],
                5,
            );
            let six = source(
                ff::AV_SAMPLE_FMT_FLT,
                48000,
                6,
                8.0,
                Shape::Music,
                &[1024],
                5,
            );
            for (name, f) in [("mono", &mono), ("5.1", &six)] {
                let sp = sink(ff::AV_SAMPLE_FMT_FLT, f[0].sample_rate());
                let base = run(f, &two_pass_dynamic(), &sp, threads, true, true).unwrap();
                let rep = run_traced(
                    f,
                    &two_pass_dynamic(),
                    &sp,
                    threads,
                    true,
                    true,
                    InTraceMode::Replay(t.clone()),
                )
                .unwrap();
                assert!(!rep.replaying, "{name}: key mismatch must not replay");
                same(&base, &rep, name);
            }
            // dual_mono differs on a mono input
            let tm = record(
                &mono,
                &dynamic(),
                &sink(ff::AV_SAMPLE_FMT_FLT, 48000),
                threads,
            );
            let p2 = LoudnormParams {
                dual_mono: true,
                ..two_pass_dynamic()
            };
            let sp = sink(ff::AV_SAMPLE_FMT_FLT, 48000);
            let base = run(&mono, &p2, &sp, threads, true, true).unwrap();
            let rep = run_traced(
                &mono,
                &p2,
                &sp,
                threads,
                true,
                true,
                InTraceMode::Replay(tm),
            )
            .unwrap();
            assert!(!rep.replaying, "dual_mono mismatch must not replay");
            same(&base, &rep, "dual_mono");
        }
    }

    #[test]
    fn replay_notices_a_different_chunk_count() {
        let long = source(
            ff::AV_SAMPLE_FMT_FLT,
            48000,
            2,
            8.0,
            Shape::Music,
            &[1024],
            5,
        );
        let shorter = source(
            ff::AV_SAMPLE_FMT_FLT,
            48000,
            2,
            6.0,
            Shape::Music,
            &[1024],
            5,
        );
        let longer = source(
            ff::AV_SAMPLE_FMT_FLT,
            48000,
            2,
            10.0,
            Shape::Music,
            &[1024],
            5,
        );
        let spec = sink(ff::AV_SAMPLE_FMT_FLT, 48000);
        for threads in [false, true] {
            let t = record(&long, &dynamic(), &spec, threads);
            // more input than recorded: an error
            let r = run_traced(
                &longer,
                &two_pass_dynamic(),
                &spec,
                threads,
                true,
                true,
                InTraceMode::Replay(t.clone()),
            );
            assert!(
                matches!(r, Err(crate::error::Error::ReplayMismatch(_))),
                "threads={threads}: {:?}",
                r.err()
            );
            // less input: the statistics are withheld
            let r = run_traced(
                &shorter,
                &two_pass_dynamic(),
                &spec,
                threads,
                true,
                true,
                InTraceMode::Replay(t),
            );
            match r {
                Ok(o) => assert!(
                    o.stats.is_none(),
                    "threads={threads}: stats from a short replay"
                ),
                Err(crate::error::Error::ReplayMismatch(_)) => {}
                Err(e) => panic!("threads={threads}: {e}"),
            }
        }
    }
}
