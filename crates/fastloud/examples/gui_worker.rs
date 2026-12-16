// SPDX-License-Identifier: LGPL-2.1-or-later
//! How a GUI runs FastLoud: the work on its own thread, progress and the
//! result over a channel, cancelling at any time.
//!
//! ```text
//! cargo run --release -p fastloud --example gui_worker -- IN.mkv OUT.mkv [CANCEL_AFTER_SECONDS]
//! ```
//!
//! The terminal plays the window here: `main` is the event loop, [`Job`] is
//! what a GUI would keep in its state.

use fastloud::{
    Backend, CancelToken, CommonOptions, EncodeOptions, Error, LoudnormParams, PassReport, Phase,
    Progress,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What the worker thread tells the window.
enum Event {
    Progress(Progress),
    /// The last event, also for a failed or cancelled run.
    Ended(Result<Vec<PassReport>, Error>),
}

/// A running normalization.
struct Job {
    events: Receiver<Event>,
    cancel: CancelToken,
    thread: JoinHandle<()>,
    started: Instant,
}

impl Job {
    fn start(input: PathBuf, output: PathBuf) -> Job {
        let (tx, events) = channel();
        let cancel = CancelToken::new();
        let common = CommonOptions {
            // The default backend is FFmpeg's own loudnorm, which is slow.
            backend: Backend::auto(),
            cancel: cancel.clone(),
            ..Default::default()
        };
        let params = LoudnormParams {
            target_i: -16.0,
            target_lra: 11.0,
            target_tp: -1.5,
            ..Default::default()
        };
        let thread = std::thread::spawn(move || {
            let progress = tx.clone();
            let result = fastloud::normalize(
                &input,
                &output,
                &params,
                2,
                &EncodeOptions::default(),
                &common,
                // Runs on this thread, at most every 200 ms. A GUI would also
                // wake its event loop here. Nobody listening is no error.
                Some(&move |p: &Progress| {
                    let _ = progress.send(Event::Progress(*p));
                }),
            );
            let _ = tx.send(Event::Ended(result));
        });
        Job {
            events,
            cancel,
            thread,
            started: Instant::now(),
        }
    }
}

fn show(p: &Progress, since_start: Duration) {
    let label = match (p.phase, p.pass, p.passes) {
        (Phase::Done, ..) => "done",
        (Phase::Finishing, ..) if p.pass == p.passes => "finishing",
        (_, 1, 2) => "analyzing",
        _ => "normalizing",
    };
    // Every run has the same share of the fraction, so the rest takes about
    // as long per percent as what is done.
    let left = if p.fraction > 0.02 {
        let secs = since_start.as_secs_f64() * (1.0 - p.fraction) / p.fraction;
        format!("about {secs:.0} s left")
    } else {
        String::new()
    };
    println!(
        "{:5.1} %  {label:<11} track {}/{}  {left}",
        100.0 * p.fraction,
        p.track,
        p.tracks
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (input, output, cancel_after) = match args.as_slice() {
        [i, o] => (i, o, None),
        [i, o, s] => (i, o, s.parse().ok().map(Duration::from_secs_f64)),
        _ => {
            eprintln!("usage: gui_worker IN OUT [CANCEL_AFTER_SECONDS]");
            std::process::exit(2);
        }
    };
    // Cheap enough for a preview in the window (opens the file, decodes nothing).
    match fastloud::probe::probe(Path::new(input)) {
        Ok(info) => {
            for s in info.streams.iter().filter(|s| s.kind == "audio") {
                let layout = s.channel_layout.as_deref().unwrap_or("?");
                let language = s.language.as_deref().unwrap_or("und");
                println!(
                    "audio stream {}: {} {layout} [{language}]",
                    s.index, s.codec
                );
            }
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }

    let job = Job::start(input.into(), output.into());
    let result = loop {
        // A GUI would empty the channel with `try_recv` once per frame.
        match job.events.recv_timeout(Duration::from_millis(50)) {
            Ok(Event::Progress(p)) => show(&p, job.started.elapsed()),
            Ok(Event::Ended(r)) => break r,
            Err(_) => {}
        }
        // the "Cancel" button
        if cancel_after.is_some_and(|t| job.started.elapsed() >= t) {
            job.cancel.cancel();
        }
    };
    job.thread.join().expect("the worker thread panicked");

    match result {
        Ok(reports) => {
            for r in &reports {
                println!("pass {} ({}): {:.1} s", r.pass, r.kind, r.seconds);
            }
            for s in &reports.last().expect("one report per pass").streams {
                println!(
                    "a:{}: {} -> {} LUFS ({}), {}",
                    s.audio_index,
                    s.stats.input_i,
                    s.stats.output_i,
                    s.stats.normalization_type,
                    s.encoder.as_deref().unwrap_or("?")
                );
            }
        }
        Err(Error::Cancelled) => println!("cancelled; nothing was written to {output}"),
        Err(e) => {
            eprintln!("failed: {e}");
            std::process::exit(1);
        }
    }
}
