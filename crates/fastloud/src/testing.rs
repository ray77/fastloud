// SPDX-License-Identifier: LGPL-2.1-or-later
//! Helpers of the unit tests.

use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

/// Runs `f` on its own thread and fails if it takes more than `minutes`, which
/// should be far more than any computer needs: a deadlock then is a failed
/// test instead of a test run that never ends.
pub fn within<T: Send + 'static>(
    minutes: u64,
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = channel();
    let thread = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(60 * minutes)) {
        Ok(v) => v,
        Err(RecvTimeoutError::Timeout) => panic!("{what}: not done after {minutes} min"),
        // `f` panicked: its message is out, this passes the panic on
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(thread.join().expect_err("no result"))
        }
    }
}
