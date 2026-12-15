// SPDX-License-Identifier: LGPL-2.1-or-later
//! The threaded form of [`super::NativeChain`]: every stage that does real
//! work (up conversion, loudnorm, down conversion) runs in its own thread;
//! stages are connected by bounded channels that move the frames.
//!
//! * The caller's `push` sends into the first stage's queue, `pull` reads the
//!   final (unbounded) output queue. The last queue is unbounded on purpose:
//!   no stage ever waits for the caller, so a caller that pushes a lot before
//!   it pulls cannot deadlock (it gets the same unbounded output queue the
//!   serial chain has).
//! * Frames and errors travel in one ordered stream ([`Msg`]): an error of a
//!   stage reaches the caller after all frames that stage produced before it.
//! * End of stream is an in-band [`Msg::Eof`] that every stage forwards after
//!   flushing. Before EOF `pull` never blocks (`Again`); after `push(None)` it
//!   blocks until a frame, `Eof` or an error is available.
//! * Shutdown: closing the input queue stops the stages in order; a stage
//!   whose downstream queue is gone stops too. Threads are always joined
//!   (in `finish` and in `Drop`).
//! * A stage that releases its output in bursts (the deferred input meter
//!   releases about one 3 s ring cycle at a time) gets an output queue bounded
//!   by samples instead of frames ([`Stage::out_budget`]). With a queue of a
//!   few frames it would wait for the next stage after every burst and the two
//!   stages would take turns instead of running side by side.

use crate::av::{Frame, Recv};
use crate::error::{Error, Result, invalid};
use crate::stats::LoudnormStats;
use std::collections::VecDeque;
use std::sync::mpsc::{
    Receiver, RecvError, Sender, SyncSender, TryRecvError, channel, sync_channel,
};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;

/// Queue depth between two stages (frames).
const QUEUE: usize = 4;
/// Queue depth in front of the first stage.
const INPUT_QUEUE: usize = 16;

/// Wrapper to move a value that holds raw FFmpeg handles into one thread; the
/// value is used by exactly one thread at a time.
pub(super) struct SendBox<T>(pub T);
// SAFETY: see above; the wrapped libav* objects own all their memory and are
// not shared.
unsafe impl<T> Send for SendBox<T> {}

pub(super) enum Msg {
    Frame(Frame),
    Eof,
    Err(Error),
}

/// One processing step. `feed(Some(f))` processes a frame, `feed(None)` the
/// end of the stream; all frames that became ready are appended to `out`.
pub(super) trait Stage: Send {
    fn feed(&mut self, input: Option<Frame>, out: &mut Vec<Frame>) -> Result<()>;
    /// Called once when the stage's thread ends.
    fn finish(self: Box<Self>) -> Option<LoudnormStats> {
        None
    }
    /// Bound the output queue by this many samples (per channel) instead of
    /// [`QUEUE`] frames; a frame always fits into an empty queue.
    fn out_budget(&self) -> Option<usize> {
        None
    }
}

/// The samples queued between two stages, for [`Stage::out_budget`].
struct Budget {
    limit: usize,
    state: Mutex<Queued>,
    cv: Condvar,
}

#[derive(Default)]
struct Queued {
    samples: usize,
    /// The receiver is gone.
    closed: bool,
    /// Most samples ever queued (tests only).
    #[cfg(test)]
    peak: usize,
}

impl Budget {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Budget {
            limit,
            state: Mutex::new(Queued::default()),
            cv: Condvar::new(),
        })
    }

    /// Waits until `n` more samples fit; `false` if the receiver is gone.
    fn acquire(&self, n: usize) -> bool {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !g.closed && g.samples > 0 && g.samples + n > self.limit {
            g = self.cv.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
        if g.closed {
            return false;
        }
        g.samples += n;
        #[cfg(test)]
        {
            g.peak = g.peak.max(g.samples);
        }
        true
    }

    fn release(&self, n: usize) {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        g.samples -= n;
        drop(g);
        self.cv.notify_all();
    }

    fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.cv.notify_all();
    }
}

enum Tx {
    Bounded(SyncSender<Msg>),
    Unbounded(Sender<Msg>),
    Budget(Sender<Msg>, Arc<Budget>),
}

impl Tx {
    /// `false` if the receiving side is gone.
    fn send(&self, m: Msg) -> bool {
        match self {
            Tx::Bounded(t) => t.send(m).is_ok(),
            Tx::Unbounded(t) => t.send(m).is_ok(),
            Tx::Budget(t, b) => {
                if let Msg::Frame(f) = &m
                    && !b.acquire(f.nb_samples())
                {
                    return false;
                }
                t.send(m).is_ok()
            }
        }
    }
}

/// The receiving end of a stage's input queue.
struct Rx {
    rx: Receiver<Msg>,
    budget: Option<Arc<Budget>>,
}

impl Rx {
    fn recv(&self) -> std::result::Result<Msg, RecvError> {
        let m = self.rx.recv()?;
        if let (Some(b), Msg::Frame(f)) = (&self.budget, &m) {
            b.release(f.nb_samples());
        }
        Ok(m)
    }
}

impl Drop for Rx {
    fn drop(&mut self) {
        // a sender waiting for room must not wait forever
        if let Some(b) = &self.budget {
            b.close();
        }
    }
}

fn run_stage(mut st: Box<dyn Stage>, rx: Rx, tx: Tx) -> Option<LoudnormStats> {
    let mut out = Vec::new();
    loop {
        let (input, eof) = match rx.recv() {
            Ok(Msg::Frame(f)) => (Some(f), false),
            Ok(Msg::Eof) => (None, true),
            Ok(Msg::Err(e)) => {
                tx.send(Msg::Err(e));
                return None;
            }
            // The producer closed the queue without EOF (early shutdown).
            Err(_) => break,
        };
        let r = st.feed(input, &mut out);
        for f in out.drain(..) {
            if !tx.send(Msg::Frame(f)) {
                return st.finish();
            }
        }
        if let Err(e) = r {
            tx.send(Msg::Err(e));
            return None;
        }
        if eof {
            tx.send(Msg::Eof);
            break;
        }
    }
    st.finish()
}

pub(super) struct Pipe {
    tx: Option<SyncSender<Msg>>,
    rx: Option<Receiver<Msg>>,
    handles: Vec<JoinHandle<Option<LoudnormStats>>>,
    /// Messages taken off the output queue while looking for an error.
    backlog: VecDeque<Msg>,
    eof_pushed: bool,
    eof_seen: bool,
    failed: bool,
}

impl Pipe {
    /// Starts one thread per stage (at least one stage).
    pub(super) fn new(stages: Vec<Box<dyn Stage>>) -> Result<Self> {
        assert!(!stages.is_empty());
        let n = stages.len();
        let (in_tx, first_rx) = sync_channel::<Msg>(INPUT_QUEUE);
        let mut handles = Vec::with_capacity(n);
        let mut next_in = Some(Rx {
            rx: first_rx,
            budget: None,
        });
        let mut final_rx = None;
        for (i, st) in stages.into_iter().enumerate() {
            let rx = next_in.take().expect("stage input");
            let tx = if i + 1 == n {
                let (t, r) = channel::<Msg>();
                final_rx = Some(r);
                Tx::Unbounded(t)
            } else if let Some(limit) = st.out_budget() {
                let (t, r) = channel::<Msg>();
                let b = Budget::new(limit);
                next_in = Some(Rx {
                    rx: r,
                    budget: Some(b.clone()),
                });
                Tx::Budget(t, b)
            } else {
                let (t, r) = sync_channel::<Msg>(QUEUE);
                next_in = Some(Rx {
                    rx: r,
                    budget: None,
                });
                Tx::Bounded(t)
            };
            let h = std::thread::Builder::new()
                .name(format!("fl-stage-{i}"))
                .spawn(move || run_stage(st, rx, tx));
            match h {
                Ok(h) => handles.push(h),
                Err(e) => {
                    // Dropping in_tx stops the started threads in order.
                    drop(in_tx);
                    drop(final_rx);
                    for h in handles {
                        let _ = h.join();
                    }
                    return Err(Error::Io(e));
                }
            }
        }
        Ok(Pipe {
            tx: Some(in_tx),
            rx: final_rx,
            handles,
            backlog: VecDeque::new(),
            eof_pushed: false,
            eof_seen: false,
            failed: false,
        })
    }

    /// Feeds a frame (takes its data), or signals EOF with `None`.
    pub(super) fn push(&mut self, frame: Option<&mut Frame>) -> Result<()> {
        if self.eof_pushed {
            return invalid("native chain: input after EOF");
        }
        if self.failed {
            return invalid("native chain: a stage failed");
        }
        let msg = match frame {
            Some(f) => Msg::Frame(f.take()),
            None => {
                self.eof_pushed = true;
                Msg::Eof
            }
        };
        let sent = self.tx.as_ref().is_some_and(|t| t.send(msg).is_ok());
        if sent {
            return Ok(());
        }
        // The first stage is gone: it stopped after an error (or panicked).
        // The error is in the output stream, behind the frames before it.
        self.failed = true;
        let rx = self.rx.as_ref().expect("output queue");
        loop {
            match rx.recv() {
                Ok(Msg::Err(e)) => return Err(e),
                Ok(m) => self.backlog.push_back(m),
                Err(_) => return Err(Error::Panic),
            }
        }
    }

    pub(super) fn pull(&mut self, frame: &mut Frame) -> Result<Recv> {
        if self.eof_seen {
            return Ok(Recv::Eof);
        }
        let msg = if let Some(m) = self.backlog.pop_front() {
            m
        } else if self.eof_pushed {
            match self.rx.as_ref().expect("output queue").recv() {
                Ok(m) => m,
                Err(_) => return self.died(),
            }
        } else {
            match self.rx.as_ref().expect("output queue").try_recv() {
                Ok(m) => m,
                Err(TryRecvError::Empty) => return Ok(Recv::Again),
                Err(TryRecvError::Disconnected) => return self.died(),
            }
        };
        match msg {
            Msg::Frame(f) => {
                *frame = f;
                Ok(Recv::Got)
            }
            Msg::Eof => {
                self.eof_seen = true;
                Ok(Recv::Eof)
            }
            Msg::Err(e) => {
                self.failed = true;
                self.eof_seen = true;
                Err(e)
            }
        }
    }

    /// The output queue closed without EOF or error: a stage panicked.
    fn died(&mut self) -> Result<Recv> {
        self.failed = true;
        self.eof_seen = true;
        Err(Error::Panic)
    }

    /// Joins the threads; the first statistics a stage returned.
    pub(super) fn finish(mut self) -> Result<Option<LoudnormStats>> {
        // Without EOF the stages are told to stop; with EOF they run to the
        // end on their own (the output queue never blocks them).
        drop(self.tx.take());
        if !self.eof_pushed {
            drop(self.rx.take());
        }
        let mut stats = None;
        let mut panicked = false;
        for h in std::mem::take(&mut self.handles) {
            match h.join() {
                Ok(s) => stats = stats.or(s),
                Err(_) => panicked = true,
            }
        }
        if panicked {
            return Err(Error::Panic);
        }
        Ok(stats)
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        drop(self.tx.take());
        drop(self.rx.take());
        for h in std::mem::take(&mut self.handles) {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame without data: only `nb_samples` and `pts` are set.
    fn frame(n: usize, pts: i64) -> Frame {
        let mut f = Frame::new();
        unsafe {
            (*f.as_mut_ptr()).nb_samples = n as i32;
            (*f.as_mut_ptr()).pts = pts;
        }
        f
    }

    /// Holds its input and releases it in bursts of `every` frames (like the
    /// deferred input meter); reports the samples it had to wait for.
    struct Burst {
        held: Vec<Frame>,
        every: usize,
        budget: Option<usize>,
    }

    impl Stage for Burst {
        fn feed(&mut self, input: Option<Frame>, out: &mut Vec<Frame>) -> Result<()> {
            let eof = input.is_none();
            self.held.extend(input);
            if eof || self.held.len() >= self.every {
                out.append(&mut self.held);
            }
            Ok(())
        }
        fn out_budget(&self) -> Option<usize> {
            self.budget
        }
    }

    /// Passes each frame on after a pause (a slower next stage).
    struct Slow;

    impl Stage for Slow {
        fn feed(&mut self, input: Option<Frame>, out: &mut Vec<Frame>) -> Result<()> {
            std::thread::sleep(std::time::Duration::from_millis(2));
            out.extend(input);
            Ok(())
        }
    }

    fn run(budget: Option<usize>, sizes: &[usize], every: usize) -> Vec<i64> {
        let stages: Vec<Box<dyn Stage>> = vec![
            Box::new(Burst {
                held: Vec::new(),
                every,
                budget,
            }),
            Box::new(Burst {
                held: Vec::new(),
                every: 1,
                budget: None,
            }),
        ];
        let mut p = Pipe::new(stages).unwrap();
        let mut got = Vec::new();
        let mut f = Frame::new();
        for (i, &n) in sizes.iter().enumerate() {
            p.push(Some(&mut frame(n, i as i64))).unwrap();
            while let Recv::Got = p.pull(&mut f).unwrap() {
                got.push(f.pts());
            }
        }
        p.push(None).unwrap();
        loop {
            match p.pull(&mut f).unwrap() {
                Recv::Got => got.push(f.pts()),
                Recv::Eof => break,
                Recv::Again => unreachable!(),
            }
        }
        p.finish().unwrap();
        got
    }

    /// Bursts through a budget queue to a slow consumer: the queue never holds
    /// more than the budget, except for one frame that alone exceeds it.
    fn peak(limit: usize, sizes: &[usize], burst: usize) -> usize {
        let b = Budget::new(limit);
        let (t, r) = channel::<Msg>();
        let tx = Tx::Budget(t, b.clone());
        let rx = Rx {
            rx: r,
            budget: Some(b.clone()),
        };
        let n = sizes.len();
        let consumer = std::thread::spawn(move || {
            let mut pts = Vec::new();
            while let Ok(Msg::Frame(f)) = rx.recv() {
                std::thread::sleep(std::time::Duration::from_micros(100));
                pts.push(f.pts());
            }
            pts
        });
        for c in sizes.chunks(burst) {
            for (i, &k) in c.iter().enumerate() {
                assert!(tx.send(Msg::Frame(frame(k, i as i64))));
            }
        }
        drop(tx);
        assert_eq!(consumer.join().unwrap().len(), n);
        b.state.lock().unwrap().peak
    }

    #[test]
    fn budget_queue_keeps_order_and_bound() {
        let sizes: Vec<usize> = (0..300).map(|i| 50 + (i * 37) % 200).collect();
        let want: Vec<i64> = (0..300).collect();
        for every in [1, 7, 40, 299] {
            assert_eq!(run(None, &sizes, every), want, "frames, every {every}");
            assert_eq!(
                run(Some(1000), &sizes, every),
                want,
                "budget, every {every}"
            );
        }
        // a frame larger than the whole budget still passes an empty queue
        let big = [5000, 10, 5000, 7000, 3];
        assert_eq!(run(Some(1000), &big, 2), vec![0, 1, 2, 3, 4]);

        let p = peak(1000, &sizes, 40);
        assert!(p <= 1000 && p > 500, "peak {p}");
        assert_eq!(peak(1000, &big, 5), 7000);
    }

    #[test]
    fn budget_sender_stops_when_receiver_is_gone() {
        let b = Budget::new(10);
        assert!(b.acquire(8));
        let b2 = b.clone();
        let h = std::thread::spawn(move || b2.acquire(8));
        std::thread::sleep(std::time::Duration::from_millis(20));
        b.close();
        assert!(!h.join().unwrap());
    }

    #[test]
    fn dropping_the_pipe_while_a_burst_waits_for_room() {
        let stages: Vec<Box<dyn Stage>> = vec![
            Box::new(Burst {
                held: Vec::new(),
                every: 50,
                budget: Some(100),
            }),
            Box::new(Slow),
        ];
        let mut p = Pipe::new(stages).unwrap();
        for i in 0..60 {
            p.push(Some(&mut frame(30, i))).unwrap();
        }
        // The burst waits for room while the slow stage still works; the
        // slow stage stops at its next output (the caller is gone) and must
        // wake the burst. Joins all threads; must not hang.
        drop(p);
    }
}
