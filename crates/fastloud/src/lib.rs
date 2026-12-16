// SPDX-License-Identifier: LGPL-2.1-or-later
//! FastLoud — high-performance loudness normalization.
//!
//! Stage 1 ("reference backend"): demuxing, decoding, encoding and muxing via
//! libav*, normalization by FFmpeg's original `loudnorm` filter through
//! libavfilter. Every later optimized engine is validated bit-for-bit against
//! this backend and against the ffmpeg CLI.

pub mod av;
pub mod bench;
pub mod cancel;
pub mod chain;
pub mod error;
pub mod graph;
pub mod mux;
pub mod native;
mod os;
pub mod params;
pub mod pipeline;
pub mod probe;
pub mod progress;
pub mod spool;
pub mod stats;
pub mod timing;

pub use cancel::CancelToken;
pub use chain::Backend;
pub use error::{Error, Result};
pub use params::{LoudnormParams, Measured};
pub use pipeline::{
    AddedTrack, AudioSelection, AudioTrack, CommonOptions, EncodeOptions, PassReport, PassTrace,
    StreamResult, TrackMode, analyze, analyze_traced, normalize, render_pcm, render_pcm_traced,
    replay_enabled,
};
pub use progress::{Phase, Progress, ProgressFn};
pub use stats::LoudnormStats;

/// Sets libav*'s global log level (`AV_LOG_*`).
pub fn set_av_log_level(level: i32) {
    unsafe { fastloud_ffi::av_log_set_level(level) }
}

/// License of the linked FFmpeg libraries, as their build configuration makes
/// it, e.g. `LGPL version 2.1 or later`; packaged builds are often GPL.
pub fn ffmpeg_license() -> String {
    unsafe { av::cstr_opt(fastloud_ffi::avcodec_license()) }.unwrap_or_default()
}

/// Runtime versions of the linked FFmpeg libraries.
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
