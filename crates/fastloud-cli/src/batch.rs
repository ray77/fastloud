// SPDX-License-Identifier: LGPL-2.1-or-later
//! `fastloud batch`: normalize many files in one run.
//!
//! Every output is written under a hidden temporary name next to its final
//! path and renamed when it is complete (as every `normalize` run does), so
//! an interrupted run leaves no half-written file behind and a rerun skips
//! the files already done. Ctrl-C stops the whole run, not just one file.

use crate::{Display, ProgressFn, RunArgs, fmt_time, json_line, json_progress, progress_printer};
use anyhow::{Context, Result, bail};
use clap::Args;
use fastloud::pipeline::FileIdentity;
use fastloud::pipeline::{self, CommonOptions, EncodeOptions, PassReport, Progress};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Args)]
pub struct BatchArgs {
    /// Files and folders to normalize. Folders contribute the media files in them.
    #[arg(required = true)]
    inputs: Vec<PathBuf>,
    /// Folder for the normalized files (created if missing). Files found in a
    /// named folder keep their sub-folder path below it.
    #[arg(short = 'o', long)]
    out_dir: PathBuf,
    /// Also search the sub-folders of the named folders.
    #[arg(short = 'r', long)]
    recursive: bool,
    /// Text added to each output file name before the extension, e.g. `-loudnorm`.
    #[arg(long, default_value = "", allow_hyphen_values = true)]
    suffix: String,
    /// Output file extension (container), e.g. `mkv`. Default: the input's.
    #[arg(long)]
    ext: Option<String>,
    /// Files processed at the same time (each already uses several cores). 0 = one per four cores.
    #[arg(short = 'j', long, default_value_t = 1)]
    jobs: usize,
    #[command(flatten)]
    run: RunArgs,
    /// Overwrite existing output files. Default: skip them, so a rerun resumes.
    #[arg(short = 'y', long)]
    overwrite: bool,
    /// Show the planned files without processing them.
    #[arg(long)]
    dry_run: bool,
    /// Print a machine-readable JSON report on stdout.
    #[arg(long)]
    json: bool,
}

/// File extensions picked up from folders.
const MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "mka", "mk3d", "webm", "mp4", "m4v", "m4a", "mov", "avi", "ts", "m2ts", "mts", "mpg",
    "mpeg", "vob", "wmv", "wma", "flv", "wav", "w64", "flac", "ac3", "eac3", "ec3", "dts", "thd",
    "mlp", "mp3", "aac", "ogg", "oga", "opus",
];

struct Job {
    input: PathBuf,
    output: PathBuf,
    /// Input path as shown in messages (relative to its named folder).
    name: String,
}

#[derive(Serialize)]
struct Outcome {
    input: PathBuf,
    output: PathBuf,
    /// `ok`, `skipped`, `failed` or `cancelled` (also: never started).
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Media duration in seconds.
    duration: Option<f64>,
    /// Processing time in seconds.
    seconds: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reports: Vec<PassReport>,
}

pub fn cmd_batch(a: BatchArgs, display: Display) -> Result<()> {
    a.run.check_strict()?;
    let jobs = plan_jobs(&a)?;
    if jobs.is_empty() {
        bail!("no media files found");
    }
    let threads = match a.jobs {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get() / 4),
        n => n,
    }
    .clamp(1, jobs.len());
    if a.dry_run {
        for j in &jobs {
            let note = if j.output.exists() && !a.overwrite {
                "  (exists, skip)"
            } else {
                ""
            };
            println!("{} -> {}{note}", j.input.display(), j.output.display());
        }
        println!("{} files, {threads} at a time", jobs.len());
        return Ok(());
    }
    std::fs::create_dir_all(&a.out_dir)
        .with_context(|| format!("cannot create {}", a.out_dir.display()))?;
    let params = a.run.ln.params();
    let enc = a.run.encode(None)?;
    let common = a.run.common()?;

    let t0 = Instant::now();
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let outcomes: Mutex<Vec<Option<Outcome>>> = Mutex::new((0..jobs.len()).map(|_| None).collect());
    let status = Arc::new(Status::new(display, jobs.len(), threads));
    std::thread::scope(|s| {
        for slot in 0..threads {
            let (jobs, next, done, outcomes, status) = (&jobs, &next, &done, &outcomes, &status);
            let (params, enc, common, run) = (&params, &enc, &common, &a.run);
            s.spawn(move || {
                while !common.cancel.is_cancelled() {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else { break };
                    let o = if job.output.exists() && !a.overwrite {
                        Outcome::untouched(job, "skipped")
                    } else {
                        let progress = status.progress(slot, i, job);
                        crate::set_log_context(Some(job.name.clone()));
                        let o = process(job, params, run.passes, enc, common, progress.as_deref());
                        crate::set_log_context(None);
                        o
                    };
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    status.finished(slot, i, n, &job.name, &o);
                    outcomes.lock().unwrap()[i] = Some(o);
                }
            });
        }
    });
    status.clear();
    let outcomes: Vec<Outcome> = outcomes
        .into_inner()
        .unwrap()
        .into_iter()
        .zip(&jobs)
        .map(|(o, job)| o.unwrap_or_else(|| Outcome::untouched(job, "cancelled")))
        .collect();
    let wall = t0.elapsed().as_secs_f64();
    let count = |st: &str| outcomes.iter().filter(|o| o.status == st).count();
    let (ok, skipped, failed) = (count("ok"), count("skipped"), count("failed"));
    let cancelled = count("cancelled");
    let media: f64 = outcomes
        .iter()
        .filter(|o| o.status == "ok")
        .filter_map(|o| o.duration)
        .sum();
    if a.json {
        let j = serde_json::json!({
            "backend": common.backend, "params": params, "passes": a.run.passes,
            "tracks": common.tracks, "jobs": threads, "seconds": wall, "media_seconds": media,
            "ok": ok, "skipped": skipped, "failed": failed, "cancelled": cancelled,
            "files": outcomes,
        });
        println!("{}", serde_json::to_string_pretty(&j)?);
    } else {
        let speed = if wall > 0.0 && media > 0.0 {
            format!(" ({:.1}x realtime)", media / wall)
        } else {
            String::new()
        };
        let rest = match cancelled {
            0 => String::new(),
            n => format!(", {n} cancelled"),
        };
        println!(
            "batch: {ok} normalized, {skipped} skipped, {failed} failed{rest}; {} of media in {}{speed}, {threads} at a time",
            fmt_time(media),
            fmt_time(wall)
        );
    }
    if cancelled > 0 {
        return Err(fastloud::Error::Cancelled.into());
    }
    if failed > 0 {
        bail!("{failed} of {} files failed", outcomes.len());
    }
    Ok(())
}

impl Outcome {
    /// Of a file that was not processed.
    fn untouched(job: &Job, status: &'static str) -> Self {
        Outcome {
            input: job.input.clone(),
            output: job.output.clone(),
            status,
            error: None,
            duration: None,
            seconds: 0.0,
            reports: Vec::new(),
        }
    }
}

fn process(
    job: &Job,
    params: &fastloud::LoudnormParams,
    passes: u32,
    enc: &EncodeOptions,
    common: &CommonOptions,
    progress: Option<&pipeline::ProgressFn>,
) -> Outcome {
    let t0 = Instant::now();
    let duration = fastloud::probe::probe(&job.input)
        .ok()
        .and_then(|m| m.duration);
    let r = std::fs::create_dir_all(job.output.parent().unwrap_or(Path::new(".")))
        .context("cannot create the output folder")
        .and_then(|()| {
            pipeline::normalize(
                &job.input,
                &job.output,
                params,
                passes,
                enc,
                common,
                progress,
            )
            .map_err(anyhow::Error::from)
        });
    let (status, error, reports) = match r {
        Ok(reports) => ("ok", None, reports),
        Err(e) if crate::is_cancelled(&e) => ("cancelled", None, Vec::new()),
        Err(e) => ("failed", Some(format!("{e:#}")), Vec::new()),
    };
    Outcome {
        input: job.input.clone(),
        output: job.output.clone(),
        status,
        error,
        duration,
        seconds: t0.elapsed().as_secs_f64(),
        reports,
    }
}

fn is_media(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| MEDIA_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

fn is_hidden(p: &Path) -> bool {
    p.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
}

/// Media files below `dir`, sorted, as paths relative to `dir`.
fn scan(
    dir: &Path,
    rel: &Path,
    recursive: bool,
    skip: &Path,
    out: &mut Vec<PathBuf>,
) -> Result<()> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir.join(rel))
        .with_context(|| format!("cannot read {}", dir.join(rel).display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for p in entries {
        if is_hidden(&p) {
            continue;
        }
        let Some(name) = p.file_name() else { continue };
        let sub = rel.join(name);
        let meta = std::fs::symlink_metadata(&p)?;
        if meta.is_dir() {
            // Never descend into the output folder (it may sit inside an input folder).
            if recursive && !same_file(&p, skip) {
                scan(dir, &sub, recursive, skip, out)?;
            }
        } else if is_media(&p) && p.is_file() {
            out.push(sub);
        }
    }
    Ok(())
}

use fastloud::pipeline::{file_identity, same_file};

fn output_name(rel: &Path, suffix: &str, ext: Option<&str>) -> PathBuf {
    let stem = rel
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = ext
        .map(|e| e.trim_start_matches('.').to_string())
        .or_else(|| rel.extension().map(|e| e.to_string_lossy().into_owned()));
    let name = match ext {
        Some(e) => format!("{stem}{suffix}.{e}"),
        None => format!("{stem}{suffix}"),
    };
    rel.with_file_name(name)
}

fn plan_jobs(a: &BatchArgs) -> Result<Vec<Job>> {
    let mut jobs = Vec::new();
    for input in &a.inputs {
        let meta =
            std::fs::metadata(input).with_context(|| format!("cannot open {}", input.display()))?;
        let mut rels = Vec::new();
        let base = if meta.is_dir() {
            scan(input, Path::new(""), a.recursive, &a.out_dir, &mut rels)?;
            input.clone()
        } else {
            let name = input.file_name().context("input without a file name")?;
            rels.push(PathBuf::from(name));
            input.parent().map_or_else(PathBuf::new, Path::to_path_buf)
        };
        for rel in rels {
            jobs.push(Job {
                input: base.join(&rel),
                output: a
                    .out_dir
                    .join(output_name(&rel, &a.suffix, a.ext.as_deref())),
                name: rel.display().to_string(),
            });
        }
    }
    // Two inputs must not end up in the same output, and no output may
    // replace an input (FastLoud never overwrites its source files): an
    // existing output is compared by identity (links and hard links too), a
    // new one by its path.
    let mut seen: HashMap<PathBuf, &Path> = HashMap::new();
    let inputs: HashSet<FileIdentity> = jobs
        .iter()
        .filter_map(|j| file_identity(&j.input))
        .collect();
    let input_paths: HashSet<PathBuf> = jobs
        .iter()
        .filter_map(|j| j.input.canonicalize().ok())
        .collect();
    for j in &jobs {
        let out = absolute(&j.output);
        if input_paths.contains(&out)
            || file_identity(&j.output).is_some_and(|o| inputs.contains(&o))
        {
            bail!(
                "{} would overwrite an input file (choose another --out-dir or a --suffix)",
                j.output.display()
            );
        }
        // Windows does not distinguish upper and lower case in names
        let key = if cfg!(windows) {
            PathBuf::from(out.to_string_lossy().to_lowercase())
        } else {
            out
        };
        if let Some(prev) = seen.insert(key, &j.input) {
            bail!(
                "{} and {} would both be written to {}",
                prev.display(),
                j.input.display(),
                j.output.display()
            );
        }
    }
    Ok(jobs)
}

/// `p` as an absolute path with its folder resolved (the file may not exist yet).
fn absolute(p: &Path) -> PathBuf {
    let dir = p
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = dir.canonicalize().unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|c| c.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    });
    dir.join(p.file_name().unwrap_or_default())
}

/// The line of `--progress json` for a file that is dealt with.
#[derive(Serialize)]
struct FileLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    input: &'a str,
    output: &'a str,
    file: usize,
    files: usize,
    /// Files dealt with so far, this one included.
    finished: usize,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    seconds: f64,
}

/// Terminal output of a batch run: one result line per file, plus a live
/// progress line (the usual one for a single job, a compact one otherwise).
struct Status {
    display: Display,
    total: usize,
    threads: usize,
    /// Per running job: file name and fraction done.
    slots: Mutex<Vec<Option<(String, f64)>>>,
}

impl Status {
    fn new(display: Display, total: usize, threads: usize) -> Self {
        Status {
            display,
            total,
            threads,
            slots: Mutex::new(vec![None; threads]),
        }
    }

    /// Progress of job number `index` (from 0).
    fn progress(self: &Arc<Self>, slot: usize, index: usize, job: &Job) -> Option<ProgressFn> {
        match self.display {
            Display::None => return None,
            Display::Json => return Some(json_progress(&job.input, Some((index + 1, self.total)))),
            Display::Text if self.threads == 1 => {
                return Some(progress_printer(format!("{} ", job.name)));
            }
            Display::Text => {}
        }
        self.slots.lock().unwrap()[slot] = Some((job.name.clone(), 0.0));
        let this = Arc::clone(self);
        Some(Box::new(move |p: &Progress| {
            let mut slots = this.slots.lock().unwrap();
            if let Some(s) = slots[slot].as_mut() {
                s.1 = p.fraction;
            }
            this.draw(&slots);
        }))
    }

    fn draw(&self, slots: &[Option<(String, f64)>]) {
        let parts: Vec<String> = slots
            .iter()
            .flatten()
            .map(|(n, f)| format!("{} {:3.0}%", short(n, 28), 100.0 * f))
            .collect();
        eprint!("\r\x1b[2K[batch] {}", parts.join("  |  "));
        let _ = std::io::stderr().flush();
    }

    /// Job number `index` (from 0) ended as the `n`th one.
    fn finished(&self, slot: usize, index: usize, n: usize, name: &str, o: &Outcome) {
        if self.display == Display::Json {
            return json_line(&FileLine {
                kind: "file",
                input: &o.input.to_string_lossy(),
                output: &o.output.to_string_lossy(),
                file: index + 1,
                files: self.total,
                finished: n,
                status: o.status,
                error: o.error.as_deref(),
                seconds: o.seconds,
            });
        }
        let mut slots = self.slots.lock().unwrap();
        slots[slot] = None;
        let what = match o.status {
            "ok" => {
                let speed = o
                    .duration
                    .filter(|_| o.seconds > 0.0)
                    .map(|d| format!(", {:.1}x realtime", d / o.seconds))
                    .unwrap_or_default();
                format!("ok    {name}  ({:.1} s{speed})", o.seconds)
            }
            "skipped" => format!("skip  {name}  (output exists)"),
            "cancelled" => format!("stop  {name}  (cancelled)"),
            _ => format!(
                "FAIL  {name}: {}",
                o.error.as_deref().unwrap_or("unknown error")
            ),
        };
        // Result lines go to stderr with the progress so stdout stays clean for --json.
        let live = self.display == Display::Text;
        let erase = if live { "\r\x1b[2K" } else { "" };
        eprintln!(
            "{erase}[{n:>w$}/{}] {what}",
            self.total,
            w = self.total.to_string().len()
        );
        if live && self.threads > 1 && slots.iter().any(Option::is_some) {
            self.draw(&slots);
        }
    }

    fn clear(&self) {
        if self.display == Display::Text && self.threads > 1 {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }
}

fn short(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        let tail: String = s.chars().skip(n - (max - 1)).collect();
        format!("…{tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let p = Path::new("Season 1/ep01.mkv");
        assert_eq!(output_name(p, "", None), Path::new("Season 1/ep01.mkv"));
        assert_eq!(
            output_name(p, "-night", Some(".mka")),
            Path::new("Season 1/ep01-night.mka")
        );
        assert!(is_media(Path::new("a.MKV")));
        assert!(!is_media(Path::new("a.srt")));
        assert_eq!(short("abcdef", 4), "…def");
    }
}
