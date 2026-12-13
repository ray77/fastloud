// SPDX-License-Identifier: LGPL-2.1-or-later
//! The reference C `ff_ebur128_*` (fastloud-cref) behind
//! [`super::Ebur128Api`], so ports can be compared against it directly.
//! Available in tests and with the `cref` feature (diagnostic backend
//! `native-cref`).

use super::Ebur128Api;

/// Reference implementation (FFmpeg's compiled ebur128.o). Only usable when
/// `fastloud_cref::AVAILABLE`; tests must check that first and skip otherwise.
pub struct CRef(pub fastloud_cref::Oracle);

impl Ebur128Api for CRef {
    fn init(channels: u32, samplerate: u64, window_ms: u64, mode: i32) -> Option<Self> {
        fastloud_cref::Oracle::new(channels, samplerate, window_ms, mode).map(CRef)
    }
    fn set_channel(&mut self, channel_number: u32, value: i32) -> i32 {
        self.0.set_channel(channel_number, value)
    }
    fn add_frames_double(&mut self, src: &[f64], frames: usize) {
        self.0.add_frames_double(src, frames)
    }
    fn loudness_global(&mut self, out: &mut f64) -> i32 {
        self.0.loudness_global(out)
    }
    fn loudness_shortterm(&mut self, out: &mut f64) -> i32 {
        self.0.loudness_shortterm(out)
    }
    fn loudness_range(&mut self, out: &mut f64) -> i32 {
        self.0.loudness_range(out)
    }
    fn relative_threshold(&mut self, out: &mut f64) -> i32 {
        self.0.relative_threshold(out)
    }
    fn sample_peak(&mut self, channel_number: u32, out: &mut f64) -> i32 {
        self.0.sample_peak(channel_number, out)
    }
}
