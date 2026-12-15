// SPDX-License-Identifier: LGPL-2.1-or-later
//! Benchmark harness (`fastloud benchmark`).
//!
//! Times the processing stages of one audio stream in isolation, on audio
//! held in memory, plus optionally the complete media pipeline:
//!
//! | stage      | input (in memory)            | work                                           |
//! |------------|------------------------------|------------------------------------------------|
//! | `decode`   | file                         | demux + decode (frames discarded)              |
//! | `up`       | decoded frames               | format/rate conversion to dbl@192 kHz           |
//! | `loudnorm` | output of `up`               | loudnorm alone (dynamic mode, 192 kHz)          |
//! | `down`     | output of `up`               | conversion back to the decoded format and rate |
//! | `chain`    | decoded frames               | the real chain: up + loudnorm + down            |
//! | `linear`   | decoded frames               | loudnorm in linear mode (pass-1 measurements)  |
//! | `e2e`      | file                         | `fastloud IN OUT` (all passes, mux, encode)    |
//!
//! Every graph is the one the reference backend uses (libavfilter with
//! default swresample options), so `chain` is exactly the per-stream work of
//! a normalization pass and `up + loudnorm + down` should add up to it.
//!
//! Numbers are measured, never estimated: wall clock (`Instant`) and process
//! CPU time (`getrusage`) per run.

use crate::av::{self, ChannelLayout, Decoder, Frame, InputFile, Packet, Recv};
use crate::chain::{Backend, Chain, Converter};
use crate::error::{Error, Result, invalid};
use crate::graph::{LoudnormGraph, SinkSpec};
use crate::params::{LoudnormParams, Measured};
use crate::pipeline::{self, AudioSelection, CommonOptions, EncodeOptions, stats_tmp_path};
use crate::stats::LoudnormStats;
use crate::timing::AudioTs;
use fastloud_ffi as ff;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Memory the in-memory stages may use before we refuse to run.
const MEMORY_LIMIT: u64 = 6 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Decode,
    Up,
    Loudnorm,
    Down,
    Chain,
    Linear,
    E2e,
}

impl Stage {
    pub const ENGINE: [Stage; 6] = [
        Stage::Decode,
        Stage::Up,
        Stage::Loudnorm,
        Stage::Down,
        Stage::Chain,
        Stage::Linear,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Stage::Decode => "decode",
            Stage::Up => "up",
            Stage::Loudnorm => "loudnorm",
            Stage::Down => "down",
            Stage::Chain => "chain",
            Stage::Linear => "linear",
            Stage::E2e => "e2e",
        }
    }

    /// Parses a comma separated list; `all` = engine stages + `e2e`,
    /// `engine` = all but `e2e`.
    pub fn parse_list(s: &str) -> Result<Vec<Stage>> {
        let mut v = Vec::new();
        for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let add: Vec<Stage> = match p {
                "all" => Stage::ENGINE.iter().copied().chain([Stage::E2e]).collect(),
                "engine" => Stage::ENGINE.to_vec(),
                _ => vec![
                    *Stage::ENGINE
                        .iter()
                        .chain(&[Stage::E2e])
                        .find(|st| st.name() == p)
                        .ok_or_else(|| Error::Invalid(format!("unknown benchmark stage '{p}'")))?,
                ],
            };
            for st in add {
                if !v.contains(&st) {
                    v.push(st);
                }
            }
        }
        if v.is_empty() {
            return invalid("no benchmark stage selected");
        }
        Ok(v)
    }
}

#[derive(Clone, Debug)]
pub struct BenchOptions {
    /// Streams for `e2e`; the engine stages use the first selected stream.
    pub audio: AudioSelection,
    /// Audio decoded into memory for the engine stages; `None` = whole stream.
    pub seconds: Option<f64>,
    pub warmup: u32,
    pub repeat: u32,
    pub stages: Vec<Stage>,
    pub params: LoudnormParams,
    /// Passes for `e2e`.
    pub passes: u32,
    /// Output file for `e2e` (deleted after every run).
    pub e2e_output: Option<PathBuf>,
    /// Implementation measured by every stage except `decode`.
    pub backend: Backend,
}

#[derive(Clone, Debug, Serialize)]
pub struct Run {
    pub wall: f64,
    pub user: f64,
    pub sys: f64,
    /// `e2e`: seconds per pass.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub passes: Vec<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StageResult {
    pub stage: Stage,
    /// What exactly ran, e.g. `fltp@48000 -> dbl@192000`.
    pub detail: String,
    /// Seconds of audio processed per run.
    pub audio_seconds: f64,
    pub runs: Vec<Run>,
    pub median_wall: f64,
    pub min_wall: f64,
    pub max_wall: f64,
    /// `audio_seconds / median_wall`.
    pub realtime: f64,
    /// Median of (user + sys) / wall: average busy cores.
    pub cpu_cores: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Skipped {
    pub stage: Stage,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Host {
    /// 1/5/15-minute load average when the benchmark started (> ~1 means
    /// other work competed for the CPU and the numbers are not clean).
    pub load_average: [f64; 3],
    pub cpu: String,
    pub logical_cores: usize,
    pub os: String,
    pub arch: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct BenchReport {
    pub input: String,
    pub backend: Backend,
    pub audio_index: usize,
    pub stream: String,
    pub audio_seconds: f64,
    pub warmup: u32,
    pub repeat: u32,
    pub params: String,
    /// Pass-1 statistics of the benchmarked audio (from `chain`).
    pub stats: Option<LoudnormStats>,
    pub results: Vec<StageResult>,
    pub skipped: Vec<Skipped>,
    /// Peak resident set size of the whole process (all stages).
    pub peak_rss_bytes: u64,
    pub host: Host,
    pub fastloud_version: &'static str,
    pub libraries: Vec<(&'static str, String)>,
}

// ------------------------------------------------------------ measuring ---

#[derive(Clone, Copy)]
struct Cpu {
    user: f64,
    sys: f64,
}

fn cpu_now() -> Cpu {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let t = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 * 1e-6;
    Cpu {
        user: t(ru.ru_utime),
        sys: t(ru.ru_stime),
    }
}

/// Peak RSS of this process in bytes.
pub fn peak_rss() -> u64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let v = ru.ru_maxrss as u64;
    if cfg!(target_os = "macos") {
        v
    } else {
        v * 1024
    }
}

fn measure<T>(f: impl FnOnce() -> Result<T>) -> Result<(Run, T)> {
    let c0 = cpu_now();
    let t0 = Instant::now();
    let v = f()?;
    let wall = t0.elapsed().as_secs_f64();
    let c1 = cpu_now();
    Ok((
        Run {
            wall,
            user: c1.user - c0.user,
            sys: c1.sys - c0.sys,
            passes: Vec::new(),
        },
        v,
    ))
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

fn summarize(stage: Stage, detail: String, audio_seconds: f64, runs: Vec<Run>) -> StageResult {
    let mut walls: Vec<f64> = runs.iter().map(|r| r.wall).collect();
    let mut cores: Vec<f64> = runs
        .iter()
        .map(|r| {
            if r.wall > 0.0 {
                (r.user + r.sys) / r.wall
            } else {
                0.0
            }
        })
        .collect();
    let med = median(&mut walls);
    StageResult {
        stage,
        detail,
        audio_seconds,
        median_wall: med,
        min_wall: walls[0],
        max_wall: walls[walls.len() - 1],
        realtime: if med > 0.0 { audio_seconds / med } else { 0.0 },
        cpu_cores: median(&mut cores),
        runs,
    }
}

// ------------------------------------------------------------- the data ---

struct Decoded {
    frames: Vec<Frame>,
    time_base: ff::AVRational,
    samples: u64,
    rate: i32,
    format: ff::AVSampleFormat,
    channels: usize,
    layout: String,
    codec: String,
}

fn fmt_desc(fmt: ff::AVSampleFormat, rate: i32) -> String {
    format!("{}@{}", av::sample_fmt_name(fmt), rate)
}

/// Decodes up to `limit` samples of absolute stream `si`. With `keep` the
/// frames are returned (timestamps as the pipeline sets them).
fn decode(path: &Path, si: usize, limit: Option<u64>, keep: bool) -> Result<Decoded> {
    let mut input = InputFile::open(path)?;
    input.discard_all_except(&[si]);
    let st = input.stream(si);
    let par = unsafe { av::CodecParams::copy_from((*st).codecpar)? };
    let pkt_tb = input.stream_time_base(si);
    let mut dec = Decoder::new(&par, pkt_tb)?;
    let mut ts = AudioTs::default();
    let mut pkt = Packet::new();
    let mut frame = Frame::new();
    let mut out = Decoded {
        frames: Vec::new(),
        time_base: ff::av_make_q(1, 1),
        samples: 0,
        rate: 0,
        format: ff::AV_SAMPLE_FMT_NONE,
        channels: 0,
        layout: String::new(),
        codec: av::codec_name(par.codec_id()),
    };
    let mut eof = false;
    while !eof {
        let got = input.read(&mut pkt)?;
        if got && pkt.stream_index() != si {
            pkt.unref();
            continue;
        }
        let r = dec.send(if got { Some(&pkt) } else { None });
        if got {
            pkt.unref();
        }
        // Like the CLI: decoding errors are not fatal.
        if r < 0 && r != ff::averror_eagain() && r != ff::AVERROR_EOF {
            log::debug!("decode error {r}");
        }
        loop {
            match dec.receive(&mut frame)? {
                Recv::Got => {
                    if out.rate == 0 {
                        out.rate = frame.sample_rate();
                        out.format = frame.format();
                        out.channels = frame.channels();
                        out.time_base = ff::av_make_q(1, out.rate);
                        out.layout = unsafe {
                            ChannelLayout::copy_from(&(*frame.as_ptr()).ch_layout)?.describe()
                        };
                    } else if (frame.sample_rate(), frame.format(), frame.channels())
                        != (out.rate, out.format, out.channels)
                    {
                        return invalid("audio format changes mid-stream; not supported");
                    }
                    ts.process(&mut frame, pkt_tb);
                    out.samples += frame.nb_samples() as u64;
                    if keep {
                        out.frames.push(frame.take());
                    } else {
                        frame.unref();
                    }
                    if limit.is_some_and(|l| out.samples >= l) {
                        eof = true;
                        break;
                    }
                }
                Recv::Again => break,
                Recv::Eof => {
                    eof = true;
                    break;
                }
            }
        }
        if !got {
            // Flushed: the loop above ran until Eof.
            eof = true;
        }
    }
    if out.samples == 0 {
        return invalid("stream decoded to no audio");
    }
    Ok(out)
}

/// Pushes `frames` (as references) through `graph`, returning the output
/// sample count; `keep` collects the output frames.
fn run_graph(
    mut graph: LoudnormGraph,
    frames: &[Frame],
    mut keep: Option<&mut Vec<Frame>>,
) -> Result<(u64, Option<LoudnormStats>)> {
    let mut out = Frame::new();
    let mut n = 0u64;
    let mut drain = |graph: &mut LoudnormGraph, keep: &mut Option<&mut Vec<Frame>>| -> Result<()> {
        loop {
            match graph.pull(&mut out)? {
                Recv::Got => {
                    n += out.nb_samples() as u64;
                    match keep {
                        Some(k) => k.push(out.take()),
                        None => out.unref(),
                    }
                }
                Recv::Again | Recv::Eof => return Ok(()),
            }
        }
    };
    for f in frames {
        graph.push_ref(f)?;
        drain(&mut graph, &mut keep)?;
    }
    graph.push(None)?;
    drain(&mut graph, &mut keep)?;
    let stats = graph.finish()?;
    Ok((n, stats))
}

/// A measured processing step: a whole chain or a single conversion.
enum Proc {
    Chain(Chain),
    Conv(Converter),
}

impl Proc {
    fn push(&mut self, f: Option<&mut Frame>) -> Result<()> {
        match self {
            Proc::Chain(c) => c.push(f),
            Proc::Conv(c) => c.push(f),
        }
    }
    fn pull(&mut self, f: &mut Frame) -> Result<Recv> {
        match self {
            Proc::Chain(c) => c.pull(f),
            Proc::Conv(c) => c.pull(f),
        }
    }
    fn finish(self) -> Result<Option<LoudnormStats>> {
        match self {
            Proc::Chain(c) => c.finish(),
            Proc::Conv(_) => Ok(None),
        }
    }
}

/// Pushes new references to `frames` through `p`, returning the output
/// sample count and the statistics, if any.
fn run_proc(mut p: Proc, frames: &[Frame]) -> Result<(u64, Option<LoudnormStats>)> {
    let mut out = Frame::new();
    let mut n = 0u64;
    let mut drain = |p: &mut Proc| -> Result<()> {
        loop {
            match p.pull(&mut out)? {
                Recv::Got => {
                    n += out.nb_samples() as u64;
                    out.unref();
                }
                Recv::Again | Recv::Eof => return Ok(()),
            }
        }
    };
    for f in frames {
        let mut r = f.new_ref()?;
        p.push(Some(&mut r))?;
        drain(&mut p)?;
    }
    p.push(None)?;
    drain(&mut p)?;
    let stats = p.finish()?;
    Ok((n, stats))
}

fn sink(fmt: ff::AVSampleFormat, rate: i32) -> SinkSpec {
    SinkSpec {
        sample_fmts: Some(vec![fmt]),
        sample_rate: Some(rate),
        ch_layout: None,
        downmix: None,
    }
}

// ------------------------------------------------------------ the bench ---

pub type BenchProgressFn = dyn Fn(&str);

pub fn benchmark(
    input_path: &Path,
    opts: &BenchOptions,
    progress: Option<&BenchProgressFn>,
) -> Result<BenchReport> {
    opts.params.validate()?;
    // The dynamic stages (loudnorm, chain, e2e) run without measurements;
    // given measurements only feed `linear`.
    let dyn_params = LoudnormParams {
        measured: None,
        ..opts.params.clone()
    };
    if opts.repeat == 0 {
        return invalid("repeat must be at least 1");
    }
    let say = |s: &str| {
        if let Some(p) = progress {
            p(s)
        }
    };
    let probe = InputFile::open(input_path)?;
    let audio_all: Vec<usize> = (0..probe.nb_streams())
        .filter(|&i| probe.stream_type(i) == ff::AVMEDIA_TYPE_AUDIO)
        .collect();
    let first = match &opts.audio {
        AudioSelection::All => 0,
        AudioSelection::Indices(v) => *v
            .first()
            .ok_or_else(|| Error::Invalid("no audio stream selected".into()))?,
    };
    let si = *audio_all.get(first).ok_or_else(|| {
        Error::Invalid(format!(
            "audio stream a:{first} does not exist ({} audio streams)",
            audio_all.len()
        ))
    })?;
    let file_seconds = probe.duration_secs();
    drop(probe);
    let host = host_info();

    let engine = opts.stages.iter().any(|s| *s != Stage::E2e);
    let mut results = Vec::new();
    let mut skipped = Vec::new();
    let mut stats: Option<LoudnormStats> = None;
    let rounds = opts.warmup + opts.repeat;
    let mut desc = String::new();
    let mut audio_seconds = 0.0;

    if engine {
        // Load once, untimed.
        let (par_rate, par_ch) = {
            let p = InputFile::open(input_path)?;
            let cp = unsafe { &*(*p.stream(si)).codecpar };
            (
                cp.sample_rate.max(1),
                cp.ch_layout.nb_channels.max(1) as u64,
            )
        };
        let limit = opts.seconds.map(|s| (s * par_rate as f64).ceil() as u64);
        // Decoded (<= 4 bytes/sample) plus upsampled dbl@192k copies.
        let expect = limit
            .or(file_seconds.map(|s| (s * par_rate as f64) as u64))
            .unwrap_or(0);
        let need = expect * par_ch * (4 + 8 * 192_000 / par_rate as u64);
        if need > MEMORY_LIMIT {
            return invalid(format!(
                "about {:.1} GiB of audio would be held in memory; limit it with --seconds",
                need as f64 / (1u64 << 30) as f64
            ));
        }
        say("loading audio into memory");
        let d = decode(input_path, si, limit, true)?;
        audio_seconds = d.samples as f64 / d.rate as f64;
        desc = format!(
            "{} {} {}ch {}",
            d.codec,
            fmt_desc(d.format, d.rate),
            d.channels,
            d.layout
        );
        let tb = d.time_base;
        let in_fmt = (d.format, d.rate);
        let first_frame = &d.frames[0];

        // Upsampled frames for `loudnorm` and `down`.
        let mut up_frames = Vec::new();
        if opts
            .stages
            .iter()
            .any(|s| matches!(s, Stage::Loudnorm | Stage::Down))
        {
            let g = LoudnormGraph::convert(first_frame, tb, &sink(ff::AV_SAMPLE_FMT_DBL, 192_000))?;
            run_graph(g, &d.frames, Some(&mut up_frames))?;
        }
        let up_tb = ff::av_make_q(1, 192_000);

        for &stage in &opts.stages {
            if stage == Stage::E2e {
                continue;
            }
            say(&format!("stage {}", stage.name()));
            let mut runs = Vec::new();
            let detail;
            match stage {
                Stage::Decode => {
                    detail = format!("{} -> {}", d.codec, fmt_desc(d.format, d.rate));
                    for i in 0..rounds {
                        let (r, _) = measure(|| decode(input_path, si, limit, false))?;
                        if i >= opts.warmup {
                            runs.push(r);
                        }
                    }
                }
                Stage::Up | Stage::Down | Stage::Chain | Stage::Loudnorm | Stage::Linear => {
                    let mut lin_params = None;
                    if stage == Stage::Linear && opts.params.measured.is_some() {
                        if !opts.params.expects_linear() {
                            skipped.push(Skipped {
                                stage,
                                reason: "loudnorm would not use linear mode with the given measurements and targets".into(),
                            });
                            continue;
                        }
                        lin_params = Some(opts.params.clone());
                    } else if stage == Stage::Linear {
                        let Some(st) = &stats else {
                            skipped.push(Skipped {
                                stage,
                                reason:
                                    "needs pass-1 statistics: run stage 'chain' before 'linear'"
                                        .into(),
                            });
                            continue;
                        };
                        let mut p = opts.params.clone();
                        match Measured::from_stats(st) {
                            Some(m) => p.measured = Some(m),
                            None => {
                                skipped.push(Skipped {
                                    stage,
                                    reason: "non-finite pass-1 statistics (silence?)".into(),
                                });
                                continue;
                            }
                        }
                        if !p.expects_linear() {
                            skipped.push(Skipped {
                                stage,
                                reason: {
                                    let f = |s: &str| s.parse::<f64>().unwrap_or(f64::NAN);
                                    let gain = p.target_i - f(&st.input_i);
                                    format!(
                                        "loudnorm would not use linear mode: needs measured LRA {} <= target {} and true peak after {:+.2} dB gain {:.2} <= target {}; lower --lufs or raise --lra/--true-peak",
                                        st.input_lra,
                                        p.target_lra,
                                        gain,
                                        f(&st.input_tp) + gain,
                                        p.target_tp
                                    )
                                },
                            });
                            continue;
                        }
                        lin_params = Some(p);
                    }
                    let (frames, ftb) = match stage {
                        Stage::Loudnorm | Stage::Down => (&up_frames, up_tb),
                        _ => (&d.frames, tb),
                    };
                    let be = opts.backend;
                    let f0 = &frames[0];
                    detail = match stage {
                        Stage::Up => format!("{} -> dbl@192000", fmt_desc(in_fmt.0, in_fmt.1)),
                        Stage::Down => format!("dbl@192000 -> {}", fmt_desc(in_fmt.0, in_fmt.1)),
                        Stage::Loudnorm => "loudnorm dynamic on dbl@192000".into(),
                        Stage::Chain => format!(
                            "{0} -> loudnorm (dynamic) -> {0}",
                            fmt_desc(in_fmt.0, in_fmt.1)
                        ),
                        _ => format!(
                            "{0} -> loudnorm (linear) -> {0}",
                            fmt_desc(in_fmt.0, in_fmt.1)
                        ),
                    };
                    for i in 0..rounds {
                        let want_stats = stage == Stage::Chain && stats.is_none();
                        let stats_path = want_stats.then(|| stats_tmp_path(si));
                        let (r, (_, st)) = measure(|| {
                            let p = match stage {
                                Stage::Up => Proc::Conv({
                                    let mut c = Converter::new(
                                        be,
                                        f0,
                                        ftb,
                                        &sink(ff::AV_SAMPLE_FMT_DBL, 192_000),
                                    )?;
                                    // as in the threaded chain
                                    if crate::chain::threads_default() {
                                        c.split_channels()?;
                                    }
                                    c
                                }),
                                Stage::Down => Proc::Conv(Converter::new(
                                    be,
                                    f0,
                                    ftb,
                                    &sink(in_fmt.0, in_fmt.1),
                                )?),
                                Stage::Loudnorm => Proc::Chain(Chain::new(
                                    be,
                                    f0,
                                    ftb,
                                    &dyn_params,
                                    &sink(ff::AV_SAMPLE_FMT_DBL, 192_000),
                                    None,
                                )?),
                                Stage::Chain => Proc::Chain(Chain::new(
                                    be,
                                    f0,
                                    ftb,
                                    &dyn_params,
                                    &sink(in_fmt.0, in_fmt.1),
                                    stats_path.as_deref(),
                                )?),
                                _ => Proc::Chain(Chain::new(
                                    be,
                                    f0,
                                    ftb,
                                    lin_params.as_ref().unwrap(),
                                    &sink(in_fmt.0, in_fmt.1),
                                    None,
                                )?),
                            };
                            run_proc(p, frames)
                        })?;
                        if let Some(st) = st {
                            stats = Some(st);
                        }
                        if i >= opts.warmup {
                            runs.push(r);
                        }
                    }
                }
                Stage::E2e => unreachable!(),
            }
            results.push(summarize(stage, detail, audio_seconds, runs));
        }
    }

    if opts.stages.contains(&Stage::E2e) {
        say("stage e2e");
        let out = opts
            .e2e_output
            .clone()
            .ok_or_else(|| Error::Invalid("e2e needs an output path".into()))?;
        let mut runs = Vec::new();
        for i in 0..rounds {
            let res = measure(|| {
                pipeline::normalize(
                    input_path,
                    &out,
                    &dyn_params,
                    opts.passes,
                    &EncodeOptions::default(),
                    &CommonOptions {
                        audio: opts.audio.clone(),
                        backend: opts.backend,
                        ..Default::default()
                    },
                    None,
                )
            });
            let _ = std::fs::remove_file(&out);
            let (mut r, reports) = res?;
            r.passes = reports.iter().map(|p| p.seconds).collect();
            if i >= opts.warmup {
                runs.push(r);
            }
        }
        let secs = file_seconds.unwrap_or(0.0);
        results.push(summarize(
            Stage::E2e,
            format!(
                "fastloud IN OUT, {} pass(es), audio {}, source codecs, whole file",
                opts.passes,
                match &opts.audio {
                    AudioSelection::All => "all".to_string(),
                    AudioSelection::Indices(v) => v
                        .iter()
                        .map(|n| format!("a:{n}"))
                        .collect::<Vec<_>>()
                        .join(","),
                }
            ),
            secs,
            runs,
        ));
    }

    Ok(BenchReport {
        input: input_path.display().to_string(),
        backend: opts.backend,
        audio_index: first,
        stream: desc,
        audio_seconds,
        warmup: opts.warmup,
        repeat: opts.repeat,
        params: opts.params.ffmpeg_filter_string(),
        stats,
        results,
        skipped,
        peak_rss_bytes: peak_rss(),
        host,
        fastloud_version: env!("CARGO_PKG_VERSION"),
        libraries: crate::library_versions(),
    })
}

// ------------------------------------------------------------- host info ---

pub fn host_info() -> Host {
    let mut load_average = [0.0f64; 3];
    unsafe { libc::getloadavg(load_average.as_mut_ptr(), 3) };
    Host {
        load_average,
        cpu: cpu_brand(),
        logical_cores: std::thread::available_parallelism().map_or(0, |n| n.get()),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    }
}

#[cfg(target_os = "macos")]
fn cpu_brand() -> String {
    let name = c"machdep.cpu.brand_string";
    let mut buf = [0u8; 256];
    let mut len = buf.len();
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr() as *mut _,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || len == 0 {
        return "unknown".into();
    }
    String::from_utf8_lossy(&buf[..len.saturating_sub(1)]).into_owned()
}

#[cfg(not(target_os = "macos"))]
fn cpu_brand() -> String {
    std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split(':').nth(1))
                .map(|v| v.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_lists() {
        assert_eq!(Stage::parse_list("engine").unwrap(), Stage::ENGINE.to_vec());
        let all = Stage::parse_list("all").unwrap();
        assert_eq!(all.len(), 7);
        assert_eq!(all[6], Stage::E2e);
        assert_eq!(
            Stage::parse_list("chain, up,chain").unwrap(),
            vec![Stage::Chain, Stage::Up]
        );
        assert!(Stage::parse_list("bogus").is_err());
        assert!(Stage::parse_list("").is_err());
    }

    #[test]
    fn median_odd_even() {
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&mut [4.0, 1.0, 3.0, 2.0]), 2.5);
    }
}
