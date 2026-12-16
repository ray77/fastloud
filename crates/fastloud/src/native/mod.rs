// SPDX-License-Identifier: LGPL-2.1-or-later
//! Native engine: Rust ports of the FFmpeg n9.0.2 code that loudnorm runs
//! (libavfilter/ebur128.c, libavfilter/af_loudnorm.c, the two swresample
//! paths), **bit-identical** to the reference build (docs/decisions.md D9/D10,
//! docs/loudnorm-algorithm.md).
//!
//! Porting rules (apply to every file in this module):
//! * Same evaluation order as the C code; multiply-adds exactly where clang
//!   fused them in the arm64 reference binary, through [`madd::Madd`], which
//!   rounds product and sum separately on x86_64 like the reference there.
//! * libm only through [`libm`] (the system libm, same functions the C code
//!   called after clang's rewrites, e.g. `pow(10, x)` -> `__exp10` on macOS).
//! * Every piece is verified against the reference before it is optimized.

pub mod ebur128;
pub mod libm;
pub mod limiter;
pub mod loudnorm;
pub mod madd;
pub mod resample;

#[cfg(any(test, feature = "cref"))]
pub mod cref_impl;

/// The subset of the `ff_ebur128_*` API that af_loudnorm.c uses, with the C
/// calling convention kept on purpose (status return + out parameter that is
/// left untouched on error), so the loudnorm port can run on the reference C
/// implementation (tests) or the Rust port without behavioural differences.
pub trait Ebur128Api: Sized {
    /// `ff_ebur128_init(channels, samplerate, window, mode)`.
    fn init(channels: u32, samplerate: u64, window_ms: u64, mode: i32) -> Option<Self>;
    /// `ff_ebur128_set_channel`; returns 0 or a negative AVERROR.
    fn set_channel(&mut self, channel_number: u32, value: i32) -> i32;
    /// `ff_ebur128_add_frames_double`; `src` is interleaved, `src.len() == frames * channels`.
    fn add_frames_double(&mut self, src: &[f64], frames: usize);
    fn loudness_global(&mut self, out: &mut f64) -> i32;
    fn loudness_shortterm(&mut self, out: &mut f64) -> i32;
    fn loudness_range(&mut self, out: &mut f64) -> i32;
    fn relative_threshold(&mut self, out: &mut f64) -> i32;
    fn sample_peak(&mut self, channel_number: u32, out: &mut f64) -> i32;

    /// Deferred queries (docs/optimization-plan.md, A1b): with `on`, answers
    /// to [`Ebur128Api::queue_shortterm`] / [`Ebur128Api::queue_range`] arrive
    /// later through [`Ebur128Api::pop_answer`], in issue order, with the
    /// values the eager calls would have returned at issue time (`None`:
    /// error, output untouched). Returns whether the mode is active; an
    /// implementation without it returns `false` and is queried eagerly.
    fn set_deferred(&mut self, on: bool) -> bool {
        let _ = on;
        false
    }
    fn queue_shortterm(&mut self) {
        unimplemented!("deferred queries are not supported")
    }
    fn queue_range(&mut self) {
        unimplemented!("deferred queries are not supported")
    }
    fn pop_answer(&mut self) -> Option<Option<f64>> {
        None
    }
    /// Completes all queued queries now.
    fn flush_deferred(&mut self) {}
}

/// `FF_EBUR128_MODE_*` (libavfilter/ebur128.h).
pub mod mode {
    pub const M: i32 = 1 << 0;
    pub const S: i32 = (1 << 1) | M;
    pub const I: i32 = (1 << 2) | M;
    pub const LRA: i32 = (1 << 3) | S;
    pub const SAMPLE_PEAK: i32 = (1 << 4) | M;
}

/// `FF_EBUR128_*` channel types (libavfilter/ebur128.h).
pub mod channel {
    pub const UNUSED: i32 = 0;
    pub const LEFT: i32 = 1;
    pub const RIGHT: i32 = 2;
    pub const CENTER: i32 = 3;
    pub const LEFT_SURROUND: i32 = 4;
    pub const RIGHT_SURROUND: i32 = 5;
    pub const DUAL_MONO: i32 = 6;
}
