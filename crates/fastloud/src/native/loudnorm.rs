// SPDX-License-Identifier: LGPL-2.1-or-later
//! Port of libavfilter/af_loudnorm.c (FFmpeg n9.0.2) **and** of the part of the
//! libavfilter framework that decides what the filter sees: how many samples
//! each `activate()` consumes, what happens at EOF, which pts/duration the
//! output frames carry.
//!
//! Source references are `af_loudnorm.c:<line>` (and `avfilter.c`,
//! `framequeue.c`, `filters.h` for the framework), all of n9.0.2.
//!
//! # Floating point
//!
//! The reference binary (`work/ffmpeg/build-n9.0.2/libavfilter/af_loudnorm.o`,
//! Apple clang `-Os`, arm64) contains exactly six fused multiply-adds
//! (`otool -tV`: six `fmadd`, no `fmsub`/`fnmadd`/`fnmsub`):
//!
//! | C expression                                                 | asm     | here ([`Madd`]) |
//! |--------------------------------------------------------------|---------|------|
//! | `gaussian_filter`: `result += delta[..] * weights[i]` (x3 inlined: 2x INNER, 1x FINAL) | `fmadd` | `madd` |
//! | INNER ramp: `gain + (n / nb) * (gain_next - gain)`            | `fmadd` | `madd` |
//! | ATTACK: `gr0 - (cnt / (len-1) * (gr0 - gr1))`                 | `fneg`+`fdiv`+`fmadd` = `fma(-(cnt/(len-1)), gr0-gr1, gr0)` | `madd` |
//! | RELEASE: `gr0 + (cnt / (len-1)) * (gr1 - gr0)`                | `fmadd` | `madd` |
//!
//! Everything else is unfused (`fmul`/`fadd` pairs, e.g. `buf * ramp * offset`).
//! On x86_64 clang fuses none of them, and neither does `madd`.
//! `pow(10., x)` is `__exp10(x)` on macOS ([`libm::exp10`]), `exp` and `log10` are the
//! system functions; `init_gaussian_filter` was constant-folded by clang
//! (`pow(x, 2.0)` -> `x*x`, `c2 = 24.5`, `c1 = 1/(3.5*sqrt(2*pi))`, the
//! negation folded into the divisor -- all exact transformations).
//!
//! # Framework semantics that are modelled
//!
//! loudnorm is an `activate()` filter; its input link is a frame queue
//! (`FFFrameQueue`) filled by `ff_filter_frame()` and drained by
//! `ff_inlink_consume_samples()` / `ff_inlink_consume_frame()`:
//!
//! * `ff_filter_frame` (avfilter.c:1068) only appends the frame to the link's
//!   fifo (the audio frames are *not* re-chunked on input, `min_samples` of the
//!   link is 0). The output `duration` is recomputed there for every frame
//!   that leaves loudnorm: `av_rescale_q(nb_samples, 1/sample_rate, link->time_base)`
//!   (avfilter.c:1090).
//! * `activate` runs repeatedly while it makes progress (the buffersink keeps
//!   requesting frames until `EAGAIN`/`EOF`); the *amount* consumed by one
//!   activation does not depend on when it runs, only on the fifo content and
//!   on whether EOF was already queued, so the model is a plain loop
//!   ([`Loudnorm::run`]).
//! * `ff_inlink_consume_samples(min, max)` (avfilter.c:1537): returns nothing
//!   unless `samples >= min || (status_in && samples > 0)`
//!   (`ff_inlink_check_available_samples`, avfilter.c:1495); at EOF
//!   (`status_in`) `min` is lowered to the number of queued samples, which is
//!   how the partial last chunk is delivered. `take_samples` (avfilter.c:1131):
//!   if the first queued frame is untouched (`!samples_skipped`) and its size is
//!   within `[min, max]` it is handed over as is; otherwise a fresh buffer of
//!   `nb_samples` is assembled from whole frames while they fit in `max`, the
//!   rest being taken from the front of the next frame, which is then trimmed
//!   with `ff_framequeue_skip_samples` (framequeue.c:133: `pts += rescale_q(n,
//!   1/sr, tb)`, `nb_samples -= n`, `samples_skipped = 1` until the next
//!   `ff_framequeue_take`, framequeue.c:104). The assembled frame gets the
//!   props -- in particular the `pts` -- of the first queued frame at that time
//!   (`av_frame_copy_props(buf, frame0)`).
//! * `ff_inlink_consume_frame` (LINEAR_MODE, avfilter.c:1517): the next whole
//!   frame; if the head was partially consumed, the remaining samples as one
//!   frame via `ff_inlink_consume_samples(n, n)`.
//! * `ff_inlink_acknowledge_status` (avfilter.c:1464) reports EOF only when
//!   the fifo is empty; then `ff_outlink_set_status` + `flush_frame()`
//!   (af_loudnorm.c:725-728). After that `FF_FILTER_FORWARD_STATUS_BACK`
//!   (filters.h:639) makes every further activation a no-op.
//!
//! Frames in the C code are written in place when writable (`out = in`); the
//! port writes every output frame into a fresh (pooled) buffer and only in
//! FINAL_FRAME, where the C code writes `dst` over `src`, starts it as a
//! copy of the input (see [`Loudnorm::filter_frame`]). Input frames are
//! queued by reference and read in place where a chunk is one whole frame.

use super::Ebur128Api;
use super::libm;
use super::limiter;
use super::madd::Madd;
use super::{channel, mode};
use crate::av::{ChannelLayout, Frame, FramePool};
use crate::error::{Result, check, invalid};
use crate::params::LoudnormParams;
use crate::stats::LoudnormStats;
use fastloud_ffi as ff;
use std::collections::VecDeque;
use std::sync::Arc;

const AV_NOPTS_VALUE: i64 = i64::MIN;
/// Frames `detect_peak` checks at once for a value above the ceiling.
const PEAK_BLOCK: i32 = 32;

/// `enum FrameType` (af_loudnorm.c:32).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FrameType {
    First,
    Inner,
    Final,
    Linear,
}

/// `enum LimiterState` (af_loudnorm.c:40).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LimiterState {
    Out,
    Attack,
    Sustain,
    Release,
}

/// `frame_size()` (af_loudnorm.c:133). `round()` is `fcvtas` (ties away).
fn frame_size(sample_rate: i32, frame_len_msec: i32) -> i32 {
    let frame_size = (sample_rate as f64 * (frame_len_msec as f64 / 1000.0)).round() as i32;
    frame_size + (frame_size % 2)
}

/// `av_rescale_q(a, bq, cq)`: `a * bq / cq` rounded to nearest, ties away
/// from zero (`AV_ROUND_NEAR_INF`).
fn rescale_q(a: i64, bq: (i64, i64), cq: (i64, i64)) -> i64 {
    let b = bq.0 as i128 * cq.1 as i128;
    let c = bq.1 as i128 * cq.0 as i128;
    let r = c / 2;
    if a < 0 {
        -(((-(a as i128)) * b + r) / c) as i64
    } else {
        ((a as i128 * b + r) / c) as i64
    }
}

/// Parsed filter options (`loudnorm_options`, af_loudnorm.c:106) with the
/// same ranges libavfilter enforces when they are set.
struct Options {
    target_i: f64,
    target_lra: f64,
    target_tp: f64,
    measured_i: f64,
    measured_lra: f64,
    measured_tp: f64,
    measured_thresh: f64,
    offset: f64,
    linear: bool,
    dual_mono: bool,
}

impl Options {
    fn from_params(p: &LoudnormParams) -> Result<Self> {
        fn parse(name: &str, s: &str, lo: f64, hi: f64) -> Result<f64> {
            let v: f64 = s
                .trim()
                .parse()
                .map_err(|_| crate::error::Error::Invalid(format!("{name}: bad number {s:?}")))?;
            check_range(name, v, lo, hi)
        }
        fn check_range(name: &str, v: f64, lo: f64, hi: f64) -> Result<f64> {
            // av_opt: `!(d >= min && d <= max)` is an error (NaN included).
            if !(v >= lo && v <= hi) {
                return invalid(format!("{name} = {v} is out of range [{lo}, {hi}]"));
            }
            Ok(v)
        }
        let mut o = Options {
            target_i: check_range("I", p.target_i, -70., -5.)?,
            target_lra: check_range("LRA", p.target_lra, 1., 50.)?,
            target_tp: check_range("TP", p.target_tp, -9., 0.)?,
            measured_i: 0.,
            measured_lra: 0.,
            measured_tp: 99.,
            measured_thresh: -70.,
            offset: 0.,
            linear: p.linear,
            dual_mono: p.dual_mono,
        };
        if let Some(m) = &p.measured {
            o.measured_i = parse("measured_I", &m.i, -99., 0.)?;
            o.measured_lra = parse("measured_LRA", &m.lra, 0., 99.)?;
            o.measured_tp = parse("measured_TP", &m.tp, -99., 99.)?;
            o.measured_thresh = parse("measured_thresh", &m.thresh, -99., 0.)?;
            o.offset = parse("offset", &m.offset, -99., 99.)?;
        } else if let Some(off) = p.offset {
            o.offset = check_range("offset", off, -99., 99.)?;
        }
        Ok(o)
    }

    /// The linear-mode decision of `init()` (af_loudnorm.c:815-826).
    /// Returns the `offset` (in dB) if LINEAR_MODE is chosen.
    fn linear_offset(&self) -> Option<f64> {
        if self.linear {
            let offset = self.target_i - self.measured_i;
            let offset_tp = self.measured_tp + offset;

            if self.measured_tp != 99.
                && self.measured_thresh != -70.
                && self.measured_lra != 0.
                && self.measured_i != 0.
                && (offset_tp <= self.target_tp)
                && (self.measured_lra <= self.target_lra)
            {
                return Some(offset);
            }
        }
        None
    }
}

/// The sample rate loudnorm demands on its input (`query_formats`,
/// af_loudnorm.c:735-755): 192000 Hz, unless `init()` chose LINEAR_MODE, in
/// which case any rate (the source rate is kept).
///
/// Panics-free: invalid parameter strings (which libavfilter rejects when
/// setting the options) fall back to the dynamic-mode answer; [`Loudnorm::new`]
/// reports them as errors.
pub fn input_sample_rate(params: &LoudnormParams, source_rate: i32) -> i32 {
    match Options::from_params(params) {
        Ok(o) if o.linear_offset().is_some() => source_rate,
        _ => 192_000,
    }
}

/// One frame in the input fifo (`FFFrameQueue` bucket): a reference to the
/// pushed frame (packed `dbl`, checked on push); `off` samples at the front
/// were already skipped, `nb` remain.
struct QFrame {
    frame: Frame,
    off: usize,
    nb: usize,
    pts: i64,
}

impl QFrame {
    /// The `nb` remaining interleaved samples.
    fn samples(&self, chu: usize) -> &[f64] {
        // SAFETY: only packed dbl frames with `channels == chu` are queued.
        let all = unsafe { self.frame.dbl_samples() };
        &all[self.off * chu..(self.off + self.nb) * chu]
    }
}

/// Where the samples of a [`Chunk`] live.
enum ChunkData {
    /// Assembled from several frames (or built by `flush_frame`).
    Owned(Vec<f64>),
    /// A whole queued frame, used in place; the range is in values.
    Frame(Frame, std::ops::Range<usize>),
}

/// A frame as handed to `filter_frame()`.
struct Chunk {
    data: ChunkData,
    nb: usize,
    pts: i64,
}

impl Chunk {
    fn samples(&self) -> &[f64] {
        match &self.data {
            ChunkData::Owned(v) => v,
            // SAFETY: as `QFrame::samples`.
            ChunkData::Frame(f, r) => unsafe { &f.dbl_samples()[r.clone()] },
        }
    }
}

/// Test-only branch coverage counters (which limiter/gain paths ran).
#[cfg(test)]
#[derive(Default, Clone, Debug)]
pub(crate) struct Cov {
    first_clip: u32,
    out_detect: u32,
    attack_done: u32,
    sustain_none: u32,
    sustain_reattack: u32,
    sustain_hold: u32,
    release_done: u32,
    below_thresh_boost: u32,
    delta_hold: u32,
    delta_new: u32,
    lra_clamp: u32,
    detect_rejected: u32,
    /// `detect_peak` blocks passed over (no value above the ceiling).
    peak_skip: u32,
    /// `detect_peak` blocks scanned value by value.
    peak_scan: u32,
    /// INNER_FRAME gain segments (more than frames: the rings wrapped).
    gain_segments: u32,
    /// INNER_FRAME gain value by value (buffer indices apart).
    gain_slow: u32,
}

#[cfg(test)]
macro_rules! cov {
    ($s:ident . $f:ident) => {
        $s.cov.$f += 1
    };
}
#[cfg(not(test))]
macro_rules! cov {
    ($s:ident . $f:ident) => {};
}

#[cfg(test)]
thread_local! {
    /// Test only: run the INNER_FRAME gain value by value (the fallback).
    static GAIN_SLOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn gain_slow_forced() -> bool {
    #[cfg(test)]
    {
        GAIN_SLOW.with(|g| g.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// The input link of the filter: the frame queue and the `ff_inlink_*`
/// calls that drain it (see the module docs). Used by [`Loudnorm`] and, with
/// identical behaviour, by [`InMeter`].
struct Framer {
    channels: usize,
    sample_rate: i32,
    time_base: ff::AVRational,
    fifo: VecDeque<QFrame>,
    queued_samples: usize,
    samples_skipped: bool,
    /// EOF was queued on the input link (`status_in`).
    status_in: bool,
    /// Buffer of the last assembled chunk, reused for the next one.
    spare: Vec<f64>,
}

impl Framer {
    fn new(channels: usize, sample_rate: i32, time_base: ff::AVRational) -> Self {
        Framer {
            channels,
            sample_rate,
            time_base,
            fifo: VecDeque::new(),
            queued_samples: 0,
            samples_skipped: false,
            status_in: false,
            spare: Vec::new(),
        }
    }

    /// Takes back the buffer of a chunk that was handed out.
    fn recycle(&mut self, c: Chunk) {
        if let ChunkData::Owned(v) = c.data
            && v.capacity() > self.spare.capacity()
        {
            self.spare = v;
        }
    }

    /// `ff_filter_frame()` on the link (queues a reference to the frame)
    /// or, with `None`, the EOF status.
    fn push(&mut self, frame: Option<&Frame>) -> Result<()> {
        match frame {
            Some(f) => {
                check_frame(f, self.channels, self.sample_rate)?;
                let nb = f.nb_samples();
                if self.status_in {
                    return invalid("loudnorm: frame after EOF");
                }
                self.fifo.push_back(QFrame {
                    frame: f.new_ref()?,
                    off: 0,
                    nb,
                    pts: f.pts(),
                });
                self.queued_samples += nb;
            }
            None => self.status_in = true,
        }
        Ok(())
    }

    /// `ff_inlink_check_available_samples(link, min)` (avfilter.c:1495).
    fn check_available_samples(&self, min: usize) -> bool {
        self.queued_samples >= min || (self.status_in && self.queued_samples > 0)
    }

    /// `ff_framequeue_take`: the head frame (complete part).
    fn fifo_take(&mut self) -> QFrame {
        let f = self.fifo.pop_front().expect("fifo not empty");
        self.queued_samples -= f.nb;
        self.samples_skipped = false;
        f
    }

    /// `ff_framequeue_skip_samples(fq, n, time_base)` (framequeue.c:133).
    fn fifo_skip_samples(&mut self, n: usize) {
        let f = self.fifo.front_mut().expect("fifo not empty");
        assert!(n < f.nb);
        if f.pts != AV_NOPTS_VALUE {
            f.pts += rescale_q(
                n as i64,
                (1, self.sample_rate as i64),
                (self.time_base.num as i64, self.time_base.den as i64),
            );
        }
        f.nb -= n;
        f.off += n;
        self.queued_samples -= n;
        self.samples_skipped = true;
    }

    /// `take_samples()` (avfilter.c:1131).
    fn take_samples(&mut self, min: usize, max: usize) -> Chunk {
        let chu = self.channels;
        let frame0 = &self.fifo[0];
        if !self.samples_skipped && frame0.nb >= min && frame0.nb <= max {
            let f = self.fifo_take();
            return Chunk {
                data: ChunkData::Frame(f.frame, f.off * chu..(f.off + f.nb) * chu),
                nb: f.nb,
                pts: f.pts,
            };
        }
        let pts = frame0.pts;
        let mut nb_frames = 0usize;
        let mut nb_samples = 0usize;
        let mut idx = 0usize;
        loop {
            let fnb = self.fifo[idx].nb;
            if nb_samples + fnb > max {
                if nb_samples < min {
                    nb_samples = max;
                }
                break;
            }
            nb_samples += fnb;
            nb_frames += 1;
            if nb_frames == self.fifo.len() {
                break;
            }
            idx = nb_frames;
        }

        let mut data = std::mem::take(&mut self.spare);
        data.clear();
        data.reserve(nb_samples * chu);
        let mut p = 0usize;
        for _ in 0..nb_frames {
            let f = self.fifo_take();
            data.extend_from_slice(f.samples(chu));
            p += f.nb;
        }
        if p < nb_samples {
            let n = nb_samples - p;
            data.extend_from_slice(&self.fifo[0].samples(chu)[..n * chu]);
            self.fifo_skip_samples(n);
        }
        debug_assert_eq!(data.len(), nb_samples * chu);
        Chunk {
            data: ChunkData::Owned(data),
            nb: nb_samples,
            pts,
        }
    }

    /// `ff_inlink_consume_samples()` (avfilter.c:1537).
    fn consume_samples(&mut self, mut min: usize, max: usize) -> Option<Chunk> {
        if !self.check_available_samples(min) {
            return None;
        }
        if self.status_in {
            min = min.min(self.queued_samples);
        }
        Some(self.take_samples(min, max))
    }

    /// `ff_inlink_consume_frame()` (avfilter.c:1517).
    fn consume_frame(&mut self) -> Option<Chunk> {
        if self.fifo.is_empty() {
            return None;
        }
        if self.samples_skipped {
            let n = self.fifo[0].nb;
            return self.consume_samples(n, n);
        }
        let chu = self.channels;
        let f = self.fifo_take();
        Some(Chunk {
            data: ChunkData::Frame(f.frame, f.off * chu..(f.off + f.nb) * chu),
            nb: f.nb,
            pts: f.pts,
        })
    }
}

/// The output-side ebur128 state: synchronous while loudnorm still queries
/// it, then (optionally) owned by a worker thread that is fed owned copies of
/// the same chunks in the same order.
enum OutMeter<E> {
    Sync(E),
    Worker(OutWorker<E>),
    Empty,
}

struct OutWorker<E> {
    tx: Option<std::sync::mpsc::SyncSender<Frame>>,
    handle: Option<std::thread::JoinHandle<E>>,
}

impl<E> Drop for OutWorker<E> {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl<E: Ebur128Api + Send + 'static> OutMeter<E> {
    /// `ff_ebur128_add_frames_double(r128_out, out, out->nb_samples)` on the
    /// (possibly offloaded) state: `out` is the finished output frame
    /// (packed `dbl`, `chu` channels); `offload` allows moving to a worker,
    /// which then reads the frame through its own reference.
    fn add_frame(&mut self, out: &Frame, chu: usize, offload: bool) -> Result<()> {
        if offload && matches!(self, OutMeter::Sync(_)) {
            let OutMeter::Sync(mut e) = std::mem::replace(self, OutMeter::Empty) else {
                unreachable!()
            };
            let (tx, rx) = std::sync::mpsc::sync_channel::<Frame>(16);
            let handle = std::thread::Builder::new()
                .name("fl-r128-out".into())
                .spawn(move || {
                    while let Ok(f) = rx.recv() {
                        // SAFETY: loudnorm only sends finished packed dbl
                        // frames that nobody writes to any more.
                        let samples = unsafe { f.dbl_samples() };
                        debug_assert_eq!(samples.len(), f.nb_samples() * chu);
                        e.add_frames_double(samples, f.nb_samples());
                    }
                    e
                })
                .expect("cannot spawn the r128_out thread");
            *self = OutMeter::Worker(OutWorker {
                tx: Some(tx),
                handle: Some(handle),
            });
        }
        match self {
            // SAFETY: a finished packed dbl frame (see above).
            OutMeter::Sync(e) => {
                e.add_frames_double(unsafe { out.dbl_samples() }, out.nb_samples())
            }
            OutMeter::Worker(w) => {
                let tx = w.tx.as_ref().expect("r128_out worker open");
                // A send error means the worker died; into_inner() reports it.
                let _ = tx.send(out.new_ref()?);
            }
            OutMeter::Empty => unreachable!("r128_out used after into_inner"),
        }
        Ok(())
    }

    /// The synchronous state; only valid before the offload (callers query
    /// it only while `above_threshold` is false).
    fn sync(&mut self) -> &mut E {
        match self {
            OutMeter::Sync(e) => e,
            _ => unreachable!("r128_out queried after offload"),
        }
    }

    /// Joins the worker (if any) and returns the state.
    fn into_inner(self) -> E {
        match self {
            OutMeter::Sync(e) => e,
            OutMeter::Worker(mut w) => {
                drop(w.tx.take());
                match w.handle.take().expect("worker handle").join() {
                    Ok(e) => e,
                    Err(p) => std::panic::resume_unwind(p),
                }
            }
            OutMeter::Empty => unreachable!(),
        }
    }
}

/// What loudnorm reads from `r128_in` while it filters one frame: the answers
/// of exactly the queries `filter_frame()` makes for that frame type (the
/// other fields stay 0).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct InMeasure {
    /// Frames in the chunk.
    nb: usize,
    shortterm: f64,
    global: f64,
    lra: f64,
    rel_thresh: f64,
    true_peak: f64,
}

/// Everything `r128_in`'s answers depend on besides the samples themselves.
/// Two loudnorm instances with equal keys that are fed the same input make
/// the same input-side measurements.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InKey {
    channels: u32,
    layout: String,
    sample_rate: i32,
    /// `dual_mono` as it applies (mono input only).
    dual_mono: bool,
    /// The filter starts in dynamic mode (first chunk 3 s, then 100 ms).
    dynamic_start: bool,
}

/// What loudnorm's input-side ebur128 produced during a run: every
/// [`InMeasure`] `filter_frame()` consumed, in order (the flush frame's
/// included), and the four input results `uninit()` reads. A later run with
/// the same [`InKey`] over the same input can replay it instead of running
/// `r128_in` (see [`Loudnorm::replay_in_trace`]).
#[derive(Clone, Debug, PartialEq)]
pub struct InTrace {
    key: InKey,
    measures: Vec<InMeasure>,
    lra: f64,
    global: f64,
    thresh: f64,
    peak: f64,
}

impl InTrace {
    /// Number of recorded chunk measures.
    pub fn len(&self) -> usize {
        self.measures.len()
    }

    pub fn is_empty(&self) -> bool {
        self.measures.is_empty()
    }
}

/// `ff_ebur128_add_frames_double(r128_in, src, nb)` followed by the queries
/// `filter_frame()` makes for a chunk of type `ft` (af_loudnorm.c:452-587),
/// in the same order. `FIRST` chunks shorter than 3 s turn the filter into
/// linear mode: they only query the global loudness and the sample peaks.
fn measure_chunk<E: Ebur128Api>(
    e: &mut E,
    ft: FrameType,
    src: &[f64],
    nb: usize,
    channels: usize,
    rate: i32,
) -> InMeasure {
    measure_chunk_q(e, ft, src, nb, channels, rate, false).m
}

/// [`measure_chunk`]; with `defer` the short-term and range queries are
/// queued on `e` (deferred mode, A1b) and their fields filled in later by
/// [`PendingMeasure::fill`], in the order they were queued.
fn measure_chunk_q<E: Ebur128Api>(
    e: &mut E,
    ft: FrameType,
    src: &[f64],
    nb: usize,
    channels: usize,
    rate: i32,
    defer: bool,
) -> PendingMeasure {
    let mut p = PendingMeasure {
        m: InMeasure {
            nb,
            ..InMeasure::default()
        },
        need: [Later::Range; 2],
        queued: 0,
        filled: 0,
    };
    e.add_frames_double(src, nb);

    if ft == FrameType::First && (nb as i32) < frame_size(rate, 3000) {
        e.loudness_global(&mut p.m.global);
        for c in 0..channels {
            let mut tmp = 0.0;
            e.sample_peak(c as u32, &mut tmp);
            if c == 0 || tmp > p.m.true_peak {
                p.m.true_peak = tmp;
            }
        }
        return p;
    }
    match ft {
        FrameType::First => {
            if defer {
                e.queue_shortterm();
                p.later(Later::Short);
            } else {
                e.loudness_shortterm(&mut p.m.shortterm);
            }
        }
        FrameType::Inner => {
            if defer {
                e.queue_range();
                p.later(Later::Range);
            } else {
                e.loudness_range(&mut p.m.lra);
            }
            e.loudness_global(&mut p.m.global);
            if defer {
                e.queue_shortterm();
                p.later(Later::Short);
            } else {
                e.loudness_shortterm(&mut p.m.shortterm);
            }
            e.relative_threshold(&mut p.m.rel_thresh);
        }
        FrameType::Final | FrameType::Linear => {}
    }
    p
}

/// A field of [`InMeasure`] whose query was queued.
#[derive(Clone, Copy, Debug)]
enum Later {
    Range,
    Short,
}

/// A chunk's measure while some of its answers are still queued.
#[derive(Debug)]
struct PendingMeasure {
    m: InMeasure,
    need: [Later; 2],
    queued: usize,
    filled: usize,
}

impl PendingMeasure {
    fn later(&mut self, f: Later) {
        self.need[self.queued] = f;
        self.queued += 1;
    }

    fn complete(&self) -> bool {
        self.filled == self.queued
    }

    /// The next queued answer (`None`: the query failed, field untouched).
    fn fill(&mut self, answer: Option<f64>) {
        if let Some(v) = answer {
            match self.need[self.filled] {
                Later::Range => self.m.lra = v,
                Later::Short => self.m.shortterm = v,
            }
        }
        self.filled += 1;
    }
}

/// Deferred window queries in the input meter (A1b); `FASTLOUD_DEFER=0`
/// switches them off (for measurements).
fn defer_enabled() -> bool {
    std::env::var("FASTLOUD_DEFER").map_or(true, |v| v != "0")
}

/// Where loudnorm's input-side ebur128 state lives.
enum InSource<E> {
    /// In the loudnorm thread: add and query per frame (serial chain).
    Sync(E),
    /// In an [`InMeter`] running ahead: the per-chunk answers arrive on
    /// `measures`, the state itself on `end` after the last chunk.
    Ahead {
        measures: std::sync::mpsc::Receiver<InMeasure>,
        end: std::sync::mpsc::Receiver<E>,
    },
    /// Received from the meter at the final (flush) frame.
    Owned(E),
    /// Pass 1's recorded answers, handed out in order; no ebur128 at all.
    Replay {
        trace: std::sync::Arc<InTrace>,
        pos: usize,
    },
    /// Transient while the variant changes.
    Empty,
}

impl<E> InSource<E> {
    /// The state itself (waits for the meter to hand it over); `None` if
    /// the meter is gone without having done so.
    fn into_inner(self) -> Option<E> {
        match self {
            InSource::Sync(e) | InSource::Owned(e) => Some(e),
            InSource::Ahead { end, .. } => end.recv().ok(),
            InSource::Replay { .. } | InSource::Empty => None,
        }
    }
}

/// The input side of [`Loudnorm`] one pipeline stage earlier: frames the same
/// chunks as `activate()` would, feeds them to `r128_in` and sends the
/// answers loudnorm needs ([`InMeasure`]) over a channel; at EOF it hands the
/// ebur128 state over (the flush frame adds to it and the final statistics
/// read it). Created by [`Loudnorm::split_in_meter`]; the sequence of
/// operations on the ebur128 state is exactly the serial one.
///
/// With deferred queries (A1b) the answers of a chunk can be known only up
/// to one ring cycle (3 s) later; they are sent in chunk order as soon as
/// they are complete. [`InMeter::issued`] and [`InMeter::sent`] let the
/// caller hold frames back until the measures they complete are out.
pub struct InMeter<E: Ebur128Api> {
    framer: Framer,
    r128: Option<E>,
    frame_type: FrameType,
    channels: usize,
    rate: i32,
    tx: std::sync::mpsc::Sender<InMeasure>,
    end: std::sync::mpsc::Sender<E>,
    done: bool,
    deferred: bool,
    pending: std::collections::VecDeque<PendingMeasure>,
    issued: u64,
    sent: u64,
}

impl<E: Ebur128Api> InMeter<E> {
    /// Feeds one input frame (the same frames, in the same order, that go to
    /// [`Loudnorm::push`]) or EOF (`None`); sends a measure for every chunk
    /// that became complete.
    pub fn push(&mut self, frame: Option<&Frame>) -> Result<()> {
        self.framer.push(frame)?;
        while !self.done {
            let mut progress = false;
            let r = if self.frame_type != FrameType::Linear {
                let n = if self.frame_type == FrameType::First {
                    frame_size(self.rate, 3000)
                } else {
                    frame_size(self.rate, 100)
                } as usize;
                self.framer.consume_samples(n, n)
            } else {
                self.framer.consume_frame()
            };
            if let Some(chunk) = r {
                progress = true;
                self.measure(chunk)?;
            }
            if self.framer.fifo.is_empty() && self.framer.status_in {
                self.done = true;
                progress = true;
                // complete the queued queries; the filter itself queries eagerly
                if let Some(e) = self.r128.as_mut() {
                    e.flush_deferred();
                }
                self.drain()?;
                if let Some(e) = self.r128.as_mut() {
                    e.set_deferred(false);
                }
                if let Some(e) = self.r128.take() {
                    // A closed channel means loudnorm is gone; its own
                    // error (or the shutdown) is what gets reported.
                    let _ = self.end.send(e);
                }
            }
            if !progress {
                break;
            }
        }
        Ok(())
    }

    /// Whether the 3 s window queries are deferred (A1b).
    pub fn is_deferred(&self) -> bool {
        self.deferred
    }

    /// Chunks measured so far.
    pub fn issued(&self) -> u64 {
        self.issued
    }

    /// Measures sent so far (complete, in chunk order).
    pub fn sent(&self) -> u64 {
        self.sent
    }

    fn measure(&mut self, chunk: Chunk) -> Result<()> {
        let e = self.r128.as_mut().expect("state present until EOF");
        let ft = self.frame_type;
        let p = measure_chunk_q(
            e,
            ft,
            chunk.samples(),
            chunk.nb,
            self.channels,
            self.rate,
            self.deferred,
        );
        if ft == FrameType::First {
            self.frame_type = if (chunk.nb as i32) < frame_size(self.rate, 3000) {
                FrameType::Linear
            } else {
                FrameType::Inner
            };
        }
        self.framer.recycle(chunk);
        self.issued += 1;
        self.pending.push_back(p);
        self.drain()
    }

    /// Hands the available answers to the pending measures and sends every
    /// complete measure at the front.
    fn drain(&mut self) -> Result<()> {
        if let Some(e) = self.r128.as_mut() {
            while let Some(a) = e.pop_answer() {
                let p = self
                    .pending
                    .iter_mut()
                    .find(|p| !p.complete())
                    .expect("an answer belongs to a queued query");
                p.fill(a);
            }
        }
        while self.pending.front().is_some_and(PendingMeasure::complete) {
            let p = self.pending.pop_front().expect("checked");
            if self.tx.send(p.m).is_err() {
                return invalid("loudnorm input meter: the loudnorm stage is gone");
            }
            self.sent += 1;
        }
        Ok(())
    }
}

/// af_loudnorm.c `LoudNormContext` + the state of its input link.
pub struct Loudnorm<E: Ebur128Api> {
    #[cfg(test)]
    pub(crate) cov: Cov,
    // options
    target_i: f64,
    target_lra: f64,
    target_tp: f64,
    measured_i: f64,
    measured_thresh: f64,
    offset: f64,
    print_json: bool,

    buf: Vec<f64>,
    buf_size: i32,
    buf_index: i32,
    prev_buf_index: i32,

    delta: [f64; 30],
    weights: [f64; 21],
    prev_delta: f64,
    index: i32,

    gain_reduction: [f64; 2],
    limiter_buf: Vec<f64>,
    prev_smp: Vec<f64>,
    limiter_buf_index: i32,
    limiter_buf_size: i32,
    limiter_state: LimiterState,
    peak_index: i32,
    env_index: i32,
    env_cnt: i32,
    attack_length: i32,
    release_length: i32,

    pts: [i64; 30],
    frame_type: FrameType,
    above_threshold: bool,
    prev_nb_samples: i32,
    channels: i32,

    r128_in: InSource<E>,
    r128_out: OutMeter<E>,
    in_key: InKey,
    /// Records every consumed [`InMeasure`] (see [`Loudnorm::record_in_trace`]).
    rec: Option<Vec<InMeasure>>,
    /// Offload `r128_out` to a worker once it no longer steers the audio.
    offload_out: bool,

    // --- the link: format and input fifo (FilterLinkInternal)
    sample_rate: i32,
    time_base: ff::AVRational,
    layout: ChannelLayout,
    framer: Framer,
    /// loudnorm acknowledged EOF and set the status on its output link.
    status_out: bool,
    out: VecDeque<Frame>,
    /// Buffers of the output frames.
    pool: FramePool,
}

impl<E: Ebur128Api + Send + 'static> Loudnorm<E> {
    /// `init()` + `config_input()` (af_loudnorm.c:757-829) for packed `dbl`
    /// input of the given layout/rate. `time_base` is the link time base
    /// (only used for the output `duration` and for pts adjustments of
    /// partially consumed frames). `wants_stats`: `print_format=json`.
    pub fn new(
        params: &LoudnormParams,
        wants_stats: bool,
        layout: &ChannelLayout,
        sample_rate: i32,
        time_base: ff::AVRational,
    ) -> Result<Self> {
        let opt = Options::from_params(params)?;
        let nb_channels = layout.nb_channels() as i32;
        if nb_channels < 1 {
            return invalid("loudnorm: no channels");
        }
        if sample_rate < 1 {
            return invalid("loudnorm: bad sample rate");
        }

        // init() (af_loudnorm.c:805)
        let mut frame_type = FrameType::First;
        let mut offset = opt.offset;
        if let Some(o) = opt.linear_offset() {
            frame_type = FrameType::Linear;
            offset = o;
        }
        if frame_type != FrameType::Linear && sample_rate != 192_000 {
            return invalid(format!(
                "loudnorm: dynamic mode needs 192000 Hz input, got {sample_rate} Hz"
            ));
        }

        // config_input() (af_loudnorm.c:757)
        let ebur_mode = mode::I | mode::S | mode::LRA | mode::SAMPLE_PEAK;
        let mut r128_in = E::init(nb_channels as u32, sample_rate as u64, 0, ebur_mode)
            .ok_or_else(|| crate::error::Error::Invalid("ff_ebur128_init failed".into()))?;
        let mut r128_out = E::init(nb_channels as u32, sample_rate as u64, 0, ebur_mode)
            .ok_or_else(|| crate::error::Error::Invalid("ff_ebur128_init failed".into()))?;

        if nb_channels == 1 && opt.dual_mono {
            r128_in.set_channel(0, channel::DUAL_MONO);
            r128_out.set_channel(0, channel::DUAL_MONO);
        }

        let buf_size = frame_size(sample_rate, 3000) * nb_channels;
        let limiter_buf_size = frame_size(sample_rate, 210) * nb_channels;

        let mut s = Loudnorm {
            #[cfg(test)]
            cov: Cov::default(),
            target_i: opt.target_i,
            target_lra: opt.target_lra,
            target_tp: opt.target_tp,
            measured_i: opt.measured_i,
            measured_thresh: opt.measured_thresh,
            offset,
            print_json: wants_stats,
            buf: vec![0.0; buf_size as usize],
            buf_size,
            buf_index: 0,
            prev_buf_index: 0,
            delta: [0.0; 30],
            weights: [0.0; 21],
            prev_delta: 0.0,
            index: 1,
            gain_reduction: [0.0; 2],
            limiter_buf: vec![0.0; limiter_buf_size as usize],
            prev_smp: vec![0.0; nb_channels as usize],
            limiter_buf_index: 0,
            limiter_buf_size,
            limiter_state: LimiterState::Out,
            peak_index: 0,
            env_index: 0,
            env_cnt: 0,
            attack_length: 0,
            release_length: 0,
            pts: [0; 30],
            frame_type,
            above_threshold: false,
            prev_nb_samples: 0,
            channels: nb_channels,
            r128_in: InSource::Sync(r128_in),
            r128_out: OutMeter::Sync(r128_out),
            in_key: InKey {
                channels: nb_channels as u32,
                layout: layout.describe(),
                sample_rate,
                dual_mono: nb_channels == 1 && opt.dual_mono,
                dynamic_start: frame_type != FrameType::Linear,
            },
            rec: None,
            offload_out: false,
            sample_rate,
            time_base,
            layout: layout.clone(),
            framer: Framer::new(nb_channels as usize, sample_rate, time_base),
            status_out: false,
            out: VecDeque::new(),
            pool: FramePool::new(),
        };
        s.init_gaussian_filter();
        // af_loudnorm.c:797-800
        s.offset = libm::exp10(s.offset / 20.);
        s.target_tp = libm::exp10(s.target_tp / 20.);
        s.attack_length = frame_size(sample_rate, 10);
        s.release_length = frame_size(sample_rate, 100);
        Ok(s)
    }

    /// Whether `init()` selected LINEAR_MODE (before any input is seen).
    pub fn is_linear_mode_at_start(&self) -> bool {
        self.frame_type == FrameType::Linear
    }

    // ----------------------------------------------------------- the filter

    /// af_loudnorm.c:139. Folded by clang as described in the module docs.
    fn init_gaussian_filter(&mut self) {
        let mut total_weight = 0.0;
        let sigma = 3.5f64;

        let offset = 21 / 2;
        let c1 = 1.0 / (sigma * (2.0 * std::f64::consts::PI).sqrt());
        let c2 = 2.0 * (sigma * sigma);

        for i in 0..21 {
            let x = i as i32 - offset;
            let xf = x as f64;
            self.weights[i] = c1 * libm::exp(-((xf * xf) / c2));
            total_weight += self.weights[i];
        }

        let adjust = 1.0 / total_weight;
        for i in 0..21 {
            self.weights[i] *= adjust;
        }
    }

    /// af_loudnorm.c:161. Fused (`fmadd`).
    fn gaussian_filter(&self, mut index: i32) -> f64 {
        let mut result = 0.;

        index = if index - 10 > 0 {
            index - 10
        } else {
            index + 20
        };
        for i in 0..21i32 {
            let k = if (index + i) < 30 {
                index + i
            } else {
                index + i - 30
            };
            result = self.delta[k as usize].madd(self.weights[i as usize], result);
        }

        result
    }

    /// af_loudnorm.c:173. Returns `(peak_delta, peak_value)`; `peak_value`
    /// is only meaningful if `peak_delta != -1`. Frames are checked in blocks
    /// of [`PEAK_BLOCK`] first (see the loop).
    fn detect_peak(&mut self, offset: i32, nb_samples: i32, channels: i32) -> (i32, f64) {
        let ceiling = self.target_tp;
        let size = self.limiter_buf_size;
        // `x < size ? x : x - size`
        let wrap = |x: i32| if x < size { x } else { x - size };

        let mut index = self.limiter_buf_index + (offset * channels) + (1920 * channels);
        if index >= size {
            index -= size;
        }

        if self.frame_type == FrameType::First {
            for c in 0..channels {
                self.prev_smp[c as usize] = self.limiter_buf[(index + c - channels) as usize].abs();
            }
        }

        let chu = channels as usize;
        let mut n = 0;
        while n < nb_samples {
            // Pre-filter: in a block of frames without any value above the
            // ceiling nothing can be detected (`this > ceiling` fails), and
            // the loop below would only set prev_smp[c] to the last value
            // of every channel. Otherwise the block runs value by value.
            let room = (size - index) / channels;
            let end = if room > 0 {
                let k = PEAK_BLOCK.min(nb_samples - n).min(room);
                let (lo, hi) = (index as usize, (index + k * channels) as usize);
                if !limiter::any_above(&self.limiter_buf[lo..hi], ceiling) {
                    cov!(self.peak_skip);
                    for c in 0..chu {
                        self.prev_smp[c] = self.limiter_buf[hi - chu + c].abs();
                    }
                    n += k;
                    index += k * channels;
                    if index >= size {
                        index -= size;
                    }
                    continue;
                }
                cov!(self.peak_scan);
                n + k
            } else {
                n + 1
            };
            while n < end {
                let mut c = 0;
                while c < channels {
                    let this = self.limiter_buf[wrap(index + c) as usize].abs();
                    let mut next = self.limiter_buf[wrap(index + c + channels) as usize].abs();

                    if (self.prev_smp[c as usize] <= this)
                        && (next <= this)
                        && (this > ceiling)
                        && (n > 0)
                    {
                        let mut detected = true;
                        for i in 2..12 {
                            next =
                                self.limiter_buf[wrap(index + c + (i * channels)) as usize].abs();
                            if next > this {
                                detected = false;
                                break;
                            }
                        }

                        if !detected {
                            cov!(self.detect_rejected);
                            // `continue` of the `for c` loop: skips prev_smp[c] = this.
                            c += 1;
                            continue;
                        }

                        let mut max_peak = 0.0;
                        for c2 in 0..channels {
                            if c2 == 0 || self.limiter_buf[(index + c2) as usize].abs() > max_peak {
                                max_peak = self.limiter_buf[(index + c2) as usize].abs();
                            }

                            self.prev_smp[c2 as usize] =
                                self.limiter_buf[wrap(index + c2) as usize].abs();
                        }

                        self.peak_index = index;
                        return (n, max_peak);
                    }

                    self.prev_smp[c as usize] = this;
                    c += 1;
                }

                index += channels;
                if index >= size {
                    index -= size;
                }
                n += 1;
            }
        }
        (-1, 0.0)
    }

    /// af_loudnorm.c:236. Writes `nb_samples * channels` values to `out`.
    fn true_peak_limiter(&mut self, out: &mut [f64], nb_samples: i32, channels: i32) {
        let ceiling = self.target_tp;
        let mut index = self.limiter_buf_index;
        let mut smp_cnt: i32 = 0;

        if self.frame_type == FrameType::First {
            let mut max = 0.;
            let mut b = 0usize;
            for _n in 0..1920 {
                for c in 0..channels as usize {
                    let v = self.limiter_buf[b + c].abs();
                    max = if v > max { v } else { max };
                }
                b += channels as usize;
            }

            if max > ceiling {
                cov!(self.first_clip);
                self.gain_reduction[1] = ceiling / max;
                self.limiter_state = LimiterState::Sustain;
                b = 0;

                for _n in 0..1920 {
                    for c in 0..channels as usize {
                        let env = self.gain_reduction[1];
                        self.limiter_buf[b + c] *= env;
                    }
                    b += channels as usize;
                }
            }
        }

        loop {
            match self.limiter_state {
                LimiterState::Out => {
                    let (peak_delta, peak_value) =
                        self.detect_peak(smp_cnt, nb_samples - smp_cnt, channels);
                    if peak_delta != -1 {
                        cov!(self.out_detect);
                        self.env_cnt = 0;
                        smp_cnt += peak_delta - self.attack_length;
                        self.gain_reduction[0] = 1.;
                        self.gain_reduction[1] = ceiling / peak_value;
                        self.limiter_state = LimiterState::Attack;

                        self.env_index = self.peak_index - (self.attack_length * channels);
                        if self.env_index < 0 {
                            self.env_index += self.limiter_buf_size;
                        }

                        self.env_index += self.env_cnt * channels;
                        if self.env_index > self.limiter_buf_size {
                            self.env_index -= self.limiter_buf_size;
                        }
                    } else {
                        smp_cnt = nb_samples;
                    }
                }

                LimiterState::Attack => {
                    while self.env_cnt < self.attack_length {
                        for c in 0..channels {
                            // fma(-(cnt / (len - 1)), gr0 - gr1, gr0)
                            let ratio = -(self.env_cnt as f64) / (self.attack_length - 1) as f64;
                            let env = ratio.madd(
                                self.gain_reduction[0] - self.gain_reduction[1],
                                self.gain_reduction[0],
                            );
                            self.limiter_buf[(self.env_index + c) as usize] *= env;
                        }

                        self.env_index += channels;
                        if self.env_index >= self.limiter_buf_size {
                            self.env_index -= self.limiter_buf_size;
                        }

                        smp_cnt += 1;
                        if smp_cnt >= nb_samples {
                            self.env_cnt += 1;
                            break;
                        }
                        self.env_cnt += 1;
                    }

                    if smp_cnt < nb_samples {
                        cov!(self.attack_done);
                        self.env_cnt = 0;
                        self.attack_length = 1920;
                        self.limiter_state = LimiterState::Sustain;
                    }
                }

                LimiterState::Sustain => {
                    let (peak_delta, peak_value) = self.detect_peak(smp_cnt, nb_samples, channels);
                    if peak_delta == -1 {
                        cov!(self.sustain_none);
                        self.limiter_state = LimiterState::Release;
                        self.gain_reduction[0] = self.gain_reduction[1];
                        self.gain_reduction[1] = 1.;
                        self.env_cnt = 0;
                    } else {
                        let gain_reduction = ceiling / peak_value;

                        if gain_reduction < self.gain_reduction[1] {
                            cov!(self.sustain_reattack);
                            self.limiter_state = LimiterState::Attack;

                            self.attack_length = peak_delta;
                            if self.attack_length <= 1 {
                                self.attack_length = 2;
                            }

                            self.gain_reduction[0] = self.gain_reduction[1];
                            self.gain_reduction[1] = gain_reduction;
                            self.env_cnt = 0;
                        } else {
                            cov!(self.sustain_hold);
                            self.env_cnt = 0;
                            while self.env_cnt < peak_delta {
                                for c in 0..channels {
                                    let env = self.gain_reduction[1];
                                    self.limiter_buf[(self.env_index + c) as usize] *= env;
                                }

                                self.env_index += channels;
                                if self.env_index >= self.limiter_buf_size {
                                    self.env_index -= self.limiter_buf_size;
                                }

                                smp_cnt += 1;
                                if smp_cnt >= nb_samples {
                                    self.env_cnt += 1;
                                    break;
                                }
                                self.env_cnt += 1;
                            }
                        }
                    }
                }

                LimiterState::Release => {
                    while self.env_cnt < self.release_length {
                        for c in 0..channels {
                            // fma(cnt / (len - 1), gr1 - gr0, gr0)
                            let ratio = self.env_cnt as f64 / (self.release_length - 1) as f64;
                            let env = ratio.madd(
                                self.gain_reduction[1] - self.gain_reduction[0],
                                self.gain_reduction[0],
                            );
                            self.limiter_buf[(self.env_index + c) as usize] *= env;
                        }

                        self.env_index += channels;
                        if self.env_index >= self.limiter_buf_size {
                            self.env_index -= self.limiter_buf_size;
                        }

                        smp_cnt += 1;
                        if smp_cnt >= nb_samples {
                            self.env_cnt += 1;
                            break;
                        }
                        self.env_cnt += 1;
                    }

                    if smp_cnt < nb_samples {
                        cov!(self.release_done);
                        self.env_cnt = 0;
                        self.limiter_state = LimiterState::Out;
                    }
                }
            }

            if smp_cnt >= nb_samples {
                break;
            }
        }

        // out = limiter_buf, clamped to ±ceiling; in segments up to the end
        // of the ring (`index` is a multiple of `channels`).
        let mut o = 0usize;
        let mut n = 0;
        while n < nb_samples {
            let room = (self.limiter_buf_size - index) / channels;
            if room <= 0 {
                // not reached (index < size); keeps the C indexing
                let chu = channels as usize;
                for c in 0..chu {
                    out[o + c] = self.limiter_buf[index as usize + c];
                    if out[o + c].abs() > ceiling {
                        out[o + c] = ceiling * (if out[o + c] < 0. { -1. } else { 1. });
                    }
                }
                o += chu;
                index += channels;
                n += 1;
                continue;
            }
            let k = room.min(nb_samples - n);
            let len = (k * channels) as usize;
            let i = index as usize;
            limiter::clamp(&mut out[o..o + len], &self.limiter_buf[i..i + len], ceiling);
            o += len;
            n += k;
            index += k * channels;
            if index >= self.limiter_buf_size {
                index -= self.limiter_buf_size;
            }
        }
    }

    /// Splits the input-side ebur128 state off into an [`InMeter`] that must
    /// be fed the same frames as this filter, one stage earlier. Must be
    /// called before any input was pushed. From then on this filter reads
    /// the meter's answers instead of querying `r128_in` itself.
    pub fn split_in_meter(&mut self) -> Result<InMeter<E>> {
        let started = !matches!(self.frame_type, FrameType::First | FrameType::Linear)
            || self.framer.status_in
            || !self.framer.fifo.is_empty();
        if started || !matches!(self.r128_in, InSource::Sync(_)) {
            return invalid("loudnorm: the input meter can only be split off before any input");
        }
        let (mtx, mrx) = std::sync::mpsc::channel();
        let (etx, erx) = std::sync::mpsc::channel();
        let InSource::Sync(e) = std::mem::replace(
            &mut self.r128_in,
            InSource::Ahead {
                measures: mrx,
                end: erx,
            },
        ) else {
            unreachable!("checked above")
        };
        let mut e = e;
        let deferred = defer_enabled() && e.set_deferred(true);
        Ok(InMeter {
            framer: Framer::new(self.channels as usize, self.sample_rate, self.time_base),
            r128: Some(e),
            frame_type: self.frame_type,
            channels: self.channels as usize,
            rate: self.sample_rate,
            tx: mtx,
            end: etx,
            done: false,
            deferred,
            pending: std::collections::VecDeque::new(),
            issued: 0,
            sent: 0,
        })
    }

    /// Whether nothing was pushed yet and `r128_in` still lives here.
    fn pristine(&self) -> bool {
        matches!(self.frame_type, FrameType::First | FrameType::Linear)
            && !self.framer.status_in
            && self.framer.fifo.is_empty()
            && matches!(self.r128_in, InSource::Sync(_))
    }

    /// Makes [`Loudnorm::finish`] attach an [`InTrace`] of this run to the
    /// statistics. Must be called before any input was pushed.
    pub fn record_in_trace(&mut self) -> Result<()> {
        if !self.pristine() {
            return invalid("loudnorm: the input trace can only be recorded from the start");
        }
        self.rec = Some(Vec::new());
        Ok(())
    }

    /// Replays `trace` instead of running `r128_in`, if it was recorded by an
    /// instance with the same [`InKey`] (and this one starts in dynamic
    /// mode, so it chunks like the recording did). Returns whether it will.
    /// The caller guarantees that the input is the one that was recorded;
    /// any deviation that loudnorm itself can see (chunk sizes, number of
    /// chunks) ends the run with [`crate::error::Error::ReplayMismatch`].
    /// Must be called before any input was pushed.
    pub fn replay_in_trace(&mut self, trace: &std::sync::Arc<InTrace>) -> Result<bool> {
        if !self.pristine() {
            return invalid("loudnorm: the input trace can only be replayed from the start");
        }
        if !self.in_key.dynamic_start || trace.key != self.in_key {
            return Ok(false);
        }
        self.r128_in = InSource::Replay {
            trace: trace.clone(),
            pos: 0,
        };
        Ok(true)
    }

    /// [`Loudnorm::measure_source`], recording the answer if asked to.
    fn in_measure(&mut self, src: &[f64], nb: usize) -> Result<InMeasure> {
        let m = self.measure_source(src, nb)?;
        if let Some(r) = self.rec.as_mut() {
            r.push(m);
        }
        Ok(m)
    }

    /// `r128_in` for one chunk: adds it and answers the queries of the
    /// current frame type, either right here, from the input meter or from
    /// a recorded trace.
    fn measure_source(&mut self, src: &[f64], nb: usize) -> Result<InMeasure> {
        let ft = self.frame_type;
        if ft == FrameType::Final && matches!(self.r128_in, InSource::Ahead { .. }) {
            // The flush frame adds to the state itself: take it over.
            let InSource::Ahead { end, .. } = std::mem::replace(&mut self.r128_in, InSource::Empty)
            else {
                unreachable!("checked above")
            };
            match end.recv() {
                Ok(e) => self.r128_in = InSource::Owned(e),
                Err(_) => return invalid("loudnorm: the input meter ended without its state"),
            }
        }
        let (ch, rate) = (self.channels as usize, self.sample_rate);
        match &mut self.r128_in {
            InSource::Sync(e) | InSource::Owned(e) => Ok(measure_chunk(e, ft, src, nb, ch, rate)),
            InSource::Ahead { measures, .. } => match measures.recv() {
                Ok(m) if m.nb == nb => Ok(m),
                Ok(m) => invalid(format!(
                    "loudnorm: input meter out of step ({} samples measured, chunk has {nb})",
                    m.nb
                )),
                Err(_) => invalid("loudnorm: the input meter ended early"),
            },
            InSource::Replay { trace, pos } => match trace.measures.get(*pos) {
                Some(m) if m.nb == nb => {
                    *pos += 1;
                    Ok(*m)
                }
                Some(m) => Err(crate::error::Error::ReplayMismatch(format!(
                    "chunk {pos} has {nb} samples, the recording has {}",
                    m.nb
                ))),
                None => Err(crate::error::Error::ReplayMismatch(format!(
                    "more chunks than recorded ({})",
                    trace.measures.len()
                ))),
            },
            InSource::Empty => invalid("loudnorm: input state lost"),
        }
    }

    /// `filter_frame()` (af_loudnorm.c:415). The result is queued in
    /// `self.out`.
    fn filter_frame(&mut self, input: &Chunk) -> Result<()> {
        let ch = self.channels;
        let chu = ch as usize;
        let in_nb = input.nb as i32;
        let src: &[f64] = input.samples();

        let out_pts = self.pts[0];
        self.pts.copy_within(1..30, 0);

        // r128_in: add_frames_double plus the queries this frame type makes
        // (done here, or already done ahead by the input meter).
        let m = self.in_measure(src, input.nb)?;

        if self.frame_type == FrameType::First && in_nb < frame_size(self.sample_rate, 3000) {
            let (global, true_peak) = (m.global, m.true_peak);

            let offset = libm::exp10((self.target_i - global) / 20.);
            let offset_tp = true_peak * offset;
            self.offset = if offset_tp < self.target_tp {
                offset
            } else {
                self.target_tp / true_peak
            };
            self.frame_type = FrameType::Linear;
        }

        // The output frame, written in place. Every frame type writes all of
        // its samples (the limiter writes `nb_samples * channels` values,
        // linear mode every value), except FINAL_FRAME: in C `out = in`
        // there (the flush frame is writable), so the input stays where the
        // limiter does not write.
        let out_nb = if self.frame_type == FrameType::First {
            frame_size(self.sample_rate, 100)
        } else {
            in_nb
        };
        let mut out = self.pool.packed_audio(
            ff::AV_SAMPLE_FMT_DBL,
            self.sample_rate,
            &self.layout,
            out_nb as usize,
        )?;
        // SAFETY: a fresh pooled frame, no other reference exists until it
        // is handed to r128_out below, after the last write.
        let dst: &mut [f64] = unsafe { out.dbl_samples_mut() };
        if self.frame_type == FrameType::Final {
            dst.copy_from_slice(src);
        }

        match self.frame_type {
            FrameType::First => {
                let mut s_off = 0usize;
                for _n in 0..in_nb {
                    for c in 0..chu {
                        self.buf[self.buf_index as usize + c] = src[s_off + c];
                    }
                    s_off += chu;
                    self.buf_index += ch;
                }

                let shortterm = m.shortterm;

                let env_shortterm = if shortterm < self.measured_thresh {
                    self.above_threshold = false;
                    if shortterm <= -70. {
                        0.
                    } else {
                        self.target_i - self.measured_i
                    }
                } else {
                    self.above_threshold = true;
                    if shortterm <= -70. {
                        0.
                    } else {
                        self.target_i - shortterm
                    }
                };

                for n in 0..30 {
                    self.delta[n] = libm::exp10(env_shortterm / 20.);
                }
                self.prev_delta = self.delta[self.index as usize];

                self.buf_index = 0;
                self.limiter_buf_index = 0;

                for _n in 0..(self.limiter_buf_size / ch) {
                    for c in 0..chu {
                        self.limiter_buf[self.limiter_buf_index as usize + c] = self.buf
                            [self.buf_index as usize + c]
                            * self.delta[self.index as usize]
                            * self.offset;
                    }
                    self.limiter_buf_index += ch;
                    if self.limiter_buf_index >= self.limiter_buf_size {
                        self.limiter_buf_index -= self.limiter_buf_size;
                    }

                    self.buf_index += ch;
                }

                let subframe_length = frame_size(self.sample_rate, 100);
                self.true_peak_limiter(dst, subframe_length, ch);
                let offload = self.offload_out && self.above_threshold;
                self.r128_out.add_frame(&out, chu, offload)?;

                self.frame_type = FrameType::Inner;
            }

            FrameType::Inner => {
                let gain = self.gaussian_filter(if self.index + 10 < 30 {
                    self.index + 10
                } else {
                    self.index + 10 - 30
                });
                let gain_next = self.gaussian_filter(if self.index + 11 < 30 {
                    self.index + 11
                } else {
                    self.index + 11 - 30
                });

                // Per value: buf[prev_buf_index] = src, then limiter_buf =
                // buf[buf_index] * ramp * offset. buf_index runs 210 ms ahead
                // of prev_buf_index (FIRST_FRAME advanced it while filling
                // limiter_buf), so the values read are older input. When the
                // ranges read and written in this frame do not overlap in the
                // ring, the order does not matter: first limiter_buf from the
                // range read, then src into the range written, both in
                // segments up to the next ring wrap. Value by value otherwise.
                let mut n0 = 0;
                let len_all = in_nb * ch;
                let mut dist = self.buf_index - self.prev_buf_index;
                if dist < 0 {
                    dist += self.buf_size;
                }
                if len_all <= dist
                    && len_all <= self.buf_size - dist
                    && self.limiter_buf_index < self.limiter_buf_size
                    && self.buf_index < self.buf_size
                    && self.prev_buf_index < self.buf_size
                    && !gain_slow_forced()
                {
                    let mut n = 0;
                    while n < in_nb {
                        cov!(self.gain_segments);
                        let k = (in_nb - n)
                            .min((self.limiter_buf_size - self.limiter_buf_index) / ch)
                            .min((self.buf_size - self.buf_index) / ch);
                        let len = (k * ch) as usize;
                        let (b, l) = (self.buf_index as usize, self.limiter_buf_index as usize);
                        limiter::gain_ramp(
                            &mut self.limiter_buf[l..l + len],
                            &self.buf[b..b + len],
                            chu,
                            n as usize,
                            in_nb as usize,
                            gain,
                            gain_next,
                            self.offset,
                        );
                        n += k;
                        self.limiter_buf_index += k * ch;
                        if self.limiter_buf_index >= self.limiter_buf_size {
                            self.limiter_buf_index -= self.limiter_buf_size;
                        }
                        self.buf_index += k * ch;
                        if self.buf_index >= self.buf_size {
                            self.buf_index -= self.buf_size;
                        }
                    }
                    let mut n = 0;
                    while n < in_nb {
                        let k = (in_nb - n).min((self.buf_size - self.prev_buf_index) / ch);
                        let len = (k * ch) as usize;
                        let (w, o) = (self.prev_buf_index as usize, n as usize * chu);
                        self.buf[w..w + len].copy_from_slice(&src[o..o + len]);
                        n += k;
                        self.prev_buf_index += k * ch;
                        if self.prev_buf_index >= self.buf_size {
                            self.prev_buf_index -= self.buf_size;
                        }
                    }
                    n0 = in_nb;
                }
                let mut s_off = n0 as usize * chu;
                for n in n0..in_nb {
                    cov!(self.gain_slow);
                    for c in 0..chu {
                        self.buf[self.prev_buf_index as usize + c] = src[s_off + c];
                        // gain + (n / nb) * (gain_next - gain): fused.
                        let ramp = ((n as f64) / (in_nb as f64)).madd(gain_next - gain, gain);
                        self.limiter_buf[self.limiter_buf_index as usize + c] =
                            self.buf[self.buf_index as usize + c] * ramp * self.offset;
                    }
                    s_off += chu;

                    self.limiter_buf_index += ch;
                    if self.limiter_buf_index >= self.limiter_buf_size {
                        self.limiter_buf_index -= self.limiter_buf_size;
                    }

                    self.prev_buf_index += ch;
                    if self.prev_buf_index >= self.buf_size {
                        self.prev_buf_index -= self.buf_size;
                    }

                    self.buf_index += ch;
                    if self.buf_index >= self.buf_size {
                        self.buf_index -= self.buf_size;
                    }
                }

                let subframe_length = (frame_size(self.sample_rate, 100) - in_nb) * ch;
                self.limiter_buf_index =
                    if self.limiter_buf_index + subframe_length < self.limiter_buf_size {
                        self.limiter_buf_index + subframe_length
                    } else {
                        self.limiter_buf_index + subframe_length - self.limiter_buf_size
                    };

                self.true_peak_limiter(dst, in_nb, ch);
                // Once above the threshold nothing reads r128_out again
                // before finish() (the shortterm query below is guarded).
                let offload = self.offload_out && self.above_threshold;
                self.r128_out.add_frame(&out, chu, offload)?;

                let (global, shortterm, relative_threshold) = (m.global, m.shortterm, m.rel_thresh);

                if !self.above_threshold {
                    let mut shortterm_out = 0.0;

                    if shortterm > self.measured_thresh {
                        cov!(self.below_thresh_boost);
                        self.prev_delta *= 1.0058;
                    }

                    self.r128_out.sync().loudness_shortterm(&mut shortterm_out);
                    if shortterm_out >= self.target_i {
                        self.above_threshold = true;
                    }
                }

                if shortterm < relative_threshold || shortterm <= -70. || !self.above_threshold {
                    cov!(self.delta_hold);
                    self.delta[self.index as usize] = self.prev_delta;
                } else {
                    cov!(self.delta_new);
                    let env_global = if (shortterm - global).abs() < (self.target_lra / 2.) {
                        shortterm - global
                    } else {
                        cov!(self.lra_clamp);
                        (self.target_lra / 2.) * (if (shortterm - global) < 0. { -1. } else { 1. })
                    };
                    let env_shortterm = self.target_i - shortterm;
                    self.delta[self.index as usize] =
                        libm::exp10((env_global + env_shortterm) / 20.);
                }

                self.prev_delta = self.delta[self.index as usize];
                self.index += 1;
                if self.index >= 30 {
                    self.index -= 30;
                }
                self.prev_nb_samples = in_nb;
            }

            FrameType::Final => {
                let gain = self.gaussian_filter(if self.index + 10 < 30 {
                    self.index + 10
                } else {
                    self.index + 10 - 30
                });
                self.limiter_buf_index = 0;
                let mut src_index: i32 = 0;

                for _n in 0..(self.limiter_buf_size / ch) {
                    for c in 0..chu {
                        self.limiter_buf[self.limiter_buf_index as usize + c] =
                            src[src_index as usize + c] * gain * self.offset;
                    }
                    src_index += ch;

                    self.limiter_buf_index += ch;
                    if self.limiter_buf_index >= self.limiter_buf_size {
                        self.limiter_buf_index -= self.limiter_buf_size;
                    }
                }

                let subframe_length = frame_size(self.sample_rate, 100);
                let mut d_off = 0usize;
                for _i in 0..(in_nb / subframe_length) {
                    self.true_peak_limiter(&mut dst[d_off..], subframe_length, ch);

                    for _n in 0..subframe_length {
                        for c in 0..chu {
                            if src_index < (in_nb * ch) {
                                self.limiter_buf[self.limiter_buf_index as usize + c] =
                                    src[src_index as usize + c] * gain * self.offset;
                            } else {
                                self.limiter_buf[self.limiter_buf_index as usize + c] = 0.;
                            }
                        }

                        if src_index < (in_nb * ch) {
                            src_index += ch;
                        }

                        self.limiter_buf_index += ch;
                        if self.limiter_buf_index >= self.limiter_buf_size {
                            self.limiter_buf_index -= self.limiter_buf_size;
                        }
                    }

                    d_off += subframe_length as usize * chu;
                }

                let offload = self.offload_out && self.above_threshold;
                self.r128_out.add_frame(&out, chu, offload)?;
            }

            FrameType::Linear => {
                for i in 0..input.nb * chu {
                    dst[i] = src[i] * self.offset;
                }

                let offload = self.offload_out;
                self.r128_out.add_frame(&out, chu, offload)?;
            }
        }

        // ff_filter_frame(outlink, out): duration is recomputed there.
        let duration = rescale_q(
            out_nb as i64,
            (1, self.sample_rate as i64),
            (self.time_base.num as i64, self.time_base.den as i64),
        );
        out.set_pts(out_pts);
        out.set_duration(duration);
        out.set_time_base(self.time_base);
        self.out.push_back(out);
        Ok(())
    }

    /// `flush_frame()` (af_loudnorm.c:638).
    fn flush_frame(&mut self) -> Result<()> {
        if self.frame_type == FrameType::Inner {
            let ch = self.channels;
            let chu = ch as usize;

            let mut nb_samples = (self.buf_size / ch) - self.prev_nb_samples;
            nb_samples -= frame_size(self.sample_rate, 100) - self.prev_nb_samples;

            let mut src = vec![0.0f64; nb_samples as usize * chu];

            let mut offset = ((self.limiter_buf_size / ch) - self.prev_nb_samples) * ch;
            offset -= (frame_size(self.sample_rate, 100) - self.prev_nb_samples) * ch;
            self.buf_index = if self.buf_index - offset < 0 {
                self.buf_index - offset + self.buf_size
            } else {
                self.buf_index - offset
            };

            let mut s_off = 0usize;
            for _n in 0..nb_samples {
                for c in 0..chu {
                    src[s_off + c] = self.buf[self.buf_index as usize + c];
                }
                s_off += chu;
                self.buf_index += ch;
                if self.buf_index >= self.buf_size {
                    self.buf_index -= self.buf_size;
                }
            }

            self.frame_type = FrameType::Final;
            self.filter_frame(&Chunk {
                data: ChunkData::Owned(src),
                nb: nb_samples as usize,
                pts: AV_NOPTS_VALUE,
            })?;
        }
        Ok(())
    }

    // ----------------------------------------------------------- framework

    /// `activate()` (af_loudnorm.c:682). Returns whether anything happened
    /// (a frame was consumed or EOF was forwarded), i.e. whether the
    /// framework would schedule the filter again.
    fn activate(&mut self) -> Result<bool> {
        // FF_FILTER_FORWARD_STATUS_BACK(outlink, inlink): the status of the
        // output link is set once EOF was forwarded; later calls do nothing
        // (the queued frames, none, would be dropped).
        if self.status_out {
            return Ok(false);
        }

        let mut progress = false;
        let r = if self.frame_type != FrameType::Linear {
            let nb_samples = if self.frame_type == FrameType::First {
                frame_size(self.sample_rate, 3000)
            } else {
                frame_size(self.sample_rate, 100)
            } as usize;
            self.framer.consume_samples(nb_samples, nb_samples)
        } else {
            self.framer.consume_frame()
        };

        if let Some(input) = r {
            progress = true;
            if self.frame_type == FrameType::First {
                let nb_samples = frame_size(self.sample_rate, 100);

                for i in 0..self.pts.len() {
                    self.pts[i] = input.pts.wrapping_add(i as i64 * nb_samples as i64);
                }
            } else if self.frame_type == FrameType::Linear {
                self.pts[0] = input.pts;
            } else {
                self.pts[29] = input.pts;
            }
            self.filter_frame(&input)?;
            self.framer.recycle(input);
        }

        // ff_inlink_acknowledge_status: only when the fifo is empty.
        if self.framer.fifo.is_empty() && self.framer.status_in {
            self.status_out = true;
            self.flush_frame()?;
            progress = true;
        }
        Ok(progress)
    }

    /// Runs `activate()` until the framework would stop scheduling it.
    fn run(&mut self) -> Result<()> {
        while self.activate()? {}
        Ok(())
    }

    /// Lets a worker thread take over `r128_out` as soon as it only feeds
    /// the final statistics (above the threshold, or linear mode). The
    /// chunks it receives are exactly the ones the synchronous path adds.
    pub fn enable_offload_out(&mut self) {
        self.offload_out = true;
    }

    /// Feeds one input frame (packed `dbl`, the layout/rate given to
    /// [`Loudnorm::new`]) or signals EOF with `None`; processes everything
    /// that becomes possible. Output frames are collected for [`Loudnorm::pull`].
    pub fn push(&mut self, frame: Option<&Frame>) -> Result<()> {
        self.framer.push(frame)?;
        self.run()
    }

    /// Next output frame (packed `dbl`), if any.
    pub fn pull(&mut self) -> Option<Frame> {
        self.out.pop_front()
    }

    /// `uninit()` (af_loudnorm.c:831): the statistics loudnorm prints with
    /// `print_format=json`; `None` if statistics were not requested.
    pub fn finish(self) -> Option<LoudnormStats> {
        if !self.print_json {
            return None;
        }
        let ch = self.channels;
        let (mut lra_in, mut i_in, mut thresh_in) = (0.0, 0.0, 0.0);
        let (mut lra_out, mut i_out, mut thresh_out) = (0.0, 0.0, 0.0);
        let (mut tp_in, mut tp_out) = (0.0, 0.0);

        let mut recorded: Option<Arc<InTrace>> = None;
        if let InSource::Replay { trace, pos } = &self.r128_in {
            // Everything recorded must have been consumed, else the input
            // was shorter than the recording.
            if *pos != trace.measures.len() {
                return None;
            }
            lra_in = trace.lra;
            i_in = trace.global;
            thresh_in = trace.thresh;
            tp_in = trace.peak;
        } else {
            let Some(mut r128_in) = self.r128_in.into_inner() else {
                // The input meter ended without handing its state over (it
                // failed); the error is reported by the pipeline.
                return None;
            };
            r128_in.loudness_range(&mut lra_in);
            r128_in.loudness_global(&mut i_in);
            r128_in.relative_threshold(&mut thresh_in);
            for c in 0..ch {
                let mut tmp = 0.0;
                r128_in.sample_peak(c as u32, &mut tmp);
                if (c == 0) || (tmp > tp_in) {
                    tp_in = tmp;
                }
            }
            if let Some(measures) = self.rec {
                recorded = Some(Arc::new(InTrace {
                    key: self.in_key,
                    measures,
                    lra: lra_in,
                    global: i_in,
                    thresh: thresh_in,
                    peak: tp_in,
                }));
            }
        }

        let mut r128_out = self.r128_out.into_inner();
        r128_out.loudness_range(&mut lra_out);
        r128_out.loudness_global(&mut i_out);
        r128_out.relative_threshold(&mut thresh_out);
        for c in 0..ch {
            let mut tmp = 0.0;
            r128_out.sample_peak(c as u32, &mut tmp);
            if (c == 0) || (tmp > tp_out) {
                tp_out = tmp;
            }
        }

        Some(LoudnormStats {
            input_i: c_format("%.2f", i_in),
            input_tp: c_format("%.2f", 20. * libm::log10(tp_in)),
            input_lra: c_format("%.2f", lra_in),
            input_thresh: c_format("%.2f", thresh_in),
            output_i: c_format("%.2f", i_out),
            output_tp: c_format("%+.2f", 20. * libm::log10(tp_out)),
            output_lra: c_format("%.2f", lra_out),
            output_thresh: c_format("%.2f", thresh_out),
            normalization_type: if self.frame_type == FrameType::Linear {
                "linear"
            } else {
                "dynamic"
            }
            .to_string(),
            target_offset: c_format("%.2f", self.target_i - i_out),
            trace: recorded,
            film: None,
        })
    }
}

/// `snprintf(buf, .., fmt, v)` with a single `double` conversion, so that
/// rounding and the spelling of `inf`/`nan` are the C library's.
fn c_format(fmt: &str, v: f64) -> String {
    let f = std::ffi::CString::new(fmt).expect("format without NUL");
    let mut buf = vec![0u8; 512];
    let n = unsafe {
        libc::snprintf(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            f.as_ptr(),
            v,
        )
    };
    assert!(n >= 0 && (n as usize) < buf.len(), "snprintf failed");
    buf.truncate(n as usize);
    String::from_utf8(buf).expect("ASCII")
}

/// Checks that an input frame is packed `dbl` with the configured layout
/// and rate.
fn check_frame(f: &Frame, channels: usize, rate: i32) -> Result<()> {
    if f.format() != ff::AV_SAMPLE_FMT_DBL {
        return invalid("loudnorm: input frames must be packed dbl");
    }
    if f.channels() != channels || f.sample_rate() != rate {
        return invalid("loudnorm: input frame layout/rate changed");
    }
    Ok(())
}

/// Builds a packed `dbl` audio frame (`ff_get_audio_buffer` + props).
pub fn make_dbl_frame(
    layout: &ChannelLayout,
    rate: i32,
    time_base: ff::AVRational,
    pts: i64,
    duration: i64,
    nb: usize,
    data: &[f64],
) -> Result<Frame> {
    let ch = layout.nb_channels();
    assert_eq!(data.len(), nb * ch);
    let mut f = Frame::new();
    unsafe {
        let p = f.as_mut_ptr();
        (*p).format = ff::AV_SAMPLE_FMT_DBL;
        (*p).nb_samples = nb as i32;
        (*p).sample_rate = rate;
        check(
            ff::av_channel_layout_copy(&mut (*p).ch_layout, layout.as_ptr()),
            || "av_channel_layout_copy".into(),
        )?;
        check(ff::av_frame_get_buffer(p, 0), || {
            "av_frame_get_buffer".into()
        })?;
        std::ptr::copy_nonoverlapping(
            data.as_ptr() as *const u8,
            *(*p).extended_data,
            data.len() * 8,
        );
    }
    f.set_pts(pts);
    f.set_duration(duration);
    f.set_time_base(time_base);
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::super::cref_impl::CRef;
    use super::*;
    use crate::av::Recv;
    use crate::graph::{LoudnormGraph, SinkSpec};
    use crate::params::Measured;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    macro_rules! require_cref {
        () => {
            if !fastloud_cref::AVAILABLE {
                eprintln!("fastloud-cref not available, skipping");
                return;
            }
        };
    }

    // ------------------------------------------------------------ sources

    fn default_layout(ch: usize) -> ChannelLayout {
        let mut l = ff::AVChannelLayout::default();
        unsafe { ff::av_channel_layout_default(&mut l, ch as i32) };
        ChannelLayout(l)
    }

    /// xorshift64* uniform in [-1, 1).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            let v = self.0.wrapping_mul(0x2545F4914F6CDD1D);
            (v >> 11) as f64 / (1u64 << 52) as f64 - 1.0
        }
        fn below(&mut self, n: usize) -> usize {
            (((self.next() + 1.0) / 2.0 * n as f64) as usize).min(n - 1)
        }
    }

    /// Synthetic programme: sines + noise with a slowly varying level that
    /// includes loud bursts (limiter), quiet stretches and optional digital
    /// silence. Interleaved, `secs` seconds.
    fn synth(ch: usize, rate: i32, secs: f64, seed: u64, kind: Synth) -> Vec<f64> {
        let n = (secs * rate as f64) as usize;
        let mut rng = Rng(seed | 1);
        let mut v = Vec::with_capacity(n * ch);
        for i in 0..n {
            let t = i as f64 / rate as f64;
            let env = match kind {
                Synth::Silence => 0.0,
                Synth::Steady => 0.2,
                Synth::Music => {
                    // 0.5 s bursts every 4 s, level wobble, quiet start.
                    let wob = 0.35 + 0.3 * (t * 0.37).sin();
                    let burst = if (t % 4.0) < 0.5 { 2.2 } else { 1.0 };
                    let ramp = (t / 6.0).min(1.0);
                    wob * burst * (0.15 + 0.85 * ramp)
                }
                Synth::QuietThenLoud => {
                    if t < secs / 2.0 {
                        0.003
                    } else {
                        0.5
                    }
                }
                Synth::Clipping => 1.0,
            };
            for c in 0..ch {
                let f0 = 110.0 * (c as f64 + 1.0);
                let tone = (2.0 * std::f64::consts::PI * f0 * t).sin()
                    + 0.5 * (2.0 * std::f64::consts::PI * f0 * 7.3 * t).sin();
                let x = env * (0.6 * tone + 0.4 * rng.next());
                v.push(x);
            }
        }
        v
    }

    #[derive(Clone, Copy)]
    enum Synth {
        Silence,
        Steady,
        Music,
        QuietThenLoud,
        Clipping,
    }

    /// Cuts `data` (interleaved) into frames of the given size pattern
    /// (cycled), pts in `tb` from `pts0` (contiguous, rescaled).
    #[derive(Clone)]
    struct Framing {
        sizes: Vec<usize>,
        tb: ff::AVRational,
        pts0: i64,
    }

    impl Framing {
        fn fixed(n: usize) -> Self {
            Framing {
                sizes: vec![n],
                tb: ff::av_make_q(1, 192_000),
                pts0: 0,
            }
        }
        fn with_tb(mut self, tb: (i32, i32), pts0: i64) -> Self {
            self.tb = ff::av_make_q(tb.0, tb.1);
            self.pts0 = pts0;
            self
        }
        fn rate_tb(mut self, rate: i32) -> Self {
            self.tb = ff::av_make_q(1, rate);
            self
        }
    }

    /// Iterator of `dbl` frames over an interleaved buffer.
    struct VecSource {
        data: Vec<f64>,
        ch: usize,
        rate: i32,
        layout: ChannelLayout,
        fr: Framing,
        pos: usize,
        k: usize,
    }

    impl VecSource {
        fn new(data: Vec<f64>, ch: usize, rate: i32, fr: Framing) -> Self {
            VecSource {
                data,
                ch,
                rate,
                layout: default_layout(ch),
                fr,
                pos: 0,
                k: 0,
            }
        }
    }

    impl Iterator for VecSource {
        type Item = Frame;
        fn next(&mut self) -> Option<Frame> {
            let total = self.data.len() / self.ch;
            if self.pos >= total {
                return None;
            }
            let want = self.fr.sizes[self.k % self.fr.sizes.len()];
            self.k += 1;
            let n = want.min(total - self.pos);
            let pts = self.fr.pts0
                + rescale_q(
                    self.pos as i64,
                    (1, self.rate as i64),
                    (self.fr.tb.num as i64, self.fr.tb.den as i64),
                );
            let f = make_dbl_frame(
                &self.layout,
                self.rate,
                self.fr.tb,
                pts,
                0,
                n,
                &self.data[self.pos * self.ch..(self.pos + n) * self.ch],
            )
            .unwrap();
            self.pos += n;
            Some(f)
        }
    }

    // ------------------------------------------------------------ harness

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn stats_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "fastloud-ln-test-{}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[derive(Default, Debug)]
    struct Report {
        out_frames: usize,
        out_samples: u64,
        stats: Option<LoudnormStats>,
        cov: Cov,
    }

    fn frame_bytes(f: &Frame) -> Vec<u8> {
        let mut v = Vec::new();
        f.append_packed_bytes(&mut v);
        v
    }

    fn compare_frames(ctx: &str, k: usize, a: &Frame, b: &Frame) {
        assert_eq!(
            a.nb_samples(),
            b.nb_samples(),
            "{ctx}: frame {k} nb_samples"
        );
        assert_eq!(a.pts(), b.pts(), "{ctx}: frame {k} pts");
        assert_eq!(a.duration(), b.duration(), "{ctx}: frame {k} duration");
        let (x, y) = (frame_bytes(a), frame_bytes(b));
        if x != y {
            let i = x.iter().zip(&y).position(|(p, q)| p != q).unwrap();
            panic!(
                "{ctx}: frame {k} ({} samples) differs at byte {i} (sample {})",
                a.nb_samples(),
                i / 8
            );
        }
    }

    /// Runs the real libavfilter loudnorm and the port on the same frames and
    /// compares everything. `tb`: time base of the input frames.
    fn diff_run(
        ctx: &str,
        params: &LoudnormParams,
        tb: ff::AVRational,
        source: impl Iterator<Item = Frame>,
    ) -> Report {
        let mut source = source.peekable();
        let first = source.peek().expect("no input frames");
        let rate_in = first.sample_rate();
        let layout = default_layout(first.channels());
        let rate = input_sample_rate(params, rate_in);
        assert_eq!(rate, rate_in, "{ctx}: test feeds the wrong rate");
        let path = stats_path();
        let mut graph = LoudnormGraph::new(
            first,
            tb,
            params,
            &SinkSpec {
                sample_fmts: Some(vec![ff::AV_SAMPLE_FMT_DBL]),
                sample_rate: Some(rate),
                ch_layout: None,
                downmix: None,
            },
            Some(&path),
        )
        .unwrap();
        let mut ln = Loudnorm::<CRef>::new(params, true, &layout, rate, tb).unwrap();
        // The output-side meter runs on a worker once it only feeds the
        // statistics; every test using this helper then checks that path.
        ln.enable_offload_out();

        let mut rep = Report::default();
        let mut gq: VecDeque<Frame> = VecDeque::new();
        let mut k = 0usize;
        let mut out = Frame::new();

        let mut drain = |graph: &mut LoudnormGraph,
                         ln: &mut Loudnorm<CRef>,
                         gq: &mut VecDeque<Frame>,
                         rep: &mut Report,
                         k: &mut usize| {
            while let Recv::Got = graph.pull(&mut out).unwrap() {
                gq.push_back(out.take());
            }
            while let Some(m) = ln.pull() {
                let g = gq
                    .pop_front()
                    .unwrap_or_else(|| panic!("{ctx}: port produced frame {k} before libavfilter"));
                compare_frames(ctx, *k, &g, &m);
                rep.out_frames += 1;
                rep.out_samples += m.nb_samples() as u64;
                *k += 1;
            }
        };

        for f in source {
            graph.push_ref(&f).unwrap();
            ln.push(Some(&f)).unwrap();
            drain(&mut graph, &mut ln, &mut gq, &mut rep, &mut k);
        }
        graph.push(None).unwrap();
        ln.push(None).unwrap();
        drain(&mut graph, &mut ln, &mut gq, &mut rep, &mut k);
        assert!(
            gq.is_empty(),
            "{ctx}: libavfilter produced {} more frames",
            gq.len()
        );

        let gs = graph.finish().unwrap().expect("graph stats");
        rep.cov = ln.cov.clone();
        let ms = ln.finish().expect("port stats");
        assert_eq!(gs, ms, "{ctx}: statistics");
        rep.stats = Some(ms);
        eprintln!(
            "  ok {ctx}: {} frames, {} samples, {} / in {} out {} LRA {}->{}",
            rep.out_frames,
            rep.out_samples,
            rep.stats.as_ref().unwrap().normalization_type,
            rep.stats.as_ref().unwrap().input_i,
            rep.stats.as_ref().unwrap().output_i,
            rep.stats.as_ref().unwrap().input_lra,
            rep.stats.as_ref().unwrap().output_lra,
        );
        rep
    }

    fn p(i: f64, lra: f64, tp: f64) -> LoudnormParams {
        LoudnormParams {
            target_i: i,
            target_lra: lra,
            target_tp: tp,
            ..Default::default()
        }
    }

    fn run_synth(
        ctx: &str,
        params: &LoudnormParams,
        ch: usize,
        secs: f64,
        kind: Synth,
        fr: Framing,
    ) -> Report {
        let rate = input_sample_rate(params, 48_000);
        let rate = if rate == 192_000 { 192_000 } else { 48_000 };
        let fr = if fr.tb.den == 192_000 && rate != 192_000 {
            fr.rate_tb(rate)
        } else {
            fr
        };
        let data = synth(ch, rate, secs, 0x1234_5678 + ch as u64, kind);
        let tb = fr.tb;
        diff_run(ctx, params, tb, VecSource::new(data, ch, rate, fr))
    }

    // -------------------------------------------------------------- tests

    #[test]
    fn unit_helpers() {
        assert_eq!(frame_size(192_000, 3000), 576_000);
        assert_eq!(frame_size(192_000, 100), 19_200);
        assert_eq!(frame_size(192_000, 210), 40_320);
        assert_eq!(frame_size(192_000, 10), 1_920);
        assert_eq!(frame_size(44_100, 100), 4_410);
        assert_eq!(frame_size(11_025, 100), 1_104);
        assert_eq!(rescale_q(5, (1, 192_000), (1, 1000)), 0);
        assert_eq!(rescale_q(96_000, (1, 192_000), (1, 1000)), 500);
        assert_eq!(rescale_q(288, (1, 192_000), (1, 1000)), 2);
        assert_eq!(rescale_q(-288, (1, 192_000), (1, 1000)), -2);
        assert_eq!(c_format("%.2f", f64::NEG_INFINITY), "-inf");
        assert_eq!(c_format("%+.2f", -0.004), "-0.00");
        assert_eq!(c_format("%.2f", f64::INFINITY), "inf");
        let lin = LoudnormParams {
            measured: Some(Measured {
                i: "-30.00".into(),
                lra: "5.00".into(),
                tp: "-10.00".into(),
                thresh: "-40.00".into(),
                offset: "0.0".into(),
            }),
            ..Default::default()
        };
        assert!(lin.expects_linear());
        assert_eq!(input_sample_rate(&lin, 44_100), 44_100);
        assert_eq!(
            input_sample_rate(&LoudnormParams::default(), 44_100),
            192_000
        );
    }

    #[test]
    fn dynamic_targets() {
        require_cref!();
        for (i, lra, tp) in [(-24., 7., -2.), (-16., 11., -1.5), (-14., 5., -1.)] {
            for kind in [Synth::Music, Synth::QuietThenLoud] {
                let name = format!("dyn I{i} LRA{lra} TP{tp}");
                run_synth(&name, &p(i, lra, tp), 2, 24.0, kind, Framing::fixed(19_200));
            }
        }
    }

    #[test]
    fn limiter_heavy() {
        require_cref!();
        // Hot, clipping-level input driven far over the ceiling.
        run_synth(
            "clipping",
            &p(-5., 20., -9.),
            2,
            12.0,
            Synth::Clipping,
            Framing::fixed(4096),
        );
        run_synth(
            "hot -9 TP",
            &p(-10., 3., -9.),
            2,
            15.0,
            Synth::Music,
            Framing::fixed(4096),
        );
        run_synth(
            "tp 0",
            &p(-8., 8., 0.),
            2,
            15.0,
            Synth::Music,
            Framing::fixed(4096),
        );
    }

    #[test]
    fn branch_coverage() {
        require_cref!();
        // Synthetic programmes that walk every limiter state and gain path.
        let mut total = Cov::default();
        let mut add = |c: &Cov| {
            total.first_clip += c.first_clip;
            total.out_detect += c.out_detect;
            total.attack_done += c.attack_done;
            total.sustain_none += c.sustain_none;
            total.sustain_reattack += c.sustain_reattack;
            total.sustain_hold += c.sustain_hold;
            total.release_done += c.release_done;
            total.below_thresh_boost += c.below_thresh_boost;
            total.delta_hold += c.delta_hold;
            total.delta_new += c.delta_new;
            total.lra_clamp += c.lra_clamp;
            total.detect_rejected += c.detect_rejected;
            total.peak_skip += c.peak_skip;
            total.peak_scan += c.peak_scan;
            total.gain_segments += c.gain_segments;
            total.gain_slow += c.gain_slow;
        };
        for (params, kind) in [
            (p(-5., 20., -9.), Synth::Clipping),
            (p(-10., 3., -9.), Synth::Music),
            (p(-14., 5., -1.), Synth::Music),
            (p(-16., 11., -1.5), Synth::QuietThenLoud),
            (p(-24., 1., -2.), Synth::Music),
            (
                // pass-2 style dynamic run whose first 3 s lie below measured_thresh
                LoudnormParams {
                    measured: Some(Measured {
                        i: "-30.00".into(),
                        lra: "5.00".into(),
                        tp: "-10.00".into(),
                        thresh: "-20.00".into(),
                        offset: "0.00".into(),
                    }),
                    linear: false,
                    ..p(-16., 11., -1.5)
                },
                Synth::QuietThenLoud,
            ),
        ] {
            let r = run_synth("cov", &params, 2, 20.0, kind, Framing::fixed(19_200));
            add(&r.cov);
        }
        eprintln!("coverage: {total:?}");
        assert!(total.first_clip > 0, "first-frame clip");
        assert!(total.out_detect > 0, "OUT -> ATTACK");
        assert!(total.attack_done > 0, "ATTACK -> SUSTAIN");
        assert!(total.sustain_none > 0, "SUSTAIN -> RELEASE");
        assert!(total.sustain_reattack > 0, "SUSTAIN -> ATTACK");
        assert!(total.release_done > 0, "RELEASE -> OUT");
        assert!(total.delta_new > 0 && total.delta_hold > 0);
        assert!(total.below_thresh_boost > 0, "prev_delta *= 1.0058");
        assert!(total.lra_clamp > 0, "env_global clamped to LRA/2");
        assert!(
            total.detect_rejected > 0,
            "detect_peak look-ahead rejection"
        );
        assert!(
            total.peak_skip > 0 && total.peak_scan > 0,
            "detect_peak pre-filter"
        );
        // every INNER_FRAME is one delta_new or delta_hold; more segments than
        // frames: the rings wrapped inside frames
        assert!(
            total.gain_segments > total.delta_new + total.delta_hold,
            "gain segments across ring wraps"
        );
        assert_eq!(total.gain_slow, 0, "the buf indices move in step");

        // The value-by-value fallback of the gain, against the C code.
        GAIN_SLOW.with(|g| g.set(true));
        let r = run_synth(
            "cov gain fallback",
            &p(-14., 5., -1.),
            2,
            8.0,
            Synth::Music,
            Framing::fixed(19_200),
        );
        GAIN_SLOW.with(|g| g.set(false));
        assert!(r.cov.gain_slow > 0 && r.cov.gain_segments == 0);
    }

    /// `detect_peak` as written in af_loudnorm.c:173, value by value (the
    /// code before the block pre-filter).
    #[allow(clippy::too_many_arguments)]
    fn detect_peak_reference(
        buf: &[f64],
        size: i32,
        limiter_buf_index: i32,
        prev_smp: &mut [f64],
        first: bool,
        ceiling: f64,
        offset: i32,
        nb_samples: i32,
        channels: i32,
    ) -> (i32, f64, Option<i32>) {
        let wrap = |x: i32| if x < size { x } else { x - size };
        let mut index = limiter_buf_index + (offset * channels) + (1920 * channels);
        if index >= size {
            index -= size;
        }
        if first {
            for c in 0..channels {
                prev_smp[c as usize] = buf[(index + c - channels) as usize].abs();
            }
        }
        for n in 0..nb_samples {
            let mut c = 0;
            while c < channels {
                let this = buf[wrap(index + c) as usize].abs();
                let mut next = buf[wrap(index + c + channels) as usize].abs();
                if (prev_smp[c as usize] <= this) && (next <= this) && (this > ceiling) && (n > 0) {
                    let mut detected = true;
                    for i in 2..12 {
                        next = buf[wrap(index + c + (i * channels)) as usize].abs();
                        if next > this {
                            detected = false;
                            break;
                        }
                    }
                    if !detected {
                        c += 1;
                        continue;
                    }
                    let mut max_peak = 0.0;
                    for c2 in 0..channels {
                        if c2 == 0 || buf[(index + c2) as usize].abs() > max_peak {
                            max_peak = buf[(index + c2) as usize].abs();
                        }
                        prev_smp[c2 as usize] = buf[wrap(index + c2) as usize].abs();
                    }
                    return (n, max_peak, Some(index));
                }
                prev_smp[c as usize] = this;
                c += 1;
            }
            index += channels;
            if index >= size {
                index -= size;
            }
        }
        (-1, 0.0, None)
    }

    #[test]
    fn detect_peak_prefilter_matches_scalar() {
        use super::super::ebur128::Ebur128;
        // Random limiter buffers (values below the ceiling, sparse peaks
        // above it, NaN), random ring positions, prev_smp states and ranges:
        // the block pre-filter must give the result, the peak position and
        // the prev_smp state of the value-by-value code.
        let tb = ff::av_make_q(1, 192_000);
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rnd = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let (mut found, mut skipped) = (0, 0);
        for ch in [1usize, 2, 3, 6, 8] {
            let layout = default_layout(ch);
            let mut ln =
                Loudnorm::<Ebur128>::new(&p(-16., 11., -1.5), false, &layout, 192_000, tb).unwrap();
            let size = ln.limiter_buf_size;
            let ceiling = ln.target_tp;
            for case in 0..150u32 {
                // per mille: peaks, NaN
                let (peaks, nans) = match case % 4 {
                    0 => (1, 1),
                    1 => (5, 0),
                    2 => (20, 50),
                    _ => (2, 10),
                };
                for v in ln.limiter_buf.iter_mut() {
                    let r = rnd();
                    let x = ((r >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 1.9 * ceiling;
                    let m = r % 1000;
                    *v = if m < peaks {
                        x.signum() * ceiling * (1.0 + (r >> 40) as f64 / (1u64 << 24) as f64)
                    } else if m < peaks + nans {
                        if r & 1 == 0 { f64::NAN } else { -f64::NAN }
                    } else {
                        x
                    };
                }
                for v in ln.prev_smp.iter_mut() {
                    let r = rnd();
                    *v = match r % 4 {
                        0 => f64::NAN,
                        1 => ceiling * 3.0,
                        _ => ((r >> 11) as f64 / (1u64 << 53) as f64) * ceiling,
                    };
                }
                let lbi = (rnd() % (size / ch as i32) as u64) as i32 * ch as i32;
                ln.limiter_buf_index = lbi;
                let first = case % 9 == 0;
                ln.frame_type = if first {
                    FrameType::First
                } else {
                    FrameType::Inner
                };
                let offset = (rnd() % 19_201) as i32;
                let nb = 1 + (rnd() % 19_200) as i32;
                let mut prev = ln.prev_smp.clone();
                let want = detect_peak_reference(
                    &ln.limiter_buf,
                    size,
                    lbi,
                    &mut prev,
                    first,
                    ceiling,
                    offset,
                    nb,
                    ch as i32,
                );
                let skip0 = ln.cov.peak_skip;
                let got = ln.detect_peak(offset, nb, ch as i32);
                let ctx = format!("ch {ch} case {case}");
                assert_eq!(got.0, want.0, "{ctx}: peak_delta");
                assert_eq!(got.1.to_bits(), want.1.to_bits(), "{ctx}: peak value");
                let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
                assert_eq!(bits(&ln.prev_smp), bits(&prev), "{ctx}: prev_smp");
                if let Some(i) = want.2 {
                    assert_eq!(ln.peak_index, i, "{ctx}: peak_index");
                    found += 1;
                }
                skipped += usize::from(ln.cov.peak_skip > skip0);
            }
        }
        assert!(
            found > 300 && skipped > 300,
            "found {found}, skipped {skipped}"
        );
    }

    #[test]
    fn channel_layouts() {
        require_cref!();
        for ch in [1usize, 2, 6, 8] {
            run_synth(
                &format!("{ch}ch"),
                &p(-23., 7., -2.),
                ch,
                9.0,
                Synth::Music,
                Framing::fixed(19_200),
            );
        }
        for dm in [false, true] {
            let params = LoudnormParams {
                dual_mono: dm,
                ..p(-23., 7., -2.)
            };
            run_synth(
                &format!("mono dual_mono={dm}"),
                &params,
                1,
                9.0,
                Synth::Music,
                Framing::fixed(6144),
            );
            // linear short path too
            run_synth(
                &format!("mono short dual_mono={dm}"),
                &params,
                1,
                1.0,
                Synth::Music,
                Framing::fixed(6144),
            );
        }
    }

    #[test]
    fn in_meter_mismatch_is_an_error() {
        use super::super::ebur128::Ebur128;
        use std::sync::mpsc::channel;

        let lay = default_layout(2);
        let tb = ff::av_make_q(1, 192_000);
        let params = LoudnormParams {
            target_i: -16.0,
            target_lra: 11.0,
            target_tp: -1.5,
            ..Default::default()
        };
        let mk = || Loudnorm::<Ebur128>::new(&params, false, &lay, 192_000, tb).unwrap();
        let n = 576_000usize; // the first (3 s) chunk
        let frame =
            || make_dbl_frame(&lay, 192_000, tb, 0, n as i64, n, &vec![0.1; n * 2]).unwrap();

        // The measure belongs to a chunk of another size.
        let mut ln = mk();
        let (mtx, mrx) = channel();
        let (_etx, erx) = channel::<Ebur128>();
        ln.r128_in = InSource::Ahead {
            measures: mrx,
            end: erx,
        };
        mtx.send(InMeasure {
            nb: 5,
            ..InMeasure::default()
        })
        .unwrap();
        let e = ln.push(Some(&frame())).expect_err("nb mismatch");
        assert!(format!("{e}").contains("out of step"), "{e}");

        // The meter is gone: an error, not a hang.
        let mut ln = mk();
        let (mtx, mrx) = channel::<InMeasure>();
        let (etx, erx) = channel::<Ebur128>();
        ln.r128_in = InSource::Ahead {
            measures: mrx,
            end: erx,
        };
        drop((mtx, etx));
        assert!(ln.push(Some(&frame())).is_err());

        // The meter can only be split off once, before any input.
        let mut ln = mk();
        let _meter = ln.split_in_meter().unwrap();
        assert!(ln.split_in_meter().is_err());
    }

    #[test]
    fn short_inputs() {
        require_cref!();
        let one = 1.0 / 192_000.0;
        for secs in [
            0.0005,
            0.1,
            0.5,
            2.9,
            2.99,
            3.0 - one,
            3.0,
            3.0 + one,
            3.05,
            3.1,
            3.1 + one,
            3.2,
            3.25,
            3.3,
            3.5,
            4.0,
            4.0 + 5.0 * one,
            5.0,
        ] {
            for fr in [
                Framing::fixed(19_200),
                Framing::fixed(1536),
                Framing::fixed(1 << 30),
            ] {
                run_synth(
                    &format!("short {secs}s fr{}", fr.sizes[0]),
                    &p(-24., 7., -2.),
                    2,
                    secs,
                    Synth::Music,
                    fr,
                );
            }
        }
        // quiet input: exercises the above_threshold == 0 path
        run_synth(
            "short quiet",
            &p(-16., 11., -1.5),
            2,
            6.0,
            Synth::QuietThenLoud,
            Framing::fixed(7777),
        );
    }

    #[test]
    fn silence_and_inf_stats() {
        require_cref!();
        for secs in [0.3, 3.0, 8.0] {
            let r = run_synth(
                &format!("silence {secs}"),
                &p(-24., 7., -2.),
                2,
                secs,
                Synth::Silence,
                Framing::fixed(19_200),
            );
            assert_eq!(r.stats.unwrap().input_i, "-inf");
        }
        run_synth(
            "steady",
            &p(-24., 7., -2.),
            2,
            8.0,
            Synth::Steady,
            Framing::fixed(19_200),
        );
    }

    #[test]
    fn upstream_framing() {
        require_cref!();
        let params = p(-16., 11., -1.5);
        let mut rng = Rng(99);
        let random: Vec<usize> = (0..64).map(|_| 1 + rng.below(30_000)).collect();
        let tiny: Vec<usize> = (0..64).map(|_| 1 + rng.below(40)).collect();
        let framings: Vec<(&str, Framing)> = vec![
            ("1536", Framing::fixed(1536)),
            ("4096", Framing::fixed(4096)),
            ("19200", Framing::fixed(19_200)),
            ("odd 12345", Framing::fixed(12_345)),
            (
                "random",
                Framing {
                    sizes: random.clone(),
                    ..Framing::fixed(1)
                },
            ),
            (
                "tiny",
                Framing {
                    sizes: tiny,
                    ..Framing::fixed(1)
                },
            ),
            (
                "big+small",
                Framing {
                    sizes: vec![600_000, 3, 1_000_000, 17],
                    ..Framing::fixed(1)
                },
            ),
            ("3s", Framing::fixed(576_000)),
            ("huge", Framing::fixed(1 << 30)),
            (
                "tb 1/1000 + pts offset",
                Framing {
                    sizes: random.clone(),
                    ..Framing::fixed(1)
                }
                .with_tb((1, 1000), 777),
            ),
            (
                "tb 1/90000",
                Framing::fixed(31_337).with_tb((1, 90_000), -5),
            ),
            (
                "tb 1/44100 odd",
                Framing {
                    sizes: random,
                    ..Framing::fixed(1)
                }
                .with_tb((1, 44_100), 12_345_678_901),
            ),
        ];
        for (name, fr) in framings {
            run_synth(
                &format!("framing {name}"),
                &params,
                2,
                14.0,
                Synth::Music,
                fr,
            );
        }
    }

    #[test]
    fn offset_and_pass2_dynamic() {
        require_cref!();
        // explicit offset, no measurements
        let params = LoudnormParams {
            offset: Some(3.5),
            ..p(-20., 7., -2.)
        };
        run_synth(
            "offset 3.5",
            &params,
            2,
            12.0,
            Synth::Music,
            Framing::fixed(19_200),
        );
        let params = LoudnormParams {
            offset: Some(-6.0),
            ..p(-20., 7., -2.)
        };
        run_synth(
            "offset -6",
            &params,
            2,
            12.0,
            Synth::Music,
            Framing::fixed(5000),
        );

        // pass 1 -> pass 2 with linear=false: dynamic with measured_thresh set
        let base = p(-18., 9., -1.5);
        let r1 = run_synth(
            "pass1",
            &base,
            2,
            14.0,
            Synth::Music,
            Framing::fixed(19_200),
        );
        let m = Measured::from_stats(r1.stats.as_ref().unwrap()).expect("finite stats");
        let params = LoudnormParams {
            measured: Some(m.clone()),
            linear: false,
            ..base.clone()
        };
        assert!(!params.expects_linear());
        let r2 = run_synth(
            "pass2 dynamic",
            &params,
            2,
            14.0,
            Synth::Music,
            Framing::fixed(19_200),
        );
        assert_eq!(r2.stats.unwrap().normalization_type, "dynamic");
        // Quiet start so shortterm < measured_thresh in the first frame.
        let m2 = Measured {
            thresh: "-20.00".into(),
            ..m.clone()
        };
        let params = LoudnormParams {
            measured: Some(m2),
            linear: false,
            ..base.clone()
        };
        run_synth(
            "pass2 dynamic, high thresh",
            &params,
            2,
            14.0,
            Synth::QuietThenLoud,
            Framing::fixed(19_200),
        );
        // measured but not linear-eligible (offset_tp > target) -> dynamic
        let m3 = Measured {
            tp: "-0.50".into(),
            ..m
        };
        let params = LoudnormParams {
            measured: Some(m3),
            ..base
        };
        assert!(!params.expects_linear());
        run_synth(
            "pass2 ineligible",
            &params,
            2,
            14.0,
            Synth::Music,
            Framing::fixed(19_200),
        );
    }

    #[test]
    fn linear_mode() {
        require_cref!();
        let linear = |i: &str, lra: &str, tp: &str, th: &str, off: &str, ti: f64| LoudnormParams {
            measured: Some(Measured {
                i: i.into(),
                lra: lra.into(),
                tp: tp.into(),
                thresh: th.into(),
                offset: off.into(),
            }),
            ..p(ti, 7., -2.)
        };
        let cases = [
            linear("-30.00", "5.00", "-10.00", "-40.00", "0.30", -24.),
            linear("-27.35", "3.10", "-8.00", "-37.50", "-0.10", -23.),
            linear("-16.00", "6.00", "-5.00", "-26.50", "0.00", -23.),
        ];
        for (k, params) in cases.iter().enumerate() {
            assert!(params.expects_linear());
            for ch in [1usize, 2, 6] {
                for fr in [
                    Framing::fixed(1536),
                    Framing::fixed(4096),
                    Framing {
                        sizes: vec![1, 7, 1000, 48_000],
                        ..Framing::fixed(1)
                    },
                    Framing::fixed(1 << 30),
                ] {
                    let r = run_synth(
                        &format!("linear#{k} {ch}ch fr{}", fr.sizes[0]),
                        params,
                        ch,
                        10.0,
                        Synth::Music,
                        fr,
                    );
                    assert_eq!(r.stats.unwrap().normalization_type, "linear");
                }
            }
        }
        // 44.1 kHz and odd rate: frame_size() differs
        let params = &cases[0];
        for rate in [44_100, 8000] {
            let data = synth(2, rate, 6.0, 5, Synth::Music);
            diff_run(
                &format!("linear {rate} Hz"),
                params,
                ff::av_make_q(1, rate),
                VecSource::new(data, 2, rate, Framing::fixed(1000).rate_tb(rate)),
            );
        }
    }

    // ---------------------------------------------------------- real audio

    /// Decodes a clip and converts it with libavfilter (`aresample`) to
    /// `dbl` at `rate`, frame by frame, exactly as the full chain would feed
    /// loudnorm.
    struct ClipSource {
        input: crate::av::InputFile,
        si: usize,
        dec: crate::av::Decoder,
        pkt_tb: ff::AVRational,
        conv: Option<LoudnormGraph>,
        rate: i32,
        limit: u64,
        read: u64,
        flushed: bool,
        eof_in: bool,
        pkt: crate::av::Packet,
        queue: VecDeque<Frame>,
        pts_base: i64,
    }

    fn clip_path(name: &str) -> Option<PathBuf> {
        let p = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../work/clips"))
            .join(format!("{name}-120s.mkv"));
        p.exists().then_some(p)
    }

    impl ClipSource {
        fn open(path: &std::path::Path, rate: i32, secs: f64) -> Self {
            use crate::av::{CodecParams, Decoder, InputFile, Packet};
            let input = InputFile::open(path).unwrap();
            let si = (0..input.nb_streams())
                .find(|&i| input.stream_type(i) == ff::AVMEDIA_TYPE_AUDIO)
                .unwrap();
            let mut input = input;
            input.discard_all_except(&[si]);
            let par = unsafe { CodecParams::copy_from((*input.stream(si)).codecpar).unwrap() };
            let pkt_tb = input.stream_time_base(si);
            let dec = Decoder::new(&par, pkt_tb).unwrap();
            ClipSource {
                input,
                si,
                dec,
                pkt_tb,
                conv: None,
                rate,
                limit: (secs * 48_000.0) as u64,
                read: 0,
                flushed: false,
                eof_in: false,
                pkt: Packet::new(),
                queue: VecDeque::new(),
                pts_base: 0,
            }
        }

        fn feed(&mut self, f: Option<&mut Frame>) {
            if self.conv.is_none() {
                let f = f.as_ref().expect("first frame");
                let tb = ff::av_make_q(1, f.sample_rate());
                self.conv = Some(
                    LoudnormGraph::convert(
                        f,
                        tb,
                        &SinkSpec {
                            sample_fmts: Some(vec![ff::AV_SAMPLE_FMT_DBL]),
                            sample_rate: Some(self.rate),
                            ch_layout: None,
                            downmix: None,
                        },
                    )
                    .unwrap(),
                );
            }
            let conv = self.conv.as_mut().unwrap();
            conv.push(f).unwrap();
            let mut out = Frame::new();
            while let Recv::Got = conv.pull(&mut out).unwrap() {
                self.queue.push_back(out.take());
            }
        }

        fn time_base(&self) -> ff::AVRational {
            ff::av_make_q(1, self.rate)
        }
    }

    impl Iterator for ClipSource {
        type Item = Frame;
        fn next(&mut self) -> Option<Frame> {
            while self.queue.is_empty() {
                if self.flushed {
                    return None;
                }
                let mut frame = Frame::new();
                // decode more
                let mut produced = false;
                if !self.eof_in {
                    use crate::av::Recv;
                    // drain decoder first
                    loop {
                        match self.dec.receive(&mut frame).unwrap() {
                            Recv::Got => {
                                frame.set_pts(self.pts_base);
                                self.pts_base += frame.nb_samples() as i64;
                                self.read += frame.nb_samples() as u64;
                                self.feed(Some(&mut frame));
                                produced = true;
                                if self.read >= self.limit {
                                    self.eof_in = true;
                                }
                                break;
                            }
                            Recv::Again => {
                                let got = self.input.read(&mut self.pkt).unwrap();
                                if got && self.pkt.stream_index() != self.si {
                                    self.pkt.unref();
                                    continue;
                                }
                                self.dec.send(if got { Some(&self.pkt) } else { None });
                                if got {
                                    self.pkt.unref();
                                }
                            }
                            Recv::Eof => {
                                self.eof_in = true;
                                break;
                            }
                        }
                    }
                }
                let _ = self.pkt_tb;
                if !produced && self.eof_in {
                    self.feed(None);
                    self.flushed = true;
                }
            }
            self.queue.pop_front()
        }
    }

    fn real_case(clip: &str, params: &LoudnormParams, secs: f64, name: &str) -> Option<Report> {
        let path = clip_path(clip)?;
        let rate = input_sample_rate(params, 48_000);
        let src = ClipSource::open(&path, rate, secs);
        let tb = src.time_base();
        Some(diff_run(&format!("{clip} {name}"), params, tb, src))
    }

    #[test]
    fn real_audio_dynamic() {
        require_cref!();
        let mut any = false;
        for clip in ["testmovie1", "testmovie2", "testmovie3"] {
            for (i, lra, tp) in [(-24., 7., -2.), (-16., 11., -1.5), (-14., 5., -1.)] {
                any |=
                    real_case(clip, &p(i, lra, tp), 30.0, &format!("{i}/{lra}/{tp} 30s")).is_some();
            }
        }
        if !any {
            eprintln!("no clips available, skipped");
        }
    }

    #[test]
    fn real_audio_120s() {
        require_cref!();
        real_case("testmovie1", &p(-23., 7., -1.), 120.0, "120s");
    }

    #[test]
    fn real_audio_two_pass() {
        require_cref!();
        for clip in ["testmovie2", "testmovie3"] {
            let base = p(-30., 11., -1.5);
            let Some(r1) = real_case(clip, &base, 30.0, "pass1 dynamic") else {
                continue;
            };
            let st = r1.stats.unwrap();
            let Some(m) = Measured::from_stats(&st) else {
                continue;
            };
            // linear (48 kHz) when eligible, else exercise dynamic pass 2
            let params = LoudnormParams {
                measured: Some(m.clone()),
                ..base.clone()
            };
            eprintln!("  {clip}: expects_linear = {}", params.expects_linear());
            real_case(clip, &params, 30.0, "pass2 (linear if eligible)");
            let params = LoudnormParams {
                measured: Some(m),
                linear: false,
                ..base
            };
            real_case(clip, &params, 30.0, "pass2 dynamic");
        }
    }
}
