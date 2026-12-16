// SPDX-License-Identifier: LGPL-2.1-or-later
//! Port of the resampling half of libswresample/swresample.c: the input
//! buffer logic of `resample()` (:496), `swr_convert` (:725) and
//! `swr_convert_internal` (:591) for the resampling case, `swr_next_pts`
//! (:929), plus `multiple_resample`, `resample_flush`, `invert_initial_buffer`
//! and `get_delay` of resample.c (:349-502).
//!
//! The format conversions before and after (`in_convert` / `out_convert`,
//! audioconvert.c) are done by the caller on planar buffers of the internal
//! sample type `T`; `swr_convert_internal` is split at exactly those points.

use super::filter::{ResampleContext, Sample, resample_init};
use super::util::{AV_NOPTS_VALUE, av_rescale};

/// `padless` of `resample()` (swresample.c:501): on x86 the kernels load whole
/// vectors, so the last samples of an input frame always go through `in_buffer`.
const PADLESS: i32 = if cfg!(target_arch = "x86_64") { 7 } else { 0 };

/// Samples kept behind `AudioData::count`, which such a load can reach.
#[cfg(target_arch = "x86_64")]
const TAIL: usize = super::x86::OVERREAD;
#[cfg(not(target_arch = "x86_64"))]
const TAIL: usize = 0;

/// `AudioData` of a planar internal buffer; `count` mirrors `AudioData.count`
/// (capacity in samples), which steers the copy-vs-realloc decisions below.
/// Every plane holds `TAIL` more samples, see [`AudioData::fill_tail`].
pub(super) struct AudioData<T> {
    pub ch: Vec<Vec<T>>,
    pub count: usize,
}

impl<T: Sample> AudioData<T> {
    fn new(ch_count: usize) -> Self {
        AudioData {
            ch: vec![Vec::new(); ch_count],
            count: 0,
        }
    }

    /// `swri_realloc_audio` (swresample.c:408).
    fn realloc(&mut self, count: usize) {
        if self.count >= count {
            return;
        }
        let count = count * 2;
        for c in &mut self.ch {
            c.truncate(self.count); // the tail is not part of the data
            c.resize(count + TAIL, T::default());
        }
        self.count = count;
    }

    /// Fills the `TAIL` samples behind every plane with what a load past the
    /// plane sees in the C code: the planes are one allocation, each aligned to
    /// 32 bytes (zero padding), so the next channel follows. Behind the last
    /// channel C reads unrelated heap memory; here that is zero.
    fn fill_tail(&mut self) {
        let pad = (self.count * size_of::<T>()).next_multiple_of(32) / size_of::<T>() - self.count;
        for i in 0..self.ch.len() {
            let mut tail = [T::default(); TAIL];
            if let Some(next) = self.ch.get(i + 1) {
                for (t, &v) in tail.iter_mut().skip(pad).zip(next) {
                    *t = v;
                }
            }
            self.ch[i][self.count..].copy_from_slice(&tail);
        }
    }
}

/// `SwrContext` restricted to the resampling configuration of aresample
/// (no rematrix, no dither, no channel map, no compensation).
pub struct Swr<T: Sample> {
    pub in_rate: i32,
    pub out_rate: i32,
    ch_count: usize,
    resample: ResampleContext<T>,
    in_buffer: AudioData<T>,
    in_buffer_index: i32,
    in_buffer_count: i32,
    resample_in_constraint: bool,
    flushed: bool,
    /// `s->preout`: resampler output in the internal format.
    pub(super) preout: AudioData<T>,
    outpts: i64,
    firstpts: i64,
}

impl<T: Sample> Swr<T> {
    /// `swr_init` for `out_rate != in_rate` (swresample.c:286), `None` if the resampler cannot be set up.
    pub fn new(ch_count: usize, in_rate: i32, out_rate: i32) -> Option<Self> {
        assert_ne!(in_rate, out_rate);
        let resample = resample_init::<T>(out_rate, in_rate)?;
        Some(Swr {
            in_rate,
            out_rate,
            ch_count,
            resample,
            in_buffer: AudioData::new(ch_count),
            in_buffer_index: 0,
            in_buffer_count: 0,
            resample_in_constraint: false,
            flushed: false,
            preout: AudioData::new(ch_count),
            outpts: 0, // zeroed by av_mallocz, swr_alloc only sets firstpts
            firstpts: AV_NOPTS_VALUE,
        })
    }

    /// `get_delay` (resample.c:408) via `swr_get_delay` (swresample.c:879).
    pub fn get_delay(&self, base: i64) -> i64 {
        let c = &self.resample;
        let mut num = self.in_buffer_count as i64 - ((c.filter_length - 1) / 2) as i64;
        num *= c.phase_count as i64;
        num -= c.index as i64;
        num *= c.src_incr as i64;
        num -= c.frac as i64;
        av_rescale(
            num,
            base,
            self.in_rate as i64 * c.src_incr as i64 * c.phase_count as i64,
        )
    }

    /// `swr_next_pts` (swresample.c:929) with the default `min_compensation = FLT_MAX`.
    pub fn next_pts(&mut self, pts: i64) -> i64 {
        if pts == i64::MIN {
            return self.outpts;
        }
        if self.firstpts == AV_NOPTS_VALUE {
            self.outpts = pts;
            self.firstpts = pts;
        }
        // min_compensation >= FLT_MAX: no compensation, the other branch is dead.
        self.outpts = pts - self.get_delay(self.in_rate as i64 * self.out_rate as i64);
        self.outpts
    }

    /// `swr_convert` (swresample.c:725) with resampling enabled, up to
    /// `swr_convert_internal`'s `resample()` call. `input = None` is the
    /// flush call (`in_arg == NULL`); `in_count` samples per plane are read
    /// from `input`. Returns the number of samples now in `self.preout`
    /// (planar, internal format), which the caller converts to the output format.
    pub fn convert(&mut self, input: Option<&[&[T]]>, in_count: i32, out_count: i32) -> i32 {
        if input.is_none() {
            if !self.flushed {
                self.resample_flush();
            }
            self.resample_in_constraint = false;
            self.flushed = true;
        }
        let empty: Vec<&[T]> = vec![&[]; self.ch_count];
        let input: &[&[T]] = input.unwrap_or(&empty);

        // swr_convert_internal (:591): swri_realloc_audio(&s->postin/midbuf/preout, ...)
        // are plain buffer management; `resample_first` / `midbuf` only decide
        // which scratch buffer is used, not any value.
        self.preout.realloc(out_count.max(0) as usize);
        let ret = self.resample(out_count, input, in_count);
        if ret > 0 {
            // drop_output is always 0
            self.outpts += ret as i64 * self.in_rate as i64;
        }
        ret
    }

    /// `resample_flush` (resample.c:437): mirror the end of the stream.
    fn resample_flush(&mut self) {
        let c = &self.resample;
        let a = &mut self.in_buffer;
        let reflection = ((self.in_buffer_count.min(c.filter_length) + 1) / 2) as usize;
        a.realloc(self.in_buffer_index as usize + self.in_buffer_count as usize + reflection);
        let base = self.in_buffer_index as usize + self.in_buffer_count as usize;
        // channels are independent
        for ch in &mut a.ch {
            for j in 0..reflection {
                ch[base + j] = ch[base - j - 1];
            }
        }
        self.in_buffer_count += reflection as i32;
    }

    /// `resample()` (swresample.c:496). `in_count` is clamped to what `input` provides by the caller.
    fn resample(&mut self, mut out_count: i32, input: &[&[T]], mut in_count: i32) -> i32 {
        let mut ret_sum = 0i32;
        let mut border: i32;
        let mut padless = PADLESS;
        let mut out_off = 0usize;
        let mut in_off = 0usize;

        let r = self.invert_initial_buffer(input, in_count);
        if r == i32::MAX {
            return 0;
        }
        border = r;
        if border != 0 {
            in_off += border as usize;
            in_count -= border;
            self.resample_in_constraint = false;
        }

        loop {
            if !self.resample_in_constraint && self.in_buffer_count != 0 {
                let idx = self.in_buffer_index as usize;
                if idx + self.in_buffer_count as usize + TAIL > self.in_buffer.count {
                    self.in_buffer.fill_tail();
                }
                let (ret, consumed) = {
                    let src: Vec<&[T]> = self.in_buffer.ch.iter().map(|c| &c[idx..]).collect();
                    multiple_resample(
                        &mut self.resample,
                        &mut self.preout.ch,
                        out_off,
                        out_count,
                        &src,
                        self.in_buffer_count,
                    )
                };
                out_count -= ret;
                ret_sum += ret;
                out_off += ret as usize;
                self.in_buffer_count -= consumed;
                self.in_buffer_index += consumed;

                if in_count == 0 {
                    break;
                }
                if self.in_buffer_count <= border {
                    in_off -= self.in_buffer_count as usize;
                    in_count += self.in_buffer_count;
                    self.in_buffer_count = 0;
                    self.in_buffer_index = 0;
                    border = 0;
                }
            }

            if (self.flushed || in_count > padless) && self.in_buffer_count == 0 {
                self.in_buffer_index = 0;
                let src: Vec<&[T]> = input.iter().map(|c| &c[in_off..]).collect();
                let (ret, consumed) = multiple_resample(
                    &mut self.resample,
                    &mut self.preout.ch,
                    out_off,
                    out_count,
                    &src,
                    (in_count - padless).max(0),
                );
                out_count -= ret;
                ret_sum += ret;
                out_off += ret as usize;
                in_count -= consumed;
                in_off += consumed as usize;
            }

            // TODO is this check sane considering the advanced copy avoidance below
            let size = self.in_buffer_index + self.in_buffer_count + in_count;
            if size as usize > self.in_buffer.count
                && self.in_buffer_count + in_count <= self.in_buffer_index
            {
                let (idx, n) = (self.in_buffer_index as usize, self.in_buffer_count as usize);
                for ch in &mut self.in_buffer.ch {
                    ch.copy_within(idx..idx + n, 0);
                }
                self.in_buffer_index = 0;
            } else {
                self.in_buffer.realloc(size as usize);
            }

            if in_count != 0 {
                let mut count = in_count;
                if self.in_buffer_count != 0 && self.in_buffer_count + 2 < count && out_count != 0 {
                    count = self.in_buffer_count + 2;
                }
                let dst = (self.in_buffer_index + self.in_buffer_count) as usize;
                for (ch, src) in self.in_buffer.ch.iter_mut().zip(input) {
                    ch[dst..dst + count as usize]
                        .copy_from_slice(&src[in_off..in_off + count as usize]);
                }
                self.in_buffer_count += count;
                in_count -= count;
                border += count;
                in_off += count as usize;
                self.resample_in_constraint = false;
                if self.in_buffer_count != count || in_count != 0 {
                    continue;
                }
                if padless != 0 {
                    padless = 0;
                    continue;
                }
            }
            break;
        }

        self.resample_in_constraint = out_count != 0;

        ret_sum
    }

    /// `invert_initial_buffer` (resample.c:457), operating on `self.in_buffer`
    /// with `(out_idx, out_sz) = (in_buffer_index, in_buffer_count)`.
    /// Returns `i32::MAX` if more data is needed first.
    fn invert_initial_buffer(&mut self, src: &[&[T]], in_count: i32) -> i32 {
        let c = &mut self.resample;
        let fl = c.filter_length;
        let out_sz = &mut self.in_buffer_count;
        let out_idx = &mut self.in_buffer_index;
        let num = (in_count + *out_sz).min(fl + 1);

        if c.index >= 0 {
            return 0;
        }

        self.in_buffer.realloc(fl as usize * 2 + 1);

        // copy
        for n in *out_sz..num {
            for (ch, s) in self.in_buffer.ch.iter_mut().zip(src) {
                ch[(fl + n) as usize] = s[(n - *out_sz) as usize];
            }
        }

        // if not enough data is in, return and wait for more
        if num < fl + 1 {
            *out_sz = num;
            *out_idx = fl;
            return i32::MAX;
        }

        // else invert
        for n in 1..=fl {
            for ch in &mut self.in_buffer.ch {
                ch[(fl - n) as usize] = ch[(fl + n) as usize];
            }
        }

        let res = num - *out_sz;
        *out_idx = fl;
        while c.index < 0 {
            *out_idx -= 1;
            c.index += c.phase_count;
        }
        *out_sz = (*out_sz + fl).max(1 + fl * 2) - *out_idx;

        res.max(0)
    }
}

/// `multiple_resample` (resample.c:349) without compensation.
/// `dst` planes are written from `dst_off`, `src` planes start at the first
/// sample to use. Returns `(dst_size, consumed)`.
fn multiple_resample<T: Sample>(
    c: &mut ResampleContext<T>,
    dst: &mut [Vec<T>],
    dst_off: usize,
    mut dst_size: i32,
    src: &[&[T]],
    mut src_size: i32,
) -> (i32, i32) {
    let max_src_size = (i64::MAX / 2 / c.phase_count as i64) / c.src_incr as i64;

    if c.compensation_distance != 0 {
        dst_size = dst_size.min(c.compensation_distance);
    }
    src_size = (src_size as i64).min(max_src_size) as i32;

    let mut consumed = 0;

    if c.filter_length == 1 && c.phase_count == 1 {
        let index2 =
            (1i64 << 32) * c.frac as i64 / c.src_incr as i64 + (1i64 << 32) * c.index as i64 + 1;
        let incr = (1i64 << 32) * c.dst_incr as i64 / c.src_incr as i64 + 1;
        let new_size = ((src_size as i64 * c.src_incr as i64 - c.frac as i64 + c.dst_incr as i64
            - 1)
            / c.dst_incr as i64) as i32;

        dst_size = dst_size.min(new_size).max(0);
        if dst_size > 0 {
            let nch = dst.len();
            for i in 0..nch {
                T::resample_one(
                    &mut dst[i][dst_off..],
                    src[i],
                    dst_size as usize,
                    index2,
                    incr,
                );
                if i + 1 == nch {
                    c.index += dst_size * c.dst_incr_div;
                    c.index += ((c.frac as i64 + dst_size as i64 * c.dst_incr_mod as i64)
                        / c.src_incr as i64) as i32;
                    consumed = c.index;
                    c.frac = ((c.frac as i64 + dst_size as i64 * c.dst_incr_mod as i64)
                        % c.src_incr as i64) as i32;
                    c.index = 0;
                }
            }
        }
    } else {
        let end_index = (1i64 + src_size as i64 - c.filter_length as i64) * c.phase_count as i64;
        let delta_frac = (end_index - c.index as i64) * c.src_incr as i64 - c.frac as i64;
        let delta_n = ((delta_frac + c.dst_incr as i64 - 1) / c.dst_incr as i64) as i32;

        dst_size = dst_size.min(delta_n).max(0);
        if dst_size > 0 {
            /* resample_linear and resample_common should have same behavior
             * when frac and dst_incr_mod are zero */
            let linear = c.linear && (c.frac != 0 || c.dst_incr_mod != 0);
            let nch = dst.len();
            // channels are independent; only the last one updates index/frac
            if linear {
                for i in 0..nch {
                    let d = &mut dst[i][dst_off..];
                    consumed =
                        T::resample_linear(c, d, src[i], dst_size as usize, i + 1 == nch) as i32;
                }
            } else {
                let mut ds: Vec<&mut [T]> = dst.iter_mut().map(|d| &mut d[dst_off..]).collect();
                consumed =
                    T::resample_common_multi(c, &mut ds, src, dst_size as usize, true) as i32;
            }
        }
    }

    if c.compensation_distance != 0 {
        c.compensation_distance -= dst_size;
        if c.compensation_distance == 0 {
            c.dst_incr = c.ideal_dst_incr;
            c.dst_incr_div = c.dst_incr / c.src_incr;
            c.dst_incr_mod = c.dst_incr % c.src_incr;
        }
    }

    (dst_size, consumed)
}
