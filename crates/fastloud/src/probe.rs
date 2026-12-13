// SPDX-License-Identifier: LGPL-2.1-or-later
//! `fastloud probe`: container and stream overview.

use crate::av::{self, InputFile, cstr_opt};
use crate::error::Result;
use fastloud_ffi as ff;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct StreamInfo {
    pub index: usize,
    pub kind: &'static str,
    pub codec: String,
    pub bit_rate: Option<i64>,
    pub sample_rate: Option<i32>,
    pub channels: Option<usize>,
    pub channel_layout: Option<String>,
    pub sample_format: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
    pub forced: bool,
    /// Object-based audio (Atmos/DTS:X) cannot survive re-encoding.
    pub object_audio_warning: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct MediaInfo {
    pub format: String,
    pub duration: Option<f64>,
    pub bit_rate: Option<i64>,
    pub chapters: usize,
    pub metadata: BTreeMap<String, String>,
    pub streams: Vec<StreamInfo>,
}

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
