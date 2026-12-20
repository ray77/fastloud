// SPDX-License-Identifier: LGPL-2.1-or-later
//! Media pipeline.
//!
//! ```text
//!               +--> audio worker (decode -> loudnorm -> encode) --+
//! demux thread -+--> audio worker ...                              +--> mux thread
//!               +--> stream copy (video/subtitles/attachments) ----+
//! ```
//!
//! Each processed audio stream runs on its own thread. All queues are
//! bounded, so a slow stage applies backpressure to the demuxer and memory
//! stays constant. Video is never decoded.
//!
//! With several audio streams, [`TrackMode::Sequential`] (the default) runs
//! them one after the other instead: one analysis run per stream, then one
//! normalization run per stream; every stream but the last is encoded into a
//! packet spool ([`crate::spool`]) and the last run muxes the spooled packets
//! next to the stream it encodes. The output is the same as with
//! [`TrackMode::Parallel`].

use crate::av::{
    self, CodecParams, Decoder, Encoder, EncoderSetup, Frame, InputFile, Packet, Recv, codec_name,
    encoder_name, rescale,
};
use crate::cancel::CancelToken;
use crate::chain::{Backend, Chain, FilmChain, InTraceMode};
use crate::error::{Error, Result, invalid};
use crate::film::{FilmParams, FilmPlan, FilmStats};
use crate::graph::SinkSpec;
use crate::mux::OutputFile;
use crate::native::loudnorm::InTrace;
use crate::os;
use crate::packet_ts::DemuxTs;
use crate::params::{LoudnormParams, Measured};
use crate::progress::{Clock, Overall, Prog, REPORT_EVERY};
pub use crate::progress::{Phase, Progress, ProgressFn};
use crate::spool::{SpoolFile, SpoolReader, SpoolWriter};
use crate::stats::LoudnormStats;
use crate::timing::{AudioTs, Slicer};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use fastloud_ffi as ff;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Packets queued per audio worker (~1.5 s of AC3 at 32 ms per packet).
const WORKER_QUEUE: usize = 48;
/// Packets queued for the muxer.
const MUX_QUEUE: usize = 256;
/// Filtered frames queued per encoder thread.
const ENCODER_QUEUE: usize = 32;
/// Time span the muxer's held packets may cover before the oldest goes out
/// without waiting for the encoded audio (seconds). Far above the normal lag
/// of the encoded audio (decoder, loudnorm look-ahead, encoder: a few
/// seconds); reached only when an encoded stream has a long gap or ended
/// before the other streams.
const HOLD_MAX_SPAN_SECS: i64 = 30;
/// Bytes the muxer's held packets may take before the oldest goes out anyway.
const HOLD_MAX_BYTES: usize = 512 << 20;
/// Bytes the muxer buffers while it still waits for an encoded stream's first
/// frame (it cannot write the header before); beyond this the run fails, like
/// the ffmpeg CLI's "Too many packets buffered".
const PRE_HEADER_MAX_BYTES: usize = 1 << 30;

// ------------------------------------------------------------ public API ---

/// Which audio streams to process (indices count audio streams only, like
/// `-map 0:a:N`).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub enum AudioSelection {
    /// Every audio stream.
    #[default]
    All,
    /// These streams, e.g. `vec![0]` for the first one.
    Indices(Vec<usize>),
    /// One stream per entry, found in each file by its properties.
    Tracks(Vec<AudioTrack>),
}

/// One audio stream of an [`AudioSelection`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioTrack {
    /// `a:N`
    Index(usize),
    /// The first stream in this language (ISO 639 code, e.g. `ger`, `deu`, `de`).
    Language(String),
    /// The stream marked as default, else the first one.
    Default,
}

impl AudioTrack {
    fn parse(s: &str) -> Result<Self> {
        let p = s.trim();
        let n = p.trim_start_matches("a:");
        if let Ok(n) = n.parse::<usize>() {
            Ok(AudioTrack::Index(n))
        } else if p.eq_ignore_ascii_case("default") {
            Ok(AudioTrack::Default)
        } else if matches!(p.len(), 2 | 3)
            && p.bytes().all(|b| b.is_ascii_alphabetic())
            && !p.eq_ignore_ascii_case("all")
        {
            Ok(AudioTrack::Language(p.to_ascii_lowercase()))
        } else {
            invalid(format!(
                "invalid audio stream '{p}' (expected an index, a language code or `default`)"
            ))
        }
    }

    /// Resolves to an absolute stream index; `audio` are the audio streams of `input`.
    fn resolve(&self, input: &InputFile, audio: &[usize]) -> Result<usize> {
        match self {
            AudioTrack::Index(n) => audio.get(*n).copied().ok_or_else(|| {
                Error::Invalid(format!(
                    "audio stream a:{n} does not exist ({} audio streams)",
                    audio.len()
                ))
            }),
            AudioTrack::Default => Ok(audio
                .iter()
                .copied()
                .find(|&si| {
                    let disposition = unsafe { (*input.stream(si)).disposition };
                    disposition & ff::AV_DISPOSITION_DEFAULT as i32 != 0
                })
                .unwrap_or(audio[0])),
            AudioTrack::Language(want) => {
                let langs: Vec<String> = audio
                    .iter()
                    .map(|&si| {
                        unsafe { av::dict_entries((*input.stream(si)).metadata) }
                            .into_iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("language"))
                            .map_or_else(|| "und".into(), |(_, v)| v)
                    })
                    .collect();
                match langs.iter().position(|l| same_language(l, want)) {
                    Some(n) => Ok(audio[n]),
                    None => {
                        let have: Vec<String> = langs
                            .iter()
                            .enumerate()
                            .map(|(n, l)| format!("a:{n} {l}"))
                            .collect();
                        invalid(format!(
                            "no audio stream in language '{want}' (found: {})",
                            have.join(", ")
                        ))
                    }
                }
            }
        }
    }
}

impl std::fmt::Display for AudioTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AudioTrack::Index(n) => write!(f, "a:{n}"),
            AudioTrack::Language(l) => f.write_str(l),
            AudioTrack::Default => f.write_str("default"),
        }
    }
}

/// Compares two ISO 639 codes: 639-1 (`de`), 639-2/T (`deu`) and 639-2/B
/// (`ger`) name the same language; a region (`de-AT`) is ignored.
fn same_language(a: &str, b: &str) -> bool {
    /// Languages with a 639-1 code that are common in media files or have
    /// two different 639-2 codes.
    const CODES: &[&[&str]] = &[
        &["ar", "ara"],
        &["bg", "bul"],
        &["bo", "bod", "tib"],
        &["ca", "cat"],
        &["cs", "ces", "cze"],
        &["cy", "cym", "wel"],
        &["da", "dan"],
        &["de", "deu", "ger"],
        &["el", "ell", "gre"],
        &["en", "eng"],
        &["es", "spa"],
        &["et", "est"],
        &["eu", "eus", "baq"],
        &["fa", "fas", "per"],
        &["fi", "fin"],
        &["fr", "fra", "fre"],
        &["he", "heb"],
        &["hi", "hin"],
        &["hr", "hrv"],
        &["hu", "hun"],
        &["hy", "hye", "arm"],
        &["id", "ind"],
        &["is", "isl", "ice"],
        &["it", "ita"],
        &["ja", "jpn"],
        &["ka", "kat", "geo"],
        &["ko", "kor"],
        &["lt", "lit"],
        &["lv", "lav"],
        &["mi", "mri", "mao"],
        &["mk", "mkd", "mac"],
        &["ms", "msa", "may"],
        &["my", "mya", "bur"],
        &["nl", "nld", "dut"],
        &["no", "nor"],
        &["pl", "pol"],
        &["pt", "por"],
        &["ro", "ron", "rum"],
        &["ru", "rus"],
        &["sk", "slk", "slo"],
        &["sl", "slv"],
        &["sq", "sqi", "alb"],
        &["sr", "srp"],
        &["sv", "swe"],
        &["th", "tha"],
        &["tr", "tur"],
        &["uk", "ukr"],
        &["vi", "vie"],
        &["zh", "zho", "chi"],
    ];
    let base = |s: &str| {
        let s = s.split(['-', '_']).next().unwrap_or(s);
        s.trim().to_ascii_lowercase()
    };
    let (a, b) = (base(a), base(b));
    a == b
        || CODES
            .iter()
            .any(|c| c.contains(&a.as_str()) && c.contains(&b.as_str()))
}

impl AudioSelection {
    /// `all`, or a comma-separated list with one stream per entry: an index
    /// (`0` or `a:0`), a language code or `default`.
    pub fn parse(s: &str) -> Result<Self> {
        if s.trim().eq_ignore_ascii_case("all") {
            return Ok(AudioSelection::All);
        }
        let v = s
            .split(',')
            .map(AudioTrack::parse)
            .collect::<Result<Vec<_>>>()?;
        let indices: Option<Vec<usize>> = v
            .iter()
            .map(|t| match t {
                AudioTrack::Index(n) => Some(*n),
                _ => None,
            })
            .collect();
        Ok(match indices {
            Some(ix) => AudioSelection::Indices(ix),
            None => AudioSelection::Tracks(v),
        })
    }

    /// Resolves to absolute stream indices of `input`.
    pub(crate) fn resolve(&self, input: &InputFile) -> Result<Vec<usize>> {
        let audio: Vec<usize> = (0..input.nb_streams())
            .filter(|&i| input.stream_type(i) == ff::AVMEDIA_TYPE_AUDIO)
            .collect();
        if audio.is_empty() {
            return invalid("input has no audio streams");
        }
        let tracks: Vec<AudioTrack> = match self {
            AudioSelection::All => return Ok(audio),
            AudioSelection::Indices(ix) => ix.iter().map(|&n| AudioTrack::Index(n)).collect(),
            AudioSelection::Tracks(v) => v.clone(),
        };
        if tracks.is_empty() {
            return invalid("no audio stream selected");
        }
        let mut out = Vec::with_capacity(tracks.len());
        for t in &tracks {
            let si = t.resolve(input, &audio)?;
            if out.contains(&si) {
                let n = audio.iter().position(|&x| x == si).unwrap_or(0);
                return invalid(format!("audio stream a:{n} selected twice"));
            }
            out.push(si);
        }
        Ok(out)
    }
}

impl std::fmt::Display for AudioSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |v: &[AudioTrack]| {
            v.iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        match self {
            AudioSelection::All => f.write_str("all"),
            AudioSelection::Indices(v) => {
                let v: Vec<_> = v.iter().map(|&n| AudioTrack::Index(n)).collect();
                f.write_str(&list(&v))
            }
            AudioSelection::Tracks(v) => f.write_str(&list(v)),
        }
    }
}

/// How several selected audio streams are processed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum TrackMode {
    /// One stream after the other (less CPU time; the default).
    #[default]
    Sequential,
    /// All streams at the same time (shorter wall time on idle cores).
    Parallel,
}

impl TrackMode {
    /// `sequential` or `parallel`.
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "sequential" => Ok(TrackMode::Sequential),
            "parallel" => Ok(TrackMode::Parallel),
            _ => invalid(format!("invalid track mode '{s}' (sequential or parallel)")),
        }
    }
}

/// Settings of a run that do not concern the sound or the output format.
/// Write it with `..Default::default()`: fields may be added.
#[derive(Clone, Debug, Default)]
pub struct CommonOptions {
    /// Which audio streams to normalize (default: all).
    pub audio: AudioSelection,
    /// Several selected audio streams: one after the other or all at once.
    pub tracks: TrackMode,
    /// Which loudnorm implementation runs (default: FastLoud's own engine,
    /// [`Backend::Native`]).
    pub backend: Backend,
    /// Compute SHA-256 over the PCM handed to the encoder / sink.
    pub hash_pcm: bool,
    /// Write that PCM (packed little-endian) to this directory.
    pub dump_pcm: Option<PathBuf>,
    /// Stops the call from another thread ([`Error::Cancelled`]).
    pub cancel: CancelToken,
}

// ---------------------------------------------------- measure replay (D12) ---

/// What pass 1 of a two-pass run leaves for pass 2 of one audio stream:
/// a fingerprint of every decoded frame and loudnorm's input-side measures.
#[derive(Clone, Debug)]
pub struct StreamTrace {
    input_index: usize,
    frames: Arc<Vec<u64>>,
    /// `None` for backends without a native loudnorm.
    ln: Option<Arc<InTrace>>,
}

/// The [`StreamTrace`]s of an analysis pass. Pass 2 may replay pass 1's
/// input measures instead of measuring again, but only while it provably
/// sees the same input: every decoded frame is compared with the fingerprint
/// pass 1 recorded, and any deviation fails pass 2 with
/// [`Error::ReplayMismatch`] (callers then rerun it without the trace).
#[derive(Clone, Debug, Default)]
pub struct PassTrace {
    streams: Vec<StreamTrace>,
    /// Test hook: pretend that this frame's fingerprint differed.
    corrupt_frame: Option<usize>,
}

impl PassTrace {
    /// Test hook for the fallback: makes pass 2 see a mismatch at frame
    /// `frame` of every stream.
    pub fn with_corrupt_frame(mut self, frame: usize) -> Self {
        self.corrupt_frame = Some(frame);
        self
    }

    /// Applies the test-only environment hook `FASTLOUD_TEST_CORRUPT_REPLAY=1`
    /// (forces a mismatch at the 3rd decoded frame so the fallback can be
    /// tested end-to-end).
    pub fn with_env_hook(self) -> Self {
        if std::env::var("FASTLOUD_TEST_CORRUPT_REPLAY").is_ok_and(|v| v == "1") {
            self.with_corrupt_frame(2)
        } else {
            self
        }
    }

    fn stream(&self, input_index: usize) -> Option<&StreamTrace> {
        self.streams.iter().find(|s| s.input_index == input_index)
    }
}

/// Whether two-pass runs may replay pass 1's measures: on unless the
/// environment says `FASTLOUD_REPLAY=0`.
pub fn replay_enabled() -> bool {
    std::env::var("FASTLOUD_REPLAY").map_or(true, |v| v != "0")
}

/// How a worker treats the fingerprints of its decoded frames.
enum FrameCheck {
    Off,
    /// Pass 1: collect them.
    Record(Vec<u64>),
    /// Pass 2 with replay: compare each frame with the recorded one.
    Verify {
        expected: Arc<Vec<u64>>,
        pos: usize,
    },
}

/// What one pass found and did for one audio stream.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct StreamResult {
    /// Absolute input stream index.
    pub input_index: usize,
    /// Index among the input's audio streams (`a:N`).
    pub audio_index: usize,
    /// Output stream index (normalize only).
    pub output_index: Option<usize>,
    /// Name of FFmpeg's decoder.
    pub decoder: String,
    /// Channel layout of the source, e.g. `5.1(side)`.
    pub input_layout: String,
    /// Sample rate of the source, Hz.
    pub input_sample_rate: i32,
    /// Layout the stream was mixed down to before loudnorm (D17).
    pub downmix: Option<String>,
    /// Loudness before and after.
    pub stats: LoudnormStats,
    /// What the film mode did ([`normalize_film`] only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub film: Option<FilmStats>,
    #[serde(skip)]
    film_plan: Option<Arc<FilmPlan>>,
    /// Samples per channel that were decoded.
    pub samples_in: u64,
    /// Samples per channel that loudnorm delivered.
    pub samples_out: u64,
    /// Packets the decoder rejected. The run goes on without them, like the
    /// ffmpeg CLI.
    pub decode_errors: u64,
    /// Format of the PCM leaving the filter graph, e.g. `fltp@48000`.
    pub output_pcm: Option<String>,
    /// SHA-256 of that PCM, with [`CommonOptions::hash_pcm`].
    pub pcm_sha256: Option<String>,
    /// Name of FFmpeg's encoder (normalize only).
    pub encoder: Option<String>,
    /// Bit rate of the encoded stream in bit/s (normalize only).
    pub bit_rate: Option<i64>,
    /// Recorded by an analysis pass that was asked to; moved out into a
    /// [`PassTrace`] by [`analyze_traced`].
    #[serde(skip)]
    trace: Option<StreamTrace>,
    /// This pass took loudnorm's input measures from the analysis pass.
    #[serde(skip)]
    pub replayed: bool,
}

/// The result of one pass.
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct PassReport {
    /// Number of the pass (from 1).
    pub pass: u32,
    /// `analyze` or `normalize`.
    pub kind: &'static str,
    /// How long it took.
    pub seconds: f64,
    /// One entry per selected audio stream, in the order of the selection.
    pub streams: Vec<StreamResult>,
}

// ------------------------------------------------------- worker messages ---

enum MuxMsg {
    Ready {
        out_index: usize,
        par: CodecParams,
        time_base: ff::AVRational,
        /// Encoded in this pass (its packets come from an encoder thread,
        /// behind the demuxer), not replayed from a spool.
        live: bool,
    },
    Packet {
        out_index: usize,
        pkt: Packet,
        time_base: ff::AVRational,
    },
    /// A live stream sent its last packet.
    Done { out_index: usize },
}

/// What a run does with the sound.
#[derive(Clone)]
pub(crate) enum Job {
    Loudnorm(LoudnormParams),
    /// Film mode (D32): measure, or with a plan apply it.
    Film(FilmParams, Option<Arc<FilmPlan>>),
}

impl Job {
    fn validate(&self) -> Result<()> {
        match self {
            Job::Loudnorm(p) => p.validate(),
            Job::Film(p, _) => p.validate(),
        }
    }

    /// The job of pass 2 for a stream that pass 1 analyzed.
    fn after(&self, analysis: &StreamResult) -> Job {
        match self {
            Job::Loudnorm(p) => {
                let mut p = p.clone();
                match Measured::from_stats(&analysis.stats) {
                    Some(m) => p.measured = Some(m),
                    None => log::warn!(
                        "stream {}: analysis gave non-finite values (silence?); using single-pass dynamic mode",
                        analysis.input_index
                    ),
                }
                Job::Loudnorm(p)
            }
            Job::Film(p, _) => Job::Film(p.clone(), analysis.film_plan.clone()),
        }
    }
}

enum Sink {
    /// Analysis: output frames are discarded.
    Discard,
    /// Re-encode and send packets to the muxer. The encoder runs on its own
    /// thread ([`EncodeStage`]), like in the ffmpeg CLI, so encoding overlaps
    /// with decoding and filtering.
    Encode {
        codec: *const ff::AVCodec,
        sample_rate: Option<i32>,
        out_index: usize,
        /// Moved to the encoder thread when the worker starts.
        stage: Option<EncodeStage>,
        /// Frames (with the decoder's `bits_per_raw_sample`) to the encoder thread.
        to_enc: Option<Sender<(Frame, i32)>>,
        next_pts: i64,
        /// Filter output / encoder time base (`1/sample_rate`, as in the CLI).
        tb: ff::AVRational,
        /// Time base of the graph output link.
        sink_tb: ff::AVRational,
    },
    /// Write PCM in a fixed packed format to a writer.
    Pcm {
        sample_fmt: ff::AVSampleFormat,
        sample_rate: Option<i32>,
        out: Box<dyn Write + Send>,
    },
}
unsafe impl Send for Sink {}

struct Worker {
    backend: Backend,
    cancel: CancelToken,
    /// How far the last stage of this stream got (progress).
    clock: Clock,
    input_index: usize,
    audio_index: usize,
    job: Job,
    /// Mix down to this layout before loudnorm (D17).
    downmix: Option<String>,
    decoder: Decoder,
    pkt_tb: ff::AVRational,
    sink: Sink,
    graph: Option<Chain>,
    stats_path: PathBuf,
    /// Pass 1: record the input measures and frame fingerprints.
    record: bool,
    /// Pass 2: replay these if the chain accepts them.
    replay: Option<StreamTrace>,
    corrupt_frame: Option<usize>,
    check: FrameCheck,
    replayed: bool,
    // per-stream bookkeeping
    in_fmt: Option<(ff::AVSampleFormat, i32, usize)>,
    ts: AudioTs,
    /// Time base of the frames leaving the graph.
    out_tb: ff::AVRational,
    samples_in: u64,
    samples_out: u64,
    decode_errors: u64,
    hasher: Option<Sha256>,
    dump: Option<std::io::BufWriter<std::fs::File>>,
    pcm_buf: Vec<u8>,
    output_pcm: Option<String>,
    frame: Frame,
    out: Frame,
}

static STATS_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn stats_tmp_path(stream: usize) -> PathBuf {
    let n = STATS_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "fastloud-{}-{}-{}.json",
        std::process::id(),
        stream,
        n
    ))
}

impl Worker {
    fn run(mut self, rx: Receiver<Packet>) -> Result<StreamResult> {
        let stage = match &mut self.sink {
            Sink::Encode { stage, .. } => stage.take(),
            _ => None,
        };
        let Some(stage) = stage else {
            return self.run_stream(rx);
        };
        let name = format!("encode-{}", self.input_index);
        // `move`: the scope waits for the encoder thread, which waits for more
        // frames as long as `self` exists. After a panic in here only the
        // closure's end drops it (D29).
        std::thread::scope(move |s| {
            let (ftx, frx) = bounded::<(Frame, i32)>(ENCODER_QUEUE);
            if let Sink::Encode { to_enc, .. } = &mut self.sink {
                *to_enc = Some(ftx);
            }
            let h = std::thread::Builder::new()
                .name(name)
                .spawn_scoped(s, move || stage.run(frx))?;
            let res = self.run_stream(rx);
            // Close the queue (also on error) so the encoder thread ends.
            if let Sink::Encode { to_enc, .. } = &mut self.sink {
                *to_enc = None;
            }
            let enc = h.join().unwrap_or(Err(Error::Panic));
            match (res, enc) {
                (Ok(mut r), Ok((encoder, bit_rate))) => {
                    r.encoder = encoder;
                    r.bit_rate = bit_rate;
                    Ok(r)
                }
                // The worker only saw the closed queue: report the cause.
                (Err(Error::StageFailed), Err(e)) => Err(e),
                (Err(e), _) | (Ok(_), Err(e)) => Err(e),
            }
        })
    }

    fn run_stream(&mut self, rx: Receiver<Packet>) -> Result<StreamResult> {
        for pkt in rx.iter() {
            self.cancel.check()?;
            let r = self.decoder.send(Some(&pkt));
            drop(pkt);
            if r < 0 && r != ff::averror_eagain() {
                // Same policy as the ffmpeg CLI: report and continue.
                self.decode_errors += 1;
                log::warn!(
                    "stream {}: error decoding packet: {}",
                    self.input_index,
                    crate::error::av_err_str(r)
                );
            }
            self.drain_decoder()?;
        }
        // flush decoder, graph and encoder
        self.decoder.send(None);
        self.drain_decoder()?;
        if let FrameCheck::Verify { expected, pos } = &self.check
            && *pos != expected.len()
        {
            return Err(Error::ReplayMismatch(format!(
                "{pos} frames decoded, the analysis pass saw {}",
                expected.len()
            )));
        }
        if let Some(g) = self.graph.as_mut() {
            g.push(None)?;
            self.drain_graph()?;
        }
        self.flush_sink()?;
        let decoder =
            unsafe { av::cstr_opt((*(*self.decoder.as_ptr()).codec).name) }.unwrap_or_default();
        let (layout, rate) = unsafe {
            let c = self.decoder.as_ptr();
            (
                av::ChannelLayout::copy_from(&(*c).ch_layout)?.describe(),
                (*c).sample_rate,
            )
        };
        let graph = self.graph.take().ok_or_else(|| {
            Error::Invalid(format!(
                "stream {}: no audio could be decoded",
                self.input_index
            ))
        })?;
        let replayed = graph.replaying();
        let mut stats = graph.finish()?.ok_or_else(|| {
            if replayed {
                Error::ReplayMismatch("fewer chunks than recorded".into())
            } else {
                Error::Stats("loudnorm wrote no statistics".into())
            }
        })?;
        let trace = match std::mem::replace(&mut self.check, FrameCheck::Off) {
            FrameCheck::Record(frames) => Some(StreamTrace {
                input_index: self.input_index,
                frames: Arc::new(frames),
                ln: stats.trace.take(),
            }),
            _ => None,
        };
        stats.trace = None;
        let film_plan = stats.film.take();
        if let Some(d) = self.dump.as_mut() {
            d.flush()?;
        }
        let output_index = match &self.sink {
            Sink::Encode { out_index, .. } => Some(*out_index),
            _ => None,
        };
        Ok(StreamResult {
            input_index: self.input_index,
            audio_index: self.audio_index,
            output_index,
            decoder,
            input_layout: layout,
            input_sample_rate: rate,
            downmix: self.downmix.clone(),
            stats,
            film: film_plan.as_ref().map(|p| p.stats.clone()),
            film_plan,
            samples_in: self.samples_in,
            samples_out: self.samples_out,
            decode_errors: self.decode_errors,
            output_pcm: self.output_pcm.clone(),
            pcm_sha256: self.hasher.take().map(|h| hex(&h.finalize())),
            // Filled in by `run` from the encoder thread.
            encoder: None,
            bit_rate: None,
            trace,
            replayed: self.replayed,
        })
    }

    fn drain_decoder(&mut self) -> Result<()> {
        loop {
            let mut frame = std::mem::take(&mut self.frame);
            let r = self.decoder.receive(&mut frame);
            let res = match r? {
                Recv::Got => self.on_decoded(&mut frame).map(|_| true),
                Recv::Again | Recv::Eof => Ok(false),
            };
            frame.unref();
            self.frame = frame;
            if !res? {
                return Ok(());
            }
        }
    }

    fn on_decoded(&mut self, frame: &mut Frame) -> Result<()> {
        let n = frame.nb_samples();
        let rate = frame.sample_rate();
        let shape = (frame.format(), rate, frame.channels());
        match self.in_fmt {
            None => self.in_fmt = Some(shape),
            Some(s) if s != shape => {
                return invalid(format!(
                    "stream {}: audio format changes mid-stream ({}@{} {}ch -> {}@{} {}ch); not supported yet",
                    self.input_index,
                    av::sample_fmt_name(s.0),
                    s.1,
                    s.2,
                    av::sample_fmt_name(shape.0),
                    shape.1,
                    shape.2
                ));
            }
            _ => {}
        }
        // Sample-accurate timestamps in 1/sample_rate, exactly like the CLI.
        let tb = ff::av_make_q(1, rate);
        self.ts.process(frame, self.pkt_tb);
        self.samples_in += n as u64;

        if self.graph.is_none() {
            self.init_graph(frame, tb)?;
        }
        match &mut self.check {
            FrameCheck::Off => {}
            FrameCheck::Record(v) => v.push(frame.content_hash()),
            FrameCheck::Verify { expected, pos } => {
                let mut want = expected.get(*pos).copied();
                if self.corrupt_frame == Some(*pos) {
                    want = want.map(|h| !h);
                }
                if want != Some(frame.content_hash()) {
                    return Err(Error::ReplayMismatch(format!(
                        "decoded frame {pos} differs from the analysis pass"
                    )));
                }
                *pos += 1;
            }
        }
        self.graph.as_mut().unwrap().push(Some(frame))?;
        self.drain_graph()
    }

    fn init_graph(&mut self, first: &Frame, tb: ff::AVRational) -> Result<()> {
        let layout = unsafe { av::ChannelLayout::copy_from(&(*first.as_ptr()).ch_layout)? };
        let spec = match &self.sink {
            Sink::Discard => SinkSpec {
                downmix: self.downmix.clone(),
                ..SinkSpec::default()
            },
            Sink::Encode {
                codec, sample_rate, ..
            } => {
                let rate = sample_rate.unwrap_or(first.sample_rate());
                if let Some(rates) = av::encoder_sample_rates(*codec)
                    && !rates.contains(&rate)
                {
                    return invalid(format!(
                        "encoder {} does not support {rate} Hz (supported: {rates:?})",
                        encoder_name(*codec)
                    ));
                }
                SinkSpec {
                    sample_fmts: av::encoder_sample_fmts(*codec),
                    sample_rate: Some(rate),
                    ch_layout: Some(self.downmix.clone().unwrap_or_else(|| layout.describe())),
                    downmix: self.downmix.clone(),
                }
            }
            Sink::Pcm {
                sample_fmt,
                sample_rate,
                ..
            } => SinkSpec {
                sample_fmts: Some(vec![*sample_fmt]),
                sample_rate: Some(sample_rate.unwrap_or(first.sample_rate())),
                ch_layout: Some(layout.describe()),
                downmix: None,
            },
        };
        let mode = match (&self.replay, self.record) {
            (Some(StreamTrace { ln: Some(t), .. }), _) => InTraceMode::Replay(t.clone()),
            (_, true) => InTraceMode::Record,
            _ => InTraceMode::Off,
        };
        let graph = match &self.job {
            Job::Loudnorm(p) => Chain::new_traced(
                self.backend,
                first,
                tb,
                p,
                &spec,
                Some(&self.stats_path),
                mode,
            )?,
            Job::Film(p, plan) => Chain::Film(FilmChain::new(first, tb, p, plan.clone(), &spec)?),
        };
        if graph.replaying()
            && let Some(t) = self.replay.take()
        {
            log::debug!(
                "stream {}: replaying the analysis pass's input measures",
                self.input_index
            );
            self.replayed = true;
            self.check = FrameCheck::Verify {
                expected: t.frames,
                pos: 0,
            };
        }
        let sf = graph.sink_format()?;
        self.output_pcm = Some(format!(
            "{}@{}",
            av::sample_fmt_name(sf.sample_fmt),
            sf.sample_rate
        ));

        self.out_tb = sf.time_base;
        if let Sink::Encode { tb, sink_tb, .. } = &mut self.sink {
            *sink_tb = sf.time_base;
            *tb = ff::av_make_q(1, sf.sample_rate);
        }
        self.graph = Some(graph);
        Ok(())
    }

    fn drain_graph(&mut self) -> Result<()> {
        loop {
            self.cancel.check()?;
            let mut out = std::mem::take(&mut self.out);
            let r = self.graph.as_mut().unwrap().pull(&mut out);
            let res = match r? {
                Recv::Got => self.consume(&mut out).map(|_| true),
                Recv::Again | Recv::Eof => Ok(false),
            };
            out.unref();
            self.out = out;
            if !res? {
                return Ok(());
            }
        }
    }

    /// Handles one frame leaving the filter graph.
    fn consume(&mut self, out: &mut Frame) -> Result<()> {
        self.samples_out += out.nb_samples() as u64;
        let need_bytes =
            self.hasher.is_some() || self.dump.is_some() || matches!(self.sink, Sink::Pcm { .. });
        if need_bytes {
            self.pcm_buf.clear();
            out.append_packed_bytes(&mut self.pcm_buf);
            if let Some(h) = self.hasher.as_mut() {
                h.update(&self.pcm_buf);
            }
            if let Some(d) = self.dump.as_mut() {
                d.write_all(&self.pcm_buf)?;
            }
        }
        match &mut self.sink {
            Sink::Discard => {
                let dur = rescale(
                    out.nb_samples() as i64,
                    ff::av_make_q(1, out.sample_rate()),
                    self.out_tb,
                );
                self.clock.set(out.pts(), dur, self.out_tb);
                Ok(())
            }
            Sink::Pcm { out: w, .. } => Ok(w.write_all(&self.pcm_buf)?),
            Sink::Encode { .. } => self.encode_frame(out),
        }
    }

    /// Timestamps like the CLI's filter output stage, then hands the frame
    /// to the encoder thread.
    fn encode_frame(&mut self, out: &mut Frame) -> Result<()> {
        let dec_bprs = unsafe { (*self.decoder.as_ptr()).bits_per_raw_sample };
        let Sink::Encode {
            to_enc,
            next_pts,
            tb,
            sink_tb,
            ..
        } = &mut self.sink
        else {
            unreachable!()
        };
        let pts = if out.pts() != ff::AV_NOPTS_VALUE {
            rescale(out.pts(), *sink_tb, *tb)
        } else {
            *next_pts
        };
        let dur = rescale(
            out.nb_samples() as i64,
            ff::av_make_q(1, out.sample_rate()),
            *tb,
        );
        out.set_pts(pts);
        out.set_duration(dur);
        out.set_time_base(*tb);
        *next_pts = pts + dur;
        to_enc
            .as_ref()
            .expect("encoder queue")
            .send((out.take(), dec_bprs))
            .map_err(|_| Error::StageFailed)
    }

    fn flush_sink(&mut self) -> Result<()> {
        match &mut self.sink {
            Sink::Encode { to_enc, .. } => {
                // EOF for the encoder thread.
                *to_enc = None;
                Ok(())
            }
            Sink::Pcm { out, .. } => Ok(out.flush()?),
            _ => Ok(()),
        }
    }
}

fn drain_encoder(
    enc: &mut Encoder,
    pkt: &mut Packet,
    tx: &Sender<MuxMsg>,
    out_index: usize,
    clock: &Clock,
) -> Result<()> {
    loop {
        match enc.receive(pkt)? {
            Recv::Got => {
                let time_base = enc.time_base();
                let (ts, dur) = (packet_ts(pkt), pkt.duration());
                tx.send(MuxMsg::Packet {
                    out_index,
                    pkt: pkt.take(),
                    time_base,
                })
                .map_err(|_| Error::StageFailed)?;
                clock.set(ts, dur, time_base);
            }
            Recv::Again | Recv::Eof => return Ok(()),
        }
    }
}

/// Encoder of one output stream (own thread). Opened on the first frame like
/// the CLI's `enc_open` (format, rate, layout and — for encoders without
/// variable frame size — frame size from that frame), re-slices like the CLI
/// sync queue, sends packets to the muxer.
struct EncodeStage {
    codec: *const ff::AVCodec,
    bit_rate: i64,
    global_header: bool,
    out_index: usize,
    tx: Sender<MuxMsg>,
    encoder: Option<Encoder>,
    slicer: Option<Slicer>,
    pkt: Packet,
    cancel: CancelToken,
    clock: Clock,
}
unsafe impl Send for EncodeStage {}

impl EncodeStage {
    fn new(
        codec: *const ff::AVCodec,
        bit_rate: i64,
        global_header: bool,
        out_index: usize,
        tx: Sender<MuxMsg>,
        cancel: CancelToken,
    ) -> Self {
        EncodeStage {
            codec,
            bit_rate,
            global_header,
            out_index,
            tx,
            encoder: None,
            slicer: None,
            pkt: Packet::new(),
            cancel,
            clock: Clock::default(),
        }
    }

    /// Returns the encoder name and bit rate.
    fn run(mut self, rx: Receiver<(Frame, i32)>) -> Result<(Option<String>, Option<i64>)> {
        for (f, dec_bprs) in rx.iter() {
            self.cancel.check()?;
            self.frame(f, dec_bprs)?;
        }
        self.flush()?;
        if self.encoder.is_some() {
            // the muxer stops waiting for this stream; it may be gone already
            let _ = self.tx.send(MuxMsg::Done {
                out_index: self.out_index,
            });
        }
        Ok(match &self.encoder {
            Some(e) => unsafe {
                (
                    Some(encoder_name((*e.as_ptr()).codec)),
                    Some((*e.as_ptr()).bit_rate),
                )
            },
            None => (None, None),
        })
    }

    fn frame(&mut self, f: Frame, dec_bprs: i32) -> Result<()> {
        if self.encoder.is_none() {
            let enc = Encoder::open(&EncoderSetup {
                codec: self.codec,
                sample_fmt: f.format(),
                sample_rate: f.sample_rate(),
                ch_layout: unsafe { av::ChannelLayout::copy_from(&(*f.as_ptr()).ch_layout)? },
                bit_rate: self.bit_rate,
                global_header: self.global_header,
                first_frame_samples: f.nb_samples() as i32,
                decoder_bits_per_raw_sample: dec_bprs,
            })?;
            self.slicer = enc.frame_samples().map(Slicer::new);
            self.tx
                .send(MuxMsg::Ready {
                    out_index: self.out_index,
                    par: enc.params()?,
                    time_base: enc.time_base(),
                    live: true,
                })
                .map_err(|_| Error::StageFailed)?;
            self.encoder = Some(enc);
        }
        let enc = self.encoder.as_mut().unwrap();
        match &mut self.slicer {
            Some(sl) => {
                sl.push(f);
                while let Some(f) = sl.pop(false)? {
                    enc.send(Some(&f))?;
                    drain_encoder(enc, &mut self.pkt, &self.tx, self.out_index, &self.clock)?;
                }
                Ok(())
            }
            None => {
                enc.send(Some(&f))?;
                drain_encoder(enc, &mut self.pkt, &self.tx, self.out_index, &self.clock)
            }
        }
    }

    fn flush(&mut self) -> Result<()> {
        let Some(enc) = self.encoder.as_mut() else {
            return Ok(());
        };
        if let Some(sl) = &mut self.slicer {
            while let Some(f) = sl.pop(true)? {
                self.cancel.check()?;
                enc.send(Some(&f))?;
                drain_encoder(enc, &mut self.pkt, &self.tx, self.out_index, &self.clock)?;
            }
        }
        enc.send(None)?;
        drain_encoder(enc, &mut self.pkt, &self.tx, self.out_index, &self.clock)
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ------------------------------------------------------------- the runs ---

struct WorkerSpec {
    input_index: usize,
    audio_index: usize,
    job: Job,
    /// Mix down to this layout before loudnorm (D17).
    downmix: Option<String>,
    sink: Sink,
    /// Analysis pass of a run that may replay: record a trace.
    record: bool,
    /// Normalization pass: the trace of the analysis pass.
    replay: Option<StreamTrace>,
    corrupt_frame: Option<usize>,
}

fn make_worker(
    input: &InputFile,
    spec: WorkerSpec,
    common: &CommonOptions,
    pass: u32,
) -> Result<Worker> {
    let st = input.stream(spec.input_index);
    let mut par = unsafe { CodecParams::copy_from((*st).codecpar)? };
    if let Some(l) = par.guess_channel_layout() {
        log::debug!("stream {}: guessed channel layout {l}", spec.input_index);
    }
    let pkt_tb = input.stream_time_base(spec.input_index);
    let decoder = match spec.job {
        Job::Loudnorm(_) => Decoder::new(&par, pkt_tb)?,
        // two dynamic range compressions on top of each other pump
        Job::Film(..) => Decoder::without_drc(&par, pkt_tb)?,
    };
    let dump = match &common.dump_pcm {
        Some(dir) => {
            std::fs::create_dir_all(dir)?;
            let p = dir.join(format!("pass{pass}-a{}.pcm", spec.audio_index));
            Some(std::io::BufWriter::with_capacity(
                1 << 20,
                std::fs::File::create(p)?,
            ))
        }
        None => None,
    };
    let mut sink = spec.sink;
    let clock = Clock::default();
    if let Sink::Encode {
        stage: Some(stage), ..
    } = &mut sink
    {
        stage.clock = clock.clone();
    }
    Ok(Worker {
        backend: common.backend,
        cancel: common.cancel.clone(),
        clock,
        input_index: spec.input_index,
        audio_index: spec.audio_index,
        job: spec.job,
        downmix: spec.downmix,
        decoder,
        pkt_tb,
        sink,
        graph: None,
        stats_path: stats_tmp_path(spec.input_index),
        record: spec.record,
        replay: spec.replay,
        corrupt_frame: spec.corrupt_frame,
        check: if spec.record {
            FrameCheck::Record(Vec::new())
        } else {
            FrameCheck::Off
        },
        replayed: false,
        in_fmt: None,
        ts: AudioTs::default(),
        out_tb: ff::av_make_q(1, 1),
        samples_in: 0,
        samples_out: 0,
        decode_errors: 0,
        hasher: common.hash_pcm.then(Sha256::new),
        dump,
        pcm_buf: Vec::new(),
        output_pcm: None,
        frame: Frame::new(),
        out: Frame::new(),
    })
}

enum Route {
    Drop,
    Audio(usize),
    Copy(usize),
    /// To an audio worker and, unchanged, to an output stream (added track).
    Both {
        worker: usize,
        copy: usize,
    },
}

/// Where the encoded packets of a pass go.
enum MuxTarget {
    /// The output file; `pending` streams still have to announce their
    /// parameters before the header is written.
    File {
        out: OutputFile,
        pending: usize,
        rx: Receiver<MuxMsg>,
    },
    /// A packet spool for the single encoded stream of the pass.
    Spool {
        writer: SpoolWriter,
        rx: Receiver<MuxMsg>,
    },
}

/// What a spool pass leaves for the muxing pass.
struct SpoolOut {
    par: CodecParams,
    time_base: ff::AVRational,
}

/// An already encoded stream, read back from its spool and muxed in step
/// with the demuxer (so the muxer's interleaving queue stays short).
struct SpoolFeed {
    out_index: usize,
    time_base: ff::AVRational,
    par: Option<CodecParams>,
    reader: SpoolReader,
    next: Option<Packet>,
}

impl SpoolFeed {
    fn open(s: &SpooledStream, out_index: usize) -> Result<Self> {
        let mut reader = SpoolReader::open(s.file.path())?;
        let next = reader.next_packet()?;
        Ok(SpoolFeed {
            out_index,
            time_base: s.time_base,
            par: Some(unsafe { CodecParams::copy_from(s.par.as_ptr())? }),
            reader,
            next,
        })
    }

    /// Sends the queued packets up to `limit` (`None`: all of them) to the
    /// muxer; `Ok(false)` if the muxer is gone.
    fn send_until(
        &mut self,
        limit: Option<(i64, ff::AVRational)>,
        tx: &Sender<MuxMsg>,
    ) -> Result<bool> {
        while let Some(pkt) = &self.next {
            if let Some((ts, tb)) = limit {
                let own = if pkt.dts() != ff::AV_NOPTS_VALUE {
                    pkt.dts()
                } else {
                    pkt.pts()
                };
                if own != ff::AV_NOPTS_VALUE
                    && unsafe { ff::av_compare_ts(own, self.time_base, ts, tb) } > 0
                {
                    return Ok(true);
                }
            }
            let pkt = self.next.take().unwrap();
            let msg = MuxMsg::Packet {
                out_index: self.out_index,
                pkt,
                time_base: self.time_base,
            };
            if tx.send(msg).is_err() {
                return Ok(false);
            }
            self.next = self.reader.next_packet()?;
        }
        Ok(true)
    }
}

/// Demuxes `input`, dispatching packets according to `routes` and muxing the
/// spooled streams of `feeds` alongside; returns the first real error from
/// any stage.
#[allow(clippy::too_many_arguments)]
fn run_demux(
    mut input: InputFile,
    routes: Vec<Route>,
    workers: Vec<Worker>,
    mux: Option<MuxTarget>,
    mux_tx: Option<Sender<MuxMsg>>,
    mut feeds: Vec<SpoolFeed>,
    cancel: &CancelToken,
    progress: Option<Prog>,
) -> Result<(Vec<StreamResult>, Option<SpoolOut>)> {
    let mut progress = progress.map(|p| {
        let clocks = workers.iter().map(|w| w.clock.clone()).collect();
        p.run(input.duration_secs(), clocks)
    });

    std::thread::scope(|s| {
        // Every thread holds a sender; the channel closes when all have ended.
        let (running, ended) = bounded::<()>(0);
        let mut worker_tx = Vec::new();
        let mut worker_handles = Vec::new();
        for w in workers {
            let (tx, rx) = bounded::<Packet>(WORKER_QUEUE);
            worker_tx.push(tx);
            let name = format!("audio-{}", w.input_index);
            let running = running.clone();
            worker_handles.push(std::thread::Builder::new().name(name).spawn_scoped(
                s,
                move || {
                    let _running = running;
                    w.run(rx)
                },
            )?);
        }
        let mux_handle = match mux {
            Some(target) => {
                let name = match target {
                    MuxTarget::File { .. } => "mux",
                    MuxTarget::Spool { .. } => "spool",
                };
                let builder = std::thread::Builder::new().name(name.into());
                Some(builder.spawn_scoped(s, move || {
                    let _running = running;
                    match target {
                        MuxTarget::File { out, pending, rx } => {
                            run_mux(out, pending, rx, cancel).map(|()| None)
                        }
                        MuxTarget::Spool { writer, rx } => run_spool(writer, rx, cancel).map(Some),
                    }
                })?)
            }
            None => {
                drop(running);
                None
            }
        };
        let mut demux_err = None;
        for f in &mut feeds {
            let par = f.par.take().expect("parameters sent once");
            let msg = MuxMsg::Ready {
                out_index: f.out_index,
                par,
                time_base: f.time_base,
                live: false,
            };
            let tx = mux_tx.as_ref().expect("spool feed without muxer");
            if tx.send(msg).is_err() {
                break;
            }
        }

        let mut demux_ts = DemuxTs::new(&input);
        let mut pkt = Packet::new();
        let mut complete = false;
        'demux: loop {
            match input.read(&mut pkt) {
                Ok(true) => {}
                Ok(false) => {
                    complete = true;
                    break;
                }
                Err(e) => {
                    demux_err = Some(e);
                    break;
                }
            }
            if cancel.is_cancelled() {
                break;
            }
            let si = pkt.stream_index();
            if si >= routes.len() {
                pkt.unref();
                continue;
            }
            demux_ts.demuxed(&input, &mut pkt);
            if !feeds.is_empty() {
                let ts = demux_ts.dts(si);
                let tx = mux_tx.as_ref().expect("spool feed without muxer");
                for f in &mut feeds {
                    match f.send_until(Some((ts, ff::AV_TIME_BASE_Q)), tx) {
                        Ok(true) => {}
                        Ok(false) => break 'demux,
                        Err(e) => {
                            demux_err = Some(e);
                            break 'demux;
                        }
                    }
                }
            }
            if let Some(prog) = &mut progress {
                let ts = packet_ts(&pkt);
                if ts != ff::AV_NOPTS_VALUE {
                    let worker = match routes[si] {
                        Route::Audio(w) | Route::Both { worker: w, .. } => Some(w),
                        Route::Drop | Route::Copy(_) => None,
                    };
                    prog.demuxed(ts as f64 * ff::av_q2d(input.stream_time_base(si)), worker);
                    prog.tick();
                }
            }
            let send_copy = |ts: &mut DemuxTs, out_index, mut pkt: Packet| {
                if !ts.copied(si, &mut pkt) {
                    return true;
                }
                let tx = mux_tx.as_ref().expect("copy route without muxer");
                tx.send(MuxMsg::Packet {
                    out_index,
                    pkt,
                    time_base: input.stream_time_base(si),
                })
                .is_ok()
            };
            let ok = match routes[si] {
                Route::Drop => {
                    pkt.unref();
                    true
                }
                Route::Audio(w) => worker_tx[w].send(pkt.take()).is_ok(),
                Route::Copy(out_index) => send_copy(&mut demux_ts, out_index, pkt.take()),
                Route::Both { worker, copy } => match pkt.new_ref() {
                    Ok(dup) => {
                        send_copy(&mut demux_ts, copy, dup)
                            && worker_tx[worker].send(pkt.take()).is_ok()
                    }
                    Err(e) => {
                        demux_err = Some(e);
                        break 'demux;
                    }
                },
            };
            if !ok {
                break; // a downstream stage failed; its error is collected below
            }
        }
        if complete && demux_err.is_none() {
            let tx = mux_tx.as_ref();
            for f in &mut feeds {
                match f.send_until(None, tx.expect("spool feed without muxer")) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        demux_err = Some(e);
                        break;
                    }
                }
            }
        }
        drop(feeds);
        drop(worker_tx);
        drop(mux_tx);
        if complete
            && demux_err.is_none()
            && let Some(prog) = &mut progress
        {
            prog.finishing();
            while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(REPORT_EVERY) {
                prog.report();
            }
        }

        let mut first_err: Option<Error> = demux_err;
        let mut note = |e: Error| match (&first_err, &e) {
            (None, _) | (Some(Error::StageFailed), _) => first_err = Some(e),
            _ => {}
        };
        let mut results = Vec::new();
        for h in worker_handles {
            match h.join() {
                Ok(Ok(r)) => results.push(r),
                Ok(Err(e)) => note(e),
                Err(_) => note(Error::Panic),
            }
        }
        let mut spooled = None;
        if let Some(h) = mux_handle {
            match h.join() {
                Ok(Ok(sp)) => spooled = sp,
                Ok(Err(e)) => note(e),
                Err(_) => note(Error::Panic),
            }
        }
        // whatever the stages made of it: the run was asked to stop
        cancel.check()?;
        if let Some(e) = first_err {
            return Err(e);
        }
        if let Some(prog) = progress.take() {
            prog.end();
        }
        Ok((results, spooled))
    })
}

/// The muxer of a spool pass: stores the packets of its one encoded stream.
fn run_spool(
    mut writer: SpoolWriter,
    rx: Receiver<MuxMsg>,
    cancel: &CancelToken,
) -> Result<SpoolOut> {
    let mut out: Option<SpoolOut> = None;
    for msg in rx.iter() {
        cancel.check()?;
        match msg {
            MuxMsg::Ready { par, time_base, .. } => {
                if out.is_some() {
                    return invalid("spool pass with more than one encoded stream");
                }
                out = Some(SpoolOut { par, time_base });
            }
            MuxMsg::Packet { pkt, time_base, .. } => {
                let Some(o) = &out else {
                    return invalid("spooled packet before its stream parameters");
                };
                if (o.time_base.num, o.time_base.den) != (time_base.num, time_base.den) {
                    return invalid("spooled packets change their time base");
                }
                writer.write(&pkt)?;
            }
            MuxMsg::Done { .. } => {}
        }
    }
    writer.finish()?;
    // no parameters: the encoder never got a frame; the parallel muxer
    // reports that (header never written) as a failed stage too
    out.ok_or(Error::StageFailed)
}

/// Packets the muxer has but does not pass on yet: those of the copied and
/// spooled streams, until every live stream has caught up with them.
///
/// The demuxer runs ahead of the live (encoded) audio by everything buffered
/// in the decoder, the loudnorm chain and the encoder. libavformat's
/// interleaving waits for a packet of every stream, but only until the
/// buffered packets span `max_interleave_delta` (10 s); then it writes the
/// oldest anyway, and a later audio packet lands behind newer ones. Whether
/// that happens would depend on buffer sizes and timing. Holding the other
/// streams back here keeps the live audio level with them at the muxer
/// input, so the container gets the plain dts order every time, like the
/// ffmpeg CLI (whose audio lags by much less than 10 s).
struct Holdback {
    live: Vec<Live>,
    held: VecDeque<(usize, Packet, ff::AVRational)>,
    /// Bytes in `held`.
    bytes: usize,
    /// Latest time stamp in `held`.
    newest: Option<(i64, ff::AVRational)>,
    /// Packets that went out before every live stream had caught up.
    forced: u64,
}

/// A stream encoded in this pass, as far as the muxer has seen it.
struct Live {
    out_index: usize,
    /// Last time stamp (`None`: no packet yet).
    last: Option<(i64, ff::AVRational)>,
    done: bool,
}

impl Live {
    fn new(out_index: usize) -> Self {
        Live {
            out_index,
            last: None,
            done: false,
        }
    }
}

fn packet_ts(p: &Packet) -> i64 {
    if p.dts() != ff::AV_NOPTS_VALUE {
        p.dts()
    } else {
        p.pts()
    }
}

impl Holdback {
    fn new(live: Vec<Live>) -> Self {
        Holdback {
            live,
            held: VecDeque::new(),
            bytes: 0,
            newest: None,
            forced: 0,
        }
    }

    fn is_live(&self, out_index: usize) -> bool {
        self.live.iter().any(|l| l.out_index == out_index)
    }

    /// Takes a packet. One of a live stream comes back: it goes to the muxer
    /// after those that [`release`](Self::release) returns now.
    fn packet(
        &mut self,
        out_index: usize,
        pkt: Packet,
        tb: ff::AVRational,
    ) -> Option<(usize, Packet, ff::AVRational)> {
        if let Some(l) = self.live.iter_mut().find(|l| l.out_index == out_index) {
            let ts = packet_ts(&pkt);
            if ts != ff::AV_NOPTS_VALUE {
                l.last = Some((ts, tb));
            }
            return Some((out_index, pkt, tb));
        }
        let ts = packet_ts(&pkt);
        if ts != ff::AV_NOPTS_VALUE
            && self
                .newest
                .is_none_or(|(n, ntb)| (unsafe { ff::av_compare_ts(ts, tb, n, ntb) }) > 0)
        {
            self.newest = Some((ts, tb));
        }
        self.bytes += pkt.size();
        self.held.push_back((out_index, pkt, tb));
        None
    }

    fn done(&mut self, out_index: usize) {
        if let Some(l) = self.live.iter_mut().find(|l| l.out_index == out_index) {
            l.done = true;
        }
    }

    /// The next held packet every live stream has caught up with, or the
    /// oldest one when the held packets exceed the span or size limit (an
    /// encoded stream with a long gap must not make the muxer buffer the
    /// rest of the file; the ffmpeg CLI's muxer stops waiting after 10 s).
    fn release(&mut self) -> Option<(usize, Packet, ff::AVRational)> {
        let (_, p, tb) = self.held.front()?;
        let ts = packet_ts(p);
        let ready = ts == ff::AV_NOPTS_VALUE
            || self.live.iter().all(|l| {
                l.done
                    || l.last.is_some_and(|(lts, ltb)| unsafe {
                        ff::av_compare_ts(lts, ltb, ts, *tb) >= 0
                    })
            });
        let over = || {
            self.bytes > HOLD_MAX_BYTES
                || self.newest.is_some_and(|(n, ntb)| {
                    let span = rescale(
                        HOLD_MAX_SPAN_SECS * ff::AV_TIME_BASE as i64,
                        ff::AV_TIME_BASE_Q,
                        *tb,
                    );
                    (unsafe { ff::av_compare_ts(n, ntb, ts.saturating_add(span), *tb) }) > 0
                })
        };
        if !ready {
            if !over() {
                return None;
            }
            if self.forced == 0 {
                log::debug!(
                    "an encoded stream lags more than {HOLD_MAX_SPAN_SECS} s (gap or early end); writing the other streams without waiting"
                );
            }
            self.forced += 1;
        }
        let x = self.held.pop_front()?;
        self.bytes -= x.1.size();
        Some(x)
    }
}

#[cfg(test)]
mod holdback_tests {
    use super::*;

    const MS: ff::AVRational = ff::AVRational { num: 1, den: 1000 };
    const AUDIO: ff::AVRational = ff::AVRational { num: 1, den: 48000 };

    fn pkt(dts: i64) -> Packet {
        let mut p = Packet::new();
        unsafe {
            (*p.as_mut_ptr()).dts = dts;
            (*p.as_mut_ptr()).pts = dts;
        }
        p
    }

    fn drain(hb: &mut Holdback) -> Vec<(usize, i64)> {
        std::iter::from_fn(|| hb.release())
            .map(|(i, p, _)| (i, p.dts()))
            .collect()
    }

    #[test]
    fn held_until_every_live_stream_caught_up() {
        let mut hb = Holdback::new(vec![Live::new(1), Live::new(2)]);
        // video (0) runs ahead; no time stamp goes out at once
        assert!(hb.packet(0, pkt(ff::AV_NOPTS_VALUE), MS).is_none());
        assert_eq!(drain(&mut hb), vec![(0, ff::AV_NOPTS_VALUE)]);
        for t in [0, 40, 80, 120] {
            assert!(hb.packet(0, pkt(t), MS).is_none());
        }
        assert!(drain(&mut hb).is_empty(), "no live stream has a packet yet");
        // live packets pass straight through
        assert!(hb.packet(1, pkt(48 * 90), AUDIO).is_some());
        assert!(drain(&mut hb).is_empty(), "stream 2 still behind");
        assert!(hb.packet(2, pkt(48 * 40), AUDIO).is_some());
        assert_eq!(drain(&mut hb), vec![(0, 0), (0, 40)]);
        assert!(hb.packet(2, pkt(48 * 200), AUDIO).is_some());
        assert_eq!(drain(&mut hb), vec![(0, 80)]);
        // a finished stream no longer holds anything back
        hb.done(1);
        assert_eq!(drain(&mut hb), vec![(0, 120)]);
        // arrival order is kept, also for a spooled stream (3)
        assert!(hb.packet(3, pkt(150), MS).is_none());
        assert!(hb.packet(0, pkt(140), MS).is_none());
        assert_eq!(drain(&mut hb), vec![(3, 150), (0, 140)]);
        assert!(hb.packet(0, pkt(260), MS).is_none());
        assert!(drain(&mut hb).is_empty());
        hb.done(2);
        assert_eq!(drain(&mut hb), vec![(0, 260)]);
        assert_eq!(hb.forced, 0);
    }

    #[test]
    fn a_silent_live_stream_holds_back_at_most_the_span_limit() {
        // stream 1 is encoded but sends nothing (a gap, or it ended early)
        let mut hb = Holdback::new(vec![Live::new(1)]);
        let mut out = Vec::new();
        for s in 0..=40 {
            assert!(hb.packet(0, pkt(s * 1000), MS).is_none());
            out.extend(drain(&mut hb));
        }
        let expect: Vec<_> = (0..10).map(|s| (0, s * 1000)).collect();
        assert_eq!(
            out, expect,
            "everything older than 30 s before the newest goes out"
        );
        assert_eq!(hb.forced, 10);
        assert_eq!(hb.held.len(), 31);
    }
}

fn run_mux(
    mut out: OutputFile,
    mut pending: usize,
    rx: Receiver<MuxMsg>,
    cancel: &CancelToken,
) -> Result<()> {
    let mut buffered: Vec<MuxMsg> = Vec::new();
    let mut buffered_bytes = 0usize;
    let mut hb = Holdback::new(Vec::new());
    if pending == 0 {
        out.write_header()?;
    }
    // Packets wait in `buffered` until every encoded stream has its
    // parameters and the header is written.
    let step = |out: &mut OutputFile, hb: &mut Holdback, msg: MuxMsg| -> Result<()> {
        let live = match msg {
            MuxMsg::Ready { .. } => None,
            MuxMsg::Packet {
                out_index,
                pkt,
                time_base,
            } => hb.packet(out_index, pkt, time_base),
            MuxMsg::Done { out_index } => {
                hb.done(out_index);
                None
            }
        };
        // The live packet goes last. libavformat derives the offset that
        // avoids negative timestamps from the packets it has when every
        // stream has sent one; this way it has seen all earlier ones.
        while let Some((i, p, tb)) = hb.release() {
            out.write(i, p, tb)?;
        }
        match live {
            Some((i, p, tb)) => out.write(i, p, tb),
            None => Ok(()),
        }
    };
    for msg in rx.iter() {
        cancel.check()?;
        if let MuxMsg::Ready {
            out_index,
            par,
            time_base,
            live,
        } = &msg
        {
            out.set_encoded_params(*out_index, par, *time_base)?;
            if *live && !hb.is_live(*out_index) {
                hb.live.push(Live::new(*out_index));
            }
            pending -= 1;
            if pending == 0 {
                out.write_header()?;
                for m in std::mem::take(&mut buffered) {
                    step(&mut out, &mut hb, m)?;
                }
            }
            continue;
        }
        if pending > 0 {
            if let MuxMsg::Packet { pkt, .. } = &msg {
                buffered_bytes += pkt.size();
                if buffered_bytes > PRE_HEADER_MAX_BYTES {
                    return invalid(format!(
                        "an encoded audio stream has no output after {} MiB of other packets (audio starting very late?)",
                        PRE_HEADER_MAX_BYTES >> 20
                    ));
                }
            }
            buffered.push(msg);
        } else {
            step(&mut out, &mut hb, msg)?;
        }
    }
    if pending > 0 {
        return Err(Error::StageFailed);
    }
    // the input ended: what is still held goes out in arrival order
    for (i, p, tb) in std::mem::take(&mut hb.held) {
        cancel.check()?;
        out.write(i, p, tb)?;
    }
    out.finish()
}

fn chapter_offset(input: &InputFile) -> i64 {
    // Like the ffmpeg CLI without -copyts: the file starts at 0. Packets have
    // their own offset (`DemuxTs`); it only differs where the clock may jump.
    input.start_time().map_or(0, |s| -s)
}

/// Analysis pass: decodes the selected audio streams and runs loudnorm on
/// each (in parallel), returning loudnorm's statistics.
///
/// `progress` is the callback with the current pass and the number of passes
/// to report; `Some((&callback, 1, 1))` for a single analysis.
pub fn analyze(
    input_path: &Path,
    params: &LoudnormParams,
    common: &CommonOptions,
    progress: Option<(&ProgressFn, u32, u32)>,
) -> Result<PassReport> {
    let overall = Overall::default();
    let prog = Prog::new(progress, &overall);
    let job = Job::Loudnorm(params.clone());
    let r = analyze_impl(input_path, &job, common, prog, false, None)?;
    if let Some(prog) = prog {
        prog.done();
    }
    Ok(r)
}

/// [`analyze`] that also records what the second pass of a two-pass run can
/// replay ([`PassTrace`]); the trace is empty for the reference backend.
pub fn analyze_traced(
    input_path: &Path,
    params: &LoudnormParams,
    common: &CommonOptions,
    progress: Option<(&ProgressFn, u32, u32)>,
) -> Result<(PassReport, PassTrace)> {
    let overall = Overall::default();
    let prog = Prog::new(progress, &overall);
    let job = Job::Loudnorm(params.clone());
    let r = analyze_traced_for(input_path, &job, common, prog, None)?;
    if let Some(prog) = prog {
        prog.done();
    }
    Ok(r)
}

/// [`analyze_traced`] that measures every stream as `enc` will encode it:
/// mixed down first where its encoder needs that (D17).
fn analyze_traced_for(
    input_path: &Path,
    job: &Job,
    common: &CommonOptions,
    progress: Option<Prog>,
    enc: Option<&EncodeOptions>,
) -> Result<(PassReport, PassTrace)> {
    let mut r = analyze_impl(
        input_path,
        job,
        common,
        progress,
        common.backend != Backend::Reference,
        enc,
    )?;
    let streams = r
        .streams
        .iter_mut()
        .filter_map(|s| s.trace.take())
        .collect();
    Ok((
        r,
        PassTrace {
            streams,
            corrupt_frame: None,
        },
    ))
}

fn analyze_impl(
    input_path: &Path,
    job: &Job,
    common: &CommonOptions,
    progress: Option<Prog>,
    record: bool,
    enc: Option<&EncodeOptions>,
) -> Result<PassReport> {
    job.validate()?;
    let t0 = Instant::now();
    let mut input = InputFile::open_cancellable(input_path, &common.cancel)?;
    let selected = common.audio.resolve(&input)?;
    let audio_all: Vec<usize> = (0..input.nb_streams())
        .filter(|&i| input.stream_type(i) == ff::AVMEDIA_TYPE_AUDIO)
        .collect();
    if common.tracks == TrackMode::Sequential && selected.len() > 1 {
        // one run per stream, each demuxing only its stream
        drop(input);
        let n = selected.len() as u32;
        let mut streams = Vec::with_capacity(selected.len());
        for (k, &si) in selected.iter().enumerate() {
            let a = audio_all.iter().position(|&x| x == si).unwrap();
            let c = CommonOptions {
                audio: AudioSelection::Indices(vec![a]),
                tracks: TrackMode::Parallel,
                ..common.clone()
            };
            let prog = progress.map(|p| p.track(k as u32 + 1, n));
            streams.extend(analyze_impl(input_path, job, &c, prog, record, enc)?.streams);
        }
        return Ok(PassReport {
            pass: 1,
            kind: "analyze",
            seconds: t0.elapsed().as_secs_f64(),
            streams,
        });
    }
    input.discard_all_except(&selected);

    let mut routes: Vec<Route> = (0..input.nb_streams()).map(|_| Route::Drop).collect();
    let mut workers = Vec::new();
    for (w, &si) in selected.iter().enumerate() {
        routes[si] = Route::Audio(w);
        let audio_index = audio_all.iter().position(|&x| x == si).unwrap();
        let downmix = match enc {
            Some(e) => {
                let par = unsafe { CodecParams::copy_from((*input.stream(si)).codecpar)? };
                plan_output(&par, e)?.downmix
            }
            None => None,
        };
        workers.push(make_worker(
            &input,
            WorkerSpec {
                input_index: si,
                audio_index,
                job: job.clone(),
                downmix,
                sink: Sink::Discard,
                record,
                replay: None,
                corrupt_frame: None,
            },
            common,
            1,
        )?);
    }
    let (streams, _) = run_demux(
        input,
        routes,
        workers,
        None,
        None,
        Vec::new(),
        &common.cancel,
        progress,
    )?;
    Ok(PassReport {
        pass: 1,
        kind: "analyze",
        seconds: t0.elapsed().as_secs_f64(),
        streams,
    })
}

/// Encoder for sources FFmpeg decodes but has no stable encoder for
/// (TrueHD, DTS, ...), and its bit rate (D17).
const FALLBACK_ENCODER: &str = "ac3";
const FALLBACK_BIT_RATE: i64 = 640_000;
/// Layout for sources with more channels than their encoder stores (D17).
const DOWNMIX_LAYOUT: &str = "5.1(side)";

/// How one selected audio stream is encoded.
struct OutputPlan {
    codec: *const ff::AVCodec,
    bit_rate: i64,
    /// Output sample rate (`None` = the source's).
    sample_rate: Option<i32>,
    /// Mix down to this layout before loudnorm.
    downmix: Option<String>,
    /// Where the output differs from the source's codec and layout.
    notes: Vec<String>,
}

/// The output rule (D17): the requested encoder, else the source's codec,
/// and where FFmpeg has no stable encoder for that one, AC3 at 640 kbit/s.
/// A layout the encoder cannot store (7.1 into AC3) is mixed down to
/// 5.1(side) before loudnorm, so that loudnorm measures and limits the
/// channels that are delivered. A source rate the encoder does not take
/// (96 kHz into AC3) becomes the closest one it takes, as the ffmpeg CLI
/// picks it without `-ar`.
fn plan_output(par: &CodecParams, enc: &EncodeOptions) -> Result<OutputPlan> {
    let mut par = unsafe { CodecParams::copy_from(par.as_ptr())? };
    par.guess_channel_layout();
    let mut notes = Vec::new();
    let (codec, fallback) = match &enc.codec {
        Some(name) => (av::find_encoder_by_name(name)?, false),
        None => match av::find_encoder_by_id(par.codec_id()) {
            Ok(c) if !av::encoder_is_experimental(c) => (c, false),
            _ => {
                notes.push(format!(
                    "FFmpeg has no stable {} encoder: writing {FALLBACK_ENCODER} at {} kbit/s",
                    codec_name(par.codec_id()),
                    FALLBACK_BIT_RATE / 1000
                ));
                (av::find_encoder_by_name(FALLBACK_ENCODER)?, true)
            }
        },
    };
    let bit_rate = enc.bit_rate.unwrap_or(if fallback {
        FALLBACK_BIT_RATE
    } else if enc.codec.is_none() {
        par.bit_rate()
    } else {
        0
    });
    let src_rate = par.sample_rate();
    let sample_rate = match (enc.sample_rate, av::encoder_sample_rates(codec)) {
        (None, Some(rates)) if !rates.contains(&src_rate) && !rates.is_empty() => {
            // closest rate, the higher one on a tie
            let r = *rates
                .iter()
                .min_by_key(|&&r| ((r - src_rate).abs(), -r))
                .unwrap();
            notes.push(format!(
                "{} does not take {src_rate} Hz: resampling to {r} Hz",
                encoder_name(codec)
            ));
            Some(r)
        }
        (r, _) => r,
    };
    let src = par.channel_layout()?;
    let downmix = match av::encoder_ch_layouts(codec) {
        Some(ok)
            if src.0.order == ff::AV_CHANNEL_ORDER_NATIVE
                && !ok.iter().any(|l| l.same_as(&src)) =>
        {
            let to = av::ChannelLayout::from_description(DOWNMIX_LAYOUT)?;
            if src.nb_channels() <= to.nb_channels() || !ok.iter().any(|l| l.same_as(&to)) {
                return invalid(format!(
                    "encoder {} cannot store {} audio (choose another one with --codec)",
                    encoder_name(codec),
                    src.describe()
                ));
            }
            notes.push(format!(
                "{} cannot store {}: mixing it down to {DOWNMIX_LAYOUT} before loudnorm",
                encoder_name(codec),
                src.describe()
            ));
            Some(DOWNMIX_LAYOUT.to_string())
        }
        _ => None,
    };
    Ok(OutputPlan {
        codec,
        bit_rate,
        sample_rate,
        downmix,
        notes,
    })
}

/// How the normalized streams are encoded. The default keeps codec, bit rate
/// and sample rate of the source. Write it with `..Default::default()`: fields
/// may be added.
#[derive(Clone, Debug, Default)]
pub struct EncodeOptions {
    /// Encoder name (`ac3`, `aac`, `eac3`, `flac`, ...). `None` = same codec
    /// as the source, or AC3 where FFmpeg has no stable encoder for it (D17).
    pub codec: Option<String>,
    /// Bit rate in bit/s. `None` = source bit rate (or encoder default; 640
    /// kbit/s for the AC3 fallback).
    pub bit_rate: Option<i64>,
    /// Output sample rate. `None` = source sample rate.
    pub sample_rate: Option<i32>,
    /// Container format name (`None` = from output file extension).
    pub format: Option<String>,
    /// Keep the source audio streams (copied unchanged) and add the
    /// normalized streams after all other streams. `None` = the normalized
    /// streams replace the source streams.
    pub add_track: Option<AddedTrack>,
}

/// How an added normalized track is labelled.
#[derive(Clone, Debug, Default)]
pub struct AddedTrack {
    /// Title tag of the added track.
    pub title: String,
    /// Mark the (first) added track as the default audio track instead of
    /// the source track. Otherwise added tracks are never the default.
    pub default: bool,
}

/// Normalization pass: writes `output` with the selected audio streams
/// normalized and re-encoded; every other stream is copied unchanged.
/// `per_stream` gives the loudnorm parameters for each selected audio stream
/// in selection order.
///
/// With `replay`, streams whose loudnorm starts dynamic and fits the trace
/// take its input measures instead of measuring (D12); if the input turns
/// out not to be the traced one the pass fails with [`Error::ReplayMismatch`]
/// (the output file is then incomplete; run again without `replay`).
///
/// All selected streams are processed at the same time, whatever
/// `common.tracks` says ([`normalize`] runs them one after the other).
#[allow(clippy::too_many_arguments)]
pub fn normalize_pass(
    input_path: &Path,
    output_path: &Path,
    per_stream: &dyn Fn(usize) -> LoudnormParams,
    enc: &EncodeOptions,
    common: &CommonOptions,
    pass: u32,
    progress: Option<(&ProgressFn, u32, u32)>,
    replay: Option<&PassTrace>,
) -> Result<PassReport> {
    let target = PassTarget::Output { spooled: &[] };
    let per_stream = |w: usize| Job::Loudnorm(per_stream(w));
    let overall = Overall::default();
    let prog = Prog::new(progress, &overall);
    let (r, _) = normalize_pass_ex(
        input_path,
        output_path,
        &per_stream,
        enc,
        common,
        pass,
        prog,
        replay,
        &target,
    )?;
    if let Some(prog) = prog {
        prog.done();
    }
    Ok(r)
}

/// What one normalization run produces.
enum PassTarget<'a> {
    /// The output file. Selected streams found in `spooled` (by selection
    /// position) are muxed from their spools, the others are encoded live.
    Output { spooled: &'a [SpooledStream] },
    /// Only the selected stream at position `w`, encoded into a spool; the
    /// output file is planned (same stream indices) but not written.
    Spool { w: usize, path: &'a Path },
}

/// A stream normalized by an earlier spool run.
struct SpooledStream {
    w: usize,
    file: SpoolFile,
    par: CodecParams,
    time_base: ff::AVRational,
    result: StreamResult,
}

#[allow(clippy::too_many_arguments)]
fn normalize_pass_ex(
    input_path: &Path,
    output_path: &Path,
    per_stream: &dyn Fn(usize) -> Job,
    enc: &EncodeOptions,
    common: &CommonOptions,
    pass: u32,
    progress: Option<Prog>,
    replay: Option<&PassTrace>,
    target: &PassTarget,
) -> Result<(PassReport, Option<SpoolOut>)> {
    let t0 = Instant::now();
    let mut input = InputFile::open_cancellable(input_path, &common.cancel)?;
    let selected = common.audio.resolve(&input)?;
    // Where the clock may jump, a jump in one stream moves the others, too.
    if let PassTarget::Spool { w, .. } = target
        && !input.may_jump()
    {
        input.discard_all_except(&[selected[*w]]);
    }
    let audio_all: Vec<usize> = (0..input.nb_streams())
        .filter(|&i| input.stream_type(i) == ff::AVMEDIA_TYPE_AUDIO)
        .collect();

    let mut out = OutputFile::create(output_path, enc.format.as_deref())?;
    let global_header = out.wants_global_header();
    let (mux_tx, mux_rx) = bounded::<MuxMsg>(MUX_QUEUE);

    let mut routes: Vec<Route> = (0..input.nb_streams()).map(|_| Route::Drop).collect();
    let mut workers = Vec::new();
    let mut feeds = Vec::new();
    let to_file = matches!(target, PassTarget::Output { .. });
    // Output streams in order: (input stream, audio selection slot if it is
    // encoded). An added track keeps the source stream in place as a copy and
    // appends the normalized stream after all others.
    let added = enc.add_track.as_ref();
    let mut default_open = added.is_some_and(|a| a.default);
    let clear_default = default_open;
    let mut order: Vec<(usize, Option<usize>)> = (0..input.nb_streams())
        .map(|si| (si, selected.iter().position(|&x| x == si)))
        .collect();
    if added.is_some() {
        let encoded: Vec<_> = order.iter().filter(|o| o.1.is_some()).copied().collect();
        order.iter_mut().for_each(|o| o.1 = None);
        order.extend(encoded);
    }
    for (si, slot) in order {
        let st = input.stream(si);
        let ty = input.stream_type(si);
        if let Some(w) = slot {
            let par = unsafe { CodecParams::copy_from((*st).codecpar)? };
            let plan = plan_output(&par, enc)?;
            let codec = plan.codec;
            let cid = unsafe { (*codec).id };
            if !out.supports_codec(cid) {
                return invalid(format!(
                    "{} cannot store {}",
                    out.format_name(),
                    codec_name(cid)
                ));
            }
            let bit_rate = plan.bit_rate;
            let tag = format!(
                "FastLoud {} (lavc {})",
                env!("CARGO_PKG_VERSION"),
                encoder_name(codec)
            );
            let label = added.map(|a| (a.title.as_str(), std::mem::take(&mut default_open)));
            let out_index = out.add_encoded_stream(st, &tag, label)?;
            let live = match target {
                PassTarget::Output { spooled } => match spooled.iter().find(|s| s.w == w) {
                    Some(sp) => {
                        feeds.push(SpoolFeed::open(sp, out_index)?);
                        false
                    }
                    None => true,
                },
                PassTarget::Spool { w: only, .. } => w == *only,
            };
            if !live {
                continue;
            }
            routes[si] = match routes[si] {
                Route::Copy(copy) => Route::Both {
                    worker: workers.len(),
                    copy,
                },
                _ => Route::Audio(workers.len()),
            };
            let audio_index = audio_all.iter().position(|&x| x == si).unwrap();
            for note in &plan.notes {
                log::warn!("a:{audio_index}: {note}");
            }
            workers.push(make_worker(
                &input,
                WorkerSpec {
                    input_index: si,
                    audio_index,
                    job: per_stream(w),
                    downmix: plan.downmix.clone(),
                    sink: Sink::Encode {
                        codec,
                        sample_rate: plan.sample_rate,
                        out_index,
                        stage: Some(EncodeStage::new(
                            codec,
                            bit_rate,
                            global_header,
                            out_index,
                            mux_tx.clone(),
                            common.cancel.clone(),
                        )),
                        to_enc: None,
                        next_pts: 0,
                        tb: ff::av_make_q(1, 1),
                        sink_tb: ff::av_make_q(1, 1),
                    },
                    record: false,
                    replay: replay.and_then(|t| t.stream(si)).cloned(),
                    corrupt_frame: replay.and_then(|t| t.corrupt_frame),
                },
                common,
                pass,
            )?);
        } else {
            let id = unsafe { (*(*st).codecpar).codec_id };
            if out.can_copy(ty, id) {
                let out_index = out.add_copy_stream(st)?;
                if clear_default && ty == ff::AVMEDIA_TYPE_AUDIO {
                    out.clear_default(out_index);
                }
                if to_file {
                    routes[si] = Route::Copy(out_index);
                    if out.hides_subtitles(id) {
                        log::warn!(
                            "stream {si} (subtitle {}): players will not show it, {} has no text subtitles",
                            codec_name(id),
                            out.format_name()
                        );
                    }
                }
            } else if to_file {
                log::warn!(
                    "dropping stream {si} ({} {}): not supported by {}",
                    av::media_type_name(ty),
                    codec_name(id),
                    out.format_name()
                );
            }
        }
    }
    let mux = match target {
        PassTarget::Output { .. } => {
            out.copy_global(&input, chapter_offset(&input))?;
            let pending = workers.len() + feeds.len();
            MuxTarget::File {
                out,
                pending,
                rx: mux_rx,
            }
        }
        PassTarget::Spool { path, .. } => MuxTarget::Spool {
            writer: SpoolWriter::create(path)?,
            rx: mux_rx,
        },
    };
    let (streams, spool) = run_demux(
        input,
        routes,
        workers,
        Some(mux),
        Some(mux_tx),
        feeds,
        &common.cancel,
        progress,
    )?;
    Ok((
        PassReport {
            pass,
            kind: "normalize",
            seconds: t0.elapsed().as_secs_f64(),
            streams,
        },
        spool,
    ))
}

/// Runs a normalization pass with pass 1's trace; if pass 2 turns out to see
/// different input, logs it and runs the pass again without.
fn with_replay_fallback<T>(
    trace: Option<&PassTrace>,
    fell_back: &mut bool,
    mut run: impl FnMut(Option<&PassTrace>) -> Result<T>,
) -> Result<T> {
    match run(trace) {
        Err(Error::ReplayMismatch(why)) => {
            log::warn!("replaying the analysis measures failed ({why}); rerunning pass 2 without");
            *fell_back = true;
            run(None)
        }
        r => r,
    }
}

/// Normalizes the selected audio streams of `input` and writes everything
/// else unchanged next to them into `output`. This is the command
/// `fastloud IN OUT`.
///
/// * `output`: its extension selects the container, unless
///   [`EncodeOptions::format`] does. An existing file is replaced; `input`
///   itself is refused.
/// * `passes`: 2 measures first and then normalizes, with one constant gain
///   where the targets allow it. 1 normalizes at once, with a gain that
///   changes over time (unless [`LoudnormParams::measured`] is set).
/// * `progress`: called at most every 200 ms and at the end of every pass.
///
/// Returns one report per pass.
///
/// Two passes replay pass 1's loudness measurements in pass 2 when that is
/// provably equivalent (D12), unless `FASTLOUD_REPLAY=0`; should pass 2 turn
/// out to see different input, it is logged and rerun without replay.
///
/// Blocks until the output is complete; `progress` is called on this thread.
/// The output appears under its final name only at the very end, so a failed
/// or cancelled run ([`CommonOptions::cancel`], [`Error::Cancelled`]) leaves
/// an existing file there untouched and no temporary files behind.
pub fn normalize(
    input: &Path,
    output: &Path,
    params: &LoudnormParams,
    passes: u32,
    enc: &EncodeOptions,
    common: &CommonOptions,
    progress: Option<&ProgressFn>,
) -> Result<Vec<PassReport>> {
    normalize_with(
        input,
        output,
        params,
        passes,
        enc,
        common,
        progress,
        replay_enabled(),
        |t| t.with_env_hook(),
    )
    .map(|(reports, _)| reports)
}

/// [`normalize`] with explicit control over the replay (tests). `tweak`
/// may alter the trace between the passes; the flag says whether pass 2 had
/// to be rerun without replay.
#[allow(clippy::too_many_arguments)]
pub(crate) fn normalize_with(
    input: &Path,
    output: &Path,
    params: &LoudnormParams,
    passes: u32,
    enc: &EncodeOptions,
    common: &CommonOptions,
    progress: Option<&ProgressFn>,
    replay: bool,
    tweak: impl FnOnce(PassTrace) -> PassTrace,
) -> Result<(Vec<PassReport>, bool)> {
    let job = Job::Loudnorm(params.clone());
    run_passes(
        input, output, &job, passes, enc, common, progress, replay, tweak,
    )
}

/// Normalizes the selected audio streams for films on loudspeakers, as an
/// alternative to loudnorm: one gain for the whole film that brings the
/// dialogue to [`FilmParams::dialogue`], on top of it slow changes that turn
/// loud scenes down and lift quiet ones a little, and a true peak limiter.
/// This is the command `fastloud IN OUT --film`.
///
/// Everything else is as in [`normalize`] with two passes: the options, the
/// progress, the reports (with [`StreamResult::film`]; their loudness values
/// after pass 1 are a forecast) and what happens to the files.
/// [`CommonOptions::backend`] has no effect. Dynamic range compression that an
/// AC3 or E-AC3 source asks for is left out.
pub fn normalize_film(
    input: &Path,
    output: &Path,
    params: &FilmParams,
    enc: &EncodeOptions,
    common: &CommonOptions,
    progress: Option<&ProgressFn>,
) -> Result<Vec<PassReport>> {
    let job = Job::Film(params.clone(), None);
    run_passes(input, output, &job, 2, enc, common, progress, false, |t| t)
        .map(|(reports, _)| reports)
}

/// The passes of [`normalize_with`] and [`normalize_film`].
#[allow(clippy::too_many_arguments)]
fn run_passes(
    input: &Path,
    output: &Path,
    job: &Job,
    passes: u32,
    enc: &EncodeOptions,
    common: &CommonOptions,
    progress: Option<&ProgressFn>,
    replay: bool,
    tweak: impl FnOnce(PassTrace) -> PassTrace,
) -> Result<(Vec<PassReport>, bool)> {
    job.validate()?;
    if !(1..=2).contains(&passes) {
        return invalid("passes must be 1 or 2");
    }
    check_distinct(input, output)?;
    if let Err(e) = os::check_replaceable(output) {
        return invalid(format!("cannot replace {}: {e}", output.display()));
    }
    common.cancel.check()?;
    let overall = Overall::default();
    let prog = |pass: u32| Prog::new(progress.map(|f| (f, pass, passes)), &overall);
    // Written under a hidden name and renamed when complete: an interrupted
    // run leaves no partial file, and `output` itself is never opened for
    // writing, so a link to the input (or the input) cannot be truncated.
    let part = PartFile::new(output);
    let final_output = output;
    let output = part.path.as_path();
    let mut reports = Vec::new();
    let mut per: Vec<Job> = Vec::new();
    let mut trace = None;
    if passes == 2 {
        let c = CommonOptions {
            hash_pcm: false,
            dump_pcm: None,
            ..common.clone()
        };
        let a = if replay {
            let (a, t) = analyze_traced_for(input, job, &c, prog(1), Some(enc))?;
            trace = Some(tweak(t));
            a
        } else {
            analyze_impl(input, job, &c, prog(1), false, Some(enc))?
        };
        per.extend(a.streams.iter().map(|s| job.after(s)));
        reports.push(a);
    }
    let per_stream = |w: usize| per.get(w).cloned().unwrap_or_else(|| job.clone());
    let pass = passes;
    let probe = InputFile::open_cancellable(input, &common.cancel)?;
    let n = common.audio.resolve(&probe)?.len();
    drop(probe);
    let one_by_one = common.tracks == TrackMode::Sequential && n > 1;
    let runs = if one_by_one { n as u32 } else { 1 };
    let mut fell_back = false;
    let run = |target: &PassTarget, track: u32, fell_back: &mut bool| {
        let prog = prog(pass).map(|p| p.track(track, runs));
        with_replay_fallback(trace.as_ref(), fell_back, |t| {
            normalize_pass_ex(
                input,
                output,
                &per_stream,
                enc,
                common,
                pass,
                prog,
                t,
                target,
            )
        })
    };
    let report = if one_by_one {
        // every stream but the last into a spool, then the last one muxed
        // together with the spooled ones
        let t0 = Instant::now();
        let mut spooled: Vec<SpooledStream> = Vec::with_capacity(n - 1);
        for w in 0..n - 1 {
            let file = SpoolFile::beside(output, &w.to_string());
            let target = PassTarget::Spool {
                w,
                path: file.path(),
            };
            let (mut r, sp) = run(&target, w as u32 + 1, &mut fell_back)?;
            let (Some(sp), Some(result)) = (sp, r.streams.pop()) else {
                return Err(Error::StageFailed);
            };
            spooled.push(SpooledStream {
                w,
                file,
                par: sp.par,
                time_base: sp.time_base,
                result,
            });
        }
        let target = PassTarget::Output { spooled: &spooled };
        let (mut last, _) = run(&target, n as u32, &mut fell_back)?;
        let mut streams: Vec<StreamResult> = spooled.into_iter().map(|s| s.result).collect();
        streams.append(&mut last.streams);
        streams.sort_by_key(|s| s.input_index);
        PassReport {
            pass,
            kind: "normalize",
            seconds: t0.elapsed().as_secs_f64(),
            streams,
        }
    } else {
        run(&PassTarget::Output { spooled: &[] }, 1, &mut fell_back)?.0
    };
    reports.push(report);
    // from here on the output is complete and the run counts as done
    common.cancel.check()?;
    part.commit(final_output)?;
    if let Some(prog) = prog(pass) {
        prog.done();
    }
    Ok((reports, fell_back))
}

/// Renders the normalized PCM of one audio stream to a raw file, like
/// `ffmpeg -i IN -map 0:a:N -af loudnorm=... -ar R -c:a pcm_<fmt> -f <fmt> OUT`.
pub fn render_pcm(
    input_path: &Path,
    audio_index: usize,
    params: &LoudnormParams,
    sample_fmt: ff::AVSampleFormat,
    sample_rate: Option<i32>,
    out: Box<dyn Write + Send>,
    common: &CommonOptions,
) -> Result<PassReport> {
    render_pcm_traced(
        input_path,
        audio_index,
        params,
        sample_fmt,
        sample_rate,
        out,
        common,
        None,
    )
}

/// [`render_pcm`] replaying the measures of an analysis pass ([`PassTrace`]);
/// fails with [`Error::ReplayMismatch`] if the input differs (what was
/// written to `out` is then incomplete).
#[allow(clippy::too_many_arguments)]
pub fn render_pcm_traced(
    input_path: &Path,
    audio_index: usize,
    params: &LoudnormParams,
    sample_fmt: ff::AVSampleFormat,
    sample_rate: Option<i32>,
    out: Box<dyn Write + Send>,
    common: &CommonOptions,
    replay: Option<&PassTrace>,
) -> Result<PassReport> {
    params.validate()?;
    let t0 = Instant::now();
    let mut input = InputFile::open_cancellable(input_path, &common.cancel)?;
    let si = AudioSelection::Indices(vec![audio_index]).resolve(&input)?[0];
    input.discard_all_except(&[si]);
    let mut routes: Vec<Route> = (0..input.nb_streams()).map(|_| Route::Drop).collect();
    routes[si] = Route::Audio(0);
    let w = make_worker(
        &input,
        WorkerSpec {
            input_index: si,
            audio_index,
            job: Job::Loudnorm(params.clone()),
            downmix: None,
            sink: Sink::Pcm {
                sample_fmt,
                sample_rate,
                out,
            },
            record: false,
            replay: replay.and_then(|t| t.stream(si)).cloned(),
            corrupt_frame: replay.and_then(|t| t.corrupt_frame),
        },
        common,
        1,
    )?;
    let (streams, _) = run_demux(
        input,
        routes,
        vec![w],
        None,
        None,
        Vec::new(),
        &common.cancel,
        None,
    )?;
    Ok(PassReport {
        pass: 1,
        kind: "render",
        seconds: t0.elapsed().as_secs_f64(),
        streams,
    })
}

/// What makes an existing file the same file under another name: volume and
/// file number (device and inode on Unix), so hard links count, or the
/// resolved path where the file system has no file numbers (FAT on Windows).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FileIdentity {
    Id { volume: u64, file: u128 },
    Path(PathBuf),
}

/// The identity of an existing file, `None` if it does not exist.
pub fn file_identity(p: &Path) -> Option<FileIdentity> {
    if let Ok(id) = os::file_id(p) {
        return Some(FileIdentity::Id {
            volume: id.volume,
            file: id.file,
        });
    }
    std::fs::canonicalize(p).ok().map(FileIdentity::Path)
}

/// Whether `a` and `b` name the same existing file (through symbolic or hard links too).
pub fn same_file(a: &Path, b: &Path) -> bool {
    matches!((file_identity(a), file_identity(b)), (Some(x), Some(y)) if x == y)
}

fn check_distinct(input: &Path, output: &Path) -> Result<()> {
    if same_file(input, output) {
        return invalid("output must not be the input file");
    }
    Ok(())
}

/// Hidden name an output is written under until it is complete; it keeps the
/// extension, so the container format is still chosen from it.
pub fn part_path(output: &Path) -> PathBuf {
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = match output.extension() {
        Some(e) => format!(".{stem}.fastloud-part.{}", e.to_string_lossy()),
        None => format!(".{stem}.fastloud-part"),
    };
    output.with_file_name(name)
}

/// An output being written under [`part_path`]; removed on drop unless
/// [`PartFile::commit`] renamed it to its final name.
struct PartFile {
    path: PathBuf,
    done: bool,
}

impl PartFile {
    fn new(output: &Path) -> Self {
        PartFile {
            path: part_path(output),
            done: false,
        }
    }
    fn commit(mut self, output: &Path) -> Result<()> {
        os::replace(&self.path, output)?;
        self.done = true;
        Ok(())
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::within;

    /// Writes a 16-bit PCM WAV with a bursty synthetic signal (quiet and loud
    /// passages, so loudnorm has a loudness range to work with).
    fn write_wav(path: &Path, channels: usize, rate: u32, secs: f64, seed: u64) {
        let total = (secs * rate as f64) as usize;
        let mut state = seed;
        let mut data = Vec::with_capacity(total * channels * 2);
        for i in 0..total {
            let t = i as f64 / rate as f64;
            let env = match (t / 2.5) as u32 % 3 {
                0 => 0.05,
                1 => 0.4,
                _ => 0.15,
            };
            for c in 0..channels {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let noise = ((state >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
                let tone = (t * 2.0 * std::f64::consts::PI * (220.0 + 110.0 * c as f64)).sin();
                let v = env * (0.7 * tone + 0.3 * noise);
                data.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
            }
        }
        let mut f = Vec::new();
        f.extend_from_slice(b"RIFF");
        f.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        f.extend_from_slice(b"WAVEfmt ");
        f.extend_from_slice(&16u32.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&(channels as u16).to_le_bytes());
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
        f.extend_from_slice(&(channels as u16 * 2).to_le_bytes());
        f.extend_from_slice(&16u16.to_le_bytes());
        f.extend_from_slice(b"data");
        f.extend_from_slice(&(data.len() as u32).to_le_bytes());
        f.extend_from_slice(&data);
        std::fs::write(path, f).unwrap();
    }

    fn test_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fastloud-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn params(linear: bool, dual_mono: bool) -> LoudnormParams {
        LoudnormParams {
            target_i: -16.0,
            target_lra: 11.0,
            target_tp: -1.5,
            linear,
            dual_mono,
            ..Default::default()
        }
    }

    fn common() -> CommonOptions {
        CommonOptions {
            backend: Backend::Native,
            hash_pcm: true,
            ..Default::default()
        }
    }

    /// Everything of a run that must not depend on the replay.
    fn essence(reports: &[PassReport]) -> Vec<String> {
        let mut v = Vec::new();
        for r in reports {
            for s in &r.streams {
                v.push(format!(
                    "{:?} {} {} {:?} {}",
                    s.stats,
                    s.samples_in,
                    s.samples_out,
                    s.pcm_sha256,
                    s.output_pcm.clone().unwrap_or_default()
                ));
            }
        }
        v
    }

    #[test]
    fn replay_equals_no_replay_end_to_end() {
        let dir = test_dir("e2e");
        // (name, channels, rate, seconds, linear allowed, dual_mono, replay expected)
        let cases = [
            ("stereo", 2, 48000, 12.37, false, false, true),
            ("mono-dual-mono", 1, 44100, 9.0, false, true, true),
            ("six-channels", 6, 48000, 7.5, false, false, true),
            ("short-linear-switch", 1, 48000, 2.0, false, false, true),
            // pass 2 starts linear: nothing to replay
            ("linear-pass-2", 2, 48000, 12.0, true, false, false),
        ];
        for (name, ch, rate, secs, linear, dm, expect) in cases {
            let input = dir.join(format!("{name}.wav"));
            write_wav(&input, ch, rate, secs, 3);
            let p = params(linear, dm);
            let enc = EncodeOptions::default();
            let a = dir.join(format!("{name}-replay.wav"));
            let b = dir.join(format!("{name}-plain.wav"));
            let (ra, fell_a) =
                normalize_with(&input, &a, &p, 2, &enc, &common(), None, true, |t| t).unwrap();
            let (rb, fell_b) =
                normalize_with(&input, &b, &p, 2, &enc, &common(), None, false, |t| t).unwrap();
            assert!(!fell_a && !fell_b, "{name}: no fallback expected");
            assert_eq!(ra[1].streams[0].replayed, expect, "{name}: replay engaged");
            assert!(!rb[1].streams[0].replayed);
            assert!(!ra[0].streams[0].replayed);
            assert_eq!(essence(&ra), essence(&rb), "{name}: reports differ");
            assert_eq!(
                std::fs::read(&a).unwrap(),
                std::fs::read(&b).unwrap(),
                "{name}: output files differ"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forced_mismatch_reruns_pass_2_with_identical_result() {
        let dir = test_dir("fallback");
        let input = dir.join("in.wav");
        write_wav(&input, 2, 48000, 10.0, 9);
        let p = params(false, false);
        let enc = EncodeOptions::default();
        let a = dir.join("forced.wav");
        let b = dir.join("plain.wav");
        for corrupt in [0, 2, 40] {
            let (ra, fell) = normalize_with(&input, &a, &p, 2, &enc, &common(), None, true, |t| {
                t.with_corrupt_frame(corrupt)
            })
            .unwrap();
            assert!(fell, "corrupt frame {corrupt}: fallback expected");
            assert!(!ra[1].streams[0].replayed);
            let (rb, _) =
                normalize_with(&input, &b, &p, 2, &enc, &common(), None, false, |t| t).unwrap();
            assert_eq!(essence(&ra), essence(&rb));
            assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_of_another_input_is_refused() {
        let dir = test_dir("other");
        let (x, y, shorter) = (dir.join("x.wav"), dir.join("y.wav"), dir.join("s.wav"));
        write_wav(&x, 2, 48000, 8.0, 1);
        write_wav(&y, 2, 48000, 8.0, 2); // same shape, other samples
        write_wav(&shorter, 2, 48000, 6.0, 1); // a prefix of x
        let p = params(false, false);
        let (_, trace) = analyze_traced(&x, &p, &common(), None).unwrap();
        let out = dir.join("out.wav");
        let pass = |input: &Path| {
            normalize_pass(
                input,
                &out,
                &|_| p.clone(),
                &EncodeOptions::default(),
                &common(),
                2,
                None,
                Some(&trace),
            )
        };
        assert!(matches!(pass(&y), Err(Error::ReplayMismatch(_))));
        assert!(matches!(pass(&shorter), Err(Error::ReplayMismatch(_))));
        // the same input is accepted
        assert!(pass(&x).unwrap().streams[0].replayed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pcm_render_replays_identically() {
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = test_dir("pcm");
        let input = dir.join("in.wav");
        write_wav(&input, 2, 48000, 9.0, 4);
        let mut p = params(false, false);
        let c = CommonOptions {
            audio: AudioSelection::Indices(vec![0]),
            ..common()
        };
        let (r, trace) = analyze_traced(&input, &p, &c, None).unwrap();
        p.measured = Measured::from_stats(&r.streams[0].stats);
        assert!(p.measured.is_some());
        let render = |t: Option<&PassTrace>| {
            let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let r = render_pcm_traced(
                &input,
                0,
                &p,
                ff::AV_SAMPLE_FMT_FLT,
                None,
                Box::new(Sink(buf.clone())),
                &c,
                t,
            );
            let bytes = buf.lock().unwrap().clone();
            (r, bytes)
        };
        let (rp, plain) = render(None);
        let (rr, replayed) = render(Some(&trace));
        let (rp, rr) = (rp.unwrap(), rr.unwrap());
        assert!(rr.streams[0].replayed && !rp.streams[0].replayed);
        assert_eq!(essence(&[rp]), essence(&[rr]));
        assert!(plain == replayed, "PCM differs");
        let bad = trace.clone().with_corrupt_frame(1);
        assert!(matches!(
            render(Some(&bad)).0,
            Err(Error::ReplayMismatch(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Muxes the WAV files into one Matroska file, one audio stream each.
    fn mux_tracks(wavs: &[PathBuf], out: &Path) {
        mux_tagged(wavs, out, &[]);
    }

    /// `tags`: language and default flag per track (empty = none).
    fn mux_tagged(wavs: &[PathBuf], out: &Path, tags: &[(&str, bool)]) {
        let mut inputs: Vec<InputFile> = wavs.iter().map(|w| InputFile::open(w).unwrap()).collect();
        let mut o = OutputFile::create(out, None).unwrap();
        for i in &inputs {
            o.add_copy_stream(i.stream(0)).unwrap();
        }
        for (k, &(language, default)) in tags.iter().enumerate() {
            o.tag_stream(k, language, default);
        }
        o.write_header().unwrap();
        let mut live = vec![true; inputs.len()];
        let mut pkt = Packet::new();
        while live.iter().any(|&l| l) {
            for (k, inp) in inputs.iter_mut().enumerate() {
                if live[k] {
                    if inp.read(&mut pkt).unwrap() {
                        o.write(k, pkt.take(), inp.stream_time_base(0)).unwrap();
                    } else {
                        live[k] = false;
                    }
                }
            }
        }
        o.finish().unwrap();
    }

    /// Every packet of a file in order: stream, timestamps, flags, payload
    /// and side data (container header bytes such as random Matroska UIDs
    /// are left out).
    #[allow(clippy::type_complexity)]
    fn packets(path: &Path) -> Vec<(usize, i64, i64, i64, i32, Vec<u8>, Vec<(u32, Vec<u8>)>)> {
        let mut inp = InputFile::open(path).unwrap();
        let mut pkt = Packet::new();
        let mut v = Vec::new();
        while inp.read(&mut pkt).unwrap() {
            unsafe {
                let p = &*pkt.as_ptr();
                let data = std::slice::from_raw_parts(p.data, p.size as usize).to_vec();
                let side = (0..p.side_data_elems as usize)
                    .map(|i| {
                        let sd = &*p.side_data.add(i);
                        (
                            sd.type_,
                            std::slice::from_raw_parts(sd.data, sd.size).to_vec(),
                        )
                    })
                    .collect();
                v.push((
                    p.stream_index as usize,
                    p.pts,
                    p.dts,
                    p.duration,
                    p.flags,
                    data,
                    side,
                ));
            }
            pkt.unref();
        }
        v
    }

    /// Codec id, rate, channels and extradata of every stream of a file.
    fn headers(path: &Path) -> Vec<(u32, i32, i32, Vec<u8>)> {
        let inp = InputFile::open(path).unwrap();
        (0..inp.nb_streams())
            .map(|i| unsafe {
                let par = &*(*inp.stream(i)).codecpar;
                let extra = if par.extradata_size > 0 {
                    std::slice::from_raw_parts(par.extradata, par.extradata_size as usize).to_vec()
                } else {
                    Vec::new()
                };
                (
                    par.codec_id,
                    par.sample_rate,
                    par.ch_layout.nb_channels,
                    extra,
                )
            })
            .collect()
    }

    fn spools_in(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().ends_with(".spool"))
            .collect()
    }

    #[test]
    fn first_stream_of_a_type_becomes_default() {
        // like the ffmpeg CLI: several streams of a type, none default
        let dir = test_dir("default");
        let wavs: Vec<PathBuf> = (0..2)
            .map(|k| {
                let w = dir.join(format!("t{k}.wav"));
                write_wav(&w, 2, 48000, 1.0, 30 + k as u64);
                w
            })
            .collect();
        let out = dir.join("two.mkv");
        mux_tracks(&wavs, &out);
        let inp = InputFile::open(&out).unwrap();
        let default =
            |k: usize| unsafe { (*inp.stream(k)).disposition } & ff::AV_DISPOSITION_DEFAULT as i32 != 0;
        assert!(default(0) && !default(1));
        // a single stream of a type keeps its flags
        let one = dir.join("one.mkv");
        mux_tracks(&wavs[..1], &one);
        let inp1 = InputFile::open(&one).unwrap();
        assert_eq!(
            unsafe { (*inp1.stream(0)).disposition } & ff::AV_DISPOSITION_DEFAULT as i32,
            0
        );
    }

    /// Attachments have no packets: their data is in the stream header.
    #[test]
    fn attachments_are_copied() {
        let dir = test_dir("attachments");
        let w = dir.join("t.wav");
        write_wav(&w, 2, 48000, 3.5, 8);
        let input = dir.join("in.mkv");
        let files: [(&str, &str, &[u8]); 2] = [
            ("a font.ttf", "application/x-truetype-font", &[7; 5000]),
            ("note.txt", "text/plain", b"hello"),
        ];
        {
            let mut wav = InputFile::open(&w).unwrap();
            let mut o = OutputFile::create(&input, None).unwrap();
            o.add_copy_stream(wav.stream(0)).unwrap();
            for (name, mime, data) in files {
                o.add_attachment(name, mime, data);
            }
            o.write_header().unwrap();
            let mut pkt = Packet::new();
            while wav.read(&mut pkt).unwrap() {
                o.write(0, pkt.take(), wav.stream_time_base(0)).unwrap();
            }
            o.finish().unwrap();
        }
        let attachments = |path: &Path| -> Vec<(String, String, Vec<u8>)> {
            let inp = InputFile::open(path).unwrap();
            let head = headers(path);
            (0..inp.nb_streams())
                .filter(|&i| inp.stream_type(i) == ff::AVMEDIA_TYPE_ATTACHMENT)
                .map(|i| {
                    let tags = unsafe { av::dict_entries((*inp.stream(i)).metadata) };
                    let tag = |key: &str| {
                        let t = tags.iter().find(|(k, _)| k == key);
                        t.map(|(_, v)| v.clone()).unwrap_or_default()
                    };
                    (tag("filename"), tag("mimetype"), head[i].3.clone())
                })
                .collect()
        };
        let want: Vec<_> = files
            .map(|(n, m, d)| (n.to_string(), m.to_string(), d.to_vec()))
            .into();
        assert_eq!(attachments(&input), want);
        let (p, enc) = (params(false, false), EncodeOptions::default());
        let out = dir.join("out.mkv");
        normalize_with(&input, &out, &p, 2, &enc, &common(), None, true, |t| t).unwrap();
        assert_eq!(attachments(&out), want);
        // a container that has none drops them and keeps the rest
        let wav = dir.join("out.wav");
        normalize_with(&input, &wav, &p, 1, &enc, &common(), None, true, |t| t).unwrap();
        assert_eq!(headers(&wav).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn never_writes_into_the_input() {
        let dir = test_dir("samefile");
        let w = dir.join("t.wav");
        write_wav(&w, 2, 48000, 3.0, 5);
        let input = dir.join("in.mkv");
        mux_tracks(&[w], &input);
        let before = std::fs::read(&input).unwrap();
        let p = params(false, false);
        let enc = EncodeOptions::default();
        // the input itself and a hard link to it are refused
        let link = dir.join("link.mkv");
        let _ = std::fs::remove_file(&link);
        std::fs::hard_link(&input, &link).unwrap();
        for out in [&input, &link] {
            let r = normalize_with(&input, out, &p, 2, &enc, &common(), None, true, |t| t);
            assert!(r.is_err(), "{}", out.display());
        }
        assert!(std::fs::read(&input).unwrap() == before, "input changed");
        // a normal run leaves only the finished output behind
        let out = dir.join("out.mkv");
        normalize_with(&input, &out, &p, 2, &enc, &common(), None, true, |t| t).unwrap();
        assert!(out.exists() && !part_path(&out).exists());
        // ... also when the output exists already
        std::fs::write(&out, b"old").unwrap();
        normalize_with(&input, &out, &p, 2, &enc, &common(), None, true, |t| t).unwrap();
        assert!(std::fs::metadata(&out).unwrap().len() > 1000 && !part_path(&out).exists());
        assert_eq!(
            part_path(Path::new("o/ep.mkv")),
            Path::new("o/.ep.fastloud-part.mkv")
        );
    }

    /// Names beyond the ANSI code page and paths beyond Windows' 260 characters,
    /// for everything that is opened: input, part file, spool, output.
    #[test]
    fn unicode_and_long_paths() {
        let mut dir = test_dir("paths");
        while dir.as_os_str().len() < 300 {
            dir.push("Größe 漢字 🎧 и так далее");
        }
        std::fs::create_dir_all(&dir).unwrap();
        let w = dir.join("töne.wav");
        write_wav(&w, 2, 48000, 3.5, 7);
        let input = dir.join("ein 漢字.mkv");
        mux_tracks(&[w.clone(), w], &input);
        for backend in [Backend::Reference, Backend::Native] {
            let out = dir.join(format!("aus 漢字 {}.mkv", backend.name()));
            let c = CommonOptions {
                backend,
                ..common()
            };
            let (r, _) = normalize_with(
                &input,
                &out,
                &params(false, false),
                2,
                &EncodeOptions::default(),
                &c,
                None,
                true,
                |t| t,
            )
            .unwrap();
            assert_eq!(r[1].streams.len(), 2);
            assert!(std::fs::metadata(&out).unwrap().len() > 1000);
            assert!(same_file(
                &out,
                &dir.join(".").join(out.file_name().unwrap())
            ));
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4);
    }

    #[test]
    fn added_tracks_keep_the_sources() {
        let dir = test_dir("addtrack");
        let wavs: Vec<PathBuf> = [(2, 48000, 6.2, 21), (6, 48000, 5.5, 22)]
            .iter()
            .enumerate()
            .map(|(k, &(ch, rate, secs, seed))| {
                let w = dir.join(format!("t{k}.wav"));
                write_wav(&w, ch, rate, secs, seed);
                w
            })
            .collect();
        let input = dir.join("in.mkv");
        mux_tracks(&wavs, &input);
        let p = params(false, false);
        let stream = |path: &Path, si: usize| -> Vec<_> {
            packets(path)
                .into_iter()
                .filter(|x| x.0 == si)
                .map(|mut x| {
                    x.0 = 0;
                    x
                })
                .collect()
        };
        let replace = dir.join("replace.mkv");
        let enc = EncodeOptions::default();
        normalize_with(&input, &replace, &p, 2, &enc, &common(), None, true, |t| t).unwrap();
        let enc = EncodeOptions {
            add_track: Some(AddedTrack {
                title: "Night".into(),
                default: false,
            }),
            ..Default::default()
        };
        for (tracks, name) in [(TrackMode::Sequential, "seq"), (TrackMode::Parallel, "par")] {
            let out = dir.join(format!("add-{name}.mkv"));
            let c = CommonOptions { tracks, ..common() };
            normalize_with(&input, &out, &p, 2, &enc, &c, None, true, |t| t).unwrap();
            assert_eq!(headers(&out).len(), 4, "{name}");
            for k in 0..2 {
                assert!(stream(&out, k) == stream(&input, k), "{name}: source a:{k}");
                assert!(
                    stream(&out, 2 + k) == stream(&replace, k),
                    "{name}: added a:{k}"
                );
            }
            let inp = InputFile::open(&out).unwrap();
            for k in 0..4 {
                let st = inp.stream(k);
                let title = unsafe { av::dict_entries((*st).metadata) }
                    .into_iter()
                    .find(|(key, _)| key == "title")
                    .map(|(_, v)| v);
                let default = unsafe { (*st).disposition } & ff::AV_DISPOSITION_DEFAULT as i32 != 0;
                if k < 2 {
                    assert_ne!(title.as_deref(), Some("Night"), "{name}: a:{k} title");
                } else {
                    assert_eq!(title.as_deref(), Some("Night"), "{name}: a:{k} title");
                    assert!(!default, "{name}: a:{k} must not be the default track");
                }
            }
            assert!(spools_in(&dir).is_empty(), "{name}: spool left behind");
        }
    }

    #[test]
    fn audio_selection_parses_indices_languages_and_default() {
        use AudioTrack::*;
        let parse = |s: &str| AudioSelection::parse(s);
        assert!(matches!(parse("all"), Ok(AudioSelection::All)));
        assert!(matches!(parse("0,a:2"), Ok(AudioSelection::Indices(v)) if v == [0, 2]));
        assert!(
            matches!(parse("GER, default,1"), Ok(AudioSelection::Tracks(v))
            if v == [Language("ger".into()), Default, Index(1)])
        );
        for bad in ["", "0,", "german", "g3r", "-1", "0,all"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(parse("de,0").unwrap().to_string(), "de,a:0");
        for (a, b) in [
            ("ger", "de"),
            ("deu", "ger"),
            ("de-AT", "ger"),
            ("xyz", "XYZ"),
        ] {
            assert!(same_language(a, b) && same_language(b, a), "{a} {b}");
        }
        assert!(!same_language("ger", "gre") && !same_language("und", "en"));
    }

    /// One added track from one source track, picked by language or default
    /// flag, and optionally marked as the default audio track.
    #[test]
    fn one_added_track_from_one_source() {
        let dir = test_dir("addone");
        let wavs: Vec<PathBuf> = (0..3)
            .map(|k| {
                let w = dir.join(format!("t{k}.wav"));
                write_wav(&w, 2, 48000, 4.0 + k as f64 * 0.3, 60 + k as u64);
                w
            })
            .collect();
        let input = dir.join("in.mkv");
        mux_tagged(
            &wavs,
            &input,
            &[("eng", false), ("ger", true), ("ger", false)],
        );
        let p = params(false, false);
        let run = |audio: &str, default: bool| {
            let out = dir.join("out.mkv");
            let enc = EncodeOptions {
                add_track: Some(AddedTrack {
                    title: "Night".into(),
                    default,
                }),
                ..Default::default()
            };
            let c = CommonOptions {
                audio: AudioSelection::parse(audio).unwrap(),
                ..common()
            };
            let (r, _) = normalize_with(&input, &out, &p, 2, &enc, &c, None, true, |t| t)?;
            let inp = InputFile::open(&out)?;
            let flags: Vec<bool> = (0..inp.nb_streams())
                .map(|i| unsafe { (*inp.stream(i)).disposition } & ff::AV_DISPOSITION_DEFAULT as i32 != 0)
                .collect();
            Ok::<_, Error>((r.last().unwrap().streams[0].input_index, flags))
        };
        // the language picks its first track, whatever code names it
        for audio in ["default", "ger", "de", "1"] {
            let (source, flags) = run(audio, false).unwrap();
            assert_eq!(source, 1, "{audio}");
            assert_eq!(flags, [false, true, false, false], "{audio}");
        }
        assert_eq!(run("en", false).unwrap().0, 0);
        assert_eq!(
            run("ger", true).unwrap(),
            (1, vec![false, false, false, true])
        );
        let e = run("fre", false).unwrap_err().to_string();
        assert!(e.contains("'fre'") && e.contains("a:1 ger"), "{e}");
        assert!(run("ger,1", false).is_err(), "same stream twice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The film mode end to end: reports, files, track modes, added tracks.
    #[test]
    fn film_mode_writes_the_tracks() {
        let dir = test_dir("film");
        let wavs: Vec<PathBuf> = [(6, 48000, 9.3), (2, 44100, 7.1), (1, 48000, 8.0)]
            .iter()
            .enumerate()
            .map(|(k, &(ch, rate, secs))| {
                let w = dir.join(format!("t{k}.wav"));
                write_wav(&w, ch, rate, secs, 70 + k as u64);
                w
            })
            .collect();
        let input = dir.join("in.mkv");
        mux_tracks(&wavs, &input);
        let p = FilmParams::default();
        let run = |name: &str, enc: &EncodeOptions, tracks, audio: &str| {
            let out = dir.join(name);
            let c = CommonOptions {
                audio: AudioSelection::parse(audio).unwrap(),
                tracks,
                ..common()
            };
            let r = normalize_film(&input, &out, &p, enc, &c, None).unwrap();
            assert_eq!(r.len(), 2);
            (r, packets(&out))
        };
        let enc = EncodeOptions::default();
        let (a, pa) = run("a.mkv", &enc, TrackMode::Sequential, "all");
        let (b, pb) = run("b.mkv", &enc, TrackMode::Parallel, "all");
        assert_eq!(essence(&a), essence(&b));
        assert!(pa == pb, "track modes differ");
        for (one, two) in a[0].streams.iter().zip(&a[1].streams) {
            let (f, g) = (one.film.as_ref().unwrap(), two.film.as_ref().unwrap());
            assert_eq!((f.dialogue, f.gain), (g.dialogue, g.gain));
            assert!(f.limiter_max.is_none() && g.limiter_max.is_some());
            assert_eq!(two.samples_in, two.samples_out);
            assert_eq!(two.stats.input_i, one.stats.input_i);
            // the forecast of pass 1 leaves out the limiter only
            let (want, got) = (one.stats.values(), two.stats.values());
            let off = want.output_i - got.output_i;
            assert!((-0.1..1.0).contains(&off), "{off}");
            assert!(got.output_tp <= p.true_peak + 0.05, "{}", got.output_tp);
        }
        // an added track at another rate in another codec
        let enc = EncodeOptions {
            codec: Some("flac".into()),
            sample_rate: Some(96000),
            add_track: Some(AddedTrack {
                title: "Film".into(),
                default: false,
            }),
            ..Default::default()
        };
        let (r, _) = run("c.mkv", &enc, TrackMode::Sequential, "0");
        let s = &r[1].streams[0];
        assert_eq!(s.output_index, Some(3));
        assert!(s.output_pcm.as_deref().unwrap().ends_with("@96000"));
        assert!(s.samples_out.abs_diff(2 * s.samples_in) < 64);
        assert!(s.stats.values().output_tp <= p.true_peak + 0.05);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sequential_tracks_equal_parallel_tracks() {
        let dir = test_dir("tracks");
        let wavs: Vec<PathBuf> = [
            (2, 48000, 7.3, 11),
            (1, 44100, 6.1, 12),
            (6, 48000, 8.0, 13),
        ]
        .iter()
        .enumerate()
        .map(|(k, &(ch, rate, secs, seed))| {
            let w = dir.join(format!("t{k}.wav"));
            write_wav(&w, ch, rate, secs, seed);
            w
        })
        .collect();
        let input = dir.join("in.mkv");
        mux_tracks(&wavs, &input);
        let p = params(false, false);
        let selections = [AudioSelection::All, AudioSelection::Indices(vec![2, 0])];
        for codec in [None, Some("flac")] {
            let enc = EncodeOptions {
                codec: codec.map(str::to_string),
                ..Default::default()
            };
            for sel in &selections {
                for passes in [2, 1] {
                    let run = |tracks: TrackMode, name: &str| {
                        let out = dir.join(format!("{name}.mkv"));
                        let c = CommonOptions {
                            audio: sel.clone(),
                            tracks,
                            ..common()
                        };
                        let (r, fell) =
                            normalize_with(&input, &out, &p, passes, &enc, &c, None, true, |t| t)
                                .unwrap();
                        assert!(!fell);
                        (r, packets(&out), headers(&out))
                    };
                    let what = format!("{codec:?} {sel:?} {passes} passes");
                    let (rs, ps, hs) = run(TrackMode::Sequential, "seq");
                    let (rp, pp, hp) = run(TrackMode::Parallel, "par");
                    assert_eq!(hs, hp, "{what}: stream headers differ");
                    if codec == Some("flac") {
                        // STREAMINFO with sample count and MD5 arrives as side data
                        // of the last packet and must survive the spool
                        let flac: Vec<_> =
                            hs.iter().filter(|h| h.0 == ff::AV_CODEC_ID_FLAC).collect();
                        assert!(!flac.is_empty() && flac.iter().all(|h| h.3.len() >= 34));
                    }
                    assert_eq!(essence(&rs), essence(&rp), "{what}: reports differ");
                    let idx = |r: &[PassReport]| -> Vec<_> {
                        r.iter()
                            .flat_map(|x| x.streams.iter().map(|s| (s.input_index, s.output_index)))
                            .collect()
                    };
                    assert_eq!(idx(&rs), idx(&rp), "{what}: stream order differs");
                    assert_eq!(ps.len(), pp.len(), "{what}: packet count differs");
                    assert!(ps == pp, "{what}: packets differ");
                    let n = match sel {
                        AudioSelection::All => 3,
                        AudioSelection::Indices(v) => v.len(),
                        AudioSelection::Tracks(v) => v.len(),
                    };
                    assert_eq!(rs.last().unwrap().streams.len(), n);
                    if passes == 2 {
                        assert!(rs[1].streams.iter().all(|s| s.replayed), "{what}: replay");
                    }
                    assert!(spools_in(&dir).is_empty(), "{what}: spool left behind");
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sequential_tracks_fall_back_per_track() {
        let dir = test_dir("tracks-fallback");
        let wavs: Vec<PathBuf> = (0..2)
            .map(|k| {
                let w = dir.join(format!("t{k}.wav"));
                write_wav(&w, 2, 48000, 6.5, 20 + k as u64);
                w
            })
            .collect();
        let input = dir.join("in.mkv");
        mux_tracks(&wavs, &input);
        let p = params(false, false);
        let enc = EncodeOptions::default();
        let (a, b) = (dir.join("forced.mkv"), dir.join("plain.mkv"));
        let c = common();
        let (ra, fell) = normalize_with(&input, &a, &p, 2, &enc, &c, None, true, |t| {
            t.with_corrupt_frame(3)
        })
        .unwrap();
        assert!(fell);
        assert!(ra[1].streams.iter().all(|s| !s.replayed));
        let (rb, _) = normalize_with(&input, &b, &p, 2, &enc, &c, None, false, |t| t).unwrap();
        assert_eq!(essence(&ra), essence(&rb));
        assert!(packets(&a) == packets(&b));
        assert!(spools_in(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs `normalize_with` and returns every progress report with it.
    /// `on` sees each report as it comes in.
    fn watched(
        input: &Path,
        output: &Path,
        passes: u32,
        c: &CommonOptions,
        tweak: impl FnOnce(PassTrace) -> PassTrace + Send + 'static,
        on: impl Fn(&Progress) + Send + Sync + 'static,
    ) -> (Result<(Vec<PassReport>, bool)>, Vec<Progress>) {
        let (input, output, c) = (input.to_path_buf(), output.to_path_buf(), c.clone());
        within(5, "normalize", move || {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = seen.clone();
            let cb = move |p: &Progress| {
                sink.lock().unwrap().push(*p);
                on(p);
            };
            let r = normalize_with(
                &input,
                &output,
                &params(false, false),
                passes,
                &EncodeOptions::default(),
                &c,
                Some(&cb),
                true,
                tweak,
            );
            let v = seen.lock().unwrap().clone();
            (r, v)
        })
    }

    /// `n` six-channel tracks of `secs` seconds in one Matroska file.
    fn long_input(dir: &Path, n: usize, secs: f64) -> PathBuf {
        let wavs: Vec<PathBuf> = (0..n)
            .map(|k| {
                let w = dir.join(format!("t{k}.wav"));
                write_wav(&w, 6, 48000, secs + k as f64 * 0.4, 70 + k as u64);
                w
            })
            .collect();
        let input = dir.join("in.mkv");
        mux_tracks(&wavs, &input);
        for w in wavs {
            std::fs::remove_file(w).unwrap();
        }
        input
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn overall_fraction_rises_to_one() {
        let dir = test_dir("fraction");
        let input = long_input(&dir, 3, 6.0);
        use TrackMode::*;
        // (track mode, passes, corrupt frame, runs)
        for (tracks, passes, corrupt, runs) in [
            (Sequential, 2, None, 6),
            (Parallel, 2, None, 2),
            (Sequential, 1, None, 3),
            (Parallel, 1, None, 1),
            // every run of pass 2 fails at that frame and is repeated (D12)
            (Sequential, 2, Some(40), 6),
            (Parallel, 2, Some(40), 2),
        ] {
            let what = format!("{tracks:?}, {passes} passes, corrupt {corrupt:?}");
            let out = dir.join("out.mkv");
            let _ = std::fs::remove_file(&out);
            let target = out.clone();
            let (r, seen) = watched(
                &input,
                &out,
                passes,
                &CommonOptions { tracks, ..common() },
                move |t| match corrupt {
                    Some(f) => t.with_corrupt_frame(f),
                    None => t,
                },
                // the output file appears together with the last report
                move |p| assert_eq!(target.exists(), p.phase == Phase::Done, "{p:?}"),
            );
            assert_eq!(r.unwrap().1, corrupt.is_some(), "{what}");
            assert!(
                seen.windows(2).all(|w| w[0].fraction <= w[1].fraction),
                "{what}: {seen:#?}"
            );
            let (last, before) = seen.split_last().unwrap();
            assert_eq!((last.phase, last.fraction), (Phase::Done, 1.0), "{what}");
            assert_eq!((last.pass, last.track), (passes, last.tracks), "{what}");
            assert!(
                before
                    .iter()
                    .all(|p| p.phase != Phase::Done && p.fraction < 0.995),
                "{what}"
            );
            // every run makes its finishing phase visible and ends at its share
            let mut ends: Vec<f64> = Vec::new();
            for p in before.iter().filter(|p| p.phase == Phase::Finishing) {
                let run = (p.pass - 1) * p.tracks + p.track;
                ends.resize(ends.len().max(run as usize), -1.0);
                ends[run as usize - 1] = p.fraction;
                assert!(p.tracks * passes == runs, "{what}");
            }
            assert_eq!(ends.len(), runs as usize, "{what}");
            for (k, e) in ends.iter().enumerate() {
                let want = 0.99 * (k + 1) as f64 / f64::from(runs);
                assert!((e - want).abs() < 1e-9, "{what}: run {k} ends at {e}");
            }
        }
        // an analysis alone reaches 1, as the first of two passes it does not
        for (pass, passes) in [(1, 1), (1, 2)] {
            let end = Arc::new(std::sync::Mutex::new(None));
            let sink = end.clone();
            let cb = move |p: &Progress| *sink.lock().unwrap() = Some((p.phase, p.fraction));
            let p = params(false, false);
            analyze(&input, &p, &common(), Some((&cb, pass, passes))).unwrap();
            let want = if passes == 1 {
                (Phase::Done, 1.0)
            } else {
                (Phase::Finishing, 0.99 / 2.0)
            };
            assert_eq!(*end.lock().unwrap(), Some(want));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_stops_every_run_and_keeps_the_target() {
        let dir = test_dir("cancel");
        let input = long_input(&dir, 2, 20.0);
        let out = dir.join("out.mkv");
        std::fs::write(&out, b"an older file").unwrap();
        let before = files_in(&dir);
        let source = std::fs::read(&input).unwrap();
        use TrackMode::*;
        // cancelled at the first report of (pass, track) in this phase
        let cases = [
            (Sequential, 1, 1, Phase::Processing),
            (Sequential, 1, 2, Phase::Finishing),
            (Sequential, 2, 1, Phase::Processing),
            (Sequential, 2, 1, Phase::Finishing),
            (Sequential, 2, 2, Phase::Finishing),
            (Parallel, 1, 1, Phase::Processing),
            (Parallel, 1, 1, Phase::Finishing),
            (Parallel, 2, 1, Phase::Processing),
            (Parallel, 2, 1, Phase::Finishing),
        ];
        // the reference backend is slow, and only its loudnorm stage differs
        for (backend, cases) in [
            (Backend::Native, &cases[..]),
            (Backend::Reference, &cases[..1]),
        ] {
            for &(tracks, pass, track, phase) in cases {
                let what = format!("{backend:?} {tracks:?} pass {pass} track {track} {phase:?}");
                let c = CommonOptions {
                    tracks,
                    backend,
                    cancel: CancelToken::new(),
                    ..common()
                };
                let (token, at) = (c.cancel.clone(), Arc::new(std::sync::Mutex::new(None)));
                let asked = at.clone();
                let (r, seen) = watched(
                    &input,
                    &out,
                    2,
                    &c,
                    |t| t,
                    move |p| {
                        // on a fast machine a run may be read before the
                        // first report of its processing phase is due
                        let there = p.phase == phase || p.phase == Phase::Finishing;
                        if (p.pass, p.track) == (pass, track) && there && !token.is_cancelled() {
                            // from another thread, as a GUI does
                            let t = token.clone();
                            std::thread::spawn(move || t.cancel()).join().unwrap();
                            *asked.lock().unwrap() = Some(Instant::now());
                        }
                    },
                );
                let took = at.lock().unwrap().expect("cancelled").elapsed();
                assert!(
                    matches!(r, Err(Error::Cancelled)),
                    "{what}: {:?}",
                    r.map(|_| ())
                );
                assert!(took.as_secs_f64() < 3.0, "{what}: stopped after {took:?}");
                assert_eq!(
                    (seen.last().unwrap().pass, seen.last().unwrap().track),
                    (pass, track)
                );
                assert!(seen.iter().all(|p| p.phase != Phase::Done), "{what}");
                assert_eq!(files_in(&dir), before, "{what}: files left behind");
                assert_eq!(std::fs::read(&out).unwrap(), b"an older file", "{what}");
            }
        }
        assert!(std::fs::read(&input).unwrap() == source, "input changed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run that fails in the middle ends with its error, however full the
    /// queues are (D29): here the result cannot be written any more.
    #[test]
    fn a_full_disk_ends_the_run() {
        /// Has room for that many bytes.
        struct Disk(usize);
        impl Write for Disk {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                let full = std::io::ErrorKind::StorageFull;
                self.0 = self.0.checked_sub(b.len()).ok_or(full)?;
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = test_dir("full-disk");
        let wav = dir.join("in.wav");
        // The conversion to 44.1 kHz is the slowest stage here. loudnorm waits
        // for it, and the input meter, 3 s at a time, for loudnorm.
        write_wav(&wav, 8, 96_000, 12.0, 9);
        for secs in 3..=10 {
            let wav = wav.clone();
            let r = within(1, &format!("no room after {secs} s"), move || {
                render_pcm(
                    &wav,
                    0,
                    &params(false, false),
                    ff::AV_SAMPLE_FMT_S16,
                    Some(44_100),
                    Box::new(Disk(secs * 44_100 * 8 * 2)),
                    &common(),
                )
            });
            let full = std::io::ErrorKind::StorageFull;
            assert!(
                matches!(&r, Err(Error::Io(e)) if e.kind() == full),
                "{:?}",
                r.map(|_| ())
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same with an encoder that cannot be opened, which shows when the
    /// first frame has come through all stages before it.
    #[test]
    fn a_failing_encoder_ends_the_run() {
        let dir = test_dir("failing-encoder");
        let (wav, input) = (dir.join("in.wav"), dir.join("in.mkv"));
        write_wav(&wav, 2, 48_000, 30.0, 9);
        mux_tracks(&[wav.clone(), wav], &input);
        let before = files_in(&dir);
        for tracks in [TrackMode::Sequential, TrackMode::Parallel] {
            let (input, out) = (input.clone(), dir.join("out.mkv"));
            let r = within(1, &format!("encoder error, {tracks:?}"), move || {
                let enc = EncodeOptions {
                    codec: Some("mp2".into()),
                    bit_rate: Some(123_456),
                    sample_rate: Some(48_000),
                    ..Default::default()
                };
                let c = CommonOptions { tracks, ..common() };
                normalize(&input, &out, &params(false, false), 1, &enc, &c, None)
            });
            assert!(
                matches!(&r, Err(Error::Av { what, .. }) if what.contains("encoder mp2")),
                "{:?}",
                r.map(|_| ())
            );
            assert_eq!(files_in(&dir), before, "{tracks:?}: files left behind");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_before_the_start() {
        let dir = test_dir("cancel-before");
        let input = dir.join("in.wav");
        write_wav(&input, 2, 48000, 1.0, 5);
        let c = common();
        c.cancel.cancel();
        let out = dir.join("out.wav");
        let (r, seen) = watched(&input, &out, 2, &c, |t| t, |_| {});
        assert!(matches!(r, Err(Error::Cancelled)) && seen.is_empty());
        let p = params(false, false);
        assert!(matches!(
            analyze(&input, &p, &c, None),
            Err(Error::Cancelled)
        ));
        assert_eq!(files_in(&dir), ["in.wav"]);
        // one libav* call may read much of a file: the reads themselves stop
        let long = dir.join("long.wav");
        write_wav(&long, 2, 48000, 30.0, 5);
        let cancel = CancelToken::new();
        let mut open = InputFile::open_cancellable(&long, &cancel).unwrap();
        let mut pkt = Packet::new();
        assert!(open.read(&mut pkt).unwrap());
        cancel.cancel();
        let total = std::fs::metadata(&long).unwrap().len();
        let mut read = 0;
        while let Ok(true) = open.read(&mut pkt) {
            read += pkt.size() as u64;
        }
        assert!(read < total / 2, "{read} of {total} bytes read");
        assert!(matches!(
            InputFile::open_cancellable(&long, &cancel),
            Err(Error::Cancelled)
        ));
        drop(open); // Windows does not delete open files
        std::fs::remove_file(&long).unwrap();
        // a fresh token runs again
        let (r, _) = watched(&input, &out, 2, &common(), |t| t, |_| {});
        r.unwrap();
        assert!(out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// D17: fallback encoder, downmix, rate and the options that override them.
    #[test]
    fn output_plan_rule() {
        fn plan(
            id: ff::AVCodecID,
            layout: &str,
            rate: i32,
            bit_rate: i64,
            codec: Option<&str>,
            br: Option<i64>,
        ) -> (String, i64, Option<i32>, Option<String>, usize) {
            let par = CodecParams::audio(id, layout, rate, bit_rate);
            let enc = EncodeOptions {
                codec: codec.map(str::to_string),
                bit_rate: br,
                ..Default::default()
            };
            let p = plan_output(&par, &enc).unwrap();
            (
                encoder_name(p.codec),
                p.bit_rate,
                p.sample_rate,
                p.downmix,
                p.notes.len(),
            )
        }
        let side = Some("5.1(side)".to_string());
        // no stable encoder: AC3 640k, 7.1 mixed down
        assert_eq!(
            plan(ff::AV_CODEC_ID_TRUEHD, "7.1", 48000, 0, None, None),
            ("ac3".into(), 640_000, None, side.clone(), 2)
        );
        assert_eq!(
            plan(
                ff::AV_CODEC_ID_DTS,
                "5.1(side)",
                48000,
                1_509_000,
                None,
                None
            ),
            ("ac3".into(), 640_000, None, None, 1)
        );
        // ... and 96 kHz down to 48 kHz
        assert_eq!(
            plan(ff::AV_CODEC_ID_TRUEHD, "5.1(side)", 96000, 0, None, None),
            ("ac3".into(), 640_000, Some(48000), None, 2)
        );
        // stable encoder: kept with the source bit rate, no notes
        assert_eq!(
            plan(ff::AV_CODEC_ID_AC3, "5.1(side)", 48000, 448_000, None, None),
            ("ac3".into(), 448_000, None, None, 0)
        );
        // E-AC3 7.1 stays E-AC3, but as 5.1(side)
        assert_eq!(
            plan(ff::AV_CODEC_ID_EAC3, "7.1", 48000, 1_024_000, None, None),
            ("eac3".into(), 1_024_000, None, side.clone(), 1)
        );
        // --codec / --bitrate win; FLAC takes 7.1 as it is
        assert_eq!(
            plan(ff::AV_CODEC_ID_TRUEHD, "7.1", 48000, 0, Some("flac"), None),
            ("flac".into(), 0, None, None, 0)
        );
        assert_eq!(
            plan(ff::AV_CODEC_ID_TRUEHD, "7.1", 48000, 0, None, Some(448_000)),
            ("ac3".into(), 448_000, None, side.clone(), 2)
        );
        // a layout known only by its channel count is guessed like the CLI does
        assert_eq!(
            plan(
                ff::AV_CODEC_ID_PCM_S24LE,
                "8 channels",
                48000,
                0,
                Some("ac3"),
                None
            ),
            ("ac3".into(), 0, None, side, 1)
        );
        // six channels AC3 cannot store: no downmix that would make sense
        let par = CodecParams::audio(ff::AV_CODEC_ID_FLAC, "6.0", 48000, 0);
        let enc = EncodeOptions {
            codec: Some("ac3".into()),
            ..Default::default()
        };
        assert!(plan_output(&par, &enc).is_err());
    }

    #[test]
    fn frame_hash_sees_every_byte() {
        let mut f = Frame::new();
        unsafe {
            let p = f.as_mut_ptr();
            (*p).format = ff::AV_SAMPLE_FMT_FLTP;
            (*p).sample_rate = 48000;
            (*p).nb_samples = 37;
            ff::av_channel_layout_default(&mut (*p).ch_layout, 2);
            assert!(ff::av_frame_get_buffer(p, 0) >= 0);
            ff::av_frame_make_writable(p);
        }
        let n = 37 * 4;
        let flip = |f: &mut Frame, plane: usize, byte: usize| unsafe {
            let p = *(*f.as_mut_ptr()).extended_data.add(plane);
            *p.add(byte) ^= 1;
        };
        for pl in 0..2 {
            unsafe { std::ptr::write_bytes(*(*f.as_mut_ptr()).extended_data.add(pl), 7, n) };
        }
        let base = f.content_hash();
        assert_eq!(base, f.content_hash());
        for plane in 0..2 {
            for byte in 0..n {
                flip(&mut f, plane, byte);
                assert_ne!(f.content_hash(), base, "plane {plane} byte {byte}");
                flip(&mut f, plane, byte);
            }
        }
        assert_eq!(f.content_hash(), base);
    }
}
