// SPDX-License-Identifier: LGPL-2.1-or-later
//! `fastloud` command line tool.

use anyhow::{Context, Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use fastloud::pipeline::{
    self, AddedTrack, AudioSelection, CommonOptions, EncodeOptions, PassReport, PassTrace, Phase,
    Progress, TrackMode,
};
use fastloud::{Backend, DialogueSource, FilmParams, FilmStats, LoudnormParams, Measured};
use serde::Serialize;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

mod batch;
mod interrupt;

#[derive(Parser)]
#[command(
    name = "fastloud",
    version,
    about = "High-performance EBU R128 loudness normalization (FFmpeg loudnorm compatible)"
)]
struct Cli {
    /// More libav* log output (-v: warnings, -vv: info, -vvv: debug).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    /// No progress display.
    #[arg(short, long, global = true)]
    quiet: bool,
    /// Progress on stderr: `text` = a line for people, only on a terminal and without `-q`;
    /// `json` = one JSON object per line for other programs, always.
    #[arg(
        long,
        global = true,
        value_enum,
        default_value = "text",
        value_name = "FORMAT"
    )]
    progress: ProgressFormat,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ProgressFormat {
    Text,
    Json,
}

/// How progress is shown: [`ProgressFormat`] after `-q` and the terminal check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Display {
    None,
    Text,
    Json,
}

#[derive(Subcommand)]
enum Cmd {
    /// Normalize audio streams and write a new file (default command).
    Normalize(NormalizeArgs),
    /// Normalize many files (files and folders) into an output folder.
    Batch(batch::BatchArgs),
    /// Measure loudness (one loudnorm analysis pass) without writing output.
    Analyze(AnalyzeArgs),
    /// Show container and stream information.
    Probe {
        input: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Render the normalized PCM of one audio stream to a raw file
    /// (validation tool; equivalent to `ffmpeg ... -c:a pcm_<fmt> -f <fmt>`).
    Pcm(PcmArgs),
    /// Time the processing stages (in memory) and optionally the whole pipeline.
    Benchmark(BenchArgs),
    /// Show hardware, backends and linked library versions.
    Devices {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args, Clone)]
struct LoudnormArgs {
    /// Integrated loudness target in LUFS (loudnorm `I`).
    #[arg(long = "lufs", short = 'I', default_value_t = -24.0, allow_negative_numbers = true)]
    lufs: f64,
    /// Maximum true peak in dBTP (loudnorm `TP`).
    #[arg(long = "true-peak", default_value_t = -2.0, allow_negative_numbers = true)]
    true_peak: f64,
    /// Loudness range target in LU (loudnorm `LRA`).
    #[arg(long, default_value_t = 7.0)]
    lra: f64,
    /// Normalize linearly if possible (loudnorm `linear`).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    linear: bool,
    /// Treat mono input as dual-mono (loudnorm `dual_mono`).
    #[arg(long)]
    dual_mono: bool,
    /// Offset gain in LU (loudnorm `offset`; single pass only).
    #[arg(long, allow_negative_numbers = true)]
    offset: Option<f64>,
}

impl LoudnormArgs {
    fn params(&self) -> LoudnormParams {
        LoudnormParams {
            target_i: self.lufs,
            target_lra: self.lra,
            target_tp: self.true_peak,
            measured: None,
            offset: self.offset,
            linear: self.linear,
            dual_mono: self.dual_mono,
        }
    }
}

/// The film mode instead of loudnorm. Its options and loudnorm's exclude each
/// other, except `--true-peak`.
#[derive(Args, Clone)]
struct FilmArgs {
    /// Film mode instead of loudnorm, for films on loudspeakers: one gain for the whole film
    /// that brings the dialogue to `--dialogue`; on top of it loud scenes are turned down and
    /// quiet ones lifted a little, slowly and ahead of time. Always two passes.
    #[arg(long, conflicts_with_all = ["lufs", "lra", "linear", "dual_mono", "offset", "passes", "backend"])]
    film: bool,
    /// Film mode: loudness of the dialogue in LUFS.
    #[arg(long, value_name = "LUFS", requires = "film", allow_negative_numbers = true,
          default_value_t = FilmParams::default().dialogue)]
    dialogue: f64,
    /// Film mode: lift quiet scenes by at most this much, in dB (0 = not at all).
    #[arg(long, value_name = "DB", requires = "film", default_value_t = FilmParams::default().lift)]
    lift: f64,
}

/// Manually supplied measurements (like loudnorm's measured_* options).
#[derive(Args, Clone)]
struct MeasuredArgs {
    #[arg(long, allow_negative_numbers = true, requires_all = ["measured_lra", "measured_tp", "measured_thresh"])]
    measured_i: Option<String>,
    #[arg(long, allow_negative_numbers = true)]
    measured_lra: Option<String>,
    #[arg(long, allow_negative_numbers = true)]
    measured_tp: Option<String>,
    #[arg(long, allow_negative_numbers = true)]
    measured_thresh: Option<String>,
}

impl MeasuredArgs {
    fn apply(&self, p: &mut LoudnormParams) {
        if let (Some(i), Some(lra), Some(tp), Some(th)) = (
            &self.measured_i,
            &self.measured_lra,
            &self.measured_tp,
            &self.measured_thresh,
        ) {
            p.measured = Some(Measured {
                i: i.clone(),
                lra: lra.clone(),
                tp: tp.clone(),
                thresh: th.clone(),
                offset: p.offset.map_or_else(|| "0".into(), |o| o.to_string()),
            });
        }
    }
}

#[derive(Args)]
struct NormalizeArgs {
    input: PathBuf,
    output: PathBuf,
    #[command(flatten)]
    run: RunArgs,
    /// Output container format (default: from file extension).
    #[arg(long)]
    format: Option<String>,
    /// Overwrite the output file if it exists.
    #[arg(short = 'y', long)]
    overwrite: bool,
    /// Print a machine-readable JSON report on stdout.
    #[arg(long)]
    json: bool,
    /// Compute SHA-256 of the normalized PCM (encoder input).
    #[arg(long)]
    hash_pcm: bool,
    /// Also write the normalized PCM (packed, little-endian) to this directory.
    #[arg(long)]
    dump_pcm: Option<PathBuf>,
}

/// Processing options shared by `normalize` and `batch`.
#[derive(Args, Clone)]
struct RunArgs {
    #[command(flatten)]
    ln: LoudnormArgs,
    #[command(flatten)]
    film: FilmArgs,
    /// Audio streams to normalize: `all`, or a list with one stream per entry: an index (`0` =
    /// a:0), a language (`ger`, `de`; its first stream) or `default` (the stream marked as
    /// default, else the first). Default: `all`; with `--add-track`: `default`.
    #[arg(long)]
    audio: Option<String>,
    /// Several audio streams: `sequential` = one after the other (less CPU
    /// time, spools encoded tracks next to the output), `parallel` = all at once.
    #[arg(long, default_value = "sequential", value_parser = ["sequential", "parallel"])]
    tracks: String,
    /// Audio encoder (`ac3`, `eac3`, `aac`, `flac`, ...). Default: same codec as the source;
    /// AC3 where FFmpeg has no stable encoder for it (TrueHD, DTS). Layouts the encoder cannot
    /// store (7.1 into AC3) are mixed down to 5.1(side) before loudnorm.
    #[arg(long)]
    codec: Option<String>,
    /// Audio bit rate, e.g. `384k`. Default: source bit rate (640k for the AC3 fallback).
    #[arg(long)]
    bitrate: Option<String>,
    /// Output sample rate. Default: source sample rate, or the closest one the encoder takes.
    #[arg(long)]
    sample_rate: Option<i32>,
    /// 2 = analysis pass + linear normalization where possible; 1 = single pass.
    #[arg(long, default_value_t = 2)]
    passes: u32,
    /// Normalization backend: `reference` = FFmpeg's loudnorm (libavfilter),
    /// `native` = FastLoud's bit-identical engine, `auto` = fastest bit-identical (`native`).
    #[arg(long, default_value = "auto", value_parser = ["auto", "reference", "native", "native-cref"])]
    backend: String,
    /// Keep the original audio tracks and add the normalized one after all other streams
    /// instead of replacing it: one track, made from the default audio track or the one
    /// chosen with `--audio` (several or `all` = one added track each). It gets the title
    /// given here (`--add-track="Night"`), else "Night mode" or "Film mode".
    #[arg(long, value_name = "TITLE", num_args = 0..=1, require_equals = true)]
    add_track: Option<Option<String>>,
    /// Make the added track the default audio track (first one if several are added).
    #[arg(long, requires = "add_track")]
    add_default: bool,
    /// Strict FFmpeg compatibility (bit-identical PCM). Always on in this version.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    strict: bool,
}

impl RunArgs {
    fn check_strict(&self) -> Result<()> {
        if !self.strict {
            bail!("non-strict mode is not available yet (both backends are bit-exact)");
        }
        Ok(())
    }
    fn encode(&self, format: Option<String>) -> Result<EncodeOptions> {
        Ok(EncodeOptions {
            codec: self.codec.clone(),
            bit_rate: self.bitrate.as_deref().map(parse_bitrate).transpose()?,
            sample_rate: self.sample_rate,
            format,
            add_track: self.add_track.clone().map(|title| AddedTrack {
                title: title.unwrap_or_else(|| {
                    let mode = if self.film.film { "Film" } else { "Night" };
                    format!("{mode} mode")
                }),
                default: self.add_default,
            }),
        })
    }
    fn film_params(&self) -> Option<FilmParams> {
        self.film.film.then_some(FilmParams {
            dialogue: self.film.dialogue,
            true_peak: self.ln.true_peak,
            lift: self.film.lift,
        })
    }
    /// The parameters of the chosen mode for the JSON report.
    fn params_json(&self) -> serde_json::Value {
        match self.film_params() {
            Some(p) => serde_json::json!({ "film": p }),
            None => serde_json::json!(self.ln.params()),
        }
    }
    /// Normalizes one file in the chosen mode.
    fn normalize(
        &self,
        input: &Path,
        output: &Path,
        enc: &EncodeOptions,
        common: &CommonOptions,
        progress: Option<&pipeline::ProgressFn>,
    ) -> fastloud::Result<Vec<PassReport>> {
        match self.film_params() {
            Some(p) => fastloud::normalize_film(input, output, &p, enc, common, progress),
            None => {
                let p = self.ln.params();
                fastloud::normalize(input, output, &p, self.passes, enc, common, progress)
            }
        }
    }
    fn common(&self) -> Result<CommonOptions> {
        let audio = match (&self.audio, &self.add_track) {
            (Some(a), _) => a.as_str(),
            (None, Some(_)) => "default",
            (None, None) => "all",
        };
        Ok(CommonOptions {
            audio: AudioSelection::parse(audio)?,
            tracks: TrackMode::parse(&self.tracks)?,
            backend: Backend::parse(&self.backend)?,
            cancel: interrupt::token(),
            ..Default::default()
        })
    }
}

#[derive(Args)]
struct AnalyzeArgs {
    input: PathBuf,
    #[command(flatten)]
    ln: LoudnormArgs,
    #[arg(long, default_value = "auto", value_parser = ["auto", "reference", "native", "native-cref"])]
    backend: String,
    #[arg(long, default_value = "all")]
    audio: String,
    /// Several audio streams: `sequential` = one after the other, `parallel` = all at once.
    #[arg(long, default_value = "sequential", value_parser = ["sequential", "parallel"])]
    tracks: String,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct PcmArgs {
    input: PathBuf,
    /// Output raw PCM file (`-` = stdout).
    output: PathBuf,
    #[command(flatten)]
    ln: LoudnormArgs,
    #[command(flatten)]
    measured: MeasuredArgs,
    /// Audio stream (a:N).
    #[arg(long, default_value_t = 0)]
    audio: usize,
    /// Sample format of the raw output.
    #[arg(long, default_value = "f64le", value_parser = ["f64le", "f32le", "s16le", "s32le"])]
    format: String,
    /// Output sample rate (default: source rate; loudnorm itself runs at 192 kHz in dynamic mode).
    #[arg(long)]
    sample_rate: Option<i32>,
    /// Compute the analysis pass first and use linear mode where possible.
    #[arg(long)]
    two_pass: bool,
    #[arg(long, default_value = "auto", value_parser = ["auto", "reference", "native", "native-cref"])]
    backend: String,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct BenchArgs {
    input: PathBuf,
    #[command(flatten)]
    ln: LoudnormArgs,
    /// Pass-1 measurements for `linear` (otherwise taken from stage `chain`).
    #[command(flatten)]
    measured: MeasuredArgs,
    /// Audio streams for `e2e`; the in-memory stages use the first selected one.
    #[arg(long, default_value = "all")]
    audio: String,
    /// Stages: decode, up, loudnorm, down, chain, linear, e2e; `engine` = all but e2e; `all`.
    #[arg(long, default_value = "engine")]
    stages: String,
    /// Seconds of audio held in memory for the engine stages (0 = whole stream).
    #[arg(long, default_value_t = 120.0)]
    seconds: f64,
    /// Measured runs per stage.
    #[arg(long, default_value_t = 3)]
    repeat: u32,
    /// Unmeasured runs before them.
    #[arg(long, default_value_t = 1)]
    warmup: u32,
    /// Passes for `e2e`.
    #[arg(long, default_value_t = 2)]
    passes: u32,
    /// Directory for the temporary `e2e` output (default: system temp dir).
    #[arg(long)]
    out_dir: Option<PathBuf>,
    /// Implementation to measure (all stages except `decode`).
    #[arg(long, default_value = "auto", value_parser = ["auto", "reference", "native", "native-cref"])]
    backend: String,
    #[arg(long)]
    json: bool,
}

fn main() {
    // The progress line is erased with an escape sequence, which the classic
    // Windows console only understands when asked to.
    #[cfg(windows)]
    let _ = anstyle_query::windows::enable_ansi_colors();
    let mut args: Vec<String> = std::env::args().collect();
    // `fastloud IN OUT ...` is shorthand for `fastloud normalize IN OUT ...`.
    let mut known: Vec<String> = Cli::command()
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    known.extend(["help", "-h", "--help", "-V", "--version"].map(String::from));
    let p = first_after_globals(&args);
    if let Some(a) = args.get(p)
        && !known.contains(a)
        && !a.starts_with('-')
    {
        args.insert(p, "normalize".into());
    }
    let cli = Cli::parse_from(args);
    init_logging(cli.verbose);
    if let Err(e) = run(cli) {
        if is_cancelled(&e) {
            eprintln!("fastloud: {e:#}");
            std::process::exit(interrupt::EXIT_CODE.into());
        }
        eprintln!("fastloud: error: {e:#}");
        std::process::exit(1);
    }
}

/// Whether `e` says that Ctrl-C ended the run.
fn is_cancelled(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(fastloud::Error::Cancelled))
}

/// Index of the first argument behind the program name and the leading global
/// flags (`-q`, `-v`, `-vv`, `--quiet`, `--verbose`, `--progress FORMAT`).
fn first_after_globals(args: &[String]) -> usize {
    let mut i = 1;
    while let Some(a) = args.get(i) {
        i += match a.as_str() {
            "--progress" => 2,
            "--quiet" | "--verbose" => 1,
            a if a.starts_with("--progress=") => 1,
            a if a.len() > 1
                && a.starts_with('-')
                && !a.starts_with("--")
                && a[1..].chars().all(|c| "qv".contains(c)) =>
            {
                1
            }
            _ => break,
        };
    }
    i
}

fn init_logging(verbose: u8) {
    use fastloud_ffi::{AV_LOG_DEBUG, AV_LOG_ERROR, AV_LOG_INFO, AV_LOG_WARNING};
    let av_level = match verbose {
        0 => AV_LOG_ERROR,
        1 => AV_LOG_WARNING,
        2 => AV_LOG_INFO,
        _ => AV_LOG_DEBUG,
    } as i32;
    fastloud::set_av_log_level(av_level);
    let level = if verbose > 0 {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Warn
    };
    static LOGGER: StderrLogger = StderrLogger;
    log::set_logger(&LOGGER).ok();
    log::set_max_level(level);
}

thread_local! {
    /// File the current thread works on, named in log lines (batch runs).
    static LOG_CONTEXT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn set_log_context(name: Option<String>) {
    LOG_CONTEXT.with(|c| *c.borrow_mut() = name);
}

struct StderrLogger;
impl log::Log for StderrLogger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::max_level()
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            // Clear a progress line first, but write no escape codes into logs.
            let erase = if std::io::stderr().is_terminal() {
                "\r\x1b[2K"
            } else {
                ""
            };
            let ctx = LOG_CONTEXT
                .with(|c| c.borrow().as_ref().map(|n| format!("{n}: ")))
                .unwrap_or_default();
            eprintln!(
                "{erase}[{}] {ctx}{}",
                r.level().as_str().to_lowercase(),
                r.args()
            );
        }
    }
    fn flush(&self) {}
}

fn run(cli: Cli) -> Result<()> {
    let quiet = cli.quiet || !std::io::stderr().is_terminal();
    let display = match cli.progress {
        ProgressFormat::Json => Display::Json,
        ProgressFormat::Text if quiet => Display::None,
        ProgressFormat::Text => Display::Text,
    };
    match cli.cmd {
        Cmd::Normalize(a) => cmd_normalize(a, display),
        Cmd::Batch(a) => batch::cmd_batch(a, display),
        Cmd::Analyze(a) => cmd_analyze(a, display),
        Cmd::Probe { input, json } => cmd_probe(input, json),
        Cmd::Pcm(a) => cmd_pcm(a),
        Cmd::Benchmark(a) => cmd_benchmark(a, quiet),
        Cmd::Devices { json } => cmd_devices(json),
    }
}

fn parse_bitrate(s: &str) -> Result<i64> {
    let s = s.trim();
    let (num, mul) = match s.chars().last() {
        Some('k' | 'K') => (&s[..s.len() - 1], 1_000.0),
        Some('m' | 'M') => (&s[..s.len() - 1], 1_000_000.0),
        _ => (s, 1.0),
    };
    let v: f64 = num
        .parse()
        .with_context(|| format!("invalid bit rate '{s}'"))?;
    Ok((v * mul).round() as i64)
}

fn fmt_time(s: f64) -> String {
    let s = s.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

type ProgressFn = Box<dyn Fn(&Progress) + Sync>;

/// One line of `--progress json`.
#[derive(Serialize)]
struct ProgressLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    input: &'a str,
    /// Number of the file in a batch run (1-based) and their count.
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<usize>,
    #[serde(flatten)]
    progress: &'a Progress,
}

/// Writes one JSON object as a line of its own to stderr, in a single write
/// so that messages of other threads cannot end up inside it.
fn json_line(v: &impl Serialize) {
    if let Ok(mut s) = serde_json::to_string(v) {
        s.push('\n');
        // a reader that went away must not stop the run
        let _ = std::io::stderr().write_all(s.as_bytes());
    }
}

/// Progress of one input file as JSON lines; `of`: its number in a batch run.
fn json_progress(input: &Path, of: Option<(usize, usize)>) -> ProgressFn {
    let input = input.to_string_lossy().into_owned();
    Box::new(move |p: &Progress| {
        json_line(&ProgressLine {
            kind: "progress",
            input: &input,
            file: of.map(|(n, _)| n),
            files: of.map(|(_, n)| n),
            progress: p,
        });
    })
}

/// Progress of a single input file in the chosen form.
fn progress_for(display: Display, input: &Path) -> Option<ProgressFn> {
    match display {
        Display::None => None,
        Display::Text => Some(progress_printer(String::new())),
        Display::Json => Some(json_progress(input, None)),
    }
}

fn progress_printer(prefix: String) -> ProgressFn {
    Box::new(move |p: &Progress| {
        if p.phase == Phase::Done {
            return; // the last line stays as it is
        }
        let speed = if p.elapsed > 0.0 {
            p.position / p.elapsed
        } else {
            0.0
        };
        let pct = p
            .duration
            .map(|d| format!(" {:5.1}%", 100.0 * p.position / d.max(1e-9)))
            .unwrap_or_default();
        let total = p
            .duration
            .map(|d| format!(" / {}", fmt_time(d)))
            .unwrap_or_default();
        let label = if p.passes == 2 && p.pass == 1 {
            "analyze"
        } else {
            "normalize"
        };
        let track = if p.tracks > 1 {
            format!(", track {}/{}", p.track, p.tracks)
        } else {
            String::new()
        };
        let finishing = if p.phase == Phase::Finishing {
            ", finishing"
        } else {
            ""
        };
        eprint!(
            "\r\x1b[2K{prefix}[pass {}/{} {label}{track}{finishing}] {}{total}{pct}  {:.1}x realtime",
            p.pass,
            p.passes,
            fmt_time(p.position),
            speed
        );
        let _ = std::io::stderr().flush();
    })
}

fn end_progress(display: Display) {
    if display == Display::Text {
        eprintln!();
    }
}

fn print_stats_table(reports: &[PassReport], duration: Option<f64>) {
    for r in reports {
        let speed = duration
            .map(|d| format!(", {:.1}x realtime", d / r.seconds))
            .unwrap_or_default();
        println!(
            "pass {} ({}) took {:.2} s{speed}",
            r.pass, r.kind, r.seconds
        );
        for s in &r.streams {
            let st = &s.stats;
            println!(
                "  a:{} (stream {}, {} {} {} Hz){}",
                s.audio_index,
                s.input_index,
                s.decoder,
                s.input_layout,
                s.input_sample_rate,
                s.output_index
                    .map(|o| format!(" -> output stream {o}"))
                    .unwrap_or_default()
            );
            println!(
                "    input : I {:>7} LUFS  TP {:>6} dBTP  LRA {:>6} LU  thresh {:>7} LUFS",
                st.input_i, st.input_tp, st.input_lra, st.input_thresh
            );
            println!(
                "    output: I {:>7} LUFS  TP {:>6} dBTP  LRA {:>6} LU  thresh {:>7} LUFS",
                st.output_i, st.output_tp, st.output_lra, st.output_thresh
            );
            match &s.film {
                Some(f) => print_film(f),
                None => println!(
                    "    mode  : {}  target offset {} LU",
                    st.normalization_type, st.target_offset
                ),
            }
            if let Some(e) = &s.encoder {
                println!(
                    "    encode: {} {} kbit/s from {}",
                    e,
                    s.bit_rate.unwrap_or(0) / 1000,
                    s.output_pcm.as_deref().unwrap_or("?")
                );
            }
            if let Some(h) = &s.pcm_sha256 {
                println!("    pcm sha256: {h}");
            }
            if s.decode_errors > 0 {
                println!("    decode errors: {}", s.decode_errors);
            }
        }
    }
}

fn print_film(f: &FilmStats) {
    let Some(level) = f.dialogue else {
        println!("    film  : silence, left as it is");
        return;
    };
    let from = match f.dialogue_source {
        DialogueSource::Centre => "from the centre",
        DialogueSource::Mid => "from the middle of left and right",
        _ => "taken from the whole programme",
    };
    println!(
        "    film  : dialogue {level:.1} LUFS ({from})  gain {:+.1} dB  quiet scenes up to {:+.1} dB  loud scenes down to {:+.1} dB",
        f.gain,
        f.max_lift,
        0.0 - f.max_cut
    );
    if let (Some(max), Some(share)) = (f.limiter_max, f.limiter_share) {
        println!(
            "    limiter: at most {:+.1} dB, active {:.1} % of the time",
            0.0 - max,
            100.0 * share
        );
    }
}

fn cmd_normalize(a: NormalizeArgs, display: Display) -> Result<()> {
    a.run.check_strict()?;
    if a.output.exists() && !a.overwrite {
        bail!("{} exists (use -y to overwrite)", a.output.display());
    }
    let enc = a.run.encode(a.format.clone())?;
    let common = CommonOptions {
        hash_pcm: a.hash_pcm,
        dump_pcm: a.dump_pcm.clone(),
        ..a.run.common()?
    };
    let duration = fastloud::probe::probe(&a.input)
        .ok()
        .and_then(|m| m.duration);
    let progress = progress_for(display, &a.input);
    let reports = a
        .run
        .normalize(&a.input, &a.output, &enc, &common, progress.as_deref());
    end_progress(display);
    let reports = reports?;
    if a.json {
        let j = serde_json::json!({
            "input": a.input, "output": a.output, "backend": common.backend, "strict": true,
            "params": a.run.params_json(), "passes": a.run.passes, "tracks": common.tracks,
            "duration": duration, "reports": reports,
        });
        println!("{}", serde_json::to_string_pretty(&j)?);
    } else {
        print_stats_table(&reports, duration);
        let total: f64 = reports.iter().map(|r| r.seconds).sum();
        println!("wrote {} in {:.2} s", a.output.display(), total);
    }
    Ok(())
}

fn cmd_analyze(a: AnalyzeArgs, display: Display) -> Result<()> {
    let params = a.ln.params();
    let common = CommonOptions {
        audio: AudioSelection::parse(&a.audio)?,
        tracks: TrackMode::parse(&a.tracks)?,
        backend: Backend::parse(&a.backend)?,
        cancel: interrupt::token(),
        ..Default::default()
    };
    let duration = fastloud::probe::probe(&a.input)
        .ok()
        .and_then(|m| m.duration);
    let progress = progress_for(display, &a.input);
    let r = pipeline::analyze(
        &a.input,
        &params,
        &common,
        progress.as_deref().map(|p| (p, 1, 1)),
    );
    end_progress(display);
    let r = r?;
    if a.json {
        let j = serde_json::json!({ "input": a.input, "params": params, "tracks": common.tracks,
            "duration": duration, "report": r });
        println!("{}", serde_json::to_string_pretty(&j)?);
    } else {
        print_stats_table(std::slice::from_ref(&r), duration);
    }
    Ok(())
}

fn cmd_probe(input: PathBuf, json: bool) -> Result<()> {
    let m = fastloud::probe::probe(&input)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&m)?);
        return Ok(());
    }
    println!(
        "{}  format {}  duration {}  chapters {}",
        input.display(),
        m.format,
        m.duration.map(fmt_time).unwrap_or("?".into()),
        m.chapters
    );
    for s in &m.streams {
        let mut d = format!("  #{:<2} {:<10} {:<18}", s.index, s.kind, s.codec);
        if let (Some(r), Some(l), Some(f)) = (s.sample_rate, &s.channel_layout, &s.sample_format) {
            d += &format!(" {r} Hz {l} {f}");
        }
        if let (Some(w), Some(h)) = (s.width, s.height) {
            d += &format!(" {w}x{h}");
        }
        if let Some(b) = s.bit_rate {
            d += &format!(" {} kbit/s", b / 1000);
        }
        if let Some(l) = &s.language {
            d += &format!(" [{l}]");
        }
        if let Some(t) = &s.title {
            d += &format!(" \"{t}\"");
        }
        if s.default {
            d += " default";
        }
        if s.forced {
            d += " forced";
        }
        println!("{d}");
        if let Some(w) = &s.object_audio_warning {
            println!("       warning: {w}");
        }
    }
    Ok(())
}

fn cmd_pcm(a: PcmArgs) -> Result<()> {
    let mut params = a.ln.params();
    a.measured.apply(&mut params);
    let fmt = match a.format.as_str() {
        "f64le" => fastloud_ffi::AV_SAMPLE_FMT_DBL,
        "f32le" => fastloud_ffi::AV_SAMPLE_FMT_FLT,
        "s16le" => fastloud_ffi::AV_SAMPLE_FMT_S16,
        "s32le" => fastloud_ffi::AV_SAMPLE_FMT_S32,
        _ => unreachable!(),
    };
    let backend = Backend::parse(&a.backend)?;
    let common = CommonOptions {
        hash_pcm: true,
        backend,
        cancel: interrupt::token(),
        ..Default::default()
    };
    let mut reports = Vec::new();
    // Pass 2 may replay pass 1's input measures (D12); not when the output
    // is a pipe (a fallback rerun could not take back what was written).
    let to_stdout = a.output.as_os_str() == "-";
    let mut trace = None;
    if a.two_pass {
        let c = CommonOptions {
            audio: AudioSelection::Indices(vec![a.audio]),
            hash_pcm: false,
            ..common.clone()
        };
        let r = if fastloud::replay_enabled() && !to_stdout {
            let (r, t) = pipeline::analyze_traced(&a.input, &params, &c, None)?;
            trace = Some(t.with_env_hook());
            r
        } else {
            pipeline::analyze(&a.input, &params, &c, None)?
        };
        match Measured::from_stats(&r.streams[0].stats) {
            Some(m) => params.measured = Some(m),
            None => eprintln!("warning: analysis values not finite; rendering single-pass"),
        }
        reports.push(r);
    }
    let render = |trace: Option<&PassTrace>| -> fastloud::Result<PassReport> {
        let out: Box<dyn Write + Send> = if to_stdout {
            Box::new(std::io::BufWriter::with_capacity(
                1 << 20,
                std::io::stdout(),
            ))
        } else {
            Box::new(std::io::BufWriter::with_capacity(
                1 << 20,
                std::fs::File::create(&a.output)?,
            ))
        };
        pipeline::render_pcm_traced(
            &a.input,
            a.audio,
            &params,
            fmt,
            a.sample_rate,
            out,
            &common,
            trace,
        )
    };
    let report = match render(trace.as_ref()) {
        Err(e @ fastloud::Error::ReplayMismatch(_)) => {
            eprintln!("warning: replaying the analysis measures failed ({e}); rerunning without");
            render(None)?
        }
        r => r?,
    };
    reports.push(report);
    if a.json {
        let j = serde_json::json!({ "input": a.input, "output": a.output, "format": a.format, "params": params,
                                    "ffmpeg_filter": params.ffmpeg_filter_string(), "reports": reports });
        let s = serde_json::to_string_pretty(&j)?;
        if a.output.as_os_str() == "-" {
            eprintln!("{s}")
        } else {
            println!("{s}")
        }
    } else if a.output.as_os_str() != "-" {
        print_stats_table(&reports, None);
        println!(
            "ffmpeg equivalent filter: {}",
            params.ffmpeg_filter_string()
        );
    }
    Ok(())
}

fn cmd_benchmark(a: BenchArgs, quiet: bool) -> Result<()> {
    use fastloud::bench::{self, BenchOptions, Stage};
    let stages = Stage::parse_list(&a.stages)?;
    let e2e_output = stages.contains(&Stage::E2e).then(|| {
        let ext = a
            .input
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
        a.out_dir
            .clone()
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("fastloud-bench-{}.{ext}", std::process::id()))
    });
    let opts = BenchOptions {
        audio: AudioSelection::parse(&a.audio)?,
        seconds: (a.seconds > 0.0).then_some(a.seconds),
        warmup: a.warmup,
        repeat: a.repeat,
        stages,
        params: {
            let mut p = a.ln.params();
            a.measured.apply(&mut p);
            p
        },
        passes: a.passes,
        e2e_output,
        backend: Backend::parse(&a.backend)?,
        cancel: interrupt::token(),
    };
    let say = |s: &str| eprintln!("benchmark: {s}");
    let r = bench::benchmark(
        &a.input,
        &opts,
        (!quiet).then_some(&say as &bench::BenchProgressFn),
    )?;
    if a.json {
        println!("{}", serde_json::to_string_pretty(&r)?);
        return Ok(());
    }
    println!("input:  {} (a:{}: {})", r.input, r.audio_index, r.stream);
    println!(
        "host:   {}, {} logical cores, {}/{}{}",
        r.host.cpu,
        r.host.logical_cores,
        r.host.os,
        r.host.arch,
        r.host
            .load_average
            .map_or(String::new(), |[a, b, c]| format!(
                ", load {a:.2} {b:.2} {c:.2}"
            ))
    );
    println!("params: {}", r.params);
    println!("backend: {}", r.backend.name());
    println!(
        "runs:   {} measured after {} warm-up; engine stages on {:.1} s of audio in memory",
        r.repeat, r.warmup, r.audio_seconds
    );
    println!();
    println!(
        "{:<9} {:>9} {:>9} {:>9} {:>10} {:>6}  detail",
        "stage", "median", "min", "max", "realtime", "cores"
    );
    for s in &r.results {
        println!(
            "{:<9} {:>8.3}s {:>8.3}s {:>8.3}s {:>9.1}x {:>6.2}  {}",
            format!("{:?}", s.stage).to_lowercase(),
            s.median_wall,
            s.min_wall,
            s.max_wall,
            s.realtime,
            s.cpu_cores,
            s.detail
        );
        if s.stage == Stage::E2e {
            for (i, run) in s.runs.iter().enumerate() {
                let p: Vec<String> = run.passes.iter().map(|x| format!("{x:.2}s")).collect();
                println!("{:<9} run {}: passes {}", "", i + 1, p.join(" + "));
            }
        }
    }
    for s in &r.skipped {
        println!(
            "{:<9} skipped: {}",
            format!("{:?}", s.stage).to_lowercase(),
            s.reason
        );
    }
    println!();
    println!(
        "peak RSS: {:.0} MiB",
        r.peak_rss_bytes as f64 / (1u64 << 20) as f64
    );
    Ok(())
}

fn cmd_devices(json: bool) -> Result<()> {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let libs = fastloud::library_versions();
    if json {
        let backends = [Backend::Native, Backend::Reference].map(|b| {
            serde_json::json!({
                "name": b.name(), "kind": "cpu", "available": true, "strict": true,
                "default": b == Backend::auto(),
            })
        });
        let j = serde_json::json!({
            "arch": std::env::consts::ARCH, "os": std::env::consts::OS, "logical_cpus": cores,
            "backends": backends,
            "ffmpeg_license": fastloud::ffmpeg_license(),
            "libraries": libs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<std::collections::BTreeMap<_,_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&j)?);
    } else {
        println!(
            "cpu: {} / {} ({} logical cores)",
            std::env::consts::ARCH,
            std::env::consts::OS,
            cores
        );
        println!(
            "backends: native (default), reference (libavfilter loudnorm); both bit-exact  [GPU backends: not implemented yet]"
        );
        for (k, v) in libs {
            println!("lib{k} {v}");
        }
        println!("FFmpeg license: {}", fastloud::ffmpeg_license());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorthand_after_global_flags() {
        for (line, want) in [
            ("in out", 1),
            ("-q in out", 2),
            ("--progress json -vv in out", 4),
            ("--progress=json in out", 2),
            ("--progress json", 3),
            ("--help", 1),
        ] {
            let args: Vec<String> = ["fastloud"]
                .into_iter()
                .chain(line.split(' '))
                .map(String::from)
                .collect();
            assert_eq!(first_after_globals(&args), want, "{line}");
        }
    }

    #[test]
    fn film_mode_options() {
        let parse = |line: &str| {
            let args = "fastloud normalize in out ".to_string() + line;
            match Cli::try_parse_from(args.split_whitespace()).map(|c| c.cmd) {
                Ok(Cmd::Normalize(a)) => Ok(a.run),
                Ok(_) => unreachable!(),
                Err(e) => Err(e.kind()),
            }
        };
        let title = |line| {
            let e = parse(line).unwrap().encode(None).unwrap();
            e.add_track.unwrap().title
        };
        assert_eq!(parse("--lufs -16").unwrap().film_params(), None);
        let film = |line| parse(line).unwrap().film_params().unwrap();
        assert_eq!(film("--film"), FilmParams::default());
        let p = film("--film --dialogue -21.5 --lift 0 --true-peak -1");
        assert_eq!((p.dialogue, p.lift, p.true_peak), (-21.5, 0.0, -1.0));
        for other in ["--lufs -16", "--lra 7", "--passes 1", "--backend native"] {
            let e = parse(&format!("--film {other}")).err();
            assert_eq!(e, Some(clap::error::ErrorKind::ArgumentConflict), "{other}");
        }
        assert!(parse("--dialogue -20").is_err(), "needs --film");
        assert_eq!(title("--add-track"), "Night mode");
        assert_eq!(title("--film --add-track"), "Film mode");
        assert_eq!(title("--film --add-track=Kino"), "Kino");
    }

    #[test]
    fn progress_lines() {
        let mut progress = Progress::default();
        progress.fraction = 0.25;
        progress.pass = 1;
        progress.passes = 2;
        progress.track = 1;
        progress.tracks = 1;
        progress.position = 60.5;
        progress.elapsed = 1.5;
        let line = |file| {
            serde_json::to_string(&ProgressLine {
                kind: "progress",
                input: "a \"b\"\n.mkv",
                file,
                files: file.map(|_| 3),
                progress: &progress,
            })
            .unwrap()
        };
        let rest = r#""fraction":0.25,"phase":"processing","pass":1,"passes":2,"track":1,"tracks":1,"position":60.5,"duration":null,"elapsed":1.5}"#;
        assert_eq!(
            line(None),
            format!(r#"{{"type":"progress","input":"a \"b\"\n.mkv",{rest}"#)
        );
        assert_eq!(
            line(Some(2)),
            format!(r#"{{"type":"progress","input":"a \"b\"\n.mkv","file":2,"files":3,{rest}"#)
        );
    }
}
