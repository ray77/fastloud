// SPDX-License-Identifier: LGPL-2.1-or-later
//! Thin RAII wrappers around the libav* objects FastLoud uses.
//!
//! The wrappers only own memory and translate error codes; all media
//! decisions live in the pipeline modules. Every wrapper that is moved between
//! threads is `Send` because libav* objects have no thread affinity — they
//! must merely never be used from two threads at the same time, which the
//! ownership model guarantees.

use crate::cancel::CancelToken;
use crate::error::{Result, check, invalid};
use fastloud_ffi as ff;
use std::ffi::{CStr, CString};
use std::os::raw::{c_int, c_void};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) fn cstring(s: &str) -> Result<CString> {
    CString::new(s).or_else(|_| invalid(format!("string contains NUL byte: {s:?}")))
}

pub(crate) fn path_cstring(p: &Path) -> Result<CString> {
    match p.to_str() {
        Some(s) => cstring(s),
        None => invalid(format!("path is not valid UTF-8: {}", p.display())),
    }
}

pub(crate) unsafe fn cstr_opt(p: *const std::os::raw::c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
    }
}

pub fn sample_fmt_name(fmt: ff::AVSampleFormat) -> String {
    unsafe { cstr_opt(ff::av_get_sample_fmt_name(fmt)) }.unwrap_or_else(|| format!("fmt{fmt}"))
}

pub fn codec_name(id: ff::AVCodecID) -> String {
    unsafe { cstr_opt(ff::avcodec_get_name(id)) }.unwrap_or_else(|| "unknown".into())
}

pub fn media_type_name(t: ff::AVMediaType) -> &'static str {
    match t {
        ff::AVMEDIA_TYPE_VIDEO => "video",
        ff::AVMEDIA_TYPE_AUDIO => "audio",
        ff::AVMEDIA_TYPE_SUBTITLE => "subtitle",
        ff::AVMEDIA_TYPE_DATA => "data",
        ff::AVMEDIA_TYPE_ATTACHMENT => "attachment",
        _ => "unknown",
    }
}

/// Rescale `v` from time base `from` to `to` (round to nearest, pass-through NOPTS).
pub fn rescale(v: i64, from: ff::AVRational, to: ff::AVRational) -> i64 {
    if v == ff::AV_NOPTS_VALUE {
        v
    } else {
        unsafe { ff::av_rescale_q(v, from, to) }
    }
}

/// Reads an AVDictionary into an ordered list of key/value pairs.
pub(crate) unsafe fn dict_entries(d: *const ff::AVDictionary) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut e: *const ff::AVDictionaryEntry = ptr::null();
    loop {
        e = unsafe { ff::av_dict_iterate(d, e) };
        if e.is_null() {
            break;
        }
        unsafe {
            out.push((
                cstr_opt((*e).key).unwrap_or_default(),
                cstr_opt((*e).value).unwrap_or_default(),
            ));
        }
    }
    out
}

// ---------------------------------------------------------------- Packet ---

pub struct Packet(*mut ff::AVPacket);
unsafe impl Send for Packet {}

impl Packet {
    pub fn new() -> Self {
        let p = unsafe { ff::av_packet_alloc() };
        assert!(!p.is_null(), "av_packet_alloc failed");
        Packet(p)
    }
    pub fn as_ptr(&self) -> *const ff::AVPacket {
        self.0
    }
    pub fn as_mut_ptr(&mut self) -> *mut ff::AVPacket {
        self.0
    }
    pub fn stream_index(&self) -> usize {
        unsafe { (*self.0).stream_index as usize }
    }
    pub fn size(&self) -> usize {
        unsafe { (*self.0).size.max(0) as usize }
    }
    pub fn pts(&self) -> i64 {
        unsafe { (*self.0).pts }
    }
    pub fn dts(&self) -> i64 {
        unsafe { (*self.0).dts }
    }
    pub fn duration(&self) -> i64 {
        unsafe { (*self.0).duration }
    }
    /// A new reference to the same packet data (`av_packet_ref`).
    pub fn new_ref(&self) -> Result<Packet> {
        let new = Packet::new();
        check(unsafe { ff::av_packet_ref(new.0, self.0) }, || {
            "av_packet_ref".into()
        })?;
        Ok(new)
    }
    /// Moves the packet content into a fresh packet, leaving `self` blank.
    pub fn take(&mut self) -> Packet {
        let new = Packet::new();
        unsafe { ff::av_packet_move_ref(new.0, self.0) };
        new
    }
    pub fn unref(&mut self) {
        unsafe { ff::av_packet_unref(self.0) }
    }
    pub fn is_key(&self) -> bool {
        unsafe { (*self.0).flags & ff::AV_PKT_FLAG_KEY as i32 != 0 }
    }
    pub fn set_ts(&mut self, pts: i64, dts: i64) {
        unsafe {
            (*self.0).pts = pts;
            (*self.0).dts = dts;
        }
    }
}

impl Default for Packet {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        unsafe { ff::av_packet_free(&mut self.0) }
    }
}

// ----------------------------------------------------------------- Frame ---

pub struct Frame(*mut ff::AVFrame);
unsafe impl Send for Frame {}

impl Frame {
    pub fn new() -> Self {
        let f = unsafe { ff::av_frame_alloc() };
        assert!(!f.is_null(), "av_frame_alloc failed");
        Frame(f)
    }
    pub fn as_ptr(&self) -> *const ff::AVFrame {
        self.0
    }
    pub fn as_mut_ptr(&mut self) -> *mut ff::AVFrame {
        self.0
    }
    pub fn nb_samples(&self) -> usize {
        unsafe { (*self.0).nb_samples.max(0) as usize }
    }
    pub fn format(&self) -> ff::AVSampleFormat {
        unsafe { (*self.0).format }
    }
    pub fn sample_rate(&self) -> i32 {
        unsafe { (*self.0).sample_rate }
    }
    pub fn channels(&self) -> usize {
        unsafe { (*self.0).ch_layout.nb_channels.max(0) as usize }
    }
    pub fn pts(&self) -> i64 {
        unsafe { (*self.0).pts }
    }
    pub fn set_pts(&mut self, pts: i64) {
        unsafe { (*self.0).pts = pts }
    }
    pub fn unref(&mut self) {
        unsafe { ff::av_frame_unref(self.0) }
    }
    pub fn duration(&self) -> i64 {
        unsafe { (*self.0).duration }
    }
    pub fn set_duration(&mut self, d: i64) {
        unsafe { (*self.0).duration = d }
    }
    pub fn time_base(&self) -> ff::AVRational {
        unsafe { (*self.0).time_base }
    }
    pub fn set_time_base(&mut self, tb: ff::AVRational) {
        unsafe { (*self.0).time_base = tb }
    }
    /// A new reference to the same data (`av_frame_ref`).
    pub fn new_ref(&self) -> crate::error::Result<Frame> {
        let new = Frame::new();
        crate::error::check(unsafe { ff::av_frame_ref(new.0, self.0) }, || {
            "av_frame_ref".into()
        })?;
        Ok(new)
    }
    /// Moves the frame's references into a new frame, leaving `self` blank.
    pub fn take(&mut self) -> Frame {
        let new = Frame::new();
        unsafe { ff::av_frame_move_ref(new.0, self.0) };
        new
    }

    /// Appends the samples of this audio frame to `out` as packed
    /// little-endian bytes (interleaving planar formats). Values are copied
    /// verbatim, never converted.
    pub fn append_packed_bytes(&self, out: &mut Vec<u8>) {
        unsafe {
            let f = &*self.0;
            let fmt = f.format;
            let bps = ff::av_get_bytes_per_sample(fmt) as usize;
            let ch = f.ch_layout.nb_channels as usize;
            let n = f.nb_samples as usize;
            if ff::av_sample_fmt_is_planar(fmt) == 0 {
                let src = std::slice::from_raw_parts(*f.extended_data, n * ch * bps);
                out.extend_from_slice(src);
            } else {
                out.reserve(n * ch * bps);
                let planes: Vec<&[u8]> = (0..ch)
                    .map(|c| std::slice::from_raw_parts(*f.extended_data.add(c), n * bps))
                    .collect();
                for i in 0..n {
                    for p in &planes {
                        out.extend_from_slice(&p[i * bps..(i + 1) * bps]);
                    }
                }
            }
        }
    }
}

impl Frame {
    /// Non-cryptographic 64-bit fingerprint of the frame's audio: sample
    /// count, format, channel count, rate and the raw bytes of every plane
    /// (FNV-1a over little-endian `u64` words, four interleaved lanes). Used
    /// to prove that two decodes produced the same input; the timestamps are
    /// not part of it.
    pub fn content_hash(&self) -> u64 {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut lanes = [OFFSET; 4];
        let mut mix = |lane: usize, w: u64| {
            lanes[lane] = (lanes[lane] ^ w).wrapping_mul(PRIME);
        };
        unsafe {
            let f = &*self.0;
            let fmt = f.format;
            let bps = ff::av_get_bytes_per_sample(fmt).max(0) as usize;
            let ch = f.ch_layout.nb_channels.max(0) as usize;
            let n = f.nb_samples.max(0) as usize;
            mix(0, n as u64);
            mix(1, fmt as u32 as u64);
            mix(2, ch as u64);
            mix(3, f.sample_rate as u32 as u64);
            let (planes, len) = if ff::av_sample_fmt_is_planar(fmt) == 0 {
                (1, n * ch * bps)
            } else {
                (ch, n * bps)
            };
            let mut k = 0usize;
            for p in 0..planes {
                let ptr = *f.extended_data.add(p);
                if ptr.is_null() {
                    continue;
                }
                let bytes = std::slice::from_raw_parts(ptr, len);
                let (words, tail) = bytes.as_chunks::<8>();
                for w in words {
                    mix(k & 3, u64::from_le_bytes(*w));
                    k += 1;
                }
                if !tail.is_empty() {
                    let mut b = [0u8; 8];
                    b[..tail.len()].copy_from_slice(tail);
                    mix(k & 3, u64::from_le_bytes(b) ^ ((tail.len() as u64) << 56));
                    k += 1;
                }
            }
        }
        let mut h = OFFSET;
        for l in lanes {
            h = (h ^ l).wrapping_mul(PRIME);
        }
        h
    }
}

/// Recycles the buffers of packed audio frames (`AVBufferPool`), so that
/// the large frames of the 192 kHz chain are not allocated and returned to
/// the system for every chunk. Frames keep their buffer alive on their own;
/// a buffer goes back to the pool when its last reference is dropped, from
/// any thread. The pool grows (a new pool, the old one is released once its
/// buffers are back) when a frame does not fit.
pub struct FramePool {
    pool: *mut ff::AVBufferPool,
    size: usize,
}
// SAFETY: `av_buffer_pool_get` and the release of pooled buffers are
// thread-safe; the pool pointer itself is only used by its owner.
unsafe impl Send for FramePool {}

impl FramePool {
    pub fn new() -> Self {
        FramePool {
            pool: ptr::null_mut(),
            size: 0,
        }
    }

    fn get(&mut self, bytes: usize) -> Result<*mut ff::AVBufferRef> {
        if bytes > self.size || self.pool.is_null() {
            // Grow by at least a quarter so that slowly growing frame sizes
            // do not create a new pool every time.
            let size = bytes.max(self.size + self.size / 4).div_ceil(4096) * 4096;
            let pool = unsafe { ff::av_buffer_pool_init(size, None) };
            if pool.is_null() {
                return invalid("av_buffer_pool_init failed");
            }
            self.release();
            self.pool = pool;
            self.size = size;
        }
        let buf = unsafe { ff::av_buffer_pool_get(self.pool) };
        if buf.is_null() {
            return invalid("av_buffer_pool_get failed");
        }
        Ok(buf)
    }

    fn release(&mut self) {
        if !self.pool.is_null() {
            unsafe { ff::av_buffer_pool_uninit(&mut self.pool) };
        }
    }

    /// A packed (interleaved) audio frame of `nb` samples with a pooled
    /// buffer; the samples are not initialized. Same properties as
    /// `av_frame_get_buffer` gives (`format`, `sample_rate`, `ch_layout`,
    /// `nb_samples`, one data plane).
    pub fn packed_audio(
        &mut self,
        fmt: ff::AVSampleFormat,
        rate: i32,
        layout: &ChannelLayout,
        nb: usize,
    ) -> Result<Frame> {
        if unsafe { ff::av_sample_fmt_is_planar(fmt) } != 0 {
            return invalid("FramePool: planar sample format");
        }
        let bps = unsafe { ff::av_get_bytes_per_sample(fmt) }.max(0) as usize;
        let bytes = nb * layout.nb_channels() * bps;
        let (Ok(nb_c), Ok(bytes_c)) = (c_int::try_from(nb), c_int::try_from(bytes)) else {
            return invalid(format!("audio frame too large: {nb} samples"));
        };
        let buf = self.get(bytes.max(1))?;
        let mut f = Frame::new();
        unsafe {
            let p = f.as_mut_ptr();
            (*p).buf[0] = buf; // owned by the frame from here on
            (*p).format = fmt;
            (*p).sample_rate = rate;
            (*p).nb_samples = nb_c;
            check(
                ff::av_channel_layout_copy(&mut (*p).ch_layout, layout.as_ptr()),
                || "av_channel_layout_copy".into(),
            )?;
            (*p).data[0] = (*buf).data;
            (*p).linesize[0] = bytes_c;
            (*p).extended_data = (*p).data.as_mut_ptr();
        }
        Ok(f)
    }
}

impl Default for FramePool {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FramePool {
    fn drop(&mut self) {
        self.release();
    }
}

impl Frame {
    /// The samples of a packed `dbl` frame (`nb_samples * channels` values).
    ///
    /// # Safety
    /// The frame must be packed `AV_SAMPLE_FMT_DBL` with its data allocated.
    pub unsafe fn dbl_samples(&self) -> &[f64] {
        let n = self.nb_samples() * self.channels();
        if n == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(*(*self.0).extended_data as *const f64, n) }
    }

    /// Mutable view of [`Frame::dbl_samples`].
    ///
    /// # Safety
    /// As [`Frame::dbl_samples`]; additionally no other reference to the
    /// frame's buffer may be read or written while the slice is in use
    /// (a fresh frame from [`FramePool::packed_audio`] qualifies).
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn dbl_samples_mut(&mut self) -> &mut [f64] {
        let n = self.nb_samples() * self.channels();
        if n == 0 {
            return &mut [];
        }
        unsafe { std::slice::from_raw_parts_mut(*(*self.0).extended_data as *mut f64, n) }
    }
}

impl Default for Frame {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { ff::av_frame_free(&mut self.0) }
    }
}

// --------------------------------------------------------- ChannelLayout ---

/// Owned `AVChannelLayout`.
pub struct ChannelLayout(pub(crate) ff::AVChannelLayout);
unsafe impl Send for ChannelLayout {}

impl ChannelLayout {
    pub(crate) unsafe fn copy_from(src: *const ff::AVChannelLayout) -> Result<Self> {
        let mut l = ff::AVChannelLayout::default();
        check(unsafe { ff::av_channel_layout_copy(&mut l, src) }, || {
            "av_channel_layout_copy".into()
        })?;
        Ok(ChannelLayout(l))
    }
    /// Parses an FFmpeg layout description such as `5.1(side)`.
    pub fn from_description(s: &str) -> Result<Self> {
        let c = cstring(s)?;
        let mut l = ff::AVChannelLayout::default();
        check(
            unsafe { ff::av_channel_layout_from_string(&mut l, c.as_ptr()) },
            || format!("unknown channel layout '{s}'"),
        )?;
        Ok(ChannelLayout(l))
    }
    /// Same channels in the same order.
    pub fn same_as(&self, other: &ChannelLayout) -> bool {
        unsafe { ff::av_channel_layout_compare(&self.0, &other.0) == 0 }
    }
    pub fn nb_channels(&self) -> usize {
        self.0.nb_channels.max(0) as usize
    }
    /// FFmpeg's textual description, e.g. `5.1(side)`.
    pub fn describe(&self) -> String {
        let mut buf = [0 as std::os::raw::c_char; 256];
        let r = unsafe { ff::av_channel_layout_describe(&self.0, buf.as_mut_ptr(), buf.len()) };
        if r < 0 {
            format!("{} channels", self.0.nb_channels)
        } else {
            unsafe { cstr_opt(buf.as_ptr()) }.unwrap_or_default()
        }
    }
    pub fn as_ptr(&self) -> *const ff::AVChannelLayout {
        &self.0
    }
}

impl Clone for ChannelLayout {
    fn clone(&self) -> Self {
        unsafe { ChannelLayout::copy_from(&self.0) }.expect("channel layout copy")
    }
}

impl Drop for ChannelLayout {
    fn drop(&mut self) {
        unsafe { ff::av_channel_layout_uninit(&mut self.0) }
    }
}

// ----------------------------------------------------------- CodecParams ---

/// Owned copy of `AVCodecParameters` that can travel to worker threads.
pub struct CodecParams(*mut ff::AVCodecParameters);
unsafe impl Send for CodecParams {}

impl CodecParams {
    pub(crate) unsafe fn copy_from(src: *const ff::AVCodecParameters) -> Result<Self> {
        let p = unsafe { ff::avcodec_parameters_alloc() };
        assert!(!p.is_null(), "avcodec_parameters_alloc failed");
        let me = CodecParams(p);
        check(unsafe { ff::avcodec_parameters_copy(p, src) }, || {
            "avcodec_parameters_copy".into()
        })?;
        Ok(me)
    }
    pub(crate) unsafe fn from_context(ctx: *const ff::AVCodecContext) -> Result<Self> {
        let p = unsafe { ff::avcodec_parameters_alloc() };
        assert!(!p.is_null(), "avcodec_parameters_alloc failed");
        let me = CodecParams(p);
        check(
            unsafe { ff::avcodec_parameters_from_context(p, ctx) },
            || "avcodec_parameters_from_context".into(),
        )?;
        Ok(me)
    }
    pub fn as_ptr(&self) -> *const ff::AVCodecParameters {
        self.0
    }
    pub fn codec_id(&self) -> ff::AVCodecID {
        unsafe { (*self.0).codec_id }
    }
    pub fn bit_rate(&self) -> i64 {
        unsafe { (*self.0).bit_rate }
    }
    pub fn sample_rate(&self) -> i32 {
        unsafe { (*self.0).sample_rate }
    }
    pub fn channel_layout(&self) -> Result<ChannelLayout> {
        unsafe { ChannelLayout::copy_from(&(*self.0).ch_layout) }
    }
    /// Parameters of an audio stream, for tests: codec, layout description
    /// (`"N channels"` = known only by its count), rate, bit rate.
    #[cfg(test)]
    pub(crate) fn audio(id: ff::AVCodecID, layout: &str, rate: i32, bit_rate: i64) -> Self {
        let p = unsafe { ff::avcodec_parameters_alloc() };
        assert!(!p.is_null());
        unsafe {
            (*p).codec_type = ff::AVMEDIA_TYPE_AUDIO;
            (*p).codec_id = id;
            (*p).sample_rate = rate;
            (*p).bit_rate = bit_rate;
            match layout.strip_suffix(" channels") {
                Some(n) => {
                    ff::av_channel_layout_uninit(&mut (*p).ch_layout);
                    (*p).ch_layout.order = ff::AV_CHANNEL_ORDER_UNSPEC;
                    (*p).ch_layout.nb_channels = n.parse().unwrap();
                }
                None => {
                    let l = ChannelLayout::from_description(layout).unwrap();
                    ff::av_channel_layout_copy(&mut (*p).ch_layout, l.as_ptr());
                }
            }
        }
        CodecParams(p)
    }
    /// The ffmpeg CLI's `guess_input_channel_layout` (ffmpeg_demux.c) with
    /// the default `guess_layout_max`: a layout known only by its channel
    /// count (PCM in Matroska, for example) becomes the default layout for
    /// that count, e.g. 8 channels -> 7.1. Returns the guess.
    pub fn guess_channel_layout(&mut self) -> Option<String> {
        unsafe {
            let l = &mut (*self.0).ch_layout;
            if l.order != ff::AV_CHANNEL_ORDER_UNSPEC {
                return None;
            }
            let n = l.nb_channels;
            ff::av_channel_layout_uninit(l);
            ff::av_channel_layout_default(l, n);
            (l.order != ff::AV_CHANNEL_ORDER_UNSPEC)
                .then(|| ChannelLayout::copy_from(l).ok().map(|c| c.describe()))
                .flatten()
        }
    }
}

impl Drop for CodecParams {
    fn drop(&mut self) {
        unsafe { ff::avcodec_parameters_free(&mut self.0) }
    }
}

// ------------------------------------------------------------- InputFile ---

pub struct InputFile {
    ctx: *mut ff::AVFormatContext,
    /// Keeps the flag alive that `ctx`'s interrupt callback reads.
    _cancel: CancelToken,
}
unsafe impl Send for InputFile {}

/// libav* asks this before every read of the input file.
unsafe extern "C" fn interrupt(flag: *mut c_void) -> c_int {
    // SAFETY: `flag` is the token's flag, which `InputFile` keeps alive.
    c_int::from(unsafe { &*(flag as *const AtomicBool) }.load(Ordering::Relaxed))
}

impl InputFile {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_cancellable(path, &CancelToken::new())
    }

    /// Reads from this input fail once `cancel` is cancelled. That matters
    /// where one libav* call reads a lot: opening a file, or looking for the
    /// next packet of a stream that ended long before the others.
    pub fn open_cancellable(path: &Path, cancel: &CancelToken) -> Result<Self> {
        let failed = |e| match cancel.check() {
            Ok(()) => e,
            Err(cancelled) => cancelled,
        };
        let c = path_cstring(path)?;
        let mut ctx = unsafe { ff::avformat_alloc_context() };
        if ctx.is_null() {
            return invalid("avformat_alloc_context failed");
        }
        unsafe {
            (*ctx).interrupt_callback = ff::AVIOInterruptCB {
                callback: Some(interrupt),
                opaque: cancel.as_ptr() as *mut c_void,
            };
        }
        // frees `ctx` on failure
        check(
            unsafe { ff::avformat_open_input(&mut ctx, c.as_ptr(), ptr::null(), ptr::null_mut()) },
            || format!("cannot open {}", path.display()),
        )
        .map_err(failed)?;
        let me = InputFile {
            ctx,
            _cancel: cancel.clone(),
        };
        check(
            unsafe { ff::avformat_find_stream_info(ctx, ptr::null_mut()) },
            || format!("cannot read stream info of {}", path.display()),
        )
        .map_err(failed)?;
        Ok(me)
    }
    pub fn as_ptr(&self) -> *mut ff::AVFormatContext {
        self.ctx
    }
    pub fn nb_streams(&self) -> usize {
        unsafe { (*self.ctx).nb_streams as usize }
    }
    pub fn stream(&self, i: usize) -> *mut ff::AVStream {
        assert!(i < self.nb_streams());
        unsafe { *(*self.ctx).streams.add(i) }
    }
    pub fn stream_type(&self, i: usize) -> ff::AVMediaType {
        unsafe { (*(*self.stream(i)).codecpar).codec_type }
    }
    pub fn stream_time_base(&self, i: usize) -> ff::AVRational {
        unsafe { (*self.stream(i)).time_base }
    }
    /// Container start time in AV_TIME_BASE units, if known.
    pub fn start_time(&self) -> Option<i64> {
        let s = unsafe { (*self.ctx).start_time };
        (s != ff::AV_NOPTS_VALUE).then_some(s)
    }
    /// Duration in seconds, if known.
    pub fn duration_secs(&self) -> Option<f64> {
        let d = unsafe { (*self.ctx).duration };
        (d != ff::AV_NOPTS_VALUE && d > 0).then(|| d as f64 / ff::AV_TIME_BASE as f64)
    }
    pub fn format_name(&self) -> String {
        unsafe { cstr_opt((*(*self.ctx).iformat).name) }.unwrap_or_default()
    }
    /// Whether timestamps may jump within a file of this format (MPEG-TS).
    pub fn may_jump(&self) -> bool {
        unsafe { (*(*self.ctx).iformat).flags & ff::AVFMT_TS_DISCONT as i32 != 0 }
    }
    pub fn discard_all_except(&mut self, keep: &[usize]) {
        for i in 0..self.nb_streams() {
            if !keep.contains(&i) {
                unsafe { (*self.stream(i)).discard = ff::AVDISCARD_ALL };
            }
        }
    }
    /// Reads the next packet. Returns `Ok(false)` at end of file.
    pub fn read(&mut self, pkt: &mut Packet) -> Result<bool> {
        let r = unsafe { ff::av_read_frame(self.ctx, pkt.as_mut_ptr()) };
        if r == ff::AVERROR_EOF {
            return Ok(false);
        }
        check(r, || "av_read_frame".into())?;
        Ok(true)
    }
}

impl Drop for InputFile {
    fn drop(&mut self) {
        unsafe { ff::avformat_close_input(&mut self.ctx) }
    }
}

// --------------------------------------------------------------- Decoder ---

pub struct Decoder {
    ctx: *mut ff::AVCodecContext,
}
unsafe impl Send for Decoder {}

pub enum Recv {
    Got,
    Again,
    Eof,
}

impl Decoder {
    pub fn new(par: &CodecParams, pkt_timebase: ff::AVRational) -> Result<Self> {
        Self::open(par, pkt_timebase, true)
    }

    /// A decoder that leaves out the dynamic range compression that AC3 and
    /// E-AC3 streams may ask for, which FFmpeg applies by default.
    pub fn without_drc(par: &CodecParams, pkt_timebase: ff::AVRational) -> Result<Self> {
        Self::open(par, pkt_timebase, false)
    }

    fn open(par: &CodecParams, pkt_timebase: ff::AVRational, drc: bool) -> Result<Self> {
        unsafe {
            let codec = ff::avcodec_find_decoder(par.codec_id());
            if codec.is_null() {
                return invalid(format!(
                    "no decoder for codec {}",
                    codec_name(par.codec_id())
                ));
            }
            let ctx = ff::avcodec_alloc_context3(codec);
            assert!(!ctx.is_null());
            let me = Decoder { ctx };
            check(ff::avcodec_parameters_to_context(ctx, par.as_ptr()), || {
                "avcodec_parameters_to_context".into()
            })?;
            (*ctx).pkt_timebase = pkt_timebase;
            (*ctx).thread_count = 0; // "auto", as the ffmpeg CLI sets it
            if !drc {
                let r = ff::av_opt_set_double(
                    ctx as *mut _,
                    c"drc_scale".as_ptr(),
                    0.0,
                    ff::AV_OPT_SEARCH_CHILDREN as i32,
                );
                // the other decoders do not know the option
                if r != ff::AVERROR_OPTION_NOT_FOUND {
                    check(r, || "cannot set drc_scale".into())?;
                }
            }
            check(ff::avcodec_open2(ctx, codec, ptr::null_mut()), || {
                format!("cannot open decoder {}", codec_name(par.codec_id()))
            })?;
            Ok(me)
        }
    }
    pub fn as_ptr(&self) -> *mut ff::AVCodecContext {
        self.ctx
    }
    /// Sends a packet (`None` = flush). Returns the raw libav* code so the
    /// caller can decide how to treat corrupt input.
    pub fn send(&mut self, pkt: Option<&Packet>) -> c_int {
        unsafe { ff::avcodec_send_packet(self.ctx, pkt.map_or(ptr::null(), |p| p.as_ptr())) }
    }
    pub fn receive(&mut self, frame: &mut Frame) -> Result<Recv> {
        let r = unsafe { ff::avcodec_receive_frame(self.ctx, frame.as_mut_ptr()) };
        if r == ff::averror_eagain() {
            return Ok(Recv::Again);
        }
        if r == ff::AVERROR_EOF {
            return Ok(Recv::Eof);
        }
        check(r, || "avcodec_receive_frame".into())?;
        Ok(Recv::Got)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { ff::avcodec_free_context(&mut self.ctx) }
    }
}

// --------------------------------------------------------------- Encoder ---

/// Encoder parameters. Like the ffmpeg CLI (`enc_open` in fftools/ffmpeg_enc.c),
/// the encoder is opened on the first filtered frame and takes format, rate,
/// layout and — for encoders without variable frame size — the frame size
/// from that frame.
pub struct EncoderSetup {
    pub codec: *const ff::AVCodec,
    pub sample_fmt: ff::AVSampleFormat,
    pub sample_rate: i32,
    pub ch_layout: ChannelLayout,
    pub bit_rate: i64,
    pub global_header: bool,
    /// `nb_samples` of the first filtered frame.
    pub first_frame_samples: i32,
    /// `bits_per_raw_sample` reported by the decoder.
    pub decoder_bits_per_raw_sample: i32,
}

pub struct Encoder {
    ctx: *mut ff::AVCodecContext,
}
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn open(s: &EncoderSetup) -> Result<Self> {
        unsafe {
            let ctx = ff::avcodec_alloc_context3(s.codec);
            assert!(!ctx.is_null());
            let me = Encoder { ctx };
            (*ctx).sample_fmt = s.sample_fmt;
            (*ctx).sample_rate = s.sample_rate;
            check(
                ff::av_channel_layout_copy(&mut (*ctx).ch_layout, s.ch_layout.as_ptr()),
                || "ch_layout".into(),
            )?;
            (*ctx).time_base = ff::av_make_q(1, s.sample_rate);
            if s.bit_rate > 0 {
                (*ctx).bit_rate = s.bit_rate;
            }
            (*ctx).thread_count = 0; // "auto", as the ffmpeg CLI sets it
            let caps = (*s.codec).capabilities as u32;
            if caps & ff::AV_CODEC_CAP_VARIABLE_FRAME_SIZE == 0 {
                (*ctx).frame_size = s.first_frame_samples;
            }
            (*ctx).bits_per_raw_sample = s
                .decoder_bits_per_raw_sample
                .min(ff::av_get_bytes_per_sample(s.sample_fmt) << 3);
            if s.global_header {
                (*ctx).flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as c_int;
            }
            if caps & ff::AV_CODEC_CAP_ENCODER_REORDERED_OPAQUE != 0 {
                (*ctx).flags |= ff::AV_CODEC_FLAG_COPY_OPAQUE as c_int;
            }
            (*ctx).flags |= ff::AV_CODEC_FLAG_FRAME_DURATION as c_int;
            check(ff::avcodec_open2(ctx, s.codec, ptr::null_mut()), || {
                format!(
                    "cannot open encoder {}",
                    cstr_opt((*s.codec).name).unwrap_or_default()
                )
            })?;
            Ok(me)
        }
    }
    pub fn as_ptr(&self) -> *mut ff::AVCodecContext {
        self.ctx
    }
    pub fn time_base(&self) -> ff::AVRational {
        unsafe { (*self.ctx).time_base }
    }
    /// Frame size the CLI re-slices to (`enc_ctx->frame_size` after opening), if any.
    pub fn frame_samples(&self) -> Option<usize> {
        let fs = unsafe { (*self.ctx).frame_size };
        (fs > 0).then_some(fs as usize)
    }
    pub fn send(&mut self, frame: Option<&Frame>) -> Result<()> {
        let r =
            unsafe { ff::avcodec_send_frame(self.ctx, frame.map_or(ptr::null(), |f| f.as_ptr())) };
        check(r, || "avcodec_send_frame".into())?;
        Ok(())
    }
    pub fn receive(&mut self, pkt: &mut Packet) -> Result<Recv> {
        let r = unsafe { ff::avcodec_receive_packet(self.ctx, pkt.as_mut_ptr()) };
        if r == ff::averror_eagain() {
            return Ok(Recv::Again);
        }
        if r == ff::AVERROR_EOF {
            return Ok(Recv::Eof);
        }
        check(r, || "avcodec_receive_packet".into())?;
        Ok(Recv::Got)
    }
    pub fn params(&self) -> Result<CodecParams> {
        unsafe { CodecParams::from_context(self.ctx) }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { ff::avcodec_free_context(&mut self.ctx) }
    }
}

/// Sample formats an encoder accepts (`None` = unrestricted).
pub(crate) fn encoder_sample_fmts(codec: *const ff::AVCodec) -> Option<Vec<ff::AVSampleFormat>> {
    unsafe {
        let mut cfg: *const std::os::raw::c_void = ptr::null();
        let mut n: c_int = 0;
        let r = ff::avcodec_get_supported_config(
            ptr::null(),
            codec,
            ff::AV_CODEC_CONFIG_SAMPLE_FORMAT,
            0,
            &mut cfg,
            &mut n,
        );
        if r < 0 || cfg.is_null() {
            return None;
        }
        let s = std::slice::from_raw_parts(cfg as *const ff::AVSampleFormat, n as usize);
        Some(s.to_vec())
    }
}

/// Sample rates an encoder accepts (`None` = unrestricted).
pub(crate) fn encoder_sample_rates(codec: *const ff::AVCodec) -> Option<Vec<i32>> {
    unsafe {
        let mut cfg: *const std::os::raw::c_void = ptr::null();
        let mut n: c_int = 0;
        let r = ff::avcodec_get_supported_config(
            ptr::null(),
            codec,
            ff::AV_CODEC_CONFIG_SAMPLE_RATE,
            0,
            &mut cfg,
            &mut n,
        );
        if r < 0 || cfg.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts(cfg as *const c_int, n as usize).to_vec())
    }
}

pub fn find_encoder_by_name(name: &str) -> Result<*const ff::AVCodec> {
    let c = cstring(name)?;
    let codec = unsafe { ff::avcodec_find_encoder_by_name(c.as_ptr()) };
    if codec.is_null() {
        return invalid(format!("unknown encoder '{name}'"));
    }
    if unsafe { (*codec).type_ } != ff::AVMEDIA_TYPE_AUDIO {
        return invalid(format!("encoder '{name}' is not an audio encoder"));
    }
    Ok(codec)
}

/// Channel layouts an encoder accepts (`None` = unrestricted).
pub(crate) fn encoder_ch_layouts(codec: *const ff::AVCodec) -> Option<Vec<ChannelLayout>> {
    unsafe {
        let mut cfg: *const std::os::raw::c_void = ptr::null();
        let mut n: c_int = 0;
        let r = ff::avcodec_get_supported_config(
            ptr::null(),
            codec,
            ff::AV_CODEC_CONFIG_CHANNEL_LAYOUT,
            0,
            &mut cfg,
            &mut n,
        );
        if r < 0 || cfg.is_null() {
            return None;
        }
        std::slice::from_raw_parts(cfg as *const ff::AVChannelLayout, n as usize)
            .iter()
            .map(|l| ChannelLayout::copy_from(l))
            .collect::<Result<Vec<_>>>()
            .ok()
    }
}

/// Whether FFmpeg marks the encoder experimental: the ffmpeg CLI refuses it
/// without `-strict experimental` (FFmpeg's DTS and TrueHD encoders).
pub(crate) fn encoder_is_experimental(codec: *const ff::AVCodec) -> bool {
    unsafe { (*codec).capabilities & ff::AV_CODEC_CAP_EXPERIMENTAL as c_int != 0 }
}

pub fn find_encoder_by_id(id: ff::AVCodecID) -> Result<*const ff::AVCodec> {
    let codec = unsafe { ff::avcodec_find_encoder(id) };
    if codec.is_null() {
        return invalid(format!("no encoder available for codec {}", codec_name(id)));
    }
    Ok(codec)
}

pub(crate) fn encoder_name(codec: *const ff::AVCodec) -> String {
    unsafe { cstr_opt((*codec).name) }.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(ch: i32) -> ChannelLayout {
        let mut l = ff::AVChannelLayout::default();
        unsafe { ff::av_channel_layout_default(&mut l, ch) };
        ChannelLayout(l)
    }

    fn fill(f: &mut Frame, v: f64) {
        for x in unsafe { f.dbl_samples_mut() } {
            *x = v;
        }
    }

    #[test]
    fn decoder_without_dynamic_range_compression() {
        let scale = |d: &Decoder| {
            let mut v = -1.0;
            let flags = ff::AV_OPT_SEARCH_CHILDREN as i32;
            let ctx = d.as_ptr() as *mut std::os::raw::c_void;
            let r = unsafe { ff::av_opt_get_double(ctx, c"drc_scale".as_ptr(), flags, &mut v) };
            (r >= 0).then_some(v)
        };
        let tb = ff::av_make_q(1, 48000);
        for (id, has_it) in [
            (ff::AV_CODEC_ID_AC3, true),
            (ff::AV_CODEC_ID_EAC3, true),
            (ff::AV_CODEC_ID_FLAC, false),
            (ff::AV_CODEC_ID_TRUEHD, false),
        ] {
            let par = unsafe {
                let p = ff::avcodec_parameters_alloc();
                (*p).codec_type = ff::AVMEDIA_TYPE_AUDIO;
                (*p).codec_id = id;
                CodecParams(p)
            };
            // the default is the ffmpeg CLI's
            assert_eq!(
                scale(&Decoder::new(&par, tb).unwrap()),
                has_it.then_some(1.0)
            );
            let d = Decoder::without_drc(&par, tb).unwrap();
            assert_eq!(scale(&d), has_it.then_some(0.0));
        }
    }

    #[test]
    fn frame_pool_reuses_grows_and_outlives() {
        let lay = layout(2);
        let mut pool = FramePool::new();
        let mut a = pool
            .packed_audio(ff::AV_SAMPLE_FMT_DBL, 192_000, &lay, 1000)
            .unwrap();
        assert_eq!(a.nb_samples(), 1000);
        assert_eq!(a.channels(), 2);
        assert_eq!(unsafe { a.dbl_samples() }.len(), 2000);
        fill(&mut a, 1.5);
        let pa = unsafe { a.dbl_samples() }.as_ptr();
        // A second reference shares the buffer; the pool hands out another one.
        let a2 = a.new_ref().unwrap();
        let b = pool
            .packed_audio(ff::AV_SAMPLE_FMT_DBL, 192_000, &lay, 1000)
            .unwrap();
        assert_ne!(unsafe { b.dbl_samples() }.as_ptr(), pa);
        drop(a);
        assert!(unsafe { a2.dbl_samples() }.iter().all(|&x| x == 1.5));
        // Back in the pool once the last reference is gone.
        drop(a2);
        let c = pool
            .packed_audio(ff::AV_SAMPLE_FMT_DBL, 192_000, &lay, 999)
            .unwrap();
        assert_eq!(unsafe { c.dbl_samples() }.as_ptr(), pa);
        // A larger frame grows the pool; old frames stay valid after the
        // pool itself is gone.
        let mut d = pool
            .packed_audio(ff::AV_SAMPLE_FMT_DBL, 192_000, &lay, 100_000)
            .unwrap();
        fill(&mut d, -2.0);
        drop(pool);
        assert_eq!(unsafe { b.dbl_samples() }.len(), 2000);
        assert!(unsafe { d.dbl_samples() }.iter().all(|&x| x == -2.0));
        // Planar formats are refused.
        let mut p2 = FramePool::new();
        assert!(
            p2.packed_audio(ff::AV_SAMPLE_FMT_DBLP, 48_000, &lay, 10)
                .is_err()
        );
    }
}
