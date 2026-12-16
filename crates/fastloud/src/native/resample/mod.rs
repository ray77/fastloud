// SPDX-License-Identifier: LGPL-2.1-or-later
//! Native replacement for the format/rate conversion that libavfilter
//! inserts around `loudnorm` (`aresample` with default swresample options):
//!
//! * before loudnorm: `fltp`@R -> `dbl`@192000 (swr internal format FLTP:
//!   NEON or x86 float kernel, 32 taps),
//! * after loudnorm: `dbl`@192000 -> `fltp`@R (internal DBLP: C or x86
//!   double kernel, `32 / (0.97 R/192000)` taps),
//! * linear mode: format conversion only (R == R).
//!
//! Bit-identical to FFmpeg n9.0.2 as built by clang `-Os` for arm64 and, with
//! the kernels FFmpeg picks for the CPU at hand, for x86_64
//! (docs/decisions.md D9, D20): same output frames (sizes, pts, duration, samples)
//! as the `abuffer -> aresample -> aformat -> abuffersink` graph, including
//! the first frames (start reflection) and the flush at end of stream.
//!
//! Layout:
//! * [`util`]   – `av_reduce`, `av_rescale_rnd` (libavutil)
//! * [`filter`] – `resample.c`, `resample_template.c`, aarch64 NEON kernel
//! * `neon`    – aarch64 NEON `resample_common` kernels (bit-identical to the scalar ports in `filter`;
//!   several outputs x channels interleaved, filter row loaded once per channel chunk)
//! * `x86`     – x86_64 kernels: SSE, AVX and FMA3 as in `x86/resample.asm`, chosen by CPU flags
//! * `block`   – loop skeleton shared by `neon` and `x86`
//! * [`swr`]    – `swresample.c` (`swr_convert`, `resample()`, buffers, `swr_next_pts`)
//! * this file  – `af_aresample.c` (frame sizes, pts, flush) and the sample
//!   format conversions of `audioconvert.c`
//!
//! Supported: input `fltp`/`flt` (internal FLTP) and `dblp`/`dbl` (internal
//! DBLP), output any of `fltp`/`flt`/`dblp`/`dbl`, any channel count up to 64,
//! any rates for which swr's `resample_init` succeeds. Everything else
//! (integer formats, whose `audioconvert` NEON kernels and rounding are not
//! ported) is rejected with [`ResampleError::Unsupported`]; the caller then
//! falls back to libswresample.

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod block;
pub mod filter;
#[cfg(target_arch = "aarch64")]
mod neon;
pub mod swr;
pub mod util;
#[cfg(target_arch = "x86_64")]
pub mod x86;

#[cfg(all(test, feature = "gpu-probe", target_os = "macos"))]
mod gpu_probe;
#[cfg(test)]
mod kernel_tests;
#[cfg(test)]
mod tests;

use super::madd::Madd;
use filter::Sample;
use swr::Swr;
use util::{AV_NOPTS_VALUE, av_rescale, rounded_div};

/// Maximum channel count of `SwrContext` (`SWR_CH_MAX`).
pub const SWR_CH_MAX: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResampleError {
    /// Configuration outside what the native port handles; use libswresample.
    #[error("unsupported resampler configuration: {0}")]
    Unsupported(String),
}

/// Sample formats the port understands (`AV_SAMPLE_FMT_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    /// `flt`: packed float
    Flt,
    /// `fltp`: planar float
    Fltp,
    /// `dbl`: packed double
    Dbl,
    /// `dblp`: planar double
    Dblp,
}

impl SampleFormat {
    fn bytes(self) -> usize {
        match self {
            SampleFormat::Flt | SampleFormat::Fltp => 4,
            SampleFormat::Dbl | SampleFormat::Dblp => 8,
        }
    }
}

/// What `abuffer` + `aresample` + `aformat` are configured with.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub channels: usize,
    pub in_fmt: SampleFormat,
    pub in_rate: i32,
    pub out_fmt: SampleFormat,
    pub out_rate: i32,
    /// `abuffer` time base (`inlink->time_base`) in which input pts are given; normally `1/in_rate`.
    pub time_base: (i32, i32),
}

impl Config {
    /// `abuffer` with `time_base = 1/in_rate`.
    pub fn new(
        channels: usize,
        in_fmt: SampleFormat,
        in_rate: i32,
        out_fmt: SampleFormat,
        out_rate: i32,
    ) -> Self {
        Config {
            channels,
            in_fmt,
            in_rate,
            out_fmt,
            out_rate,
            time_base: (1, in_rate),
        }
    }
}

/// Input samples of one frame (`AVFrame.extended_data`).
#[derive(Clone, Copy)]
pub enum InSamples<'a> {
    Fltp(&'a [&'a [f32]]),
    Flt(&'a [f32]),
    Dblp(&'a [&'a [f64]]),
    Dbl(&'a [f64]),
}

/// Input frame: `AVFrame` reduced to what aresample reads.
#[derive(Clone, Copy)]
pub struct InFrame<'a> {
    pub nb_samples: usize,
    /// In `Config::time_base`; `AV_NOPTS_VALUE` (`i64::MIN`) for none.
    pub pts: i64,
    pub samples: InSamples<'a>,
}

/// Output samples (`AVFrame.extended_data` of the sink frame).
#[derive(Debug, Clone, PartialEq)]
pub enum OutSamples {
    Fltp(Vec<Vec<f32>>),
    Flt(Vec<f32>),
    Dblp(Vec<Vec<f64>>),
    Dbl(Vec<f64>),
}

/// Output frame as the `abuffersink` delivers it (time base `1/out_rate`).
#[derive(Debug, Clone, PartialEq)]
pub struct OutFrame {
    pub nb_samples: usize,
    /// `AV_NOPTS_VALUE` if the input frame had none.
    pub pts: i64,
    /// `ff_filter_frame` sets `duration = nb_samples` in `1/out_rate` (avfilter.c:1103).
    pub duration: i64,
    pub samples: OutSamples,
}

/// Samples of an input plane layout for internal type `T`.
enum Layout<'a, T> {
    Planar(&'a [&'a [T]]),
    Packed(&'a [T]),
}

trait InternalSample: Sample {
    fn layout<'a>(s: &InSamples<'a>) -> Layout<'a, Self>;
}
impl InternalSample for f32 {
    fn layout<'a>(s: &InSamples<'a>) -> Layout<'a, f32> {
        match *s {
            InSamples::Fltp(p) => Layout::Planar(p),
            InSamples::Flt(p) => Layout::Packed(p),
            _ => panic!("input sample format does not match the internal format"),
        }
    }
}
impl InternalSample for f64 {
    fn layout<'a>(s: &InSamples<'a>) -> Layout<'a, f64> {
        match *s {
            InSamples::Dblp(p) => Layout::Planar(p),
            InSamples::Dbl(p) => Layout::Packed(p),
            _ => panic!("input sample format does not match the internal format"),
        }
    }
}

/// Resampling engine for one internal type (`swr` + `in_convert` / `out_convert`).
struct Core<T: InternalSample> {
    swr: Swr<T>,
    channels: usize,
    out_fmt: SampleFormat,
    /// Deinterleaved input for packed formats (`in_convert` into `s->postin`).
    scratch: Vec<Vec<T>>,
    /// Output buffers handed back by the caller ([`Resampler::recycle`]).
    spare: Vec<OutSamples>,
}

impl<T: InternalSample> Core<T> {
    /// `swr_convert` + `out_convert` (swresample.c:725, :716): returns the number of output samples and the samples.
    /// `input == None` is the flush call; `Some` with `in_count == 0` is a plain drain call.
    fn convert(
        &mut self,
        input: Option<&InSamples>,
        in_count: i32,
        out_count: i32,
    ) -> (i32, Option<OutSamples>) {
        let ch = self.channels;
        let n = {
            // `in_convert`: packed -> planar (exact copy), planar input is used in place.
            let planes: Option<Vec<&[T]>> = match input {
                None => None,
                Some(_) if in_count == 0 => Some(vec![&[][..]; ch]),
                Some(s) => Some(match T::layout(s) {
                    Layout::Planar(p) => p.iter().map(|p| &p[..in_count as usize]).collect(),
                    Layout::Packed(pk) => {
                        let n = in_count as usize;
                        self.scratch.resize(ch, Vec::new());
                        for (c, plane) in self.scratch.iter_mut().enumerate() {
                            plane.clear();
                            // channels are independent
                            plane.extend((0..n).map(|i| pk[i * ch + c]));
                        }
                        self.scratch.iter().map(|p| &p[..]).collect()
                    }
                }),
            };
            self.swr.convert(planes.as_deref(), in_count, out_count)
        };
        if n <= 0 {
            return (n, None);
        }
        let spare = self.spare.pop();
        (n, Some(self.out_convert(n as usize, spare)))
    }

    /// `swri_audio_convert(s->out_convert, out, preout, out_count)` (audioconvert.c:191):
    /// internal planar -> output format; float <-> double is a plain C cast
    /// (`conv_AV_SAMPLE_FMT_FLT_to_AV_SAMPLE_FMT_DBL` etc.), no scaling, rounding or clipping.
    /// `spare` is a previously returned buffer to reuse (any variant).
    fn out_convert(&self, n: usize, spare: Option<OutSamples>) -> OutSamples {
        let p = &self.swr.preout.ch;
        fn planes<U>(mut v: Vec<Vec<U>>, ch: usize) -> Vec<Vec<U>> {
            v.resize_with(ch, Vec::new);
            for pl in &mut v {
                pl.clear();
            }
            v
        }
        /// Interleaves the first `n` samples of every plane into `v`.
        fn packed<T: Copy, U>(p: &[Vec<T>], n: usize, mut v: Vec<U>, f: impl Fn(T) -> U) -> Vec<U> {
            let ch = p.len();
            v.clear();
            v.reserve(n * ch);
            let dst = &mut v.spare_capacity_mut()[..n * ch];
            for (c, plane) in p.iter().enumerate() {
                for (d, &x) in dst[c..].iter_mut().step_by(ch).zip(&plane[..n]) {
                    d.write(f(x));
                }
            }
            // SAFETY: every one of the `n * ch` values was written above.
            unsafe { v.set_len(n * ch) };
            v
        }
        match self.out_fmt {
            SampleFormat::Fltp => {
                let mut v = match spare {
                    Some(OutSamples::Fltp(v)) => planes(v, p.len()),
                    _ => planes(Vec::new(), p.len()),
                };
                for (d, c) in v.iter_mut().zip(p) {
                    d.extend(c[..n].iter().map(|v| v.to_f32()));
                }
                OutSamples::Fltp(v)
            }
            SampleFormat::Dblp => {
                let mut v = match spare {
                    Some(OutSamples::Dblp(v)) => planes(v, p.len()),
                    _ => planes(Vec::new(), p.len()),
                };
                for (d, c) in v.iter_mut().zip(p) {
                    d.extend(c[..n].iter().map(|v| v.to_f64()));
                }
                OutSamples::Dblp(v)
            }
            SampleFormat::Flt => {
                let v = match spare {
                    Some(OutSamples::Flt(v)) => v,
                    _ => Vec::new(),
                };
                OutSamples::Flt(packed(p, n, v, |x| x.to_f32()))
            }
            SampleFormat::Dbl => {
                let v = match spare {
                    Some(OutSamples::Dbl(v)) => v,
                    _ => Vec::new(),
                };
                OutSamples::Dbl(packed(p, n, v, |x| x.to_f64()))
            }
        }
    }
}

enum Engine {
    /// `swr->resample == NULL`, `full_convert` only (same rate).
    Convert {
        channels: usize,
        out_fmt: SampleFormat,
    },
    F32(Core<f32>),
    F64(Core<f64>),
}

/// The native `aresample` filter: push decoded/loudnormed frames, get the
/// frames the libavfilter graph would deliver.
pub struct Resampler {
    cfg: Config,
    engine: Engine,
    /// `AResampleContext.ratio`
    ratio: f64,
    /// `AResampleContext.more_data`
    more_data: bool,
    /// `swr->outpts` / `firstpts` of the `Convert` engine (the resampling engines keep theirs in `Swr`).
    conv_outpts: i64,
    finished: bool,
}

impl Resampler {
    /// `config_output` (af_aresample.c:128) + `swr_init`.
    pub fn new(cfg: Config) -> Result<Self, ResampleError> {
        if cfg.channels == 0 || cfg.channels > SWR_CH_MAX {
            return Err(ResampleError::Unsupported(format!(
                "{} channels",
                cfg.channels
            )));
        }
        if cfg.in_rate <= 0 || cfg.out_rate <= 0 {
            return Err(ResampleError::Unsupported("sample rate".into()));
        }
        if cfg.time_base.0 <= 0 || cfg.time_base.1 <= 0 {
            return Err(ResampleError::Unsupported("time base".into()));
        }
        if cfg.in_rate == cfg.out_rate && cfg.in_fmt == cfg.out_fmt {
            // libavfilter would not insert an aresample at all.
            return Err(ResampleError::Unsupported("identity conversion".into()));
        }
        let ch = cfg.channels;
        // swr_init (swresample.c:249): `int_sample_fmt` FLTP for <= 4 bytes/sample, else DBLP.
        let engine = if cfg.in_rate == cfg.out_rate {
            Engine::Convert {
                channels: ch,
                out_fmt: cfg.out_fmt,
            }
        } else if cfg.in_fmt.bytes() <= 4 {
            let swr = Swr::<f32>::new(ch, cfg.in_rate, cfg.out_rate)
                .ok_or_else(|| ResampleError::Unsupported("resampler init".into()))?;
            Engine::F32(Core {
                swr,
                channels: ch,
                out_fmt: cfg.out_fmt,
                scratch: Vec::new(),
                spare: Vec::new(),
            })
        } else {
            let swr = Swr::<f64>::new(ch, cfg.in_rate, cfg.out_rate)
                .ok_or_else(|| ResampleError::Unsupported("resampler init".into()))?;
            Engine::F64(Core {
                swr,
                channels: ch,
                out_fmt: cfg.out_fmt,
                scratch: Vec::new(),
                spare: Vec::new(),
            })
        };
        Ok(Resampler {
            cfg,
            engine,
            ratio: cfg.out_rate as f64 / cfg.in_rate as f64,
            more_data: false,
            conv_outpts: 0,
            finished: false,
        })
    }

    /// Hands the samples of a delivered [`OutFrame`] back for reuse, so that
    /// later frames need no new allocation. Optional.
    pub fn recycle(&mut self, s: OutSamples) {
        let spare = match &mut self.engine {
            Engine::F32(c) => &mut c.spare,
            Engine::F64(c) => &mut c.spare,
            Engine::Convert { .. } => return,
        };
        if spare.len() < 4 {
            spare.push(s);
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Time base of the output frames: `1/out_rate`.
    pub fn out_time_base(&self) -> (i32, i32) {
        (1, self.cfg.out_rate)
    }

    /// Feeds one frame (`av_buffersrc_add_frame`) and appends everything the
    /// graph would deliver to `out` (what a caller pulling the sink until
    /// `EAGAIN` receives). Frames pushed after `finish` are ignored.
    pub fn push(&mut self, frame: &InFrame, out: &mut Vec<OutFrame>) {
        if self.finished {
            return;
        }
        self.check_input(frame);
        // activate() (af_aresample.c:318), re-run until it makes no progress.
        let mut pending = Some(frame);
        loop {
            // First try to get data from the internal buffers
            if self.more_data
                && let Some(f) = self.flush_frame(false)
            {
                out.push(f);
                continue;
            }
            self.more_data = false;
            // Then consume frames from inlink
            if let Some(fr) = pending.take()
                && let Some(f) = self.filter_frame(fr)
            {
                out.push(f);
                continue;
            }
            break;
        }
    }

    fn check_input(&self, f: &InFrame) {
        let (ch, n) = (self.cfg.channels, f.nb_samples);
        let ok = match (f.samples, self.cfg.in_fmt) {
            (InSamples::Fltp(p), SampleFormat::Fltp) => {
                p.len() == ch && p.iter().all(|c| c.len() >= n)
            }
            (InSamples::Dblp(p), SampleFormat::Dblp) => {
                p.len() == ch && p.iter().all(|c| c.len() >= n)
            }
            (InSamples::Flt(p), SampleFormat::Flt) => p.len() >= n * ch,
            (InSamples::Dbl(p), SampleFormat::Dbl) => p.len() >= n * ch,
            _ => false,
        };
        assert!(
            ok,
            "input frame does not match the configured format / channel count"
        );
    }

    /// End of stream (`av_buffersrc_add_frame(NULL)`): appends the remaining frames.
    pub fn finish(&mut self, out: &mut Vec<OutFrame>) {
        if self.finished {
            return;
        }
        loop {
            if self.more_data
                && let Some(f) = self.flush_frame(false)
            {
                out.push(f);
                continue;
            }
            self.more_data = false;
            // If we hit the end flush
            match self.flush_frame(true) {
                Some(f) => out.push(f),
                None => break,
            }
        }
        self.finished = true;
    }

    /// `swr_get_delay(swr, base)` (swresample.c:879).
    fn swr_get_delay(&self, base: i64) -> i64 {
        match &self.engine {
            // (in_buffer_count * base + (in_rate >> 1)) / in_rate with in_buffer_count == 0
            Engine::Convert { .. } => {
                let _ = base;
                0
            }
            Engine::F32(c) => c.swr.get_delay(base),
            Engine::F64(c) => c.swr.get_delay(base),
        }
    }

    /// `swr_next_pts` (swresample.c:929).
    fn swr_next_pts(&mut self, pts: i64) -> i64 {
        match &mut self.engine {
            Engine::Convert { .. } => {
                if pts == i64::MIN {
                    return self.conv_outpts;
                }
                self.conv_outpts = pts; // minus swr_get_delay() == 0
                self.conv_outpts
            }
            Engine::F32(c) => c.swr.next_pts(pts),
            Engine::F64(c) => c.swr.next_pts(pts),
        }
    }

    /// `filter_frame` (af_aresample.c:231).
    fn filter_frame(&mut self, fr: &InFrame) -> Option<OutFrame> {
        let (in_rate, out_rate) = (self.cfg.in_rate as i64, self.cfg.out_rate as i64);
        let n_in = fr.nb_samples as i32;
        // `n_in * aresample->ratio + 32`: one fused multiply-add in the arm64 reference
        // binary [asm af_aresample.o: `fmadd d0, d0, d1, d2; fcvtzs w23, d0`].
        let mut n_out = (n_in as f64).madd(self.ratio, 32.0) as i32;
        let delay = self.swr_get_delay(out_rate);
        if delay > 0 {
            n_out = (n_out as i64 + delay.min(4096.max(n_out as i64))) as i32;
        }

        let pts = if fr.pts != AV_NOPTS_VALUE {
            let (num, den) = self.cfg.time_base;
            let inpts = av_rescale(fr.pts, num as i64 * out_rate * in_rate, den as i64);
            let outpts = self.swr_next_pts(inpts);
            rounded_div(outpts, in_rate)
        } else {
            AV_NOPTS_VALUE
        };

        let (n, samples) = self.swr_convert(Some(&fr.samples), n_in, n_out);
        if n <= 0 {
            return None;
        }
        self.more_data = n_out == n;
        Some(OutFrame {
            nb_samples: n as usize,
            pts,
            duration: n as i64,
            samples: samples.expect("samples for n > 0"),
        })
    }

    /// `flush_frame` (af_aresample.c:287).
    fn flush_frame(&mut self, fin: bool) -> Option<OutFrame> {
        let n_out = 4096;
        let pts = self.swr_next_pts(i64::MIN);
        let pts = rounded_div(pts, self.cfg.in_rate as i64);
        let (n, samples) = if fin {
            self.swr_convert(None, 0, n_out)
        } else {
            self.swr_convert(Some(&InSamples::Dbl(&[])), 0, n_out)
        };
        if n <= 0 {
            return None;
        }
        Some(OutFrame {
            nb_samples: n as usize,
            pts,
            duration: n as i64,
            samples: samples.expect("samples for n > 0"),
        })
    }

    /// `swr_convert` (swresample.c:725). `input == None`: `in_arg == NULL` (final flush).
    fn swr_convert(
        &mut self,
        input: Option<&InSamples>,
        in_count: i32,
        out_count: i32,
    ) -> (i32, Option<OutSamples>) {
        match &mut self.engine {
            Engine::F32(c) => c.convert(input, in_count, out_count),
            Engine::F64(c) => c.convert(input, in_count, out_count),
            Engine::Convert { channels, out_fmt } => {
                // `!s->resample` branch: `in_buffer_count` stays 0 because
                // out_count = n_in + 32 >= in_count, so the call reduces to
                // `swr_convert_internal(.., in_count, ..)` -> `full_convert`.
                let Some(s) = input else { return (0, None) }; // `!in_buffer_count` -> return 0
                if in_count == 0 {
                    return (0, None);
                }
                let n = in_count as usize;
                (in_count, Some(convert_format(s, *channels, n, *out_fmt)))
            }
        }
    }
}

/// One input element with its original type.
#[derive(Clone, Copy)]
enum Elem {
    F32(f32),
    F64(f64),
}
impl Elem {
    /// `conv_*_to_FLT`: `(float)` cast (identity for float input, bit-exact).
    fn f32(self) -> f32 {
        match self {
            Elem::F32(v) => v,
            Elem::F64(v) => v as f32,
        }
    }
    /// `conv_*_to_DBL`: `(double)` cast (identity for double input).
    fn f64(self) -> f64 {
        match self {
            Elem::F32(v) => v as f64,
            Elem::F64(v) => v,
        }
    }
}

/// `full_convert` (audioconvert.c): element-wise float/double conversion with
/// (de)interleaving; a plain C cast, no scaling, rounding or clipping.
fn convert_format(s: &InSamples, ch: usize, n: usize, out_fmt: SampleFormat) -> OutSamples {
    let get = |c: usize, i: usize| -> Elem {
        match *s {
            InSamples::Fltp(p) => Elem::F32(p[c][i]),
            InSamples::Dblp(p) => Elem::F64(p[c][i]),
            InSamples::Flt(p) => Elem::F32(p[i * ch + c]),
            InSamples::Dbl(p) => Elem::F64(p[i * ch + c]),
        }
    };
    let packed = || (0..n).flat_map(move |i| (0..ch).map(move |c| (i, c)));
    match out_fmt {
        SampleFormat::Fltp => OutSamples::Fltp(
            (0..ch)
                .map(|c| (0..n).map(|i| get(c, i).f32()).collect())
                .collect(),
        ),
        SampleFormat::Dblp => OutSamples::Dblp(
            (0..ch)
                .map(|c| (0..n).map(|i| get(c, i).f64()).collect())
                .collect(),
        ),
        SampleFormat::Flt => OutSamples::Flt(packed().map(|(i, c)| get(c, i).f32()).collect()),
        SampleFormat::Dbl => OutSamples::Dbl(packed().map(|(i, c)| get(c, i).f64()).collect()),
    }
}
