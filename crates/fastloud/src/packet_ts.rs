// SPDX-License-Identifier: LGPL-2.1-or-later
//! Packet timestamps between demuxer and muxer, replicated from the ffmpeg
//! CLI, so that files with missing, jumping or contradicting timestamps give
//! the same output (docs/decisions.md D30).
//!
//! * [`DemuxTs`]: `ts_fixup()`, `ts_discontinuity_process()`,
//!   `ist_dts_update()` (fftools/ffmpeg_demux.c) and
//!   `correct_input_start_times()` (ffmpeg_opt.c) for every packet that is
//!   read, and `of_streamcopy()` (ffmpeg_mux.c) for the copied ones.
//! * [`MuxTs`]: `mux_fixup_ts()` (ffmpeg_mux.c), right before libavformat's
//!   muxer, which rejects a packet whose dts goes back or exceeds its pts.

use crate::av::{InputFile, Packet, rescale};
use fastloud_ffi as ff;

const NOPTS: i64 = ff::AV_NOPTS_VALUE;
const SECOND: i64 = ff::AV_TIME_BASE as i64;
const US: ff::AVRational = ff::AV_TIME_BASE_Q;
/// `-dts_delta_threshold`: a jump in formats that may have them (MPEG-TS).
const DTS_DELTA_THRESHOLD: i64 = 10 * SECOND;
/// `-dts_error_threshold`: an invalid timestamp in all other formats.
const DTS_ERROR_THRESHOLD: i64 = 3600 * 30 * SECOND;

/// The timestamps of one input stream.
struct StreamTs {
    ty: ff::AVMediaType,
    tb: ff::AVRational,
    wrap_bits: i32,
    avg_frame_rate: ff::AVRational,
    frame_rate: ff::AVRational,
    video_delay: i32,
    sample_rate: i32,
    frame_size: i32,
    /// The codec has fields (`AV_CODEC_PROP_FIELDS`).
    fields: bool,

    wrap_done: bool,
    saw_first: bool,
    copy_started: bool,
    /// Estimated dts of the current packet and prediction for the next (us).
    dts: i64,
    next_dts: i64,
}

pub struct DemuxTs {
    streams: Vec<StreamTs>,
    start_time: i64,
    /// Added to every timestamp, so that the file starts at 0 (us).
    offset: i64,
    discont_format: bool,
    discont_offset: i64,
    last_ts: i64,
}

impl DemuxTs {
    pub fn new(input: &InputFile) -> Self {
        let streams = (0..input.nb_streams())
            .map(|i| unsafe {
                let st = input.stream(i);
                let par = (*st).codecpar;
                let desc = ff::avcodec_descriptor_get((*par).codec_id);
                StreamTs {
                    ty: (*par).codec_type,
                    tb: (*st).time_base,
                    wrap_bits: (*st).pts_wrap_bits,
                    avg_frame_rate: (*st).avg_frame_rate,
                    frame_rate: (*par).framerate,
                    video_delay: (*par).video_delay,
                    sample_rate: (*par).sample_rate,
                    frame_size: (*par).frame_size,
                    fields: !desc.is_null() && (*desc).props & ff::AV_CODEC_PROP_FIELDS as i32 != 0,
                    wrap_done: false,
                    saw_first: false,
                    copy_started: false,
                    dts: 0,
                    next_dts: NOPTS,
                }
            })
            .collect();
        let (start_time, offset) = start_time(input);
        DemuxTs {
            streams,
            start_time,
            offset,
            discont_format: input.may_jump(),
            discont_offset: 0,
            last_ts: NOPTS,
        }
    }

    /// `ts_fixup`: to be called for every packet read from `input`, in order.
    pub fn demuxed(&mut self, input: &InputFile, pkt: &mut Packet) {
        let i = pkt.stream_index();
        let repeat_pict = || unsafe {
            let parser = ff::av_stream_get_parser(input.stream(i));
            (!parser.is_null()).then(|| (*parser).repeat_pict)
        };
        self.fixup(i, pkt, repeat_pict);
    }

    fn fixup(&mut self, i: usize, pkt: &mut Packet, repeat_pict: impl Fn() -> Option<i32>) {
        let st = &mut self.streams[i];
        let tb = st.tb;
        let (mut pts, mut dts) = (pkt.pts(), pkt.dts());

        if !st.wrap_done && self.start_time != NOPTS && (1..64).contains(&st.wrap_bits) {
            let start = rescale(self.start_time, US, tb);
            st.wrap_done = true;
            // with 63 bits or more the period does not fit
            if let Some(period) = 1i64.checked_shl(st.wrap_bits as u32).filter(|p| *p > 0) {
                for ts in [&mut dts, &mut pts] {
                    if *ts != NOPTS && *ts > start.saturating_add(period / 2) {
                        *ts -= period;
                        st.wrap_done = false;
                    }
                }
            }
        }

        let shift = |ts: &mut i64, by: i64| {
            if *ts != NOPTS {
                *ts = ts.wrapping_add(by);
            }
        };
        for offset in [self.offset, self.discont_offset] {
            let by = rescale(offset, US, tb);
            shift(&mut dts, by);
            shift(&mut pts, by);
        }

        let av = st.ty == ff::AVMEDIA_TYPE_VIDEO || st.ty == ff::AVMEDIA_TYPE_AUDIO;
        if av && dts != NOPTS {
            let dts_us = rescale(dts, tb, US);
            if self.discont_format {
                let delta = if st.next_dts != NOPTS {
                    let delta = dts_us.wrapping_sub(st.next_dts);
                    (delta.saturating_abs() > DTS_DELTA_THRESHOLD || dts_us + SECOND / 10 < st.dts)
                        .then_some(delta)
                } else if self.last_ts != NOPTS {
                    // the first packet of a stream, compared with the others
                    let delta = dts_us.wrapping_sub(self.last_ts);
                    (delta.saturating_abs() > DTS_DELTA_THRESHOLD).then_some(delta)
                } else {
                    None
                };
                if let Some(delta) = delta {
                    self.discont_offset -= delta;
                    log::debug!(
                        "stream {i}: timestamp discontinuity of {:.3} s",
                        delta as f64 / SECOND as f64
                    );
                    let by = -rescale(delta, US, tb);
                    shift(&mut dts, by);
                    shift(&mut pts, by);
                }
                self.last_ts = rescale(dts, tb, US);
            } else if st.next_dts != NOPTS {
                let invalid =
                    |us: i64| us.wrapping_sub(st.next_dts).saturating_abs() > DTS_ERROR_THRESHOLD;
                if invalid(dts_us) {
                    log::debug!("stream {i}: dropping invalid dts {dts}");
                    dts = NOPTS;
                }
                if pts != NOPTS && invalid(rescale(pts, tb, US)) {
                    log::debug!("stream {i}: dropping invalid pts {pts}");
                    pts = NOPTS;
                }
            }
        }
        pkt.set_ts(pts, dts);
        st.update(pkt, repeat_pict);
    }

    /// The dts of the last packet of stream `i` (us), estimated if it has none.
    pub fn dts(&self, i: usize) -> i64 {
        self.streams[i].dts
    }

    /// `of_streamcopy`: completes the timestamps of a packet that goes to the
    /// muxer as it is. `false`: drop it, copying starts with a key packet.
    pub fn copied(&mut self, i: usize, pkt: &mut Packet) -> bool {
        let st = &mut self.streams[i];
        if !st.copy_started && !pkt.is_key() {
            return false;
        }
        st.copy_started = true;
        let (mut pts, mut dts) = (pkt.pts(), pkt.dts());
        if dts == NOPTS {
            dts = rescale(st.dts, US, st.tb);
        } else if st.ty == ff::AVMEDIA_TYPE_AUDIO {
            pts = dts;
        }
        pkt.set_ts(pts, dts);
        true
    }
}

impl StreamTs {
    /// `ist_dts_update`
    fn update(&mut self, pkt: &Packet, repeat_pict: impl Fn() -> Option<i32>) {
        if !self.saw_first {
            self.dts = if self.avg_frame_rate.num != 0 {
                (-(self.video_delay as i64 * SECOND) as f64 / ff::av_q2d(self.avg_frame_rate))
                    as i64
            } else {
                0
            };
            if pkt.pts() != NOPTS {
                self.dts += rescale(pkt.pts(), self.tb, US);
            }
            self.saw_first = true;
        }
        if self.next_dts == NOPTS {
            self.next_dts = self.dts;
        }
        if pkt.dts() != NOPTS {
            self.next_dts = rescale(pkt.dts(), self.tb, US);
        }
        self.dts = self.next_dts;
        let duration = rescale(pkt.duration(), self.tb, US);
        self.next_dts += match self.ty {
            ff::AVMEDIA_TYPE_AUDIO if self.sample_rate != 0 => {
                SECOND * self.frame_size as i64 / self.sample_rate as i64
            }
            ff::AVMEDIA_TYPE_AUDIO => duration,
            ff::AVMEDIA_TYPE_VIDEO if pkt.duration() != 0 => duration,
            ff::AVMEDIA_TYPE_VIDEO if self.frame_rate.num != 0 => {
                let fields = match repeat_pict() {
                    Some(repeat) if self.fields => 1 + repeat as i64,
                    _ => 2,
                };
                let field_rate = unsafe { ff::av_mul_q(self.frame_rate, ff::av_make_q(2, 1)) };
                rescale(fields, ff::av_inv_q(field_rate), US)
            }
            _ => 0,
        };
    }
}

/// The start time of the input and the offset that moves it to 0 (us). In
/// formats whose clock may jump the first stream counts, which can be earlier
/// than the container's start time (`correct_input_start_times`). All streams
/// count, also those a pass discards: every pass needs the same offset.
fn start_time(input: &InputFile) -> (i64, i64) {
    let Some(start) = input.start_time() else {
        return (NOPTS, 0);
    };
    if !input.may_jump() {
        return (start, -start);
    }
    let first = (0..input.nb_streams())
        .map(|i| unsafe {
            let st = input.stream(i);
            rescale((*st).start_time, (*st).time_base, US)
        })
        .filter(|s| *s != NOPTS)
        .min()
        .unwrap_or(start);
    (first, -start.max(first))
}

/// The timestamps of one output stream.
pub struct MuxTs {
    copied: bool,
    last_dts: i64,
    /// Where the next packet of copied audio should start (in samples).
    rescale_last: i64,
    warned: bool,
}

impl MuxTs {
    pub fn new(copied: bool) -> Self {
        MuxTs {
            copied,
            last_dts: NOPTS,
            // not NOPTS: the CLI leaves it at 0, which moves a first packet
            // that starts within a fraction of a frame after 0
            rescale_last: 0,
            warned: false,
        }
    }

    /// `mux_fixup_ts`: converts the timestamps of `pkt` from `tb` to the time
    /// base of `st` and makes them acceptable to the muxer of `format`.
    ///
    /// # Safety
    /// `st` and `format` must be valid and belong to the same output.
    pub unsafe fn fixup(
        &mut self,
        pkt: &mut Packet,
        tb: ff::AVRational,
        st: *const ff::AVStream,
        format: *const ff::AVOutputFormat,
    ) {
        let (par, out_tb, flags) = unsafe { ((*st).codecpar, (*st).time_base, (*format).flags) };
        let (ty, rate) = unsafe { ((*par).codec_type, (*par).sample_rate) };
        let p = pkt.as_mut_ptr();
        if self.copied && ty == ff::AVMEDIA_TYPE_AUDIO && rate > 0 && pkt.dts() != NOPTS {
            // keeps the accuracy when the input has a coarse time base
            let dts = unsafe {
                let samples = match ff::av_get_audio_frame_duration2(par, (*p).size) {
                    0 => (*par).frame_size,
                    n => n,
                };
                let sample_tb = ff::av_make_q(1, rate);
                let last = &mut self.rescale_last;
                (*p).duration = rescale((*p).duration, tb, out_tb);
                ff::av_rescale_delta(tb, (*p).dts, sample_tb, samples, last, out_tb)
            };
            pkt.set_ts(dts, dts);
        } else {
            unsafe { ff::av_packet_rescale_ts(p, tb, out_tb) };
        }
        if flags & ff::AVFMT_NOTIMESTAMPS as i32 == 0 {
            let timed = matches!(
                ty,
                ff::AVMEDIA_TYPE_AUDIO | ff::AVMEDIA_TYPE_VIDEO | ff::AVMEDIA_TYPE_SUBTITLE
            );
            let strict = flags & ff::AVFMT_TS_NONSTRICT as i32 == 0;
            self.repair(pkt, timed, strict);
        }
        self.last_dts = pkt.dts();
    }

    fn repair(&mut self, pkt: &mut Packet, timed: bool, strict: bool) {
        let before = (pkt.pts(), pkt.dts());
        let (mut pts, mut dts) = before;
        if dts != NOPTS && pts != NOPTS && dts > pts {
            // the middle one of the three (`last_dts` may be NOPTS, the smallest value)
            let mut guess = [pts, dts, self.last_dts.wrapping_add(1)];
            guess.sort_unstable();
            pts = guess[1];
            dts = guess[1];
        }
        if timed && dts != NOPTS && self.last_dts != NOPTS {
            let min = self.last_dts + strict as i64;
            if dts < min {
                if pts >= dts {
                    pts = pts.max(min);
                }
                dts = min;
            }
        }
        if (pts, dts) != before {
            let index = pkt.stream_index();
            log::debug!(
                "output stream {index}: pts/dts {before:?} changed to {:?}",
                (pts, dts)
            );
            if !self.warned {
                self.warned = true;
                log::warn!(
                    "output stream {index}: the input has contradicting timestamps; repaired the way ffmpeg does it"
                );
            }
            pkt.set_ts(pts, dts);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: ff::AVRational = ff::AVRational { num: 1, den: 1000 };

    fn pkt(pts: i64, dts: i64, duration: i64) -> Packet {
        let mut p = Packet::new();
        p.set_ts(pts, dts);
        unsafe { (*p.as_mut_ptr()).duration = duration };
        p
    }

    /// The timestamps `repair` makes of `input`, packet by packet.
    fn repaired(input: &[(i64, i64)], timed: bool, strict: bool) -> Vec<(i64, i64)> {
        let mut ts = MuxTs::new(true);
        let fix = |&(pts, dts): &(i64, i64)| {
            let mut p = pkt(pts, dts, 0);
            ts.repair(&mut p, timed, strict);
            ts.last_dts = p.dts();
            (p.pts(), p.dts())
        };
        input.iter().map(fix).collect()
    }

    #[test]
    fn repair_like_mux_fixup_ts() {
        // consistent timestamps stay, B-frames included
        let good = [(0, -80), (160, -40), (80, 0), (40, 40), (120, 80)];
        assert_eq!(repaired(&good, true, true), good);
        // dts after pts: the middle one of pts, dts and the previous dts + 1
        assert_eq!(repaired(&[(5, 9)], true, false), [(5, 5)]);
        assert_eq!(
            repaired(&[(0, 0), (40, 90)], true, false),
            [(0, 0), (40, 40)]
        );
        assert_eq!(
            repaired(&[(50, 50), (40, 90)], true, false),
            [(50, 50), (51, 51)]
        );
        // dts going back: at least the previous one, one more if the format is strict
        let back = [(100, 100), (60, 20), (140, 140)];
        assert_eq!(
            repaired(&back, true, false),
            [(100, 100), (100, 100), (140, 140)]
        );
        assert_eq!(
            repaired(&back, true, true),
            [(100, 100), (101, 101), (140, 140)]
        );
        // only audio, video and subtitles have to ascend
        assert_eq!(repaired(&back, false, false), back);
        // without a dts there is nothing to compare with
        let unknown = [(100, 100), (60, NOPTS), (40, 40)];
        assert_eq!(repaired(&unknown, true, false), unknown);
    }

    fn demux(discont_format: bool) -> DemuxTs {
        let video = StreamTs {
            ty: ff::AVMEDIA_TYPE_VIDEO,
            tb: MS,
            wrap_bits: 64,
            avg_frame_rate: ff::av_make_q(25, 1),
            frame_rate: ff::av_make_q(25, 1),
            video_delay: 2,
            sample_rate: 0,
            frame_size: 0,
            fields: false,
            wrap_done: false,
            saw_first: false,
            copy_started: false,
            dts: 0,
            next_dts: NOPTS,
        };
        DemuxTs {
            streams: vec![video],
            start_time: 1_000_000,
            offset: -1_000_000,
            discont_format,
            discont_offset: 0,
            last_ts: NOPTS,
        }
    }

    /// Timestamps of packets (pts, dts, duration) that are copied.
    fn copied(ts: &mut DemuxTs, input: &[(i64, i64, i64)]) -> Vec<(i64, i64)> {
        let copy = |&(pts, dts, duration): &(i64, i64, i64)| {
            let mut p = pkt(pts, dts, duration);
            unsafe { (*p.as_mut_ptr()).flags = ff::AV_PKT_FLAG_KEY as i32 };
            ts.fixup(0, &mut p, || None);
            assert!(ts.copied(0, &mut p));
            (p.pts(), p.dts())
        };
        input.iter().map(copy).collect()
    }

    #[test]
    fn a_missing_dts_is_estimated() {
        // two B-frames of delay before the first pts, then the duration,
        // then (no duration) the frame rate; a known dts takes over again
        let input = [
            (1000, NOPTS, 40),
            (1160, NOPTS, 0),
            (1080, NOPTS, 40),
            (1040, 1050, 40),
            (1120, NOPTS, 40),
        ];
        assert_eq!(
            copied(&mut demux(false), &input),
            [(0, -80), (160, -40), (80, 0), (40, 50), (120, 90)]
        );
    }

    #[test]
    fn jumps_depend_on_the_format() {
        let hour = 3_600_000;
        let input = |jump: i64| {
            [
                (1000, 1000, 40),
                (1040 + jump, 1040 + jump, 40),
                (1080, 1080, 40),
            ]
        };
        // a format with one clock: kept, unless it cannot be true
        assert_eq!(
            copied(&mut demux(false), &input(hour)),
            [(0, 0), (40 + hour, 40 + hour), (80, 80)]
        );
        assert_eq!(
            copied(&mut demux(false), &input(40 * hour)),
            [(0, 0), (NOPTS, 40), (80, 80)]
        );
        // a format whose clock may jump: closed up, in both directions
        assert_eq!(
            copied(&mut demux(true), &input(hour)),
            [(0, 0), (40, 40), (80, 80)]
        );
        // a small jump ahead is a gap
        assert_eq!(
            copied(&mut demux(true), &input(5000))[1],
            (5040, 5040),
            "below -dts_delta_threshold"
        );
    }

    #[test]
    fn copying_starts_with_a_key_packet() {
        let mut ts = demux(false);
        let mut p = pkt(1000, 1000, 40);
        ts.fixup(0, &mut p, || None);
        assert!(!ts.copied(0, &mut p));
        assert_eq!(copied(&mut ts, &[(1040, 1040, 40)]), [(40, 40)]);
        ts.fixup(0, &mut p, || None);
        assert!(ts.copied(0, &mut p), "any packet after the first");
    }
}
