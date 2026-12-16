// SPDX-License-Identifier: LGPL-2.1-or-later
//! aarch64 NEON kernels for `resample_common`. Every output sample executes
//! exactly the operation sequence of the scalar reference in `filter.rs`
//! (which mirrors libswresample's aarch64 `resample.S` and clang's compiled
//! `resample_common_double`); only independent output samples are interleaved
//! to hide the FMA latency. No reassociation, no fast-math.

#![allow(unsafe_op_in_unsafe_fn)]

use super::block::{dispatch, drive};
use super::filter::ResampleContext;
use std::arch::aarch64::*;

/// Float kernel for `KK` outputs x `GG` channels: `x8` (two `fmla` per
/// iteration into the same accumulator) / `x4` / scalar tail, as in
/// aarch64/resample_init.c. Source `sb[g] + so[k]` and filter `fb + fo[k]`
/// have `fl` valid elements; results go to `ob[g][d0 + k]`.
#[inline(always)]
unsafe fn float_block<const KK: usize, const GG: usize>(
    sb: [*const f32; GG],
    so: [usize; KK],
    fb: *const f32,
    fo: [usize; KK],
    fl: usize,
    ob: [*mut f32; GG],
    d0: usize,
) {
    let x4 = fl & !3;
    let x8 = fl & !7;
    let mut acc = [[vdupq_n_f32(0.0); GG]; KK];
    let mut i = 0usize;
    if x8 >= 8 {
        while i < x8 {
            for k in 0..KK {
                let f0 = vld1q_f32(fb.add(fo[k] + i));
                let f1 = vld1q_f32(fb.add(fo[k] + i + 4));
                for g in 0..GG {
                    let sp = sb[g].add(so[k] + i);
                    acc[k][g] = vfmaq_f32(acc[k][g], vld1q_f32(sp), f0);
                    acc[k][g] = vfmaq_f32(acc[k][g], vld1q_f32(sp.add(4)), f1);
                }
            }
            i += 8;
        }
    } else if x4 >= 4 {
        while i < x4 {
            for k in 0..KK {
                let f0 = vld1q_f32(fb.add(fo[k] + i));
                for g in 0..GG {
                    acc[k][g] = vfmaq_f32(acc[k][g], vld1q_f32(sb[g].add(so[k] + i)), f0);
                }
            }
            i += 4;
        }
    }
    for k in 0..KK {
        for g in 0..GG {
            let mut val = if i > 0 {
                // faddp v.4s; faddp s = (a0 + a1) + (a2 + a3)
                vpadds_f32(vget_low_f32(vpaddq_f32(acc[k][g], acc[k][g])))
            } else {
                0.0f32
            };
            let mut j = i;
            while j < fl {
                // `fmadd s0, s1, s2, s0`
                val = (*sb[g].add(so[k] + j)).mul_add(*fb.add(fo[k] + j), val);
                j += 1;
            }
            *ob[g].add(d0 + k) = val;
        }
    }
}

/// `fadd d0, d0, d1` of the reference with `d0 = val2` (lane 1), `d1 = val`
/// (lane 0): `val2 + val`. Addition is commutative except for which NaN
/// payload wins when both operands are NaN (the first operand does), so the
/// operand order is pinned with inline asm.
#[inline(always)]
fn fadd_val2_val(v: float64x2_t) -> f64 {
    let val = unsafe { vgetq_lane_f64::<0>(v) };
    let val2 = unsafe { vgetq_lane_f64::<1>(v) };
    let r: f64;
    // SAFETY: plain register arithmetic.
    unsafe {
        std::arch::asm!(
            "fadd {r:d}, {a:d}, {b:d}",
            r = lateout(vreg) r,
            a = in(vreg) val2,
            b = in(vreg) val,
            options(pure, nomem, nostack)
        );
    }
    r
}

/// Double kernel for `KK` outputs x `GG` channels: lane 0 = even-tap chain
/// (`val`, plus the odd leftover tap), lane 1 = odd-tap chain (`val2`);
/// result `val2 + val`.
#[inline(always)]
unsafe fn double_block<const KK: usize, const GG: usize>(
    sb: [*const f64; GG],
    so: [usize; KK],
    fb: *const f64,
    fo: [usize; KK],
    fl: usize,
    ob: [*mut f64; GG],
    d0: usize,
) {
    let pairs = fl & !1;
    let mut acc = [[vdupq_n_f64(0.0); GG]; KK];
    let mut i = 0usize;
    while i < pairs {
        for k in 0..KK {
            let f = vld1q_f64(fb.add(fo[k] + i));
            for g in 0..GG {
                acc[k][g] = vfmaq_f64(acc[k][g], vld1q_f64(sb[g].add(so[k] + i)), f);
            }
        }
        i += 2;
    }
    for k in 0..KK {
        for g in 0..GG {
            let mut v = acc[k][g];
            if i < fl {
                let l0 =
                    (*sb[g].add(so[k] + i)).mul_add(*fb.add(fo[k] + i), vgetq_lane_f64::<0>(v));
                v = vsetq_lane_f64::<0>(l0, v);
            }
            *ob[g].add(d0 + k) = fadd_val2_val(v);
        }
    }
}

/// `ff_resample_common_float_neon` for all channels of one call.
pub(super) fn resample_common_float_multi(
    c: &mut ResampleContext<f32>,
    dsts: &mut [&mut [f32]],
    srcs: &[&[f32]],
    n: usize,
    update_ctx: bool,
) -> usize {
    let fl = c.filter_length as usize;
    drive(
        c,
        dsts,
        srcs,
        n,
        update_ctx,
        fl,
        |bank, pend, d0, sc, dc| dispatch!(float_block, bank, pend, d0, sc, dc, fl, f32),
    )
}

/// `resample_common_double` for all channels of one call.
pub(super) fn resample_common_double_multi(
    c: &mut ResampleContext<f64>,
    dsts: &mut [&mut [f64]],
    srcs: &[&[f64]],
    n: usize,
    update_ctx: bool,
) -> usize {
    let fl = c.filter_length as usize;
    drive(
        c,
        dsts,
        srcs,
        n,
        update_ctx,
        fl,
        |bank, pend, d0, sc, dc| dispatch!(double_block, bank, pend, d0, sc, dc, fl, f64),
    )
}
