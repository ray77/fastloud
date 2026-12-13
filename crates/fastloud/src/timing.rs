// SPDX-License-Identifier: LGPL-2.1-or-later
//! Timestamp and frame-size handling replicated from the ffmpeg CLI, so that
//! output packets (timestamps, durations, packetisation) match it exactly.
//!
//! * [`AudioTs`] — `audio_ts_process()` / `audio_samplerate_update()` from
//!   fftools/ffmpeg_dec.c: turns decoder timestamps into a continuous,
//!   sample-accurate sequence in `1/sample_rate`.
//! * [`Slicer`] — the audio part of fftools/sync_queue.c (`receive_samples`):
//!   re-slices filtered frames to the encoder's frame size, the last frame
//!   may be shorter.

use crate::av::Frame;
use crate::error::{Result, check};
use fastloud_ffi as ff;
use std::collections::VecDeque;

pub struct AudioTs {
    last_frame_pts: i64,
    last_frame_duration_est: i64,
    last_frame_tb: ff::AVRational,
    last_frame_sample_rate: i32,
    last_filter_in_rescale_delta: i64,
}

impl Default for AudioTs {
    fn default() -> Self {
        AudioTs {
            last_frame_pts: ff::AV_NOPTS_VALUE,
            last_frame_duration_est: 0,
            last_frame_tb: ff::av_make_q(1, 1),
            last_frame_sample_rate: 0,
            last_filter_in_rescale_delta: ff::AV_NOPTS_VALUE,
        }
    }
}

impl AudioTs {
    fn samplerate_update(&mut self, sr: i32, frame_tb: ff::AVRational) -> ff::AVRational {
        if sr == self.last_frame_sample_rate {
            return self.last_frame_tb;
        }
        let prev = self.last_frame_tb.den;
        let gcd = unsafe { ff::av_gcd(prev as i64, sr as i64) };
        let mut tb_new = if prev as i64 / gcd >= (i32::MAX / sr) as i64 {
            log::warn!(
                "audio timestamps cannot be represented exactly after sample rate change: {prev} -> {sr}"
            );
            ff::av_make_q(1, 28_224_000)
        } else {
            ff::av_make_q(1, (prev as i64 / gcd * sr as i64) as i32)
        };
        if frame_tb.num == 1 && frame_tb.den > tb_new.den && frame_tb.den % tb_new.den == 0 {
            tb_new = frame_tb;
        }
        unsafe {
            if self.last_frame_pts != ff::AV_NOPTS_VALUE {
                self.last_frame_pts =
                    ff::av_rescale_q(self.last_frame_pts, self.last_frame_tb, tb_new);
            }
            self.last_frame_duration_est =
                ff::av_rescale_q(self.last_frame_duration_est, self.last_frame_tb, tb_new);
        }
        self.last_frame_tb = tb_new;
        self.last_frame_sample_rate = sr;
        tb_new
    }

    /// Processes a decoded frame whose `pts` is in `pkt_tb` (as returned by
    /// the decoder). Afterwards pts/duration/time_base are in `1/sample_rate`.
    pub fn process(&mut self, frame: &mut Frame, pkt_tb: ff::AVRational) {
        let sr = frame.sample_rate();
        let n = frame.nb_samples() as i32;
        let tb_filter = ff::av_make_q(1, sr);
        let tb = self.samplerate_update(sr, pkt_tb);
        let pts_pred = if self.last_frame_pts == ff::AV_NOPTS_VALUE {
            0
        } else {
            self.last_frame_pts + self.last_frame_duration_est
        };
        let (mut pts, mut ftb) = (frame.pts(), pkt_tb);
        unsafe {
            if pts == ff::AV_NOPTS_VALUE {
                pts = pts_pred;
                ftb = tb;
            } else if self.last_frame_pts != ff::AV_NOPTS_VALUE
                && pts > ff::av_rescale_q_rnd(pts_pred, tb, ftb, ff::AV_ROUND_UP)
            {
                // gap in timestamps: reset conversion state
                self.last_filter_in_rescale_delta = ff::AV_NOPTS_VALUE;
            }
            pts = ff::av_rescale_delta(ftb, pts, tb, n, &mut self.last_filter_in_rescale_delta, tb);
            self.last_frame_pts = pts;
            self.last_frame_duration_est = ff::av_rescale_q(n as i64, tb_filter, tb);
            frame.set_pts(ff::av_rescale_q(pts, tb, tb_filter));
        }
        frame.set_duration(n as i64);
        frame.set_time_base(tb_filter);
    }
}

/// Re-slices audio frames to a fixed size (sync_queue.c semantics).
pub struct Slicer {
    size: usize,
    /// queued frames with the number of samples already consumed from each
    queue: VecDeque<(Frame, usize)>,
    queued: usize,
}

impl Slicer {
    pub fn new(size: usize) -> Self {
        Slicer {
            size,
            queue: VecDeque::new(),
            queued: 0,
        }
    }

    pub fn push(&mut self, f: Frame) {
        self.queued += f.nb_samples();
        self.queue.push_back((f, 0));
    }

    /// Next frame of exactly `size` samples; with `eof`, also the final
    /// shorter remainder.
    pub fn pop(&mut self, eof: bool) -> Result<Option<Frame>> {
        if self.queued == 0 || (self.queued < self.size && !eof) {
            return Ok(None);
        }
        let n = self.size.min(self.queued);
        // Whole, untouched head frame of the right size: pass it through.
        if let Some((f, 0)) = self.queue.front()
            && f.nb_samples() == n {
                let (f, _) = self.queue.pop_front().unwrap();
                self.queued -= n;
                return Ok(Some(f));
            }
        let mut dst = Frame::new();
        unsafe {
            let (head, off) = self.queue.front().unwrap();
            let d = dst.as_mut_ptr();
            let h = head.as_ptr();
            (*d).format = (*h).format;
            (*d).sample_rate = (*h).sample_rate;
            check(
                ff::av_channel_layout_copy(&mut (*d).ch_layout, &(*h).ch_layout),
                || "ch_layout".into(),
            )?;
            (*d).nb_samples = n as i32;
            check(ff::av_frame_get_buffer(d, 0), || {
                "av_frame_get_buffer".into()
            })?;
            check(ff::av_frame_copy_props(d, h), || {
                "av_frame_copy_props".into()
            })?;
            let sr = ff::av_make_q(1, (*h).sample_rate);
            (*d).pts = (*h).pts + ff::av_rescale_q(*off as i64, sr, (*h).time_base);
            (*d).duration = ff::av_rescale_q(n as i64, sr, (*d).time_base);
            let channels = (*h).ch_layout.nb_channels;
            let mut filled = 0usize;
            while filled < n {
                let (src, off) = self.queue.front_mut().unwrap();
                let avail = src.nb_samples() - *off;
                let take = (n - filled).min(avail);
                check(
                    ff::av_samples_copy(
                        (*d).extended_data as *const *mut u8,
                        (*src.as_ptr()).extended_data as *const *mut u8,
                        filled as i32,
                        *off as i32,
                        take as i32,
                        channels,
                        (*d).format,
                    ),
                    || "av_samples_copy".into(),
                )?;
                filled += take;
                if take < avail {
                    *off += take;
                } else {
                    self.queue.pop_front();
                }
            }
        }
        self.queued -= n;
        Ok(Some(dst))
    }
}
