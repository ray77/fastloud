// SPDX-License-Identifier: LGPL-2.1-or-later
//! Output container handling: stream copy setup, encoded stream setup,
//! metadata/chapter transfer and interleaved packet writing.

use crate::av::{CodecParams, InputFile, Packet, cstr_opt, cstring, path_cstring};
use crate::error::{Result, check, invalid};
use crate::packet_ts::MuxTs;
use fastloud_ffi as ff;
use std::path::{Path, PathBuf};
use std::ptr;

/// Matroska/mkvmerge statistics tags that become wrong once a stream is
/// re-encoded (bit rate, byte count, ...). They are dropped from re-encoded
/// streams; untouched streams keep them.
const STALE_STAT_TAGS: &[&str] = &[
    "BPS",
    "DURATION",
    "NUMBER_OF_FRAMES",
    "NUMBER_OF_BYTES",
    "_STATISTICS_",
];

/// The ffmpeg CLI's default for `-muxdelay`. Only MPEG formats use it: how far
/// the packets run ahead of the clock, so that a player can fill its buffers.
const MAX_DELAY_US: i32 = 700_000;

pub struct OutputFile {
    ctx: *mut ff::AVFormatContext,
    path: PathBuf,
    /// Timestamp state per stream.
    ts: Vec<MuxTs>,
    header_written: bool,
    trailer_written: bool,
}
unsafe impl Send for OutputFile {}

impl OutputFile {
    pub fn create(path: &Path, format: Option<&str>) -> Result<Self> {
        let p = path_cstring(path)?;
        let f = format.map(cstring).transpose()?;
        let mut ctx: *mut ff::AVFormatContext = ptr::null_mut();
        check(
            unsafe {
                ff::avformat_alloc_output_context2(
                    &mut ctx,
                    ptr::null(),
                    f.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
                    p.as_ptr(),
                )
            },
            || format!("cannot determine output format for {}", path.display()),
        )?;
        unsafe { (*ctx).max_delay = MAX_DELAY_US };
        Ok(OutputFile {
            ctx,
            path: path.to_path_buf(),
            ts: Vec::new(),
            header_written: false,
            trailer_written: false,
        })
    }

    pub fn format_name(&self) -> String {
        unsafe { cstr_opt((*(*self.ctx).oformat).name) }.unwrap_or_default()
    }

    /// Whether encoders must put codec headers into extradata.
    pub fn wants_global_header(&self) -> bool {
        unsafe { (*(*self.ctx).oformat).flags & ff::AVFMT_GLOBALHEADER as i32 != 0 }
    }

    fn stream(&self, i: usize) -> *mut ff::AVStream {
        unsafe {
            assert!(i < (*self.ctx).nb_streams as usize);
            *(*self.ctx).streams.add(i)
        }
    }

    fn new_stream(&mut self, copied: bool) -> Result<*mut ff::AVStream> {
        let st = unsafe { ff::avformat_new_stream(self.ctx, ptr::null()) };
        if st.is_null() {
            return invalid("avformat_new_stream failed");
        }
        self.ts.push(MuxTs::new(copied));
        Ok(st)
    }

    /// Whether the muxer can store this codec, as far as libavformat knows:
    /// `false` is a definite no. Some muxers (MPEG-TS) have no list of codecs;
    /// libavformat then answers with an error instead of 0 or 1, and whether
    /// it works shows when the header is written.
    pub fn supports_codec(&self, id: ff::AVCodecID) -> bool {
        self.query_codec(id) != 0
    }

    fn query_codec(&self, id: ff::AVCodecID) -> i32 {
        unsafe {
            ff::avformat_query_codec((*self.ctx).oformat, id, ff::FF_COMPLIANCE_NORMAL as i32)
        }
    }

    /// Whether a subtitle stream goes into the file, but as data that players
    /// do not recognize: text (SRT, ASS, ...) in MPEG formats.
    pub fn hides_subtitles(&self, id: ff::AVCodecID) -> bool {
        let text = unsafe {
            let desc = ff::avcodec_descriptor_get(id);
            !desc.is_null() && (*desc).props & ff::AV_CODEC_PROP_TEXT_SUB as i32 != 0
        };
        self.query_codec(id) < 0 && text && id != ff::AV_CODEC_ID_HDMV_TEXT_SUBTITLE
    }

    /// Whether the muxer can take a copy of a stream, as far as that is known
    /// before writing the header. [`supports_codec`](Self::supports_codec)
    /// alone misses two things Matroska stores: attachments (fonts for
    /// subtitles and other files), and video codecs that only have a FOURCC,
    /// such as a PNG cover picture. The ffmpeg CLI does not ask and copies both.
    pub fn can_copy(&self, ty: ff::AVMediaType, id: ff::AVCodecID) -> bool {
        let matroska = self.format_name() == "matroska";
        match ty {
            ff::AVMEDIA_TYPE_ATTACHMENT => matroska,
            ff::AVMEDIA_TYPE_VIDEO if matroska && !self.supports_codec(id) => unsafe {
                let tags = [ff::avformat_get_riff_video_tags(), ptr::null()];
                ff::av_codec_get_tag(tags.as_ptr(), id) != 0
            },
            ff::AVMEDIA_TYPE_VIDEO | ff::AVMEDIA_TYPE_AUDIO | ff::AVMEDIA_TYPE_SUBTITLE => {
                self.supports_codec(id)
            }
            _ => false,
        }
    }

    /// Adds a stream that receives packets of `ist` unchanged.
    pub(crate) fn add_copy_stream(&mut self, ist: *const ff::AVStream) -> Result<usize> {
        unsafe {
            let st = self.new_stream(true)?;
            let ipar = (*ist).codecpar;
            check(ff::avcodec_parameters_copy((*st).codecpar, ipar), || {
                "avcodec_parameters_copy".into()
            })?;
            // Same codec tag rule as the ffmpeg CLI (streamcopy_init).
            let tags = (*(*self.ctx).oformat).codec_tag;
            let mut tmp: u32 = 0;
            let keep_tag = tags.is_null()
                || ff::av_codec_get_id(tags, (*ipar).codec_tag) == (*ipar).codec_id
                || ff::av_codec_get_tag2(tags, (*ipar).codec_id, &mut tmp) == 0;
            if !keep_tag {
                (*(*st).codecpar).codec_tag = 0;
            }
            (*st).time_base = (*ist).time_base;
            (*st).avg_frame_rate = (*ist).avg_frame_rate;
            (*st).r_frame_rate = (*ist).r_frame_rate;
            (*st).sample_aspect_ratio = (*ist).sample_aspect_ratio;
            (*st).disposition = (*ist).disposition;
            check(
                ff::av_dict_copy(&mut (*st).metadata, (*ist).metadata, 0),
                || "av_dict_copy".into(),
            )?;
            Ok((*st).index as usize)
        }
    }

    /// Adds a stream for re-encoded audio replacing `ist`. Codec parameters
    /// are filled in later by [`OutputFile::set_encoded_params`] once the
    /// encoder has been opened. With `added`, the stream is an added track
    /// next to a copy of `ist`: it gets that title, loses the forced flag,
    /// and the bool says whether it is the default track.
    pub(crate) fn add_encoded_stream(
        &mut self,
        ist: *const ff::AVStream,
        encoder_tag: &str,
        added: Option<(&str, bool)>,
    ) -> Result<usize> {
        unsafe {
            let st = self.new_stream(false)?;
            (*st).disposition = (*ist).disposition;
            if let Some((_, default)) = added {
                (*st).disposition &=
                    !((ff::AV_DISPOSITION_DEFAULT | ff::AV_DISPOSITION_FORCED) as i32);
                if default {
                    (*st).disposition |= ff::AV_DISPOSITION_DEFAULT as i32;
                }
            }
            for (k, v) in crate::av::dict_entries((*ist).metadata) {
                if STALE_STAT_TAGS.iter().any(|t| k.starts_with(t)) {
                    continue;
                }
                let (kc, vc) = (cstring(&k)?, cstring(&v)?);
                ff::av_dict_set(&mut (*st).metadata, kc.as_ptr(), vc.as_ptr(), 0);
            }
            let (kc, vc) = (cstring("encoder")?, cstring(encoder_tag)?);
            ff::av_dict_set(&mut (*st).metadata, kc.as_ptr(), vc.as_ptr(), 0);
            if let Some((t, _)) = added {
                let (kc, vc) = (cstring("title")?, cstring(t)?);
                ff::av_dict_set(&mut (*st).metadata, kc.as_ptr(), vc.as_ptr(), 0);
            }
            Ok((*st).index as usize)
        }
    }

    #[cfg(test)]
    pub(crate) fn tag_stream(&mut self, idx: usize, language: &str, default: bool) {
        let (k, v) = (cstring("language").unwrap(), cstring(language).unwrap());
        self.clear_default(idx);
        unsafe {
            let st = self.stream(idx);
            ff::av_dict_set(&mut (*st).metadata, k.as_ptr(), v.as_ptr(), 0);
            if default {
                (*st).disposition |= ff::AV_DISPOSITION_DEFAULT as i32;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn add_attachment(&mut self, name: &str, mime: &str, data: &[u8]) {
        unsafe {
            let st = self.new_stream(true).unwrap();
            let par = (*st).codecpar;
            (*par).codec_type = ff::AVMEDIA_TYPE_ATTACHMENT;
            let padded = data.len() + ff::AV_INPUT_BUFFER_PADDING_SIZE as usize;
            (*par).extradata = ff::av_mallocz(padded) as *mut u8;
            ptr::copy_nonoverlapping(data.as_ptr(), (*par).extradata, data.len());
            (*par).extradata_size = data.len() as i32;
            for (k, v) in [("filename", name), ("mimetype", mime)] {
                let (k, v) = (cstring(k).unwrap(), cstring(v).unwrap());
                ff::av_dict_set(&mut (*st).metadata, k.as_ptr(), v.as_ptr(), 0);
            }
        }
    }

    /// Takes the default flag from an output stream.
    pub(crate) fn clear_default(&mut self, idx: usize) {
        unsafe { (*self.stream(idx)).disposition &= !(ff::AV_DISPOSITION_DEFAULT as i32) };
    }

    pub fn set_encoded_params(
        &mut self,
        idx: usize,
        par: &CodecParams,
        time_base: ff::AVRational,
    ) -> Result<()> {
        unsafe {
            let st = self.stream(idx);
            check(
                ff::avcodec_parameters_copy((*st).codecpar, par.as_ptr()),
                || "avcodec_parameters_copy".into(),
            )?;
            (*(*st).codecpar).codec_tag = 0;
            (*st).time_base = time_base;
        }
        Ok(())
    }

    /// Copies global metadata and chapters (shifted like the timestamps).
    pub fn copy_global(&mut self, input: &InputFile, ts_offset: i64) -> Result<()> {
        unsafe {
            let ic = input.as_ptr();
            check(
                ff::av_dict_copy(
                    &mut (*self.ctx).metadata,
                    (*ic).metadata,
                    ff::AV_DICT_DONT_OVERWRITE as i32,
                ),
                || "av_dict_copy".into(),
            )?;
            // Same tags the ffmpeg CLI drops after copying (copy_meta in
            // fftools/ffmpeg_mux_init.c): they describe the source file.
            for key in [
                "creation_time",
                "company_name",
                "product_name",
                "product_version",
            ] {
                let k = cstring(key)?;
                ff::av_dict_set(&mut (*self.ctx).metadata, k.as_ptr(), ptr::null(), 0);
            }
            for i in 0..(*ic).nb_chapters as usize {
                let ich = *(*ic).chapters.add(i);
                let ch = ff::av_mallocz(std::mem::size_of::<ff::AVChapter>()) as *mut ff::AVChapter;
                if ch.is_null() {
                    return invalid("out of memory");
                }
                let off = ff::av_rescale_q(ts_offset, ff::AV_TIME_BASE_Q, (*ich).time_base);
                (*ch).id = (*ich).id;
                (*ch).time_base = (*ich).time_base;
                (*ch).start = (*ich).start + off;
                (*ch).end = (*ich).end + off;
                ff::av_dict_copy(&mut (*ch).metadata, (*ich).metadata, 0);
                ff::av_dynarray_add(
                    &mut (*self.ctx).chapters as *mut *mut *mut ff::AVChapter
                        as *mut std::os::raw::c_void,
                    &mut (*self.ctx).nb_chapters as *mut u32 as *mut i32,
                    ch as *mut std::os::raw::c_void,
                );
            }
        }
        Ok(())
    }

    /// The ffmpeg CLI's default-stream rule (fftools `set_dispositions`):
    /// for each media type with more than one stream, none of them marked
    /// default, the first stream of that type that is not an attached
    /// picture becomes the default one.
    fn mark_default_streams(&mut self) {
        unsafe {
            let n = (*self.ctx).nb_streams as usize;
            let streams: Vec<*mut ff::AVStream> =
                (0..n).map(|i| *(*self.ctx).streams.add(i)).collect();
            let ty = |st: *mut ff::AVStream| (*(*st).codecpar).codec_type;
            let default = ff::AV_DISPOSITION_DEFAULT as i32;
            let attached = ff::AV_DISPOSITION_ATTACHED_PIC as i32;
            let mut done: Vec<ff::AVMediaType> = Vec::new();
            for &st in &streams {
                let t = ty(st);
                if done.contains(&t) || (*st).disposition & attached != 0 {
                    continue;
                }
                let same: Vec<_> = streams.iter().filter(|&&o| ty(o) == t).collect();
                if same.len() < 2 || same.iter().any(|&&o| (*o).disposition & default != 0) {
                    done.push(t);
                    continue;
                }
                (*st).disposition |= default;
                done.push(t);
            }
        }
    }

    pub fn write_header(&mut self) -> Result<()> {
        self.mark_default_streams();
        unsafe {
            if (*(*self.ctx).oformat).flags & ff::AVFMT_NOFILE as i32 == 0 {
                let p = path_cstring(&self.path)?;
                check(
                    ff::avio_open(&mut (*self.ctx).pb, p.as_ptr(), ff::AVIO_FLAG_WRITE as i32),
                    || format!("cannot create {}", self.path.display()),
                )?;
            }
            check(ff::avformat_write_header(self.ctx, ptr::null_mut()), || {
                "writing container header".into()
            })?;
        }
        self.header_written = true;
        Ok(())
    }

    /// Writes a packet whose timestamps are in `tb` to output stream `idx`.
    pub fn write(&mut self, idx: usize, mut pkt: Packet, tb: ff::AVRational) -> Result<()> {
        unsafe {
            let st = self.stream(idx);
            let p = pkt.as_mut_ptr();
            (*p).stream_index = idx as i32;
            self.ts[idx].fixup(&mut pkt, tb, st, (*self.ctx).oformat);
            (*p).pos = -1;
            check(ff::av_interleaved_write_frame(self.ctx, p), || {
                format!("writing packet of stream {idx}")
            })?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        if self.header_written {
            check(unsafe { ff::av_write_trailer(self.ctx) }, || {
                "writing container trailer".into()
            })?;
            self.trailer_written = true;
        }
        Ok(())
    }
}

impl Drop for OutputFile {
    fn drop(&mut self) {
        unsafe {
            if !self.ctx.is_null() {
                if (*(*self.ctx).oformat).flags & ff::AVFMT_NOFILE as i32 == 0 {
                    ff::avio_closep(&mut (*self.ctx).pb);
                }
                ff::avformat_free_context(self.ctx);
                self.ctx = ptr::null_mut();
            }
        }
        if self.header_written && !self.trailer_written {
            // incomplete output: do not leave a broken file behind
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_definite_no_rules_a_codec_out() {
        let out = |name: &str| OutputFile::create(Path::new(name), None).unwrap();
        let (h264, aac, ac3) = (
            ff::AV_CODEC_ID_H264,
            ff::AV_CODEC_ID_AAC,
            ff::AV_CODEC_ID_AC3,
        );
        // these muxers have a list of codecs
        assert!(out("a.mkv").supports_codec(ac3));
        assert!(out("a.mp4").supports_codec(ac3));
        assert!(!out("a.webm").supports_codec(ac3));
        // MPEG formats have none, only a default codec
        for name in ["a.ts", "a.m2ts", "a.mpg", "a.vob"] {
            let out = out(name);
            for id in [h264, aac, ac3, ff::AV_CODEC_ID_MP2] {
                assert!(out.supports_codec(id), "{name} {id}");
            }
            assert!(out.can_copy(ff::AVMEDIA_TYPE_VIDEO, h264), "{name}");
        }
    }

    #[test]
    fn text_subtitles_are_hidden_in_mpeg_formats() {
        let out = |name: &str| OutputFile::create(Path::new(name), None).unwrap();
        let (srt, pgs) = (ff::AV_CODEC_ID_SUBRIP, ff::AV_CODEC_ID_HDMV_PGS_SUBTITLE);
        assert!(out("a.ts").hides_subtitles(srt));
        assert!(out("a.mpg").hides_subtitles(srt));
        assert!(!out("a.ts").hides_subtitles(pgs));
        assert!(!out("a.mkv").hides_subtitles(srt));
        // not stored at all, so there is nothing to hide
        assert!(!out("a.mp4").can_copy(ff::AVMEDIA_TYPE_SUBTITLE, srt));
        assert!(!out("a.mp4").hides_subtitles(srt));
    }
}
