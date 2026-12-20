// SPDX-License-Identifier: LGPL-2.1-or-later
//! FastLoud: loudness normalization of audio and video files, with the same
//! result as FFmpeg's `loudnorm` filter, bit by bit, in a fraction of the time.
//!
//! [`normalize`] reads a file, normalizes its audio tracks and writes a new
//! file in which everything else (video, subtitles, chapters, attachments) is
//! copied. [`normalize_film`] is an alternative for films that does not follow
//! loudnorm. [`analyze`] only measures, and [`probe::probe`] lists the streams.
//!
//! ```no_run
//! use fastloud::{CommonOptions, EncodeOptions, LoudnormParams};
//! use std::path::Path;
//!
//! fn main() -> fastloud::Result<()> {
//!     let params = LoudnormParams { target_i: -16.0, ..Default::default() };
//!     let reports = fastloud::normalize(
//!         Path::new("in.mkv"),
//!         Path::new("out.mkv"),
//!         &params,
//!         2, // passes
//!         &EncodeOptions::default(),
//!         &CommonOptions::default(),
//!         None, // progress callback
//!     )?;
//!     println!("{} LUFS", reports.last().unwrap().streams[0].stats.output_i);
//!     Ok(())
//! }
//! ```
//!
//! How to build a program with this crate, with progress, cancelling and
//! FFmpeg inside: `docs/library.md` in the repository.
//!
//! # Compatibility
//!
//! The API is everything in this documentation. Types that are returned, and
//! all enums, are `#[non_exhaustive]`: they may gain fields and variants in
//! any version. The options ([`CommonOptions`], [`EncodeOptions`],
//! [`LoudnormParams`]) may as well; write them with `..Default::default()`.
//! Numbers such as "D11" refer to `docs/decisions.md` in the repository.
//! Public items that are hidden here are for FastLoud's own program and tests
//! and may change at any time.

#![warn(missing_docs)]

mod cancel;
mod error;
mod film;
mod os;
mod params;
pub mod probe;
mod progress;
mod stats;
#[cfg(test)]
mod testing;

// internals, public for the command line program, its benchmarks and tests
#[doc(hidden)]
#[allow(missing_docs)]
pub mod av;
#[doc(hidden)]
#[allow(missing_docs)]
pub mod bench;
#[doc(hidden)]
pub mod chain;
#[doc(hidden)]
#[allow(missing_docs)]
pub mod graph;
#[doc(hidden)]
#[allow(missing_docs)]
pub mod mux;
#[doc(hidden)]
#[allow(missing_docs)]
pub mod native;
mod packet_ts;
#[doc(hidden)]
pub mod pipeline;
#[doc(hidden)]
#[allow(missing_docs)]
pub mod spool;
#[doc(hidden)]
#[allow(missing_docs)]
pub mod timing;

// compiles the example of the guide
#[cfg(doctest)]
#[doc = include_str!("../../../docs/library.md")]
mod guide {}

pub use cancel::CancelToken;
pub use chain::Backend;
pub use error::{Error, Result};
pub use film::{DialogueSource, FilmParams, FilmStats};
pub use params::{LoudnormParams, Measured};
pub use pipeline::{
    AddedTrack, AudioSelection, AudioTrack, CommonOptions, EncodeOptions, PassReport, StreamResult,
    TrackMode, analyze, normalize, normalize_film,
};
#[doc(hidden)]
pub use pipeline::{PassTrace, analyze_traced, render_pcm, render_pcm_traced, replay_enabled};
pub use progress::{Phase, Progress, ProgressFn};
pub use stats::{LoudnormStats, StatsValues};

/// Sets how much FFmpeg writes to stderr by itself, for the whole process:
/// 8 = fatal errors, 16 = errors, 24 = warnings, 32 = info (FFmpeg's default).
pub fn set_av_log_level(level: i32) {
    unsafe { fastloud_ffi::av_log_set_level(level) }
}

/// License of the linked FFmpeg libraries, as their build configuration makes
/// it, e.g. `LGPL version 2.1 or later`; packaged builds are often GPL.
pub fn ffmpeg_license() -> String {
    unsafe { av::cstr_opt(fastloud_ffi::avcodec_license()) }.unwrap_or_default()
}

/// Names and runtime versions of the linked FFmpeg libraries, e.g.
/// `("avcodec", "63.1.102")`.
pub fn library_versions() -> Vec<(&'static str, String)> {
    let v = |x: u32| format!("{}.{}.{}", x >> 16, (x >> 8) & 0xff, x & 0xff);
    unsafe {
        vec![
            ("avformat", v(fastloud_ffi::avformat_version())),
            ("avcodec", v(fastloud_ffi::avcodec_version())),
            ("avutil", v(fastloud_ffi::avutil_version())),
            ("swresample", v(fastloud_ffi::swresample_version())),
            ("avfilter", v(fastloud_ffi::avfilter_version())),
        ]
    }
}
