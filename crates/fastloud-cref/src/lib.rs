// SPDX-License-Identifier: LGPL-2.1-or-later
//! Test oracle: FFmpeg's reference C code (compiled object files of the
//! `-Os` reference build, see build.rs), callable piece by piece.
//!
//! Only for tests and analysis tools; FastLoud itself never links this.

#[cfg(windows)]
use fastloud_ffi as _;

/// `true` if the reference objects were found and linked.
pub const AVAILABLE: bool = cfg!(cref);

/// `FF_EBUR128_MODE_*` (libavfilter/ebur128.h).
pub mod mode {
    pub const M: i32 = 1 << 0;
    pub const S: i32 = (1 << 1) | M;
    pub const I: i32 = (1 << 2) | M;
    pub const LRA: i32 = (1 << 3) | S;
    pub const SAMPLE_PEAK: i32 = (1 << 4) | M;
    /// What af_loudnorm.c uses for both `r128_in` and `r128_out`.
    pub const LOUDNORM: i32 = I | S | LRA | SAMPLE_PEAK;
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

#[repr(C)]
pub struct FFEBUR128State {
    pub mode: i32,
    pub channels: u32,
    pub samplerate: std::os::raw::c_ulong,
    d: *mut std::ffi::c_void,
}

#[cfg(cref)]
pub mod ffi {
    use super::FFEBUR128State;
    use std::os::raw::{c_int, c_uint, c_ulong};
    unsafe extern "C" {
        pub fn ff_ebur128_init(
            channels: c_uint,
            samplerate: c_ulong,
            window: c_ulong,
            mode: c_int,
        ) -> *mut FFEBUR128State;
        pub fn ff_ebur128_destroy(st: *mut *mut FFEBUR128State);
        pub fn ff_ebur128_set_channel(
            st: *mut FFEBUR128State,
            channel_number: c_uint,
            value: c_int,
        ) -> c_int;
        pub fn ff_ebur128_add_frames_double(
            st: *mut FFEBUR128State,
            src: *const f64,
            frames: usize,
        );
        pub fn ff_ebur128_loudness_global(st: *mut FFEBUR128State, out: *mut f64) -> c_int;
        pub fn ff_ebur128_loudness_shortterm(st: *mut FFEBUR128State, out: *mut f64) -> c_int;
        pub fn ff_ebur128_loudness_range(st: *mut FFEBUR128State, out: *mut f64) -> c_int;
        pub fn ff_ebur128_loudness_range_multiple(
            sts: *mut *mut FFEBUR128State,
            size: usize,
            out: *mut f64,
        ) -> c_int;
        pub fn ff_ebur128_sample_peak(
            st: *mut FFEBUR128State,
            channel_number: c_uint,
            out: *mut f64,
        ) -> c_int;
        pub fn ff_ebur128_relative_threshold(st: *mut FFEBUR128State, out: *mut f64) -> c_int;
    }
}

/// One reference `FFEBUR128State`, with the C calling convention (status
/// return, out parameter untouched on error). Always compiles; without the
/// reference build `new` returns `None`.
pub struct Oracle(*mut FFEBUR128State);

// SAFETY: the C state is plain heap data without thread affinity.
unsafe impl Send for Oracle {}

impl Oracle {
    /// `ff_ebur128_init(channels, rate, window, mode)`.
    pub fn new(channels: u32, rate: u64, window_ms: u64, mode: i32) -> Option<Self> {
        #[cfg(cref)]
        {
            let p = unsafe { ffi::ff_ebur128_init(channels, rate as _, window_ms as _, mode) };
            (!p.is_null()).then_some(Self(p))
        }
        #[cfg(not(cref))]
        {
            let _ = (channels, rate, window_ms, mode);
            None
        }
    }
    pub fn as_ptr(&mut self) -> *mut FFEBUR128State {
        self.0
    }
}

#[cfg(cref)]
impl Oracle {
    pub fn set_channel(&mut self, ch: u32, value: i32) -> i32 {
        unsafe { ffi::ff_ebur128_set_channel(self.0, ch, value) }
    }
    /// Interleaved samples, `src.len() >= frames * channels`.
    pub fn add_frames_double(&mut self, src: &[f64], frames: usize) {
        let ch = unsafe { (*self.0).channels } as usize;
        assert!(src.len() >= frames * ch);
        unsafe { ffi::ff_ebur128_add_frames_double(self.0, src.as_ptr(), frames) }
    }
    pub fn loudness_global(&mut self, out: &mut f64) -> i32 {
        unsafe { ffi::ff_ebur128_loudness_global(self.0, out) }
    }
    pub fn loudness_shortterm(&mut self, out: &mut f64) -> i32 {
        unsafe { ffi::ff_ebur128_loudness_shortterm(self.0, out) }
    }
    pub fn loudness_range(&mut self, out: &mut f64) -> i32 {
        unsafe { ffi::ff_ebur128_loudness_range(self.0, out) }
    }
    pub fn relative_threshold(&mut self, out: &mut f64) -> i32 {
        unsafe { ffi::ff_ebur128_relative_threshold(self.0, out) }
    }
    pub fn sample_peak(&mut self, ch: u32, out: &mut f64) -> i32 {
        unsafe { ffi::ff_ebur128_sample_peak(self.0, ch, out) }
    }
}

#[cfg(not(cref))]
impl Oracle {
    pub fn set_channel(&mut self, _: u32, _: i32) -> i32 {
        unreachable!()
    }
    pub fn add_frames_double(&mut self, _: &[f64], _: usize) {
        unreachable!()
    }
    pub fn loudness_global(&mut self, _: &mut f64) -> i32 {
        unreachable!()
    }
    pub fn loudness_shortterm(&mut self, _: &mut f64) -> i32 {
        unreachable!()
    }
    pub fn loudness_range(&mut self, _: &mut f64) -> i32 {
        unreachable!()
    }
    pub fn relative_threshold(&mut self, _: &mut f64) -> i32 {
        unreachable!()
    }
    pub fn sample_peak(&mut self, _: u32, _: &mut f64) -> i32 {
        unreachable!()
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        #[cfg(cref)]
        unsafe {
            ffi::ff_ebur128_destroy(&mut self.0)
        }
    }
}

#[cfg(all(test, cref))]
mod tests {
    use super::*;

    #[test]
    fn oracle_links_and_measures() {
        let mut st = Oracle::new(2, 48000, 0, mode::LOUDNORM).unwrap();
        // 1 kHz sine at -20 dBFS, 5 s, both channels.
        let n = 48000 * 5;
        let mut v = Vec::with_capacity(n * 2);
        for i in 0..n {
            let x = 0.1 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48000.0).sin();
            v.push(x);
            v.push(x);
        }
        st.add_frames_double(&v, n);
        let mut g = 0.0;
        let r = st.loudness_global(&mut g);
        assert_eq!(r, 0);
        // 1 kHz stereo at -20 dBFS ≈ -20 LUFS + 3 dB (two channels) - 0.691 ...
        assert!(g > -21.0 && g < -15.0, "global {g}");
    }
}
