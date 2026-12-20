// SPDX-License-Identifier: LGPL-2.1-or-later
//! Raw FFI bindings to libavformat, libavcodec, libavutil, libswresample and
//! libavfilter, plus the handful of C macros and `static inline` helpers
//! bindgen cannot translate. `bindings.rs` is generated with
//! `cargo run -p bindings` and the same for all 64-bit targets.

#![allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    dead_code
)]
#![allow(clippy::all)]
#![allow(unsafe_op_in_unsafe_fn)]

include!("bindings.rs");

use std::os::raw::c_int;

/// Versions of the libraries found at build time (pkg-config modversion).
pub const BUILD_VERSIONS: &[(&str, &str)] = &[
    ("avformat", env!("FASTLOUD_AVFORMAT_VERSION")),
    ("avcodec", env!("FASTLOUD_AVCODEC_VERSION")),
    ("avutil", env!("FASTLOUD_AVUTIL_VERSION")),
    ("swresample", env!("FASTLOUD_SWRESAMPLE_VERSION")),
    ("avfilter", env!("FASTLOUD_AVFILTER_VERSION")),
];

/// `AV_NOPTS_VALUE` (macro with a cast, not emitted by bindgen).
pub const AV_NOPTS_VALUE: i64 = i64::MIN;
/// `AV_TIME_BASE_Q`
pub const AV_TIME_BASE_Q: AVRational = AVRational {
    num: 1,
    den: AV_TIME_BASE as c_int,
};

const fn fferrtag(a: u8, b: u8, c: u8, d: u8) -> c_int {
    -((a as c_int) | ((b as c_int) << 8) | ((c as c_int) << 16) | ((d as c_int) << 24))
}

/// `AVERROR(e)` for POSIX errno values.
pub const fn averror(e: c_int) -> c_int {
    -e
}
pub const AVERROR_EOF: c_int = fferrtag(b'E', b'O', b'F', b' ');
pub const AVERROR_OPTION_NOT_FOUND: c_int = fferrtag(0xF8, b'O', b'P', b'T');
pub const AVERROR_EAGAIN: c_int = averror(EAGAIN);
pub const AVERROR_ENOMEM: c_int = averror(12);
pub const AVERROR_EINVAL: c_int = averror(22);

#[cfg(any(target_os = "linux", windows))]
pub const EAGAIN: c_int = 11;
#[cfg(not(any(target_os = "linux", windows)))]
pub const EAGAIN: c_int = 35; // Darwin/BSD

/// `AVERROR(EAGAIN)` for the current platform.
pub const fn averror_eagain() -> c_int {
    -EAGAIN
}

#[inline]
pub fn av_q2d(a: AVRational) -> f64 {
    a.num as f64 / a.den as f64
}

#[inline]
pub fn av_make_q(num: c_int, den: c_int) -> AVRational {
    AVRational { num, den }
}

#[inline]
pub fn av_inv_q(q: AVRational) -> AVRational {
    AVRational {
        num: q.den,
        den: q.num,
    }
}
