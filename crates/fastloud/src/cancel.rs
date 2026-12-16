// SPDX-License-Identifier: LGPL-2.1-or-later
//! Cancelling a run from another thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Stops a run from any thread. Clones share one state: put a clone into
/// [`CommonOptions::cancel`](crate::CommonOptions::cancel), keep another one
/// and call [`cancel`](CancelToken::cancel) on it.
///
/// The run then stops all its threads, removes its temporary files, leaves an
/// existing output file as it was and returns [`Error::Cancelled`]. The token
/// stays cancelled; take a new one for the next run.
///
/// [`Error::Cancelled`]: crate::Error::Cancelled
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// A token that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks every run that holds a clone of this token to stop. Returns at
    /// once; the run returns as soon as its threads have ended.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether [`cancel`](Self::cancel) was called on any clone.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// `Err(Error::Cancelled)` once the token is cancelled.
    pub(crate) fn check(&self) -> crate::Result<()> {
        if self.is_cancelled() {
            return Err(crate::Error::Cancelled);
        }
        Ok(())
    }

    /// The flag itself, for libav*'s interrupt callback; valid while a clone
    /// of the token exists.
    pub(crate) fn as_ptr(&self) -> *const AtomicBool {
        Arc::as_ptr(&self.0)
    }
}
