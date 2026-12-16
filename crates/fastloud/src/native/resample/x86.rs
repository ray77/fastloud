// SPDX-License-Identifier: LGPL-2.1-or-later
//! Port of libswresample/x86/resample.asm (Copyright (c) 2012 Michael
//! Niedermayer, (c) 2014 James Almer, (c) 2014 Ronald S. Bultje; LGPL-2.1+)
//! and of the kernel choice in x86/resample_init.c, for the float and double
//! formats.
//!
//! FFmpeg picks the kernel by CPU ([`Isa::select`]), and the choice decides the
//! bits: the vector width sets how many partial sums there are, and only the
//! FMA kernels round product and sum once.
//!
//! | Kernel | float | double | multiply-add |
//! |---|---|---|---|
//! | SSE / SSE2 | 4 lanes | 2 lanes | two roundings |
//! | AVX | 8 lanes, folded to 4 | 4 lanes, folded to 2 | two roundings |
//! | FMA3 | 8 lanes, folded to 4 | 4 lanes, folded to 2 | fused |
//! | FMA4 (AMD Bulldozer family) | 4 lanes | – (SSE2) | fused |
//!
//! The horizontal sum is `(a0 + a2) + (a1 + a3)` for float, `a0 + a1` for
//! double. `resample_linear` interpolates the (folded) vectors of both filter
//! rows lane by lane in the sample type before that sum.
//!
//! The kernels only load whole vectors, so they read past `filter_length` (up
//! to [`OVERREAD`] samples). The taps there are the zero padding of the row,
//! except in the extra last row of the bank, which `resample_init` builds as
//! the first row shifted by one tap. `swr.rs` provides the same samples behind
//! the window as the C code has in memory.
//!
//! Every kernel exists twice: as a scalar model that follows the assembly lane
//! by lane, and with `std::arch` intrinsics, where `resample_common` runs
//! several outputs and channels side by side (`block.rs`).

use super::block::{dispatch, drive};
use super::filter::{ResampleContext, walk};
use fastloud_ffi as ff;
use std::arch::asm;
use std::arch::x86_64::*;

/// How many samples a kernel may load behind the filter window (8 float lanes).
pub(super) const OVERREAD: usize = 7;

/// Kernel family chosen by `swri_resample_dsp_x86_init`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isa {
    /// `sse` (float) / `sse2` (double)
    Sse,
    Avx,
    Fma3,
    Fma4,
}

impl Isa {
    /// The choice of `swri_resample_dsp_x86_init` (x86/resample_init.c:43) for
    /// FLTP (`float`) or DBLP, from the flags libavutil reports.
    pub fn select(float: bool) -> Isa {
        // SAFETY: plain query.
        Isa::from_flags(unsafe { ff::av_get_cpu_flags() } as u32, float)
    }

    fn from_flags(flags: u32, float: bool) -> Isa {
        let has = |f: u32| flags & f != 0;
        // EXTERNAL_AVX_FAST / EXTERNAL_FMA3_FAST (libavutil/x86/cpu.h)
        let fast = !has(ff::AV_CPU_FLAG_AVXSLOW);
        let mut isa = Isa::Sse;
        if has(ff::AV_CPU_FLAG_AVX) && fast {
            isa = Isa::Avx;
        }
        if has(ff::AV_CPU_FLAG_FMA3) && fast {
            isa = Isa::Fma3;
        }
        if float && has(ff::AV_CPU_FLAG_FMA4) {
            isa = Isa::Fma4;
        }
        isa
    }

    /// Whether the intrinsics version can run here; otherwise the scalar model
    /// computes the same values (always for FMA4, which `std::arch` lacks).
    pub(super) fn has_simd(self) -> bool {
        match self {
            Isa::Sse => true,
            Isa::Avx => is_x86_feature_detected!("avx"),
            Isa::Fma3 => is_x86_feature_detected!("avx") && is_x86_feature_detected!("fma"),
            Isa::Fma4 => false,
        }
    }

    /// `mmsize` in bytes.
    fn vector_bytes(self) -> usize {
        match self {
            Isa::Sse | Isa::Fma4 => 16,
            Isa::Avx | Isa::Fma3 => 32,
        }
    }

    fn fused(self) -> bool {
        matches!(self, Isa::Fma3 | Isa::Fma4)
    }
}

// ---------------------------------------------------------- scalar model ---

/// `$half` = lanes of an xmm register. NaN payloads are not modelled (Rust
/// leaves the operand order of a scalar addition open); the intrinsics
/// versions below get them right.
macro_rules! scalar_model {
    ($t:ty, $half:literal, $row:ident, $common:ident, $linear:ident, $hsum:expr) => {
        /// `.inner_loop` for one filter row, plus `vextractf128` + `addp` for ymm.
        fn $row(isa: Isa, s: &[$t], f: &[$t]) -> [$t; $half] {
            let lanes = isa.vector_bytes() / size_of::<$t>();
            let mut a = [0.0 as $t; 2 * $half];
            for (s, f) in s.chunks_exact(lanes).zip(f.chunks_exact(lanes)) {
                for l in 0..lanes {
                    a[l] = if isa.fused() {
                        s[l].mul_add(f[l], a[l])
                    } else {
                        a[l] + s[l] * f[l]
                    };
                }
            }
            let mut r = [0.0 as $t; $half];
            for l in 0..$half {
                r[l] = if lanes > $half {
                    a[l] + a[l + $half]
                } else {
                    a[l]
                };
            }
            r
        }

        /// Scalar model of `resample_common` (one channel).
        pub(super) fn $common(
            c: &mut ResampleContext<$t>,
            dst: &mut [$t],
            src: &[$t],
            n: usize,
            update_ctx: bool,
        ) -> usize {
            let isa = c.isa;
            let len =
                (c.filter_length as usize).next_multiple_of(isa.vector_bytes() / size_of::<$t>());
            walk(c, n, update_ctx, |c, fo, si, di, _frac| {
                dst[di] = $hsum($row(isa, &src[si..si + len], &c.filter_bank[fo..fo + len]));
            })
        }

        /// Scalar model of `resample_linear` (one channel).
        pub(super) fn $linear(
            c: &mut ResampleContext<$t>,
            dst: &mut [$t],
            src: &[$t],
            n: usize,
            update_ctx: bool,
        ) -> usize {
            let isa = c.isa;
            let len =
                (c.filter_length as usize).next_multiple_of(isa.vector_bytes() / size_of::<$t>());
            let alloc = c.filter_alloc as usize;
            let inv_src_incr = 1.0 as $t / c.src_incr as $t;
            walk(c, n, update_ctx, |c, fo, si, di, frac| {
                let s = &src[si..si + len];
                let mut v = $row(isa, s, &c.filter_bank[fo..fo + len]);
                let v2 = $row(isa, s, &c.filter_bank[fo + alloc..fo + alloc + len]);
                // val += (v2 - val) * (FELEML) frac / c->src_incr;
                let w = frac as $t * inv_src_incr;
                for l in 0..$half {
                    let d = v2[l] - v[l];
                    v[l] = if isa.fused() {
                        d.mul_add(w, v[l])
                    } else {
                        v[l] + d * w
                    };
                }
                dst[di] = $hsum(v);
            })
        }
    };
}
scalar_model!(
    f32,
    4,
    row_float,
    common_float_scalar,
    linear_float_scalar,
    |a: [f32; 4]| (a[0] + a[2]) + (a[1] + a[3])
);
scalar_model!(
    f64,
    2,
    row_double,
    common_double_scalar,
    linear_double_scalar,
    |a: [f64; 2]| a[0] + a[1]
);

// ------------------------------------------------------------ intrinsics ---

/// Additions with the operand order of the assembly. It only matters if both
/// operands are NaN (the first one wins), but LLVM is free to swap the operands
/// of `_mm_add_ps` and the like, so the order is pinned with inline asm. The
/// `{vex3}` prefix is part of that: LLVM's assembler, too, swaps the operands of
/// a commutative instruction if that makes the shorter VEX encoding possible.
macro_rules! pinned_add {
    ($name:ident, $feat:literal, $v:ty, $reg:ident, sse $op:literal) => {
        #[inline]
        #[target_feature(enable = $feat)]
        fn $name(a: $v, b: $v) -> $v {
            let r: $v;
            // SAFETY: plain register arithmetic.
            unsafe {
                asm!(concat!($op, " {a}, {b}"), a = inlateout($reg) a => r, b = in($reg) b,
                     options(pure, nomem, nostack, preserves_flags));
            }
            r
        }
    };
    ($name:ident, $feat:literal, $v:ty, $reg:ident, vex $op:literal) => {
        #[inline]
        #[target_feature(enable = $feat)]
        fn $name(a: $v, b: $v) -> $v {
            let r: $v;
            // SAFETY: plain register arithmetic, the feature is enabled here.
            unsafe {
                asm!(concat!("{{vex3}} ", $op, " {r}, {a}, {b}"), r = lateout($reg) r, a = in($reg) a,
                     b = in($reg) b, options(pure, nomem, nostack, preserves_flags));
            }
            r
        }
    };
}
pinned_add!(addps, "sse2", __m128, xmm_reg, sse "addps");
pinned_add!(addpd, "sse2", __m128d, xmm_reg, sse "addpd");
pinned_add!(vaddps, "avx", __m128, xmm_reg, vex "vaddps");
pinned_add!(vaddpd, "avx", __m128d, xmm_reg, vex "vaddpd");
pinned_add!(vaddps256, "avx", __m256, ymm_reg, vex "vaddps");
pinned_add!(vaddpd256, "avx", __m256d, ymm_reg, vex "vaddpd");

/// `acc + s * f`, fused, in the form and operand order of the assembly
/// (`fmaddp* acc, s, f, acc` of x86inc is `vfmadd231p* acc, s, f`), for the
/// same reason.
macro_rules! pinned_fma {
    ($name:ident, $v:ty, $reg:ident, $op:literal) => {
        #[inline]
        #[target_feature(enable = "avx,fma")]
        fn $name(acc: $v, s: $v, f: $v) -> $v {
            let r: $v;
            // SAFETY: plain register arithmetic, the features are enabled here.
            unsafe {
                asm!(concat!($op, " {acc}, {s}, {f}"), acc = inlateout($reg) acc => r,
                     s = in($reg) s, f = in($reg) f,
                     options(pure, nomem, nostack, preserves_flags));
            }
            r
        }
    };
}
pinned_fma!(vfmadd231ps, __m128, xmm_reg, "vfmadd231ps");
pinned_fma!(vfmadd231pd, __m128d, xmm_reg, "vfmadd231pd");
pinned_fma!(vfmadd231ps256, __m256, ymm_reg, "vfmadd231ps");
pinned_fma!(vfmadd231pd256, __m256d, ymm_reg, "vfmadd231pd");

/// One kernel family for one sample type. `$v` is the vector of the inner
/// loop, `$h` the xmm vector after folding. The bodies are macro arguments, so
/// that everything is compiled inside functions with the target feature.
macro_rules! simd_kernels {
    (
        $name:ident, $feat:literal, $t:ty, $v:ty, $h:ty, $lanes:literal,
        zero: $zero:expr,
        load: $load:ident,
        madd: |$acc:ident, $s:ident, $f:ident| $madd:expr,
        fold: |$x:ident| $fold:expr,
        interpolate: |$a:ident, $b:ident, $w:ident| $interp:expr,
        hsum: |$y:ident| $hsum:expr,
    ) => {
        mod $name {
            use super::*;

            #[inline]
            #[target_feature(enable = $feat)]
            fn madd($acc: $v, $s: $v, $f: $v) -> $v {
                $madd
            }
            #[inline]
            #[target_feature(enable = $feat)]
            fn fold($x: $v) -> $h {
                $fold
            }
            #[inline]
            #[target_feature(enable = $feat)]
            fn interpolate($a: $h, $b: $h, $w: $t) -> $h {
                $interp
            }
            #[inline]
            #[target_feature(enable = $feat)]
            fn hsum($y: $h) -> $t {
                $hsum
            }

            /// `resample_common` for `KK` outputs x `GG` channels, see `dispatch!`.
            ///
            /// # Safety
            /// Source and filter are readable for `fl` rounded up to whole
            /// vectors, the outputs writable.
            #[inline]
            #[target_feature(enable = $feat)]
            unsafe fn block<const KK: usize, const GG: usize>(
                sb: [*const $t; GG],
                so: [usize; KK],
                fb: *const $t,
                fo: [usize; KK],
                fl: usize,
                ob: [*mut $t; GG],
                d0: usize,
            ) {
                let mut acc = [[$zero; GG]; KK];
                let mut i = 0usize;
                while i < fl {
                    for k in 0..KK {
                        // SAFETY: guaranteed by the caller.
                        unsafe {
                            let f = $load(fb.add(fo[k] + i));
                            for g in 0..GG {
                                acc[k][g] = madd(acc[k][g], $load(sb[g].add(so[k] + i)), f);
                            }
                        }
                    }
                    i += $lanes;
                }
                for k in 0..KK {
                    for g in 0..GG {
                        // SAFETY: guaranteed by the caller.
                        unsafe { *ob[g].add(d0 + k) = hsum(fold(acc[k][g])) };
                    }
                }
            }

            #[target_feature(enable = $feat)]
            pub(super) fn common(
                c: &mut ResampleContext<$t>,
                dsts: &mut [&mut [$t]],
                srcs: &[&[$t]],
                n: usize,
                update_ctx: bool,
            ) -> usize {
                let fl = c.filter_length as usize;
                let len = fl.next_multiple_of($lanes);
                drive(
                    c,
                    dsts,
                    srcs,
                    n,
                    update_ctx,
                    len,
                    |bank, pend, d0, sc, dc| dispatch!(block, bank, pend, d0, sc, dc, fl, $t),
                )
            }

            #[target_feature(enable = $feat)]
            pub(super) fn linear(
                c: &mut ResampleContext<$t>,
                dst: &mut [$t],
                src: &[$t],
                n: usize,
                update_ctx: bool,
            ) -> usize {
                let len = (c.filter_length as usize).next_multiple_of($lanes);
                let alloc = c.filter_alloc as usize;
                let inv_src_incr = 1.0 as $t / c.src_incr as $t;
                walk(c, n, update_ctx, |c, fo, si, di, frac| {
                    let s = &src[si..si + len];
                    let f1 = &c.filter_bank[fo..fo + len];
                    let f2 = &c.filter_bank[fo + alloc..fo + alloc + len];
                    let (mut v, mut v2) = ($zero, $zero);
                    let mut i = 0usize;
                    while i < len {
                        // SAFETY: `len` is a multiple of the vector length and
                        // the length of all three slices.
                        unsafe {
                            let s = $load(s.as_ptr().add(i));
                            v2 = madd(v2, s, $load(f2.as_ptr().add(i)));
                            v = madd(v, s, $load(f1.as_ptr().add(i)));
                        }
                        i += $lanes;
                    }
                    dst[di] = hsum(interpolate(fold(v), fold(v2), frac as $t * inv_src_incr));
                })
            }
        }
    };
}

simd_kernels!(
    sse_float, "sse2", f32, __m128, __m128, 4,
    zero: _mm_setzero_ps(),
    load: _mm_loadu_ps,
    madd: |acc, s, f| addps(acc, _mm_mul_ps(s, f)),
    fold: |x| x,
    interpolate: |a, b, w| addps(a, _mm_mul_ps(_mm_sub_ps(b, a), _mm_set1_ps(w))),
    hsum: |y| {
        let t = addps(y, _mm_movehl_ps(y, y));
        _mm_cvtss_f32(addps(t, _mm_shuffle_ps::<0b01>(t, t)))
    },
);
simd_kernels!(
    avx_float, "avx", f32, __m256, __m128, 8,
    zero: _mm256_setzero_ps(),
    load: _mm256_loadu_ps,
    madd: |acc, s, f| vaddps256(acc, _mm256_mul_ps(s, f)),
    fold: |x| vaddps(_mm256_castps256_ps128(x), _mm256_extractf128_ps::<1>(x)),
    interpolate: |a, b, w| vaddps(a, _mm_mul_ps(_mm_sub_ps(b, a), _mm_set1_ps(w))),
    hsum: |y| {
        let t = vaddps(y, _mm_movehl_ps(y, y));
        _mm_cvtss_f32(vaddps(t, _mm_shuffle_ps::<0b01>(t, t)))
    },
);
simd_kernels!(
    fma3_float, "avx,fma", f32, __m256, __m128, 8,
    zero: _mm256_setzero_ps(),
    load: _mm256_loadu_ps,
    madd: |acc, s, f| vfmadd231ps256(acc, s, f),
    fold: |x| vaddps(_mm256_castps256_ps128(x), _mm256_extractf128_ps::<1>(x)),
    interpolate: |a, b, w| vfmadd231ps(a, _mm_sub_ps(b, a), _mm_set1_ps(w)),
    hsum: |y| {
        let t = vaddps(y, _mm_movehl_ps(y, y));
        _mm_cvtss_f32(vaddps(t, _mm_shuffle_ps::<0b01>(t, t)))
    },
);
simd_kernels!(
    sse_double, "sse2", f64, __m128d, __m128d, 2,
    zero: _mm_setzero_pd(),
    load: _mm_loadu_pd,
    madd: |acc, s, f| addpd(acc, _mm_mul_pd(s, f)),
    fold: |x| x,
    interpolate: |a, b, w| addpd(a, _mm_mul_pd(_mm_sub_pd(b, a), _mm_set1_pd(w))),
    hsum: |y| _mm_cvtsd_f64(addpd(y, _mm_unpackhi_pd(y, y))),
);
simd_kernels!(
    avx_double, "avx", f64, __m256d, __m128d, 4,
    zero: _mm256_setzero_pd(),
    load: _mm256_loadu_pd,
    madd: |acc, s, f| vaddpd256(acc, _mm256_mul_pd(s, f)),
    fold: |x| vaddpd(_mm256_castpd256_pd128(x), _mm256_extractf128_pd::<1>(x)),
    interpolate: |a, b, w| vaddpd(a, _mm_mul_pd(_mm_sub_pd(b, a), _mm_set1_pd(w))),
    hsum: |y| _mm_cvtsd_f64(vaddpd(y, _mm_unpackhi_pd(y, y))),
);
simd_kernels!(
    fma3_double, "avx,fma", f64, __m256d, __m128d, 4,
    zero: _mm256_setzero_pd(),
    load: _mm256_loadu_pd,
    madd: |acc, s, f| vfmadd231pd256(acc, s, f),
    fold: |x| vaddpd(_mm256_castpd256_pd128(x), _mm256_extractf128_pd::<1>(x)),
    interpolate: |a, b, w| vfmadd231pd(a, _mm_sub_pd(b, a), _mm_set1_pd(w)),
    hsum: |y| _mm_cvtsd_f64(vaddpd(y, _mm_unpackhi_pd(y, y))),
);

// -------------------------------------------------------------- dispatch ---

macro_rules! entry_points {
    ($t:ty, $common:ident, $linear:ident, $common_scalar:ident, $linear_scalar:ident,
     $sse:ident, $avx:ident, $fma3:ident) => {
        /// `c->dsp.resample_common` for all channels of one call; only the last
        /// channel updates the context.
        pub(super) fn $common(
            c: &mut ResampleContext<$t>,
            dsts: &mut [&mut [$t]],
            srcs: &[&[$t]],
            n: usize,
            update_ctx: bool,
        ) -> usize {
            // SAFETY: `has_simd` checked the target features.
            match c.isa {
                Isa::Sse => unsafe { $sse::common(c, dsts, srcs, n, update_ctx) },
                Isa::Avx if c.isa.has_simd() => unsafe {
                    $avx::common(c, dsts, srcs, n, update_ctx)
                },
                Isa::Fma3 if c.isa.has_simd() => unsafe {
                    $fma3::common(c, dsts, srcs, n, update_ctx)
                },
                _ => {
                    let nch = dsts.len();
                    let mut consumed = 0;
                    for (i, (d, s)) in dsts.iter_mut().zip(srcs).enumerate() {
                        consumed = $common_scalar(c, d, s, n, update_ctx && i + 1 == nch);
                    }
                    consumed
                }
            }
        }

        /// `c->dsp.resample_linear`.
        pub(super) fn $linear(
            c: &mut ResampleContext<$t>,
            dst: &mut [$t],
            src: &[$t],
            n: usize,
            update_ctx: bool,
        ) -> usize {
            // SAFETY: `has_simd` checked the target features.
            match c.isa {
                Isa::Sse => unsafe { $sse::linear(c, dst, src, n, update_ctx) },
                Isa::Avx if c.isa.has_simd() => unsafe { $avx::linear(c, dst, src, n, update_ctx) },
                Isa::Fma3 if c.isa.has_simd() => unsafe {
                    $fma3::linear(c, dst, src, n, update_ctx)
                },
                _ => $linear_scalar(c, dst, src, n, update_ctx),
            }
        }
    };
}
entry_points!(
    f32,
    common_float,
    linear_float,
    common_float_scalar,
    linear_float_scalar,
    sse_float,
    avx_float,
    fma3_float
);
entry_points!(
    f64,
    common_double,
    linear_double,
    common_double_scalar,
    linear_double_scalar,
    sse_double,
    avx_double,
    fma3_double
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_choice_matches_resample_init() {
        let (avx, slow) = (ff::AV_CPU_FLAG_AVX, ff::AV_CPU_FLAG_AVXSLOW);
        let (fma3, fma4) = (ff::AV_CPU_FLAG_FMA3, ff::AV_CPU_FLAG_FMA4);
        for (flags, float, double) in [
            (0, Isa::Sse, Isa::Sse),
            (avx, Isa::Avx, Isa::Avx),
            (avx | fma3, Isa::Fma3, Isa::Fma3),
            (avx | slow, Isa::Sse, Isa::Sse),
            (avx | slow | fma4, Isa::Fma4, Isa::Sse),
            (avx | slow | fma4 | fma3, Isa::Fma4, Isa::Sse),
        ] {
            assert_eq!(Isa::from_flags(flags, true), float, "{flags:#x}");
            assert_eq!(Isa::from_flags(flags, false), double, "{flags:#x}");
        }
    }
}
