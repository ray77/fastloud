// SPDX-License-Identifier: LGPL-2.1-or-later
//! Reference backend: FFmpeg's original `loudnorm` filter run through
//! libavfilter, with the same chain the ffmpeg CLI builds:
//!
//! ```text
//! abuffer -> [aresample=ochl=L] -> loudnorm -> aformat(constraints) -> abuffersink
//! ```
//!
//! (the explicit `aresample` only for a downmix, [`SinkSpec::downmix`]).
//!
//! Format conversions (e.g. 48 kHz fltp -> 192 kHz dbl for dynamic mode and
//! back) are inserted automatically by libavfilter's format negotiation with
//! default swresample options — exactly as in the CLI.

use crate::av::{ChannelLayout, Frame, Recv, cstring, sample_fmt_name};
use crate::error::{Error, Result, check, invalid};
use crate::params::LoudnormParams;
use crate::stats::LoudnormStats;
use fastloud_ffi as ff;
use std::path::{Path, PathBuf};
use std::ptr;

/// Output constraints for the graph sink (what the consumer accepts).
#[derive(Clone, Debug, Default)]
pub struct SinkSpec {
    /// Accepted sample formats in order of preference; `None` = any.
    pub sample_fmts: Option<Vec<ff::AVSampleFormat>>,
    /// Required output sample rate; `None` = whatever loudnorm emits.
    pub sample_rate: Option<i32>,
    /// Required channel layout (FFmpeg description); `None` = unchanged.
    pub ch_layout: Option<String>,
    /// Mix down to this layout (FFmpeg description) before loudnorm, like
    /// the CLI's `-af aresample=ochl=<layout>,loudnorm=...` (D17). Only
    /// graphs with loudnorm look at it.
    pub downmix: Option<String>,
}

/// Negotiated format at the graph output.
#[derive(Clone)]
pub struct SinkFormat {
    pub sample_fmt: ff::AVSampleFormat,
    pub sample_rate: i32,
    pub ch_layout: ChannelLayout,
    pub time_base: ff::AVRational,
}

pub struct LoudnormGraph {
    graph: *mut ff::AVFilterGraph,
    src: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
    stats_path: Option<PathBuf>,
}
unsafe impl Send for LoudnormGraph {}

unsafe fn set_opt(
    obj: *mut std::os::raw::c_void,
    name: &str,
    value: &str,
    filter: &str,
) -> Result<()> {
    let (n, v) = (cstring(name)?, cstring(value)?);
    check(
        unsafe {
            ff::av_opt_set(
                obj,
                n.as_ptr(),
                v.as_ptr(),
                ff::AV_OPT_SEARCH_CHILDREN as i32,
            )
        },
        || format!("{filter}: cannot set option {name}={value}"),
    )?;
    Ok(())
}

unsafe fn alloc_filter(
    graph: *mut ff::AVFilterGraph,
    filter: &str,
    name: &str,
) -> Result<*mut ff::AVFilterContext> {
    let f = cstring(filter)?;
    let def = unsafe { ff::avfilter_get_by_name(f.as_ptr()) };
    if def.is_null() {
        return invalid(format!("libavfilter has no '{filter}' filter"));
    }
    let n = cstring(name)?;
    let ctx = unsafe { ff::avfilter_graph_alloc_filter(graph, def, n.as_ptr()) };
    if ctx.is_null() {
        return Err(Error::Av {
            what: format!("allocating filter {filter}"),
            code: ff::AVERROR_ENOMEM,
            msg: "out of memory".into(),
        });
    }
    Ok(ctx)
}

impl LoudnormGraph {
    /// Builds and configures the graph for frames shaped like `first`.
    ///
    /// `stats_path`: if given, loudnorm writes its JSON statistics there when
    /// the graph is destroyed (see [`LoudnormGraph::finish`]).
    pub fn new(
        first: &Frame,
        time_base: ff::AVRational,
        params: &LoudnormParams,
        sink_spec: &SinkSpec,
        stats_path: Option<&Path>,
    ) -> Result<Self> {
        Self::build(first, time_base, Some((params, stats_path)), sink_spec)
    }

    /// Same graph without loudnorm: only the format/rate conversion that
    /// libavfilter inserts to satisfy `sink_spec` (used by the benchmarks to
    /// time the resampling stages in isolation).
    pub fn convert(first: &Frame, time_base: ff::AVRational, sink_spec: &SinkSpec) -> Result<Self> {
        Self::build(first, time_base, None, sink_spec)
    }

    fn build(
        first: &Frame,
        time_base: ff::AVRational,
        loudnorm: Option<(&LoudnormParams, Option<&Path>)>,
        sink_spec: &SinkSpec,
    ) -> Result<Self> {
        unsafe {
            let graph = ff::avfilter_graph_alloc();
            if graph.is_null() {
                return invalid("avfilter_graph_alloc failed");
            }
            let mut me = LoudnormGraph {
                graph,
                src: ptr::null_mut(),
                sink: ptr::null_mut(),
                stats_path: None,
            };

            // --- abuffer: describes the decoded frames.
            let layout = ChannelLayout::copy_from(&(*first.as_ptr()).ch_layout)?;
            let src = alloc_filter(graph, "abuffer", "in")?;
            let args = format!(
                "time_base={}/{}:sample_rate={}:sample_fmt={}:channel_layout={}",
                time_base.num,
                time_base.den,
                first.sample_rate(),
                sample_fmt_name(first.format()),
                layout.describe()
            );
            let a = cstring(&args)?;
            check(ff::avfilter_init_str(src, a.as_ptr()), || {
                format!("abuffer init ({args})")
            })?;
            me.src = src;

            // --- loudnorm: the original filter, options as on the CLI.
            let ln = match loudnorm {
                Some((params, stats_path)) => {
                    let ln = alloc_filter(graph, "loudnorm", "loudnorm")?;
                    for (k, v) in params.filter_options() {
                        set_opt(ln as _, k, &v, "loudnorm")?;
                    }
                    if let Some(p) = stats_path {
                        set_opt(ln as _, "print_format", "json", "loudnorm")?;
                        let ps = p.to_str().ok_or_else(|| {
                            Error::Invalid(format!("non UTF-8 path {}", p.display()))
                        })?;
                        set_opt(ln as _, "stats_file", ps, "loudnorm")?;
                        me.stats_path = Some(p.to_path_buf());
                    }
                    check(ff::avfilter_init_str(ln, ptr::null()), || {
                        "loudnorm init".into()
                    })?;
                    Some(ln)
                }
                None => None,
            };

            // --- aformat with the consumer's constraints, then a plain sink —
            // the same structure as the CLI's `format_out_*` + abuffersink.
            let fmt = alloc_filter(graph, "aformat", "format_out")?;
            if let Some(fmts) = &sink_spec.sample_fmts {
                let s: Vec<String> = fmts.iter().map(|f| sample_fmt_name(*f)).collect();
                set_opt(fmt as _, "sample_fmts", &s.join("|"), "aformat")?;
            }
            if let Some(r) = sink_spec.sample_rate {
                set_opt(fmt as _, "sample_rates", &r.to_string(), "aformat")?;
            }
            if let Some(l) = &sink_spec.ch_layout {
                set_opt(fmt as _, "channel_layouts", l, "aformat")?;
            }
            check(ff::avfilter_init_str(fmt, ptr::null()), || {
                "aformat init".into()
            })?;
            let sink = alloc_filter(graph, "abuffersink", "out")?;
            check(ff::avfilter_init_str(sink, ptr::null()), || {
                "abuffersink init".into()
            })?;
            me.sink = sink;

            match ln {
                Some(ln) => {
                    match &sink_spec.downmix {
                        Some(l) => {
                            // an explicit filter, as parsed from the CLI's -af
                            let ar = alloc_filter(graph, "aresample", "downmix")?;
                            set_opt(ar as _, "ochl", l, "aresample")?;
                            check(ff::avfilter_init_str(ar, ptr::null()), || {
                                "aresample init".into()
                            })?;
                            check(ff::avfilter_link(src, 0, ar, 0), || {
                                "link abuffer->aresample".into()
                            })?;
                            check(ff::avfilter_link(ar, 0, ln, 0), || {
                                "link aresample->loudnorm".into()
                            })?;
                        }
                        None => {
                            check(ff::avfilter_link(src, 0, ln, 0), || {
                                "link abuffer->loudnorm".into()
                            })?;
                        }
                    }
                    check(ff::avfilter_link(ln, 0, fmt, 0), || {
                        "link loudnorm->aformat".into()
                    })?;
                }
                None => {
                    check(ff::avfilter_link(src, 0, fmt, 0), || {
                        "link abuffer->aformat".into()
                    })?;
                }
            }
            check(ff::avfilter_link(fmt, 0, sink, 0), || {
                "link aformat->sink".into()
            })?;
            check(ff::avfilter_graph_config(graph, ptr::null_mut()), || {
                "configuring filter graph".into()
            })?;
            Ok(me)
        }
    }

    pub fn sink_format(&self) -> Result<SinkFormat> {
        unsafe {
            let mut l = ff::AVChannelLayout::default();
            check(ff::av_buffersink_get_ch_layout(self.sink, &mut l), || {
                "av_buffersink_get_ch_layout".into()
            })?;
            Ok(SinkFormat {
                sample_fmt: ff::av_buffersink_get_format(self.sink),
                sample_rate: ff::av_buffersink_get_sample_rate(self.sink),
                ch_layout: ChannelLayout(l),
                time_base: ff::av_buffersink_get_time_base(self.sink),
            })
        }
    }

    /// Feeds a frame (takes its data), or signals EOF with `None`.
    pub fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
        let f = frame.map_or(ptr::null_mut(), |f| f.as_mut_ptr());
        check(
            unsafe { ff::av_buffersrc_add_frame_flags(self.src, f, 0) },
            || "av_buffersrc_add_frame".into(),
        )?;
        Ok(())
    }

    /// Feeds a new reference to `frame`, leaving it untouched (the graph
    /// then treats the data as read-only).
    pub fn push_ref(&mut self, frame: &Frame) -> Result<()> {
        check(
            unsafe {
                ff::av_buffersrc_add_frame_flags(
                    self.src,
                    frame.as_ptr() as *mut _,
                    ff::AV_BUFFERSRC_FLAG_KEEP_REF as i32,
                )
            },
            || "av_buffersrc_add_frame".into(),
        )?;
        Ok(())
    }

    pub fn pull(&mut self, frame: &mut Frame) -> Result<Recv> {
        let r = unsafe { ff::av_buffersink_get_frame_flags(self.sink, frame.as_mut_ptr(), 0) };
        if r == ff::averror_eagain() {
            return Ok(Recv::Again);
        }
        if r == ff::AVERROR_EOF {
            return Ok(Recv::Eof);
        }
        check(r, || "av_buffersink_get_frame".into())?;
        Ok(Recv::Got)
    }

    /// Destroys the graph — loudnorm computes and writes its statistics in
    /// its `uninit()` — and returns the parsed statistics if requested.
    pub fn finish(mut self) -> Result<Option<LoudnormStats>> {
        unsafe { ff::avfilter_graph_free(&mut self.graph) };
        let Some(p) = self.stats_path.take() else {
            return Ok(None);
        };
        let txt = std::fs::read_to_string(&p)?;
        let _ = std::fs::remove_file(&p);
        Ok(Some(LoudnormStats::parse(&txt)?))
    }
}

impl Drop for LoudnormGraph {
    fn drop(&mut self) {
        if !self.graph.is_null() {
            unsafe { ff::avfilter_graph_free(&mut self.graph) };
        }
        if let Some(p) = self.stats_path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}
