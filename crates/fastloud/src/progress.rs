// SPDX-License-Identifier: LGPL-2.1-or-later
//! Progress reports: what the callback of a run gets, and how the overall
//! fraction is computed.
//!
//! A call such as [`normalize`](crate::normalize) consists of runs over the
//! input: one per pass, and in sequential track mode one per pass and track.
//! Every run has an equal share of the overall fraction (both passes take
//! about the same time). Within a run the fraction follows the end of the
//! pipeline, not the demuxer: the demuxer's position minus the audio that is
//! still between the demuxer and the last stage (loudnorm alone looks 3 s
//! ahead, its input meter holds up to another 3 s).

use fastloud_ffi as ff;
use serde::Serialize;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

/// Least time between two reports while a run is working.
pub(crate) const REPORT_EVERY: Duration = Duration::from_millis(200);

/// Share of the overall fraction that the runs cover. The rest is added when
/// the output file is complete under its final name.
const RUNS_SHARE: f64 = 0.99;

/// What the current run is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Phase {
    /// The input is being read.
    #[default]
    Processing,
    /// The input of this run is read to its end; decoder, loudnorm, encoder
    /// and muxer work off what is still buffered.
    Finishing,
    /// Everything is complete, the output file has its final name. Reported
    /// once, last, and only on success; `fraction` is 1.
    Done,
}

/// One report to a [`ProgressFn`]. (`Default` is for tests of programs that
/// show it: everything is 0.)
#[derive(Clone, Copy, Debug, Default, Serialize)]
#[non_exhaustive]
pub struct Progress {
    /// Progress of the whole call over all passes and tracks, 0 to 1. Never
    /// goes backwards, and reaches 1 only with [`Phase::Done`]. For an input
    /// of unknown duration it moves only from run to run.
    pub fraction: f64,
    /// What the current run is doing.
    pub phase: Phase,
    /// Current pass (1-based): with 2 passes, 1 analyzes and 2 normalizes.
    pub pass: u32,
    /// Number of passes.
    pub passes: u32,
    /// Audio stream run (1-based) of `tracks` in sequential mode; 1 of 1 otherwise.
    pub track: u32,
    /// Number of audio streams processed one after the other.
    pub tracks: u32,
    /// Media position reached by the demuxer in this run, seconds.
    pub position: f64,
    /// Media duration, seconds, if known.
    pub duration: Option<f64>,
    /// Seconds since this run (pass and track) started.
    pub elapsed: f64,
}

/// Progress callback. It is called on the thread that called into the
/// library, at most every 200 ms while a run is working and once at the end
/// of each run, and the pipeline's demuxer waits for it: return quickly.
pub type ProgressFn = dyn Fn(&Progress) + Sync;

/// What the runs of one call share.
#[derive(Default)]
pub(crate) struct Overall {
    /// Highest fraction reported so far.
    fraction: Cell<f64>,
    last: Cell<Option<Progress>>,
}

/// Progress callback of one run with the numbers it reports.
#[derive(Clone, Copy)]
pub(crate) struct Prog<'a> {
    f: &'a ProgressFn,
    overall: &'a Overall,
    pass: u32,
    passes: u32,
    track: u32,
    tracks: u32,
}

impl<'a> Prog<'a> {
    pub fn new(p: Option<(&'a ProgressFn, u32, u32)>, overall: &'a Overall) -> Option<Self> {
        p.map(|(f, pass, passes)| Prog {
            f,
            overall,
            pass,
            passes,
            track: 1,
            tracks: 1,
        })
    }

    pub fn track(self, track: u32, tracks: u32) -> Self {
        Prog {
            track,
            tracks,
            ..self
        }
    }

    /// Reports completion if this was the last pass.
    pub fn done(&self) {
        if self.pass < self.passes {
            return;
        }
        if let Some(last) = self.overall.last.get() {
            self.overall.fraction.set(1.0);
            (self.f)(&Progress {
                fraction: 1.0,
                phase: Phase::Done,
                ..last
            });
        }
    }

    /// Starts a run over an input of this duration that feeds one audio
    /// worker per clock.
    pub fn run(self, duration: Option<f64>, clocks: Vec<Clock>) -> RunProgress<'a> {
        let passes = f64::from(self.passes.max(1));
        let tracks = f64::from(self.tracks.max(1));
        let share = RUNS_SHARE / passes / tracks;
        let nth = f64::from(self.pass.max(1) - 1) * tracks + f64::from(self.track.max(1) - 1);
        // A run that repeats a failed one (D12) starts where that one
        // stopped: the rest of the share stretches over the whole rerun.
        let from = self.overall.fraction.get().max(share * nth);
        let now = Instant::now();
        RunProgress {
            prog: self,
            duration,
            from,
            to: from.max(share * (nth + 1.0)),
            start: now,
            last_report: now,
            position: 0.0,
            streams: clocks
                .into_iter()
                .map(|clock| Stream { clock, sent: None })
                .collect(),
            phase: Phase::Processing,
        }
    }
}

/// How far the last stage of one audio stream got, in media time. Set by that
/// stage, read by the reporting thread.
#[derive(Clone, Debug)]
pub(crate) struct Clock(Arc<AtomicI64>);

impl Default for Clock {
    fn default() -> Self {
        Clock(Arc::new(AtomicI64::new(i64::MIN)))
    }
}

impl Clock {
    /// `ts + duration` in `tb` is done. Ignores unknown time stamps.
    pub fn set(&self, ts: i64, duration: i64, tb: ff::AVRational) {
        if ts != ff::AV_NOPTS_VALUE {
            let us = (ts + duration.max(0)) as f64 * ff::av_q2d(tb) * 1e6;
            self.0.store(us as i64, Ordering::Relaxed);
        }
    }

    fn secs(&self) -> Option<f64> {
        let us = self.0.load(Ordering::Relaxed);
        (us != i64::MIN).then_some(us as f64 / 1e6)
    }
}

struct Stream {
    clock: Clock,
    /// Media time of the first and the last packet sent to the stream's worker.
    sent: Option<(f64, f64)>,
}

impl Stream {
    /// Seconds of audio sent to the worker that its last stage has not delivered.
    fn pending(&self) -> f64 {
        self.sent.map_or(0.0, |(first, last)| {
            (last - self.clock.secs().unwrap_or(first)).max(0.0)
        })
    }
}

/// Progress of one run, kept by the demuxer thread.
pub(crate) struct RunProgress<'a> {
    prog: Prog<'a>,
    duration: Option<f64>,
    /// Overall fraction at the start and at the end of this run.
    from: f64,
    to: f64,
    start: Instant,
    last_report: Instant,
    position: f64,
    streams: Vec<Stream>,
    phase: Phase,
}

impl RunProgress<'_> {
    /// The demuxer read a packet at media time `position` for `worker`
    /// (`None`: not for an audio worker).
    pub fn demuxed(&mut self, position: f64, worker: Option<usize>) {
        self.position = position;
        if let Some(w) = worker {
            let sent = &mut self.streams[w].sent;
            *sent = Some((sent.map_or(position, |(first, _)| first), position));
        }
    }

    /// Reports if the last report is old enough.
    pub fn tick(&mut self) {
        if self.last_report.elapsed() >= REPORT_EVERY {
            self.report();
        }
    }

    /// The input is read to its end.
    pub fn finishing(&mut self) {
        self.phase = Phase::Finishing;
        self.position = self.duration.unwrap_or(self.position);
        self.report();
    }

    /// The run is complete.
    pub fn end(mut self) {
        self.streams.clear();
        self.report_at(self.to);
    }

    pub fn report(&mut self) {
        let pending = self.streams.iter().map(Stream::pending).fold(0.0, f64::max);
        let within = self
            .duration
            .filter(|d| *d > 0.0)
            .map_or(0.0, |d| ((self.position - pending) / d).clamp(0.0, 1.0));
        self.report_at(self.from + (self.to - self.from) * within);
    }

    fn report_at(&mut self, fraction: f64) {
        self.last_report = Instant::now();
        let o = self.prog.overall;
        let fraction = fraction.max(o.fraction.get());
        let p = Progress {
            fraction,
            phase: self.phase,
            pass: self.prog.pass,
            passes: self.prog.passes,
            track: self.prog.track,
            tracks: self.prog.tracks,
            position: self.position,
            duration: self.duration,
            elapsed: self.start.elapsed().as_secs_f64(),
        };
        o.fraction.set(fraction);
        o.last.set(Some(p));
        (self.prog.f)(&p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const MS: ff::AVRational = ff::AVRational { num: 1, den: 1000 };

    /// Runs `body` with a callback that stores every report.
    fn collect(body: impl FnOnce(&ProgressFn, &Overall)) -> Vec<Progress> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        body(
            &move |p: &Progress| sink.lock().unwrap().push(*p),
            &Overall::default(),
        );
        seen.lock().unwrap().clone()
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn fraction_follows_the_last_stage() {
        let seen = collect(|f, o| {
            let clock = Clock::default();
            let mut r = Prog::new(Some((f, 1, 1)), o)
                .unwrap()
                .run(Some(100.0), vec![clock.clone()]);
            r.demuxed(10.0, Some(0));
            r.demuxed(30.0, Some(0));
            r.report(); // nothing delivered: 20 s pending
            clock.set(24_000, 1_000, MS);
            r.report(); // 5 s pending
            r.demuxed(60.0, None); // other streams go on
            r.report();
            r.finishing(); // 100 s read, 5 s pending
            clock.set(30_000, 0, MS);
            r.report();
            r.end();
            Prog::new(Some((f, 1, 1)), o).unwrap().done();
        });
        let want = [0.10, 0.25, 0.55, 0.95, 1.0, 1.0];
        for (p, w) in seen.iter().zip(want) {
            assert!(close(p.fraction, RUNS_SHARE * w), "{p:?}, expected {w}");
        }
        assert_eq!(seen.len(), 7);
        let phases: Vec<Phase> = seen.iter().map(|p| p.phase).collect();
        use Phase::*;
        assert_eq!(
            phases,
            [
                Processing, Processing, Processing, Finishing, Finishing, Finishing, Done
            ]
        );
        assert_eq!(seen[6].fraction, 1.0);
        assert_eq!(seen[6].position, 100.0);
    }

    #[test]
    fn runs_share_the_fraction_and_a_rerun_goes_on() {
        let seen = collect(|f, o| {
            let prog = |pass, track| Prog::new(Some((f, pass, 2)), o).unwrap().track(track, 2);
            for (pass, track) in [(1, 1), (1, 2), (2, 1)] {
                let r = prog(pass, track).run(Some(50.0), Vec::new());
                r.end();
                prog(1, 2).done(); // not the last pass: no report
            }
            let mut failed = prog(2, 2).run(Some(50.0), Vec::new());
            failed.demuxed(25.0, None);
            failed.report();
            let mut again = prog(2, 2).run(Some(50.0), Vec::new());
            again.report();
            again.demuxed(25.0, None);
            again.report();
            again.demuxed(20.0, None); // a time stamp that goes back
            again.report();
            again.end();
        });
        let want = [0.25, 0.5, 0.75, 0.875, 0.875, 0.9375, 0.9375, 1.0];
        assert_eq!(seen.len(), want.len());
        for (p, w) in seen.iter().zip(want) {
            assert!(close(p.fraction, RUNS_SHARE * w), "{p:?}, expected {w}");
        }
    }

    #[test]
    fn unknown_duration_moves_from_run_to_run() {
        let seen = collect(|f, o| {
            for pass in [1, 2] {
                let mut r = Prog::new(Some((f, pass, 2)), o)
                    .unwrap()
                    .run(None, Vec::new());
                r.demuxed(7.0, None);
                r.report();
                r.finishing();
                r.end();
            }
        });
        let f: Vec<f64> = seen.iter().map(|p| p.fraction / RUNS_SHARE).collect();
        assert_eq!(f, [0.0, 0.0, 0.5, 0.5, 0.5, 1.0]);
        assert_eq!(seen[1].position, 7.0);
    }
}
