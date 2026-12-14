// SPDX-License-Identifier: LGPL-2.1-or-later
//! Packet spool: the encoded packets of one output stream in a temporary
//! file, written by one pass and read back by a later one.
//!
//! When audio tracks are normalized one after the other
//! ([`crate::pipeline::TrackMode::Sequential`]), every track but the last is
//! encoded into a spool; the last pass encodes the last track and muxes the
//! spooled ones next to it. A packet comes back exactly as the encoder
//! returned it: payload, timestamps, duration, flags, time base and side
//! data (e.g. the FLAC encoder's final `NEW_EXTRADATA`).

use crate::av::Packet;
use crate::error::{Error, Result, check};
use fastloud_ffi as ff;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"FLSPOOL1";

/// A spool file that is deleted when this guard is dropped.
#[derive(Debug)]
pub struct SpoolFile {
    path: PathBuf,
}

impl SpoolFile {
    /// Names a spool next to `output` (same file system, hidden).
    pub fn beside(output: &Path, tag: &str) -> Self {
        let dir = output
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = output
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let path = dir.join(format!(
            ".{name}.fastloud-{}-{tag}.spool",
            std::process::id()
        ));
        SpoolFile { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Appends packets to a spool file.
pub struct SpoolWriter {
    w: BufWriter<File>,
    packets: u64,
}

impl SpoolWriter {
    pub fn create(path: &Path) -> Result<Self> {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(path)?);
        w.write_all(MAGIC)?;
        Ok(SpoolWriter { w, packets: 0 })
    }

    pub fn write(&mut self, pkt: &Packet) -> Result<()> {
        let w = &mut self.w;
        unsafe {
            let p = &*pkt.as_ptr();
            w.write_all(&p.pts.to_le_bytes())?;
            w.write_all(&p.dts.to_le_bytes())?;
            w.write_all(&p.duration.to_le_bytes())?;
            w.write_all(&p.flags.to_le_bytes())?;
            w.write_all(&p.time_base.num.to_le_bytes())?;
            w.write_all(&p.time_base.den.to_le_bytes())?;
            let data = if p.size > 0 && !p.data.is_null() {
                std::slice::from_raw_parts(p.data, p.size as usize)
            } else {
                &[]
            };
            w.write_all(&(data.len() as u64).to_le_bytes())?;
            w.write_all(data)?;
            let n = p.side_data_elems.max(0) as usize;
            w.write_all(&(n as u32).to_le_bytes())?;
            for i in 0..n {
                let sd = &*p.side_data.add(i);
                let bytes = if sd.size > 0 && !sd.data.is_null() {
                    std::slice::from_raw_parts(sd.data, sd.size)
                } else {
                    &[]
                };
                w.write_all(&sd.type_.to_le_bytes())?;
                w.write_all(&(bytes.len() as u64).to_le_bytes())?;
                w.write_all(bytes)?;
            }
        }
        self.packets += 1;
        Ok(())
    }

    /// Flushes and closes the file; returns the number of packets written.
    pub fn finish(mut self) -> Result<u64> {
        self.w.flush()?;
        Ok(self.packets)
    }
}

/// Reads the packets of a spool file in order.
pub struct SpoolReader {
    r: BufReader<File>,
    path: PathBuf,
}

impl SpoolReader {
    pub fn open(path: &Path) -> Result<Self> {
        let mut r = BufReader::with_capacity(1 << 20, File::open(path)?);
        let mut m = [0u8; 8];
        r.read_exact(&mut m)?;
        if &m != MAGIC {
            return Err(Error::Invalid(format!(
                "{} is not a FastLoud packet spool",
                path.display()
            )));
        }
        Ok(SpoolReader {
            r,
            path: path.to_path_buf(),
        })
    }

    fn corrupt(&self) -> Error {
        Error::Invalid(format!("packet spool {} is truncated", self.path.display()))
    }

    /// The next packet, or `None` at the end of the spool.
    pub fn next_packet(&mut self) -> Result<Option<Packet>> {
        let mut b8 = [0u8; 8];
        match self.r.read(&mut b8[..1])? {
            0 => return Ok(None),
            _ => self
                .r
                .read_exact(&mut b8[1..])
                .map_err(|_| self.corrupt())?,
        }
        let pts = i64::from_le_bytes(b8);
        let dts = self.i64()?;
        let duration = self.i64()?;
        let flags = self.i32()?;
        let tb = ff::AVRational {
            num: self.i32()?,
            den: self.i32()?,
        };
        let size = self.u64()?;
        let size_c = i32::try_from(size).map_err(|_| self.corrupt())?;
        let mut pkt = Packet::new();
        unsafe {
            let p = pkt.as_mut_ptr();
            check(ff::av_new_packet(p, size_c), || {
                "allocating a spooled packet".into()
            })?;
            if size > 0 {
                let dst = std::slice::from_raw_parts_mut((*p).data, size as usize);
                self.r.read_exact(dst).map_err(|_| self.corrupt())?;
            }
            (*p).pts = pts;
            (*p).dts = dts;
            (*p).duration = duration;
            (*p).flags = flags;
            (*p).time_base = tb;
            let n = self.u32()?;
            for _ in 0..n {
                let ty = self.u32()?;
                let sz = self.u64()?;
                let sz = usize::try_from(sz).map_err(|_| self.corrupt())?;
                let d = ff::av_packet_new_side_data(p, ty, sz);
                if d.is_null() {
                    return Err(Error::Invalid(
                        "cannot allocate packet side data".to_string(),
                    ));
                }
                if sz > 0 {
                    let dst = std::slice::from_raw_parts_mut(d, sz);
                    self.r.read_exact(dst).map_err(|_| self.corrupt())?;
                }
            }
        }
        Ok(Some(pkt))
    }

    fn i64(&mut self) -> Result<i64> {
        let mut b = [0u8; 8];
        self.r.read_exact(&mut b).map_err(|_| self.corrupt())?;
        Ok(i64::from_le_bytes(b))
    }
    fn u64(&mut self) -> Result<u64> {
        let mut b = [0u8; 8];
        self.r.read_exact(&mut b).map_err(|_| self.corrupt())?;
        Ok(u64::from_le_bytes(b))
    }
    fn i32(&mut self) -> Result<i32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b).map_err(|_| self.corrupt())?;
        Ok(i32::from_le_bytes(b))
    }
    fn u32(&mut self) -> Result<u32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b).map_err(|_| self.corrupt())?;
        Ok(u32::from_le_bytes(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(seed: u8, size: usize, side: &[(u32, usize)]) -> Packet {
        let mut pkt = Packet::new();
        unsafe {
            let p = pkt.as_mut_ptr();
            assert!(ff::av_new_packet(p, size as i32) >= 0);
            for i in 0..size {
                *(*p).data.add(i) = seed.wrapping_add(i as u8);
            }
            (*p).pts = -3 + seed as i64;
            (*p).dts = if seed.is_multiple_of(2) {
                ff::AV_NOPTS_VALUE
            } else {
                seed as i64 * 1536
            };
            (*p).duration = 1536;
            (*p).flags = ff::AV_PKT_FLAG_KEY as i32 | if seed == 2 { 2 } else { 0 };
            (*p).time_base = ff::AVRational { num: 1, den: 48000 };
            for &(ty, sz) in side {
                let d = ff::av_packet_new_side_data(p, ty, sz);
                assert!(!d.is_null());
                for i in 0..sz {
                    *d.add(i) = (ty as u8).wrapping_mul(7).wrapping_add(i as u8);
                }
            }
        }
        pkt
    }

    #[allow(clippy::type_complexity)]
    fn fields(pkt: &Packet) -> (i64, i64, i64, i32, i32, i32, Vec<u8>, Vec<(u32, Vec<u8>)>) {
        unsafe {
            let p = &*pkt.as_ptr();
            let data = if p.size > 0 {
                std::slice::from_raw_parts(p.data, p.size as usize).to_vec()
            } else {
                Vec::new()
            };
            let side = (0..p.side_data_elems as usize)
                .map(|i| {
                    let s = &*p.side_data.add(i);
                    let b = if s.size > 0 {
                        std::slice::from_raw_parts(s.data, s.size).to_vec()
                    } else {
                        Vec::new()
                    };
                    (s.type_, b)
                })
                .collect();
            (
                p.pts,
                p.dts,
                p.duration,
                p.flags,
                p.time_base.num,
                p.time_base.den,
                data,
                side,
            )
        }
    }

    #[test]
    fn roundtrip_keeps_every_field() {
        let dir = std::env::temp_dir().join(format!("fastloud-spool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let spool = SpoolFile::beside(&dir.join("out.mkv"), "a1");
        let pkts = vec![
            packet(1, 1792, &[]),
            packet(2, 0, &[]),
            packet(
                3,
                17,
                &[
                    (ff::AV_PKT_DATA_NEW_EXTRADATA, 34),
                    (ff::AV_PKT_DATA_SKIP_SAMPLES, 10),
                ],
            ),
            packet(4, 5, &[(ff::AV_PKT_DATA_PARAM_CHANGE, 0)]),
        ];
        let mut w = SpoolWriter::create(spool.path()).unwrap();
        for p in &pkts {
            w.write(p).unwrap();
        }
        assert_eq!(w.finish().unwrap(), pkts.len() as u64);
        let mut r = SpoolReader::open(spool.path()).unwrap();
        for p in &pkts {
            let q = r.next_packet().unwrap().expect("packet");
            assert_eq!(fields(p), fields(&q));
        }
        assert!(r.next_packet().unwrap().is_none());

        // a truncated spool is an error, not a short stream
        let len = std::fs::metadata(spool.path()).unwrap().len();
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(spool.path())
            .unwrap();
        f.set_len(len - 3).unwrap();
        let mut r = SpoolReader::open(spool.path()).unwrap();
        let mut err = false;
        for _ in 0..pkts.len() {
            if r.next_packet().is_err() {
                err = true;
                break;
            }
        }
        assert!(err);

        let path = spool.path().to_path_buf();
        assert!(path.exists());
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".out.mkv.fastloud-")
        );
        drop(spool);
        assert!(!path.exists(), "the guard deletes the spool");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
