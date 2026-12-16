// SPDX-License-Identifier: LGPL-2.1-or-later
//! What is in a file: container, streams, languages.

use crate::av::{self, InputFile, cstr_opt};
use crate::error::Result;
use fastloud_ffi as ff;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// One stream of a file. Fields that do not apply or are unknown are `None`.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct StreamInfo {
    /// Index among all streams of the file.
    pub index: usize,
    /// `video`, `audio`, `subtitle`, `attachment`, ...
    pub kind: &'static str,
    /// FFmpeg's name of the codec, e.g. `eac3`.
    pub codec: String,
    /// Bit rate in bit/s as the file states it.
    pub bit_rate: Option<i64>,
    /// Sample rate, Hz.
    pub sample_rate: Option<i32>,
    /// Number of audio channels.
    pub channels: Option<usize>,
    /// Channel layout, e.g. `5.1(side)`.
    pub channel_layout: Option<String>,
    /// FFmpeg's name of the sample format, e.g. `fltp`.
    pub sample_format: Option<String>,
    /// Width of the picture in pixels.
    pub width: Option<i32>,
    /// Height of the picture in pixels.
    pub height: Option<i32>,
    /// Language tag, e.g. `ger`.
    pub language: Option<String>,
    /// Title tag.
    pub title: Option<String>,
    /// Marked as default.
    pub default: bool,
    /// Marked as forced.
    pub forced: bool,
    /// Object-based audio (Atmos/DTS:X) cannot survive re-encoding.
    pub object_audio_warning: Option<String>,
}

/// Overview of a file.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct MediaInfo {
    /// FFmpeg's name of the container, e.g. `matroska,webm`.
    pub format: String,
    /// Duration in seconds.
    pub duration: Option<f64>,
    /// Bit rate of the whole file in bit/s.
    pub bit_rate: Option<i64>,
    /// Number of chapters.
    pub chapters: usize,
    /// Tags of the container.
    pub metadata: BTreeMap<String, String>,
    /// All streams in the order of the file.
    pub streams: Vec<StreamInfo>,
}

/// Opens a file and lists what is in it, without decoding it.
pub fn probe(path: &Path) -> Result<MediaInfo> {
    let input = InputFile::open(path)?;
    let mut streams = Vec::new();
    unsafe {
        for i in 0..input.nb_streams() {
            let st = input.stream(i);
            let par = &*(*st).codecpar;
            let meta: BTreeMap<String, String> =
                av::dict_entries((*st).metadata).into_iter().collect();
            let audio = par.codec_type == ff::AVMEDIA_TYPE_AUDIO;
            let video = par.codec_type == ff::AVMEDIA_TYPE_VIDEO;
            let profile = cstr_opt(ff::avcodec_profile_name(par.codec_id, par.profile));
            let object_audio_warning = match (par.codec_id, profile.as_deref()) {
                (ff::AV_CODEC_ID_TRUEHD, _) | (ff::AV_CODEC_ID_EAC3, _) if audio => Some(
                    "may carry Dolby Atmos objects, which are lost when the stream is re-encoded"
                        .to_string(),
                ),
                (ff::AV_CODEC_ID_DTS, Some(p)) if p.contains("MA") || p.contains("X") => Some(
                    "may carry DTS:X objects, which are lost when the stream is re-encoded"
                        .to_string(),
                ),
                _ => None,
            };
            let layout = audio
                .then(|| {
                    av::ChannelLayout::copy_from(&par.ch_layout)
                        .map(|l| l.describe())
                        .ok()
                })
                .flatten();
            streams.push(StreamInfo {
                index: i,
                kind: av::media_type_name(par.codec_type),
                codec: av::codec_name(par.codec_id),
                bit_rate: (par.bit_rate > 0).then_some(par.bit_rate),
                sample_rate: audio.then_some(par.sample_rate),
                channels: audio.then_some(par.ch_layout.nb_channels as usize),
                channel_layout: layout,
                sample_format: audio.then(|| av::sample_fmt_name(par.format)),
                width: video.then_some(par.width),
                height: video.then_some(par.height),
                language: meta.get("language").cloned(),
                title: meta.get("title").cloned(),
                default: (*st).disposition & ff::AV_DISPOSITION_DEFAULT as i32 != 0,
                forced: (*st).disposition & ff::AV_DISPOSITION_FORCED as i32 != 0,
                object_audio_warning,
            });
        }
        let ic = input.as_ptr();
        Ok(MediaInfo {
            format: input.format_name(),
            duration: input.duration_secs(),
            bit_rate: ((*ic).bit_rate > 0).then_some((*ic).bit_rate),
            chapters: (*ic).nb_chapters as usize,
            metadata: av::dict_entries((*ic).metadata).into_iter().collect(),
            streams,
        })
    }
}
