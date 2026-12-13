// SPDX-License-Identifier: LGPL-2.1-or-later
//! `pcmdiff` - bitwise, sample-by-sample comparison of two raw interleaved PCM files.
//!
//! ```text
//! pcmdiff A B --format <f64le|f32le|s16le|s24le|s32le> --channels N [--rate HZ] [--json] [--show K]
//! pcmdiff hash FILE        # SHA-256 + byte size
//! ```
//!
//! * `A` or `B` may be `-` (stdin) or a named pipe. Inputs are streamed in 4 MiB chunks
//!   (O(1) memory); short reads and partial samples are handled. Both inputs are hashed
//!   (SHA-256) on helper threads while the main thread compares.
//! * Identical data is detected with `memcmp`; only differing blocks are decoded per sample.
//! * Exit code: 0 identical, 1 different (including length mismatch), 2 usage / I/O error.
//! * `--json` prints a machine-readable report (snake_case fields). Non-finite numbers
//!   (NaN/Inf, which JSON cannot represent) are emitted as `null`.
//! * `hash` is recognised only as the first argument; use `./hash` for a file of that name.

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read};
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, SyncSender, channel, sync_channel};
use std::thread::JoinHandle;

/// Default chunk size for streaming reads.
pub const CHUNK_BYTES: usize = 4 << 20;
/// Frames per block used to skip equal regions inside a differing chunk.
const BLOCK_FRAMES: usize = 256;

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[value(rename_all = "lower")]
pub enum Format {
    F64le,
    F32le,
    S16le,
    S24le,
    S32le,
}

impl Format {
    fn sample_bytes(self) -> usize {
        match self {
            Format::F64le => 8,
            Format::F32le | Format::S32le => 4,
            Format::S24le => 3,
            Format::S16le => 2,
        }
    }
    fn is_float(self) -> bool {
        matches!(self, Format::F64le | Format::F32le)
    }
    /// Decode one sample to (unsigned raw bits, numeric value).
    #[inline(always)]
    fn decode(self, b: &[u8]) -> (u64, f64) {
        match self {
            Format::F64le => {
                let u = u64::from_le_bytes(b[..8].try_into().unwrap());
                (u, f64::from_bits(u))
            }
            Format::F32le => {
                let u = u32::from_le_bytes(b[..4].try_into().unwrap());
                (u as u64, f32::from_bits(u) as f64)
            }
            Format::S32le => {
                let u = u32::from_le_bytes(b[..4].try_into().unwrap());
                (u as u64, u as i32 as f64)
            }
            Format::S24le => {
                let u = b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16;
                // sign-extend from 24 bits
                (u as u64, (((u << 8) as i32) >> 8) as f64)
            }
            Format::S16le => {
                let u = u16::from_le_bytes(b[..2].try_into().unwrap());
                (u as u64, u as i16 as f64)
            }
        }
    }
    /// Map raw bits to a monotonic unsigned key (floats only) so that key distance == ULP distance.
    #[inline(always)]
    fn ordered_key(self, bits: u64) -> u64 {
        match self {
            Format::F64le => {
                if bits >> 63 != 0 {
                    !bits
                } else {
                    bits | 1 << 63
                }
            }
            _ => {
                let b = bits as u32;
                (if b >> 31 != 0 { !b } else { b | 1 << 31 }) as u64
            }
        }
    }
    fn hex(self, bits: u64) -> String {
        format!("0x{:0w$x}", bits, w = self.sample_bytes() * 2)
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "pcmdiff",
    about = "Bitwise sample-by-sample PCM comparison (use `pcmdiff hash FILE` for SHA-256)"
)]
struct DiffArgs {
    /// First input file, `-` for stdin, or a named pipe
    a: String,
    /// Second input file, `-` for stdin, or a named pipe
    b: String,
    #[arg(long, value_enum)]
    format: Format,
    #[arg(long)]
    channels: usize,
    /// Sample rate in Hz (enables time reporting)
    #[arg(long)]
    rate: Option<f64>,
    /// Machine-readable JSON output
    #[arg(long)]
    json: bool,
    /// List the first K differing samples
    #[arg(long, value_name = "K", default_value_t = 0)]
    show: usize,
}

#[derive(Parser, Debug)]
#[command(name = "pcmdiff hash", about = "Print SHA-256 and byte size of a file")]
struct HashArgs {
    file: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Diff {
    pub frame: u64,
    pub time_seconds: Option<f64>,
    pub channel: usize,
    #[serde(serialize_with = "ser_f64")]
    pub value_a: f64,
    #[serde(serialize_with = "ser_f64")]
    pub value_b: f64,
    pub bits_a: String,
    pub bits_b: String,
}

#[derive(Serialize, Debug)]
pub struct InputInfo {
    pub bytes: u64,
    pub frames: u64,
    pub trailing_bytes: u64,
    pub sha256: String,
}

#[derive(Serialize, Debug)]
pub struct ChannelReport {
    pub channel: usize,
    pub differing_samples: u64,
    pub nan_mismatches: u64,
    #[serde(serialize_with = "ser_f64")]
    pub max_abs_diff: f64,
    /// ULP distance (floats only; null for integer formats)
    pub max_ulp: Option<u64>,
    #[serde(serialize_with = "ser_f64")]
    pub rms_diff: f64,
    pub first_diff: Option<Diff>,
}

#[derive(Serialize, Debug)]
pub struct Report {
    pub identical: bool,
    pub format: Format,
    pub channels: usize,
    pub rate: Option<f64>,
    pub a: InputInfo,
    pub b: InputInfo,
    pub frames_compared: u64,
    pub total_differing_samples: u64,
    pub total_nan_mismatches: u64,
    pub length_mismatch: bool,
    pub extra_frames_a: u64,
    pub extra_frames_b: u64,
    pub first_diff: Option<Diff>,
    pub per_channel: Vec<ChannelReport>,
    pub shown: Vec<Diff>,
}

fn ser_f64<S: serde::Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    if v.is_finite() {
        s.serialize_f64(*v)
    } else {
        s.serialize_none()
    }
}

/// Read until `buf` is full or EOF; returns bytes read. Handles short reads / EINTR.
fn fill(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Background SHA-256 worker: receives filled buffers, hashes them, returns them for reuse.
struct HashWorker {
    tx: Option<SyncSender<(Vec<u8>, usize)>>,
    free: Receiver<Vec<u8>>,
    handle: Option<JoinHandle<String>>,
    chunk: usize,
}

impl HashWorker {
    fn new(chunk: usize) -> Self {
        let (tx, rx) = sync_channel::<(Vec<u8>, usize)>(3);
        let (ftx, free) = channel::<Vec<u8>>();
        let handle = std::thread::spawn(move || {
            let mut h = Sha256::new();
            for (buf, n) in rx {
                h.update(&buf[..n]);
                let _ = ftx.send(buf);
            }
            h.finalize().iter().fold(String::new(), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            })
        });
        HashWorker {
            tx: Some(tx),
            free,
            handle: Some(handle),
            chunk,
        }
    }
    fn buffer(&self) -> Vec<u8> {
        self.free
            .try_recv()
            .unwrap_or_else(|_| vec![0u8; self.chunk])
    }
    fn submit(&self, buf: Vec<u8>, n: usize) {
        if n > 0 {
            let _ = self.tx.as_ref().unwrap().send((buf, n));
        }
    }
    fn finish(mut self) -> String {
        drop(self.tx.take());
        self.handle
            .take()
            .unwrap()
            .join()
            .expect("hash thread panicked")
    }
}

#[derive(Default, Clone)]
struct ChanAcc {
    diffs: u64,
    nan: u64,
    max_abs: f64,
    max_ulp: u64,
    sumsq: f64,
    first: Option<Diff>,
}

struct Acc {
    fmt: Format,
    channels: usize,
    rate: Option<f64>,
    show: usize,
    ch: Vec<ChanAcc>,
    first: Option<Diff>,
    shown: Vec<Diff>,
}

impl Acc {
    /// Compare two equally long, frame-aligned byte slices starting at frame `base`.
    fn compare(&mut self, a: &[u8], b: &[u8], base: u64) {
        let fb = self.fmt.sample_bytes() * self.channels;
        let blk = BLOCK_FRAMES * fb;
        for (i, (ba, bb)) in a.chunks(blk).zip(b.chunks(blk)).enumerate() {
            if ba == bb {
                continue;
            }
            let f0 = base + (i * BLOCK_FRAMES) as u64;
            self.compare_block(ba, bb, f0);
        }
    }

    fn compare_block(&mut self, a: &[u8], b: &[u8], f0: u64) {
        let sb = self.fmt.sample_bytes();
        let fb = sb * self.channels;
        let fmt = self.fmt;
        for (fi, (fa, fbb)) in a.chunks_exact(fb).zip(b.chunks_exact(fb)).enumerate() {
            if fa == fbb {
                continue;
            }
            for c in 0..self.channels {
                let (sa, sbb) = (&fa[c * sb..(c + 1) * sb], &fbb[c * sb..(c + 1) * sb]);
                if sa == sbb {
                    continue;
                }
                let (ua, va) = fmt.decode(sa);
                let (ub, vb) = fmt.decode(sbb);
                let st = &mut self.ch[c];
                st.diffs += 1;
                if fmt.is_float() {
                    let ulp = fmt.ordered_key(ua).abs_diff(fmt.ordered_key(ub));
                    if va.is_nan() || vb.is_nan() {
                        st.nan += 1;
                    } else {
                        st.max_ulp = st.max_ulp.max(ulp);
                    }
                }
                if !(va.is_nan() || vb.is_nan()) {
                    let d = (va - vb).abs();
                    st.max_abs = st.max_abs.max(d);
                    st.sumsq += d * d;
                }
                let frame = f0 + fi as u64;
                let need =
                    st.first.is_none() || self.first.is_none() || self.shown.len() < self.show;
                if need {
                    let d = Diff {
                        frame,
                        time_seconds: self.rate.map(|r| frame as f64 / r),
                        channel: c,
                        value_a: va,
                        value_b: vb,
                        bits_a: fmt.hex(ua),
                        bits_b: fmt.hex(ub),
                    };
                    if st.first.is_none() {
                        st.first = Some(d.clone());
                    }
                    if self.first.is_none() {
                        self.first = Some(d.clone());
                    }
                    if self.shown.len() < self.show {
                        self.shown.push(d);
                    }
                }
            }
        }
    }
}

/// Stream-compare two readers. `chunk_bytes` is rounded down to a whole number of frames.
pub fn compare(
    mut ra: Box<dyn Read + Send>,
    mut rb: Box<dyn Read + Send>,
    fmt: Format,
    channels: usize,
    rate: Option<f64>,
    show: usize,
    chunk_bytes: usize,
) -> Result<Report> {
    if channels == 0 {
        bail!("--channels must be at least 1");
    }
    let fb = fmt.sample_bytes() * channels;
    let chunk = (chunk_bytes / fb).max(1) * fb;
    let chunk_frames = (chunk / fb) as u64;
    let (ha, hb) = (HashWorker::new(chunk), HashWorker::new(chunk));
    let mut acc = Acc {
        fmt,
        channels,
        rate,
        show,
        ch: vec![ChanAcc::default(); channels],
        first: None,
        shown: Vec::new(),
    };
    let (mut tot_a, mut tot_b, mut compared, mut base) = (0u64, 0u64, 0u64, 0u64);
    let (mut eof_a, mut eof_b) = (false, false);
    loop {
        let mut buf_a = ha.buffer();
        let mut buf_b = hb.buffer();
        let na = if eof_a {
            0
        } else {
            fill(&mut *ra, &mut buf_a).context("reading A")?
        };
        let nb = if eof_b {
            0
        } else {
            fill(&mut *rb, &mut buf_b).context("reading B")?
        };
        eof_a |= na < chunk;
        eof_b |= nb < chunk;
        if na == 0 && nb == 0 {
            break;
        }
        tot_a += na as u64;
        tot_b += nb as u64;
        let common = na.min(nb) / fb;
        if common > 0 {
            let n = common * fb;
            if buf_a[..n] != buf_b[..n] {
                acc.compare(&buf_a[..n], &buf_b[..n], base);
            }
            compared += common as u64;
        }
        base += chunk_frames;
        ha.submit(buf_a, na);
        hb.submit(buf_b, nb);
        if eof_a && eof_b {
            break;
        }
    }
    let (sha_a, sha_b) = (ha.finish(), hb.finish());
    let total: u64 = acc.ch.iter().map(|c| c.diffs).sum();
    let nan: u64 = acc.ch.iter().map(|c| c.nan).sum();
    let (fa, fb_) = (tot_a / fb as u64, tot_b / fb as u64);
    let per_channel = acc
        .ch
        .iter()
        .enumerate()
        .map(|(i, c)| ChannelReport {
            channel: i,
            differing_samples: c.diffs,
            nan_mismatches: c.nan,
            max_abs_diff: c.max_abs,
            max_ulp: fmt.is_float().then_some(c.max_ulp),
            rms_diff: if compared > 0 {
                (c.sumsq / compared as f64).sqrt()
            } else {
                0.0
            },
            first_diff: c.first.clone(),
        })
        .collect();
    Ok(Report {
        identical: tot_a == tot_b && sha_a == sha_b && total == 0,
        format: fmt,
        channels,
        rate,
        a: InputInfo {
            bytes: tot_a,
            frames: fa,
            trailing_bytes: tot_a % fb as u64,
            sha256: sha_a,
        },
        b: InputInfo {
            bytes: tot_b,
            frames: fb_,
            trailing_bytes: tot_b % fb as u64,
            sha256: sha_b,
        },
        frames_compared: compared,
        total_differing_samples: total,
        total_nan_mismatches: nan,
        length_mismatch: fa != fb_,
        extra_frames_a: fa.saturating_sub(fb_),
        extra_frames_b: fb_.saturating_sub(fa),
        first_diff: acc.first,
        per_channel,
        shown: acc.shown,
    })
}

fn open(p: &str) -> Result<Box<dyn Read + Send>> {
    if p == "-" {
        Ok(Box::new(io::stdin()))
    } else {
        Ok(Box::new(
            File::open(p).with_context(|| format!("opening {p}"))?,
        ))
    }
}

fn print_human(r: &Report, pa: &str, pb: &str) {
    let fd = |d: &Diff| {
        let t = d
            .time_seconds
            .map(|t| format!(" t={t:.6}s"))
            .unwrap_or_default();
        format!(
            "frame {}{} ch {}: A={} B={} (bits A={} B={})",
            d.frame, t, d.channel, d.value_a, d.value_b, d.bits_a, d.bits_b
        )
    };
    println!(
        "result:          {}",
        if r.identical {
            "IDENTICAL"
        } else {
            "DIFFERENT"
        }
    );
    println!(
        "format:          {:?}, {} channel(s){}",
        r.format,
        r.channels,
        r.rate.map(|x| format!(", {x} Hz")).unwrap_or_default()
    );
    for (n, p, i) in [("A", pa, &r.a), ("B", pb, &r.b)] {
        println!(
            "{n}: {p}\n   bytes={} frames={} trailing_bytes={}\n   sha256={}",
            i.bytes, i.frames, i.trailing_bytes, i.sha256
        );
    }
    println!("frames compared: {}", r.frames_compared);
    println!(
        "differing samples: {} (NaN mismatches: {})",
        r.total_differing_samples, r.total_nan_mismatches
    );
    if r.length_mismatch {
        println!(
            "length mismatch: A has {} extra frame(s), B has {} extra frame(s)",
            r.extra_frames_a, r.extra_frames_b
        );
    }
    if let Some(d) = &r.first_diff {
        println!("first difference: {}", fd(d));
    }
    if r.total_differing_samples > 0 {
        println!("per channel:");
        for c in &r.per_channel {
            let ulp = c
                .max_ulp
                .map(|u| format!(" max_ulp={u}"))
                .unwrap_or_default();
            println!(
                "  ch {}: diffs={} nan={} max_abs={:e}{} rms={:e}",
                c.channel, c.differing_samples, c.nan_mismatches, c.max_abs_diff, ulp, c.rms_diff
            );
            if let Some(d) = &c.first_diff {
                println!("        first: {}", fd(d));
            }
        }
    }
    if !r.shown.is_empty() {
        println!("first {} differing sample(s):", r.shown.len());
        for d in &r.shown {
            println!(
                "  frame {} ch {}: A={} B={}",
                d.frame, d.channel, d.value_a, d.value_b
            );
        }
    }
}

fn run() -> Result<ExitCode> {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("hash") {
        let args = HashArgs::parse_from(
            std::iter::once("pcmdiff hash".to_string()).chain(argv[2..].iter().cloned()),
        );
        let mut r = open(&args.file)?;
        let (mut h, mut n, mut buf) = (Sha256::new(), 0u64, vec![0u8; CHUNK_BYTES]);
        loop {
            let k = fill(&mut *r, &mut buf)?;
            if k == 0 {
                break;
            }
            h.update(&buf[..k]);
            n += k as u64;
        }
        let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        println!("sha256: {hex}\nbytes:  {n}");
        return Ok(ExitCode::SUCCESS);
    }
    let args = DiffArgs::parse();
    if args.a == "-" && args.b == "-" {
        bail!("only one of A and B may be stdin");
    }
    let rep = compare(
        open(&args.a)?,
        open(&args.b)?,
        args.format,
        args.channels,
        args.rate,
        args.show,
        CHUNK_BYTES,
    )?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        print_human(&rep, &args.a, &args.b);
    }
    Ok(if rep.identical {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("pcmdiff: error: {e:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Reader that returns at most `n` bytes per call, to exercise short-read handling.
    struct Trickle(Cursor<Vec<u8>>, usize);
    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let k = buf.len().min(self.1);
            self.0.read(&mut buf[..k])
        }
    }

    fn cmp(a: Vec<u8>, b: Vec<u8>, f: Format, ch: usize, chunk: usize) -> Report {
        compare(
            Box::new(Trickle(Cursor::new(a), 7)),
            Box::new(Cursor::new(b)),
            f,
            ch,
            Some(48000.0),
            4,
            chunk,
        )
        .unwrap()
    }
    fn f32s(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn identical() {
        let d = f32s(&(0..1000).map(|i| i as f32 * 0.001).collect::<Vec<_>>());
        let r = cmp(d.clone(), d, Format::F32le, 2, 64);
        assert!(r.identical && r.total_differing_samples == 0 && r.frames_compared == 500);
        assert_eq!(r.a.sha256, r.b.sha256);
        assert_eq!(r.a.bytes, 4000);
    }

    #[test]
    fn one_ulp_float() {
        let mut v: Vec<f32> = vec![1.0; 100];
        let a = f32s(&v);
        v[41] = f32::from_bits(1.0f32.to_bits() + 1);
        let r = cmp(a, f32s(&v), Format::F32le, 2, 4 << 20);
        assert!(!r.identical);
        assert_eq!(r.total_differing_samples, 1);
        let c = &r.per_channel[1];
        assert_eq!((c.differing_samples, c.max_ulp), (1, Some(1)));
        let d = r.first_diff.unwrap();
        assert_eq!((d.frame, d.channel), (20, 1));
        assert!((d.time_seconds.unwrap() - 20.0 / 48000.0).abs() < 1e-12);
    }

    #[test]
    fn ulp_across_sign() {
        let a = f32s(&[0.0]);
        let b = f32s(&[-0.0]);
        let r = cmp(a, b, Format::F32le, 1, 64);
        assert_eq!(r.per_channel[0].max_ulp, Some(1));
    }

    #[test]
    fn length_mismatch() {
        let a = f32s(&[1.0; 10]);
        let b = f32s(&[1.0; 6]);
        let r = cmp(a, b, Format::F32le, 2, 16);
        assert!(!r.identical && r.length_mismatch);
        assert_eq!(
            (r.extra_frames_a, r.extra_frames_b, r.frames_compared),
            (2, 0, 3)
        );
        assert_eq!(r.total_differing_samples, 0);
    }

    #[test]
    fn s24_sign_extension() {
        // A: -1 (ff ff ff), B: 0x7fffff ; second sample -8388608 vs -8388607
        let a = vec![0xff, 0xff, 0xff, 0x00, 0x00, 0x80];
        let b = vec![0xff, 0xff, 0x7f, 0x01, 0x00, 0x80];
        let r = cmp(a, b, Format::S24le, 1, 64);
        assert_eq!(r.total_differing_samples, 2);
        let d = r.first_diff.unwrap();
        assert_eq!((d.value_a, d.value_b), (-1.0, 8388607.0));
        assert_eq!(d.bits_a, "0xffffff");
        assert_eq!(r.per_channel[0].max_abs_diff, 8388608.0);
        assert_eq!(r.shown[1].value_a, -8388608.0);
        assert_eq!(r.per_channel[0].max_ulp, None);
    }

    #[test]
    fn diff_spans_chunk_boundary() {
        // 3 ch * 3 bytes = 9-byte frames; chunk 20 -> 18 bytes (2 frames). Differences at frames 1,2 (either side of boundary).
        let a: Vec<u8> = (0..90u32).map(|i| i as u8).collect();
        let mut b = a.clone();
        b[17] ^= 1; // frame 1, last byte
        b[18] ^= 1; // frame 2, first byte
        let r = cmp(a, b, Format::S24le, 3, 20);
        assert_eq!(r.total_differing_samples, 2);
        assert_eq!(r.shown[0].frame, 1);
        assert_eq!(r.shown[1].frame, 2);
        assert_eq!(r.shown[1].channel, 0);
    }

    #[test]
    fn nan_and_inf_do_not_crash() {
        let a = f32s(&[f32::NAN, f32::INFINITY, 1.0]);
        let b = f32s(&[1.0, f32::NEG_INFINITY, 1.0]);
        let r = cmp(a, b, Format::F32le, 1, 64);
        assert_eq!(r.total_differing_samples, 2);
        assert_eq!(r.total_nan_mismatches, 1);
        serde_json::to_string(&r).unwrap();
    }
}
