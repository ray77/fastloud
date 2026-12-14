// SPDX-License-Identifier: LGPL-2.1-or-later
//! aarch64 NEON kernels for `resample_common`. Every output sample executes
//! exactly the operation sequence of the scalar reference in `filter.rs`
//! (which mirrors libswresample's aarch64 `resample.S` and clang's compiled
//! `resample_common_double`); only independent output samples are interleaved
//! to hide the FMA latency. No reassociation, no fast-math.

#![allow(unsafe_op_in_unsafe_fn)]

use super::filter::{ResampleContext, Sample, walk};
use std::arch::aarch64::*;

/// Output samples per block (independent accumulator chains per channel).
const K: usize = 4;
/// Channels per block: the filter vectors of a row are loaded once and
/// reused for `G` channels (all channels share the `index`/`frac` sequence).
const G: usize = 3;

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

/// Walks the `index`/`frac` sequence once; every `K` outputs (and the tail)
/// are handed to `run(bank, pending, first_output, src_chunk, dst_chunk)`
/// for each chunk of up to `G` channels.
#[inline(always)]
fn drive<T: Sample>(
    c: &mut ResampleContext<T>,
    dsts: &mut [&mut [T]],
    srcs: &[&[T]],
    n: usize,
    update_ctx: bool,
    run: impl Fn(&[T], &[(usize, usize)], usize, &[&[T]], &mut [&mut [T]]),
) -> usize {
    let fl = c.filter_length as usize;
    assert_eq!(dsts.len(), srcs.len());
    for d in dsts.iter() {
        assert!(d.len() >= n);
    }
    let mut pend = [(0usize, 0usize); K];
    let mut np = 0usize;
    let mut next = 0usize;
    let mut flush = |c: &ResampleContext<T>, pend: &[(usize, usize)], next: usize| {
        for p in pend {
            for s in srcs {
                assert!(p.0 + fl <= s.len());
            }
            assert!(p.1 + fl <= c.filter_bank.len());
        }
        for (dc, sc) in dsts.chunks_mut(G).zip(srcs.chunks(G)) {
            run(&c.filter_bank, pend, next, sc, dc);
        }
    };
    let ret = walk(c, n, update_ctx, |c, filter_off, si, _di, _frac| {
        pend[np] = (si, filter_off);
        np += 1;
        if np == K {
            flush(c, &pend, next);
            next += K;
            np = 0;
        }
    });
    if np > 0 {
        // the walk borrowed `c` mutably; only the filter bank is needed here
        let pe = pend;
        for (j, p) in pe[..np].iter().enumerate() {
            flush(c, std::slice::from_ref(p), next + j);
        }
    }
    ret
}

/// Dispatch on (outputs in block, channels in chunk) to a monomorphised block.
macro_rules! dispatch {
    ($blk:ident, $bank:expr, $pend:expr, $d0:expr, $sc:expr, $dc:expr, $fl:expr, $T:ty) => {{
        let fb = $bank.as_ptr();
        macro_rules! go {
            ($kk:literal, $gg:literal) => {{
                let sb: [*const $T; $gg] = std::array::from_fn(|g| $sc[g].as_ptr());
                let ob: [*mut $T; $gg] = std::array::from_fn(|g| $dc[g].as_mut_ptr());
                let so: [usize; $kk] = std::array::from_fn(|k| $pend[k].0);
                let fo: [usize; $kk] = std::array::from_fn(|k| $pend[k].1);
                // SAFETY: bounds asserted in `drive` for every (output, channel).
                unsafe { $blk::<$kk, $gg>(sb, so, fb, fo, $fl, ob, $d0) }
            }};
        }
        match ($pend.len(), $sc.len()) {
            (1, 1) => go!(1, 1),
            (1, 2) => go!(1, 2),
            (1, 3) => go!(1, 3),
            (4, 1) => go!(4, 1),
            (4, 2) => go!(4, 2),
            (4, 3) => go!(4, 3),
            _ => unreachable!(),
        }
    }};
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
    drive(c, dsts, srcs, n, update_ctx, |bank, pend, d0, sc, dc| {
        dispatch!(float_block, bank, pend, d0, sc, dc, fl, f32)
    })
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
    drive(c, dsts, srcs, n, update_ctx, |bank, pend, d0, sc, dc| {
        dispatch!(double_block, bank, pend, d0, sc, dc, fl, f64)
    })
}
