// SPDX-License-Identifier: LGPL-2.1-or-later
//! Port of libswresample/resample.c (filter design, `resample_init`),
//! libswresample/resample_template.c (`resample_one/common/linear`, compiled
//! by clang with contraction) and libswresample/aarch64/resample_init.c +
//! resample.S (the NEON float kernel replacing `resample_common_float`).
//! On x86_64 the kernels of `x86.rs` replace all four of them.
//!
//! Only what `aresample` with default options needs: Kaiser window, FLTP and
//! DBLP internal formats, no compensation. Fusion decisions are taken from the
//! disassembly of the arm64 reference objects (`resample.o`, `resample_dsp.o`,
//! `aarch64/resample.o`), see the comments at every `madd`/`mul_add`.
//!
//! Independence (for later parallelization): all channels of one
//! `resample_common/linear` call use the same `index`/`frac` sequence and are
//! independent of each other; the output samples of one channel are
//! independent of each other given their `(sample_index, index)`.

use super::util::av_reduce;
use crate::native::libm;
use crate::native::madd::Madd;
use std::f64::consts::PI;

/// Element type of the internal format: `f32` (FLTP) or `f64` (DBLP).
pub trait Sample: Copy + Default + PartialEq + 'static {
    /// `(FELEM)(double expression)` as in `build_filter`.
    fn from_f64(v: f64) -> Self;
    fn to_f32(self) -> f32;
    fn to_f64(self) -> f64;
    /// `c->dsp.resample_one`.
    fn resample_one(dst: &mut [Self], src: &[Self], dst_size: usize, index2: i64, incr: i64);
    /// `c->dsp.resample_common` as selected by `swri_resample_dsp_init`
    /// (+ `swri_resample_dsp_aarch64_init`).
    fn resample_common(
        c: &mut ResampleContext<Self>,
        dst: &mut [Self],
        src: &[Self],
        n: usize,
        update_ctx: bool,
    ) -> usize;
    /// All channels of one `multiple_resample` call: `resample_common` per
    /// channel with identical `index`/`frac` sequences, only the last channel
    /// updating the context. Returns the `consumed` value of the last call.
    /// Implementations may process channels together (bit-identical per channel).
    fn resample_common_multi(
        c: &mut ResampleContext<Self>,
        dsts: &mut [&mut [Self]],
        srcs: &[&[Self]],
        n: usize,
        update_ctx: bool,
    ) -> usize {
        let nch = dsts.len();
        let mut consumed = 0;
        for (i, (d, s)) in dsts.iter_mut().zip(srcs).enumerate() {
            consumed = Self::resample_common(c, d, s, n, update_ctx && i + 1 == nch);
        }
        consumed
    }
    /// `c->dsp.resample_linear`.
    fn resample_linear(
        c: &mut ResampleContext<Self>,
        dst: &mut [Self],
        src: &[Self],
        n: usize,
        update_ctx: bool,
    ) -> usize;
}

/// `ResampleContext` (resample.h:28) without the compensation machinery and
/// the function pointers (selected statically through [`Sample`]).
pub struct ResampleContext<T: Sample> {
    pub filter_bank: Vec<T>,
    pub filter_length: i32,
    pub filter_alloc: i32,
    pub ideal_dst_incr: i32,
    pub dst_incr: i32,
    pub dst_incr_div: i32,
    pub dst_incr_mod: i32,
    pub index: i32,
    pub frac: i32,
    pub src_incr: i32,
    /// Always 0: `swr_set_compensation` is never called by aresample defaults
    /// (min_comp = FLT_MAX, async = 0).
    pub compensation_distance: i32,
    pub phase_count: i32,
    pub linear: bool,
    pub factor: f64,
    /// `c->dsp`: the kernels `swri_resample_dsp_x86_init` picks for this CPU.
    #[cfg(target_arch = "x86_64")]
    pub isa: super::x86::Isa,
}

/// `eval_poly` (libavutil/mathematics.c:217). Compiled as separate `fmul` and
/// `fadd` (statements, so no contraction) [asm libavutil/mathematics.o].
fn eval_poly(coeff: &[f64], x: f64) -> f64 {
    let size = coeff.len();
    let mut sum = coeff[size - 1];
    for i in (0..size - 1).rev() {
        sum *= x;
        sum += coeff[i];
    }
    sum
}

/// `av_bessel_i0` (libavutil/mathematics.c:257), modified Bessel function of
/// the first kind of order 0.
#[allow(clippy::excessive_precision)] // coefficients copied verbatim from libavutil
pub fn av_bessel_i0(x: f64) -> f64 {
    const P1: [f64; 15] = [
        -2.2335582639474375249e+15,
        -5.5050369673018427753e+14,
        -3.2940087627407749166e+13,
        -8.4925101247114157499e+11,
        -1.1912746104985237192e+10,
        -1.0313066708737980747e+08,
        -5.9545626019847898221e+05,
        -2.4125195876041896775e+03,
        -7.0935347449210549190e+00,
        -1.5453977791786851041e-02,
        -2.5172644670688975051e-05,
        -3.0517226450451067446e-08,
        -2.6843448573468483278e-11,
        -1.5982226675653184646e-14,
        -5.2487866627945699800e-18,
    ];
    const Q1: [f64; 6] = [
        -2.2335582639474375245e+15,
        7.8858692566751002988e+12,
        -1.2207067397808979846e+10,
        1.0377081058062166144e+07,
        -4.8527560179962773045e+03,
        1.0,
    ];
    const P2: [f64; 7] = [
        -2.2210262233306573296e-04,
        1.3067392038106924055e-02,
        -4.4700805721174453923e-01,
        5.5674518371240761397e+00,
        -2.3517945679239481621e+01,
        3.1611322818701131207e+01,
        -9.6090021968656180000e+00,
    ];
    const Q2: [f64; 8] = [
        -5.5194330231005480228e-04,
        3.2547697594819615062e-02,
        -1.1151759188741312645e+00,
        1.3982595353892851542e+01,
        -6.0228002066743340583e+01,
        8.5539563258012929600e+01,
        -3.1446690275135491500e+01,
        1.0,
    ];
    if x == 0.0 {
        return 1.0;
    }
    let x = x.abs();
    if x <= 15.0 {
        let y = x * x;
        eval_poly(&P1, y) / eval_poly(&Q1, y)
    } else {
        // Not reached by the Kaiser window (argument <= beta = 9); kept for completeness.
        let y = 1.0 / x - 1.0 / 15.0;
        let r = eval_poly(&P2, y) / eval_poly(&Q2, y);
        let factor = libm::exp(x) / x.sqrt();
        factor * r
    }
}

/// `build_filter` (resample.c:41) for the Kaiser window and FLTP/DBLP.
/// `filter` holds `(phase_count + 1) * alloc` elements.
///
/// Fusion in the arm64 reference binary [asm resample.o `_build_filter`]:
/// `1 - w*w` is a single `fnmadd` (fused); everything else (`x`, `y`, `w`,
/// `norm`, the final `tab[i] * scale / norm`) is unfused.
#[allow(clippy::too_many_arguments)]
fn build_filter<T: Sample>(
    filter: &mut [T],
    mut factor: f64,
    tap_count: i32,
    alloc: i32,
    phase_count: i32,
    scale: i32,
    kaiser_beta: f64,
) {
    let ph_nb = if phase_count % 2 != 0 {
        phase_count
    } else {
        phase_count / 2 + 1
    };
    let mut tab = vec![0.0f64; tap_count as usize + 1];
    let mut sin_lut = vec![0.0f64; ph_nb as usize];
    let center = (tap_count - 1) / 2;
    let mut norm = 0.0f64;

    assert!(tap_count == 1 || tap_count % 2 == 0);

    // if upsampling, only need to interpolate, no filter
    if factor > 1.0 {
        factor = 1.0;
    }

    if factor == 1.0 {
        for ph in 0..ph_nb {
            sin_lut[ph as usize] = libm::sin(PI * ph as f64 / phase_count as f64)
                * (if center & 1 != 0 { 1.0 } else { -1.0 });
        }
    }
    // Independent per phase `ph`, except `norm` (taken from ph == 0 only).
    for ph in 0..ph_nb {
        let mut s = sin_lut[ph as usize];
        for i in 0..tap_count {
            let x = PI * ((i - center) as f64 - ph as f64 / phase_count as f64) * factor;
            let mut y = if x == 0.0 {
                1.0
            } else if factor == 1.0 {
                s / x
            } else {
                libm::sin(x) / x
            };
            // SWR_FILTER_TYPE_KAISER
            let w = 2.0 * x / (factor * tap_count as f64 * PI);
            // FFMAX(1-w*w, 0): `1-w*w` fused on arm64 (fnmadd).
            let arg = (-w).madd(w, 1.0).max(0.0);
            y *= av_bessel_i0(kaiser_beta * arg.sqrt());

            tab[i as usize] = y;
            s = -s;
            if ph == 0 {
                norm += y;
            }
        }

        // normalize so that an uniform color remains the same
        for i in 0..tap_count {
            filter[(ph * alloc + i) as usize] = T::from_f64(tab[i as usize] * scale as f64 / norm);
        }
        if phase_count % 2 != 0 {
            continue;
        }
        // Sequential in-place copy exactly as in C (matters for ph == phase_count/2,
        // where source and destination row coincide).
        for i in 0..tap_count {
            filter[((phase_count - ph) * alloc + tap_count - 1 - i) as usize] =
                filter[(ph * alloc + i) as usize];
        }
    }
}

/// Parameters of `swr_init` -> `resampler->init` that aresample leaves at their defaults.
pub const FILTER_SIZE: i32 = 32;
pub const PHASE_SHIFT: i32 = 10;
pub const LINEAR_INTERP: bool = true;
pub const EXACT_RATIONAL: bool = true;
pub const KAISER_BETA: f64 = 9.0;

/// `resample_init` (resample.c:184) with the defaults above (`cutoff0 = 0`).
/// `None` if swresample would fail (`av_reduce` not exact, filter too large).
pub fn resample_init<T: Sample>(out_rate: i32, in_rate: i32) -> Option<ResampleContext<T>> {
    let cutoff = 0.97; // cutoff0 ? cutoff0 : 0.97
    let factor = (out_rate as f64 * cutoff / in_rate as f64).min(1.0);
    let mut phase_count: i32 = 1 << PHASE_SHIFT;
    let mut filter_length = ((FILTER_SIZE as f64 / factor).ceil() as i32).max(1);

    if filter_length > 1 {
        filter_length = (filter_length + 1) & !1; // FFALIGN(filter_length, 2)
    }

    if EXACT_RATIONAL {
        let (phase_count_exact, _den, _) =
            av_reduce(out_rate as i64, in_rate as i64, i32::MAX as i64);
        if phase_count_exact <= phase_count as i64 {
            phase_count = phase_count_exact as i32;
        }
    }

    if FILTER_SIZE as f64 / factor > (i32::MAX / 256) as f64 {
        return None; // "Filter length too large"
    }

    let filter_alloc = (filter_length + 7) & !7; // FFALIGN(filter_length, 8)
    let mut filter_bank = vec![T::default(); filter_alloc as usize * (phase_count as usize + 1)];
    // filter_shift is 0 for FLTP/DBLP -> scale 1
    build_filter(
        &mut filter_bank,
        factor,
        filter_length,
        filter_alloc,
        phase_count,
        1,
        KAISER_BETA,
    );
    let alloc = filter_alloc as usize;
    let pc = phase_count as usize;
    // memcpy(bank + (alloc*pc+1), bank, (alloc-1)); memcpy(bank + alloc*pc, bank + alloc-1, 1)
    filter_bank.copy_within(0..alloc - 1, alloc * pc + 1);
    filter_bank[alloc * pc] = filter_bank[alloc - 1];

    let (mut src_incr, mut dst_incr, exact) = av_reduce(
        out_rate as i64,
        in_rate as i64 * phase_count as i64,
        (i32::MAX / 2) as i64,
    );
    if !exact {
        return None;
    }
    while dst_incr < (1 << 20) && src_incr < (1 << 20) {
        dst_incr *= 2;
        src_incr *= 2;
    }
    let (src_incr, dst_incr) = (src_incr as i32, dst_incr as i32);
    Some(ResampleContext {
        filter_bank,
        filter_length,
        filter_alloc,
        ideal_dst_incr: dst_incr,
        dst_incr,
        dst_incr_div: dst_incr / src_incr,
        dst_incr_mod: dst_incr % src_incr,
        index: -phase_count * ((filter_length - 1) / 2),
        frac: 0,
        src_incr,
        compensation_distance: 0,
        phase_count,
        linear: LINEAR_INTERP,
        factor,
        #[cfg(target_arch = "x86_64")]
        isa: super::x86::Isa::select(size_of::<T>() == 4),
    })
}

// --------------------------------------------------------------- kernels ---
//
// The kernels in this file are the ones of the arm64 reference (fused, summed
// in NEON order). They are the model for `neon.rs` and the fallback on targets
// without a port of their own; x86_64 uses `x86.rs` instead.

/// Common loop skeleton of `resample_common`/`resample_linear`
/// (resample_template.c:101-147, aarch64/resample_init.c:55-87): walks `index`
/// / `frac` and calls `body(filter_row_start, sample_index, dst_index)`.
#[inline(always)]
pub(super) fn walk<T: Sample>(
    c: &mut ResampleContext<T>,
    n: usize,
    update_ctx: bool,
    mut body: impl FnMut(&ResampleContext<T>, usize, usize, usize, i32),
) -> usize {
    let mut index = c.index;
    let mut frac = c.frac;
    let mut sample_index = 0usize;

    while index >= c.phase_count {
        sample_index += 1;
        index -= c.phase_count;
    }

    for dst_index in 0..n {
        let filter_off = (c.filter_alloc * index) as usize;
        body(c, filter_off, sample_index, dst_index, frac);

        frac += c.dst_incr_mod;
        index += c.dst_incr_div;
        if frac >= c.src_incr {
            frac -= c.src_incr;
            index += 1;
        }

        while index >= c.phase_count {
            sample_index += 1;
            index -= c.phase_count;
        }
    }

    if update_ctx {
        c.frac = frac;
        c.index = index;
    }

    sample_index
}

/// `ff_resample_common_apply_filter_x4_float_neon` (aarch64/resample.S:23) [asm verified].
/// Lane `l` accumulates taps `l, l+4, ...` with fused multiply-adds, then
/// `faddp; faddp` = `(a0 + a1) + (a2 + a3)`.
#[cfg(not(any(target_arch = "x86_64", all(not(test), target_arch = "aarch64"))))]
fn apply_filter_x4_float(src: &[f32], filter: &[f32], length: usize) -> f32 {
    let mut acc = [0.0f32; 4];
    let mut k = 0;
    loop {
        for l in 0..4 {
            acc[l] = src[k + l].mul_add(filter[k + l], acc[l]);
        }
        k += 4;
        if k >= length {
            break;
        }
    }
    (acc[0] + acc[1]) + (acc[2] + acc[3])
}

/// `ff_resample_common_apply_filter_x8_float_neon` (aarch64/resample.S:36):
/// two `fmla` per iteration into the same accumulator, taps 0-3 then 4-7.
#[cfg(not(any(target_arch = "x86_64", all(not(test), target_arch = "aarch64"))))]
fn apply_filter_x8_float(src: &[f32], filter: &[f32], length: usize) -> f32 {
    let mut acc = [0.0f32; 4];
    let mut k = 0;
    loop {
        for l in 0..4 {
            acc[l] = src[k + l].mul_add(filter[k + l], acc[l]);
        }
        for l in 0..4 {
            acc[l] = src[k + 4 + l].mul_add(filter[k + 4 + l], acc[l]);
        }
        k += 8;
        if k >= length {
            break;
        }
    }
    (acc[0] + acc[1]) + (acc[2] + acc[3])
}

/// `ff_resample_common_float_neon` (aarch64/resample_init.c:43, `DECLARE_RESAMPLE_COMMON_TEMPLATE(float, ...)`).
#[cfg(not(any(target_arch = "x86_64", all(not(test), target_arch = "aarch64"))))]
pub(super) fn resample_common_float_scalar(
    c: &mut ResampleContext<f32>,
    dst: &mut [f32],
    src: &[f32],
    n: usize,
    update_ctx: bool,
) -> usize {
    let x4_aligned = (c.filter_length & !3) as usize;
    let x8_aligned = (c.filter_length & !7) as usize;
    let fl = c.filter_length as usize;
    walk(c, n, update_ctx, |c, filter_off, si, di, _frac| {
        let filter = &c.filter_bank[filter_off..filter_off + fl];
        let src = &src[si..];
        let mut val = 0.0f32;
        let mut i = 0usize;
        if x8_aligned >= 8 {
            val = apply_filter_x8_float(src, filter, x8_aligned);
            i += x8_aligned;
        } else if x4_aligned >= 4 {
            val = apply_filter_x4_float(src, filter, x4_aligned);
            i += x4_aligned;
        }
        while i < fl {
            // `fmadd s0, s1, s2, s0` [asm resample_init.o]
            val = src[i].mul_add(filter[i], val);
            i += 1;
        }
        dst[di] = val;
    })
}

/// `resample_common_double` (resample_template.c:94, `TEMPLATE_RESAMPLE_DBL`)
/// as clang compiled it: two accumulators (even/odd taps) of fused
/// multiply-adds, then `val + val2` [asm resample_dsp.o].
#[cfg(not(any(target_arch = "x86_64", all(not(test), target_arch = "aarch64"))))]
pub(super) fn resample_common_double_scalar(
    c: &mut ResampleContext<f64>,
    dst: &mut [f64],
    src: &[f64],
    n: usize,
    update_ctx: bool,
) -> usize {
    let fl = c.filter_length as usize;
    walk(c, n, update_ctx, |c, filter_off, si, di, _frac| {
        let filter = &c.filter_bank[filter_off..filter_off + fl];
        let src = &src[si..];
        let mut val = 0.0f64; // FOFFSET
        let mut val2 = 0.0f64;
        let mut i = 0usize;
        while i + 1 < fl {
            val = src[i].mul_add(filter[i], val);
            val2 = src[i + 1].mul_add(filter[i + 1], val2);
            i += 2;
        }
        if i < fl {
            val = src[i].mul_add(filter[i], val);
        }
        dst[di] = val + val2;
    })
}

/// `resample_linear_float` (resample_template.c:149, `TEMPLATE_RESAMPLE_FLT`)
/// [asm resample_dsp.o]: one fused chain per phase row in float, then
/// `val += (v2 - val) * inv_src_incr * frac` evaluated in double
/// (`fmul`, then `fmadd`), narrowed to float.
#[cfg(not(target_arch = "x86_64"))]
fn resample_linear_float(
    c: &mut ResampleContext<f32>,
    dst: &mut [f32],
    src: &[f32],
    n: usize,
    update_ctx: bool,
) -> usize {
    let fl = c.filter_length as usize;
    let alloc = c.filter_alloc as usize;
    let inv_src_incr = 1.0 / c.src_incr as f64;
    walk(c, n, update_ctx, |c, filter_off, si, di, frac| {
        let filter = &c.filter_bank[filter_off..];
        let src = &src[si..];
        let mut val = 0.0f32; // FOFFSET
        let mut v2 = 0.0f32;
        for i in 0..fl {
            val = src[i].mul_add(filter[i], val);
            v2 = src[i].mul_add(filter[i + alloc], v2);
        }
        let d = (v2 - val) as f64;
        let t = inv_src_incr * d;
        dst[di] = t.mul_add(frac as f64, val as f64) as f32;
    })
}

/// `resample_linear_double` (`TEMPLATE_RESAMPLE_DBL`) [asm resample_dsp.o].
#[cfg(not(target_arch = "x86_64"))]
fn resample_linear_double(
    c: &mut ResampleContext<f64>,
    dst: &mut [f64],
    src: &[f64],
    n: usize,
    update_ctx: bool,
) -> usize {
    let fl = c.filter_length as usize;
    let alloc = c.filter_alloc as usize;
    let inv_src_incr = 1.0 / c.src_incr as f64;
    walk(c, n, update_ctx, |c, filter_off, si, di, frac| {
        let filter = &c.filter_bank[filter_off..];
        let src = &src[si..];
        let mut val = 0.0f64;
        let mut v2 = 0.0f64;
        for i in 0..fl {
            val = src[i].mul_add(filter[i], val);
            v2 = src[i].mul_add(filter[i + alloc], v2);
        }
        let t = inv_src_incr * (v2 - val);
        dst[di] = t.mul_add(frac as f64, val);
    })
}

/// Dispatch: NEON kernel on aarch64 (bit-identical to the scalar one), the
/// kernel FFmpeg picks for the CPU on x86_64, scalar elsewhere.
#[inline]
pub(super) fn resample_common_float(
    c: &mut ResampleContext<f32>,
    dst: &mut [f32],
    src: &[f32],
    n: usize,
    update_ctx: bool,
) -> usize {
    #[cfg(target_arch = "aarch64")]
    {
        super::neon::resample_common_float_multi(c, &mut [dst], &[src], n, update_ctx)
    }
    #[cfg(target_arch = "x86_64")]
    {
        super::x86::common_float(c, &mut [dst], &[src], n, update_ctx)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        resample_common_float_scalar(c, dst, src, n, update_ctx)
    }
}

/// Dispatch, see [`resample_common_float`].
#[inline]
pub(super) fn resample_common_double(
    c: &mut ResampleContext<f64>,
    dst: &mut [f64],
    src: &[f64],
    n: usize,
    update_ctx: bool,
) -> usize {
    #[cfg(target_arch = "aarch64")]
    {
        super::neon::resample_common_double_multi(c, &mut [dst], &[src], n, update_ctx)
    }
    #[cfg(target_arch = "x86_64")]
    {
        super::x86::common_double(c, &mut [dst], &[src], n, update_ctx)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        resample_common_double_scalar(c, dst, src, n, update_ctx)
    }
}

fn resample_one_impl<T: Copy>(
    dst: &mut [T],
    src: &[T],
    dst_size: usize,
    mut index2: i64,
    incr: i64,
) {
    for d in dst.iter_mut().take(dst_size) {
        *d = src[(index2 >> 32) as usize];
        index2 = index2.wrapping_add(incr);
    }
}

impl Sample for f32 {
    fn from_f64(v: f64) -> Self {
        v as f32
    }
    fn to_f32(self) -> f32 {
        self
    }
    fn to_f64(self) -> f64 {
        self as f64
    }
    fn resample_one(dst: &mut [f32], src: &[f32], dst_size: usize, index2: i64, incr: i64) {
        resample_one_impl(dst, src, dst_size, index2, incr)
    }
    fn resample_common(
        c: &mut ResampleContext<f32>,
        dst: &mut [f32],
        src: &[f32],
        n: usize,
        u: bool,
    ) -> usize {
        resample_common_float(c, dst, src, n, u)
    }
    fn resample_common_multi(
        c: &mut ResampleContext<f32>,
        dsts: &mut [&mut [f32]],
        srcs: &[&[f32]],
        n: usize,
        u: bool,
    ) -> usize {
        #[cfg(target_arch = "aarch64")]
        {
            super::neon::resample_common_float_multi(c, dsts, srcs, n, u)
        }
        #[cfg(target_arch = "x86_64")]
        {
            super::x86::common_float(c, dsts, srcs, n, u)
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            let nch = dsts.len();
            let mut r = 0;
            for (i, (d, s)) in dsts.iter_mut().zip(srcs).enumerate() {
                r = resample_common_float(c, d, s, n, u && i + 1 == nch);
            }
            r
        }
    }
    fn resample_linear(
        c: &mut ResampleContext<f32>,
        dst: &mut [f32],
        src: &[f32],
        n: usize,
        u: bool,
    ) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            super::x86::linear_float(c, dst, src, n, u)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            resample_linear_float(c, dst, src, n, u)
        }
    }
}

impl Sample for f64 {
    fn from_f64(v: f64) -> Self {
        v
    }
    fn to_f32(self) -> f32 {
        self as f32
    }
    fn to_f64(self) -> f64 {
        self
    }
    fn resample_one(dst: &mut [f64], src: &[f64], dst_size: usize, index2: i64, incr: i64) {
        resample_one_impl(dst, src, dst_size, index2, incr)
    }
    fn resample_common(
        c: &mut ResampleContext<f64>,
        dst: &mut [f64],
        src: &[f64],
        n: usize,
        u: bool,
    ) -> usize {
        resample_common_double(c, dst, src, n, u)
    }
    fn resample_common_multi(
        c: &mut ResampleContext<f64>,
        dsts: &mut [&mut [f64]],
        srcs: &[&[f64]],
        n: usize,
        u: bool,
    ) -> usize {
        #[cfg(target_arch = "aarch64")]
        {
            super::neon::resample_common_double_multi(c, dsts, srcs, n, u)
        }
        #[cfg(target_arch = "x86_64")]
        {
            super::x86::common_double(c, dsts, srcs, n, u)
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            let nch = dsts.len();
            let mut r = 0;
            for (i, (d, s)) in dsts.iter_mut().zip(srcs).enumerate() {
                r = resample_common_double(c, d, s, n, u && i + 1 == nch);
            }
            r
        }
    }
    fn resample_linear(
        c: &mut ResampleContext<f64>,
        dst: &mut [f64],
        src: &[f64],
        n: usize,
        u: bool,
    ) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            super::x86::linear_double(c, dst, src, n, u)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            resample_linear_double(c, dst, src, n, u)
        }
    }
}
