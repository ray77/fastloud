// SPDX-License-Identifier: LGPL-2.1-or-later
//! Error type shared by the whole crate.

use fastloud_ffi as ff;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};

/// Why a call failed. The text (`Display`) is meant for people.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A call into FFmpeg's libraries failed, e.g. because the file cannot be
    /// opened or its content is damaged.
    #[error("{what}: {msg} (code {code})")]
    Av {
        /// What was being done, usually with the file's name.
        what: String,
        /// FFmpeg's error code (`AVERROR`).
        code: i32,
        /// FFmpeg's text for this code.
        msg: String,
    },
    /// The input or the options do not work (parameter out of range, no audio
    /// stream, codec the container cannot hold, ...).
    #[error("{0}")]
    Invalid(String),
    /// Reading or writing a file failed outside of FFmpeg's libraries.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// FFmpeg's loudnorm returned statistics that could not be read.
    #[error("could not parse loudnorm statistics: {0}")]
    Stats(String),
    /// Pass 2 does not see the input pass 1 measured, so pass 1's loudness
    /// measures cannot be replayed. [`normalize`](crate::normalize) handles
    /// this itself by running pass 2 without them.
    #[error("measure replay: {0}")]
    ReplayMismatch(String),
    /// A worker thread panicked, which is a bug in FastLoud.
    #[error("a worker thread panicked")]
    Panic,
    /// A stage stopped because the next one was gone. Normally the pipeline
    /// returns that stage's own error instead.
    #[error("processing stopped because another stage failed")]
    StageFailed,
    /// The run was cancelled with its [`CancelToken`](crate::CancelToken).
    #[error("cancelled")]
    Cancelled,
}

/// `Result` with FastLoud's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Human readable text for a libav* error code (`av_strerror`).
pub fn av_err_str(code: c_int) -> String {
    let mut buf = [0 as c_char; 256];
    unsafe {
        ff::av_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

/// Turns a negative libav* return value into an [`Error::Av`].
pub(crate) fn check(ret: c_int, what: impl FnOnce() -> String) -> Result<c_int> {
    if ret < 0 {
        Err(Error::Av {
            what: what(),
            code: ret,
            msg: av_err_str(ret),
        })
    } else {
        Ok(ret)
    }
}

pub(crate) fn invalid<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(msg.into()))
}
