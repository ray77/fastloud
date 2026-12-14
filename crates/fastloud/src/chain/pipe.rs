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

use crate::av::{Frame, Recv};
use crate::error::{Error, Result, invalid};
use crate::stats::LoudnormStats;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError, channel, sync_channel};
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
}

enum Tx {
    Bounded(SyncSender<Msg>),
    Unbounded(Sender<Msg>),
}

impl Tx {
    /// `false` if the receiving side is gone.
    fn send(&self, m: Msg) -> bool {
        match self {
            Tx::Bounded(t) => t.send(m).is_ok(),
            Tx::Unbounded(t) => t.send(m).is_ok(),
        }
    }
}

fn run_stage(mut st: Box<dyn Stage>, rx: Receiver<Msg>, tx: Tx) -> Option<LoudnormStats> {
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
        let mut next_in = Some(first_rx);
        let mut final_rx = None;
        for (i, st) in stages.into_iter().enumerate() {
            let rx = next_in.take().expect("stage input");
            let tx = if i + 1 == n {
                let (t, r) = channel::<Msg>();
                final_rx = Some(r);
                Tx::Unbounded(t)
            } else {
                let (t, r) = sync_channel::<Msg>(QUEUE);
                next_in = Some(r);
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
