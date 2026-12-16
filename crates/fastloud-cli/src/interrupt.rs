// SPDX-License-Identifier: LGPL-2.1-or-later
//! Ctrl-C (and SIGTERM): the first one cancels the run with the library's
//! [`CancelToken`], so that temporary files are removed and an existing
//! output stays as it is. The second one ends the program at once (D28).

use fastloud::CancelToken;
use std::sync::OnceLock;

/// Exit code after Ctrl-C, as shells report it (128 + SIGINT).
pub const EXIT_CODE: u8 = 130;

static TOKEN: OnceLock<CancelToken> = OnceLock::new();

/// The token that Ctrl-C cancels. From the first call on, Ctrl-C no longer
/// ends the program by itself, so only commands that pass the token on to
/// the library may call this.
pub fn token() -> CancelToken {
    if TOKEN.get().is_none() {
        // The handler needs the token, so it must be there first.
        let _ = TOKEN.set(CancelToken::new());
        sys::install();
    }
    TOKEN.get().expect("set above").clone()
}

/// Cancels the run. `false` if that had been asked for before. Called in a
/// signal handler: nothing here may allocate or lock.
fn cancel() -> bool {
    match TOKEN.get() {
        Some(t) if !t.is_cancelled() => {
            t.cancel();
            true
        }
        _ => false,
    }
}

#[cfg(unix)]
mod sys {
    extern "C" fn on_signal(_: libc::c_int) {
        if !super::cancel() {
            // SAFETY: `_exit` is async-signal-safe, unlike `exit`.
            unsafe { libc::_exit(super::EXIT_CODE.into()) }
        }
    }

    pub fn install() {
        for signal in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: valid pointers to zeroed (i.e. valid) `sigaction`s, and
            // a handler that only touches atomics.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(signal, std::ptr::null(), &mut old);
                if old.sa_sigaction == libc::SIG_IGN {
                    // The caller wants it ignored: a shell script does that
                    // with SIGINT for what it starts in the background.
                    continue;
                }
                let mut new: libc::sigaction = std::mem::zeroed();
                let handler: extern "C" fn(libc::c_int) = on_signal;
                new.sa_sigaction = handler as libc::sighandler_t;
                new.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut new.sa_mask);
                libc::sigaction(signal, &new, std::ptr::null_mut());
            }
        }
    }
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    use windows_sys::core::BOOL;

    /// Runs on a thread that Windows starts for it.
    unsafe extern "system" fn on_event(event: u32) -> BOOL {
        if !matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            return 0; // not ours: Windows ends the program
        }
        if !super::cancel() {
            // SAFETY: no pointers. Not `exit`, which would wait for locks of
            // threads that are still working.
            unsafe { TerminateProcess(GetCurrentProcess(), super::EXIT_CODE.into()) };
        }
        1
    }

    pub fn install() {
        // SAFETY: the handler is a plain function that lives forever.
        unsafe { SetConsoleCtrlHandler(Some(on_event), 1) };
    }
}
