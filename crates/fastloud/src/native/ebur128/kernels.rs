// SPDX-License-Identifier: LGPL-2.1-or-later
//! Inner loops of the ebur128 port: sum-of-squares chains (`calc_gating_block`),
//! the K-weighting recursion and the sample-peak scan, each as a portable
//! scalar version and (aarch64) a NEON version.
//!
//! Bit-exactness: lanes are *channels*. Every channel keeps its own strictly
//! sequential chain, with exactly the operations (and fusions) of the scalar
//! code; a NEON lane operation (`vfmaq_f64`, `vmulq_f64`) rounds like the
//! corresponding scalar operation. Nothing is reordered, split or merged.
//!
//! A "group" is one `float64x2_t`: two adjacent channels `(c, c + 1)` of the
//! interleaved layout (`pair`), or a single channel loaded into both lanes
//! (`!pair`, only for the last channel of an odd count; lane 1 is ignored).
//! Several groups run in one loop as independent chains, which hides the FMA
//! latency of the sequential chains.

use crate::native::madd::Madd;

/// One vector of channels, see the module comment.
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))] // read by the NEON kernels only
#[derive(Clone, Copy, Debug)]
pub struct Group {
    pub c: usize,
    pub pair: bool,
}

/// Which channels take part, as groups (for the NEON kernels) and as a plain
/// list (for the scalar kernels).
#[derive(Clone, Debug, Default)]
pub struct SumPlan {
    pub groups: Vec<Group>,
    pub used: Vec<usize>,
}

impl SumPlan {
    /// Groups covering every channel `c` with `is_used(c)`; a pair may contain
    /// one unused channel (its lane is computed and ignored).
    pub fn new(ch: usize, is_used: impl Fn(usize) -> bool) -> Self {
        let mut p = SumPlan::default();
        let mut c = 0;
        while c < ch {
            let pair = c + 1 < ch;
            let u0 = is_used(c);
            let u1 = pair && is_used(c + 1);
            if u0 || u1 {
                p.groups.push(Group { c, pair });
            }
            if u0 {
                p.used.push(c);
            }
            if u1 {
                p.used.push(c + 1);
            }
            c += 2;
        }
        p
    }
}

/// `acc[c] = fma(s, s, acc[c])` for the slots `lo..hi` of the interleaved ring
/// `ad` (`ch` channels), for every used channel, ascending slots.
/// `acc` must have `ch` entries; entries of unused channels are unspecified.
pub fn accumulate_squares(
    simd: bool,
    ad: &[f64],
    ch: usize,
    plan: &SumPlan,
    lo: usize,
    hi: usize,
    acc: &mut [f64],
) {
    assert!(acc.len() >= ch);
    if lo >= hi {
        return;
    }
    assert!(hi * ch <= ad.len());
    #[cfg(target_arch = "aarch64")]
    if simd {
        neon::accumulate_squares(ad, ch, plan, lo, hi, acc);
        return;
    }
    let _ = simd;
    accumulate_squares_scalar(ad, ch, plan, lo, hi, acc);
}

/// [`accumulate_squares`] for several independent chains over the same slots:
/// `accs` holds one row of `ch` accumulators per chain, and every row gets
/// exactly the FMA sequence `accumulate_squares` would apply to it alone.
/// The rows only differ in their start values, so the NEON version runs them
/// side by side (throughput instead of FMA latency) and loads each slot once.
pub fn accumulate_squares_multi(
    simd: bool,
    ad: &[f64],
    ch: usize,
    plan: &SumPlan,
    lo: usize,
    hi: usize,
    accs: &mut [f64],
) {
    assert!(ch > 0 && accs.len() % ch == 0);
    if lo >= hi || accs.is_empty() {
        return;
    }
    assert!(hi * ch <= ad.len());
    #[cfg(target_arch = "aarch64")]
    if simd {
        neon::accumulate_squares_multi(ad, ch, plan, lo, hi, accs);
        return;
    }
    let _ = simd;
    for row in accs.chunks_mut(ch) {
        accumulate_squares_scalar(ad, ch, plan, lo, hi, row);
    }
}

pub fn accumulate_squares_scalar(
    ad: &[f64],
    ch: usize,
    plan: &SumPlan,
    lo: usize,
    hi: usize,
    acc: &mut [f64],
) {
    for &c in &plan.used {
        let mut a = acc[c];
        for i in lo..hi {
            let s = ad[i * ch + c];
            a = s.madd(s, a); // FMA on arm64
        }
        acc[c] = a;
    }
}

/// Filter lane group: channels `c` (and `c + 1` when `pair`) with the filter
/// state indices `ci` of the used lanes.
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))] // read by the NEON kernels only
#[derive(Clone, Copy, Debug)]
pub struct FGroup {
    pub c: usize,
    pub pair: bool,
    pub used: [bool; 2],
    pub ci: [usize; 2],
}

/// Lane plan for the K-filter, only if all used channels have distinct filter
/// states (otherwise channels depend on each other through `v[ci]`).
/// `ci_of(c)` is `Some(state index)` for a used channel.
pub fn plan_filter(ch: usize, ci_of: impl Fn(usize) -> Option<usize>) -> Option<Vec<FGroup>> {
    let mut seen = [false; 5];
    for c in 0..ch {
        if let Some(ci) = ci_of(c) {
            if ci >= seen.len() || seen[ci] {
                return None;
            }
            seen[ci] = true;
        }
    }
    let mut groups = Vec::new();
    let mut c = 0;
    while c < ch {
        let pair = c + 1 < ch;
        let c0 = ci_of(c);
        let c1 = if pair { ci_of(c + 1) } else { None };
        if c0.is_some() || c1.is_some() {
            groups.push(FGroup {
                c,
                pair,
                used: [c0.is_some(), c1.is_some()],
                ci: [c0.unwrap_or(0), c1.unwrap_or(0)],
            });
        }
        c += 2;
    }
    Some(groups)
}

/// The K-filter recursion for `frames` frames over the groups of `plan_filter`.
/// Reads `src[src_index + i * ch + c]`, writes `dst[i * ch + c]` (`dst` starts at
/// the ring write position). Updates `v` exactly like the scalar code: `v[ci][0]`
/// is the last `v0`, `v[ci][1..5]` the shifted state, flushed if
/// `|x| < DBL_MIN`. Requires `frames > 0`.
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
pub fn filter_neon(
    groups: &[FGroup],
    b: &[f64; 5],
    a: &[f64; 5],
    v: &mut [[f64; 5]; 5],
    src: &[f64],
    src_index: usize,
    ch: usize,
    frames: usize,
    dst: &mut [f64],
) {
    assert!(frames > 0);
    assert!(src_index + frames * ch <= src.len());
    assert!(frames * ch <= dst.len());
    for chunk in groups.chunks(4) {
        match chunk.len() {
            1 => neon::filter::<1>(chunk, b, a, v, src, src_index, ch, frames, dst),
            2 => neon::filter::<2>(chunk, b, a, v, src, src_index, ch, frames, dst),
            3 => neon::filter::<3>(chunk, b, a, v, src, src_index, ch, frames, dst),
            _ => neon::filter::<4>(chunk, b, a, v, src, src_index, ch, frames, dst),
        }
    }
}

/// `max_c = max(|x|)` scan of the scalar code (`if v > max {max = v} else if
/// -v > max {max = -v}`; NaN never wins) for all `ch` channels; `peaks[c]` is
/// raised if larger.
pub fn sample_peaks(
    simd: bool,
    src: &[f64],
    src_index: usize,
    ch: usize,
    frames: usize,
    peaks: &mut [f64],
) {
    if frames == 0 {
        // the scalar code still applies `max = 0.0` (no change)
        return;
    }
    assert!(src_index + frames * ch <= src.len());
    #[cfg(target_arch = "aarch64")]
    if simd {
        neon::sample_peaks(src, src_index, ch, frames, peaks);
        return;
    }
    let _ = simd;
    for c in 0..ch {
        let mut max = 0.0_f64;
        for i in 0..frames {
            let v = src[c + src_index + i * ch];
            if v > max {
                max = v;
            } else if -v > max {
                max = -1.0 * v;
            }
        }
        max /= 1.0;
        if max > peaks[c] {
            peaks[c] = max;
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use super::{FGroup, Group, SumPlan};
    use std::arch::aarch64::*;

    #[inline(always)]
    unsafe fn load(p: *const f64, pair: bool) -> float64x2_t {
        unsafe { if pair { vld1q_f64(p) } else { vld1q_dup_f64(p) } }
    }

    pub fn accumulate_squares(
        ad: &[f64],
        ch: usize,
        plan: &SumPlan,
        lo: usize,
        hi: usize,
        acc: &mut [f64],
    ) {
        for chunk in plan.groups.chunks(4) {
            unsafe {
                match chunk.len() {
                    1 => acc_sq::<1>(ad, ch, chunk, lo, hi, acc),
                    2 => acc_sq::<2>(ad, ch, chunk, lo, hi, acc),
                    3 => acc_sq::<3>(ad, ch, chunk, lo, hi, acc),
                    _ => acc_sq::<4>(ad, ch, chunk, lo, hi, acc),
                }
            }
        }
    }

    /// Safety: `hi * ch <= ad.len()`, `acc.len() >= ch`, `groups.len() == G`
    /// (checked by the caller), every group `c (+1) < ch`.
    #[inline(never)]
    unsafe fn acc_sq<const G: usize>(
        ad: &[f64],
        ch: usize,
        groups: &[Group],
        lo: usize,
        hi: usize,
        acc: &mut [f64],
    ) {
        unsafe {
            let mut pair = [false; G];
            let mut p = [ad.as_ptr(); G];
            let mut a = [vdupq_n_f64(0.0); G];
            for g in 0..G {
                let gr = groups[g];
                assert!(gr.c + usize::from(gr.pair) < ch);
                pair[g] = gr.pair;
                p[g] = ad.as_ptr().add(lo * ch + gr.c);
                a[g] = load(acc.as_ptr().add(gr.c), gr.pair);
            }
            for _ in lo..hi {
                for g in 0..G {
                    let s = load(p[g], pair[g]);
                    // acc = fma(s, s, acc) per lane
                    a[g] = vfmaq_f64(a[g], s, s);
                    p[g] = p[g].add(ch);
                }
            }
            for g in 0..G {
                let gr = groups[g];
                if gr.pair {
                    vst1q_f64(acc.as_mut_ptr().add(gr.c), a[g]);
                } else {
                    *acc.get_unchecked_mut(gr.c) = vgetq_lane_f64::<0>(a[g]);
                }
            }
        }
    }

    /// Slots per pass of [`accumulate_squares_multi`]: ~48 KiB of 6-channel
    /// data, so the tiles after the first read it from L1.
    const SUB: usize = 1024;

    pub fn accumulate_squares_multi(
        ad: &[f64],
        ch: usize,
        plan: &SumPlan,
        lo: usize,
        hi: usize,
        accs: &mut [f64],
    ) {
        let rows = accs.len() / ch;
        let mut s = lo;
        while s < hi {
            let e = (s + SUB).min(hi);
            for chunk in plan.groups.chunks(4) {
                let mut r = 0;
                while r < rows {
                    let tile = &mut accs[r * ch..];
                    // up to ~24 vector accumulators per tile
                    let t = unsafe {
                        match (chunk.len(), rows - r) {
                            (1, 8..) => multi::<1, 8>(ad, ch, chunk, s, e, tile),
                            (2, 8..) => multi::<2, 8>(ad, ch, chunk, s, e, tile),
                            (3, 8..) => multi::<3, 8>(ad, ch, chunk, s, e, tile),
                            (1, 4..) => multi::<1, 4>(ad, ch, chunk, s, e, tile),
                            (2, 4..) => multi::<2, 4>(ad, ch, chunk, s, e, tile),
                            (3, 4..) => multi::<3, 4>(ad, ch, chunk, s, e, tile),
                            (4, 4..) => multi::<4, 4>(ad, ch, chunk, s, e, tile),
                            (1, 2..) => multi::<1, 2>(ad, ch, chunk, s, e, tile),
                            (2, 2..) => multi::<2, 2>(ad, ch, chunk, s, e, tile),
                            (3, 2..) => multi::<3, 2>(ad, ch, chunk, s, e, tile),
                            (4, 2..) => multi::<4, 2>(ad, ch, chunk, s, e, tile),
                            (1, _) => multi::<1, 1>(ad, ch, chunk, s, e, tile),
                            (2, _) => multi::<2, 1>(ad, ch, chunk, s, e, tile),
                            (3, _) => multi::<3, 1>(ad, ch, chunk, s, e, tile),
                            _ => multi::<4, 1>(ad, ch, chunk, s, e, tile),
                        }
                    };
                    r += t;
                }
            }
            s = e;
        }
    }

    /// `T` chains (rows of `accs`) times `G` channel groups over the slots
    /// `lo..hi`; returns `T`. Per lane the same `fma(s, s, acc)` sequence as
    /// [`acc_sq`]. Safety: `hi * ch <= ad.len()`, `accs.len() >= T * ch`,
    /// `groups.len() == G`, every group `c (+1) < ch`.
    #[inline(never)]
    unsafe fn multi<const G: usize, const T: usize>(
        ad: &[f64],
        ch: usize,
        groups: &[Group],
        lo: usize,
        hi: usize,
        accs: &mut [f64],
    ) -> usize {
        unsafe {
            assert!(groups.len() == G && accs.len() >= T * ch && hi * ch <= ad.len());
            let mut pair = [false; G];
            let mut off = [0usize; G];
            for g in 0..G {
                let gr = groups[g];
                assert!(gr.c + usize::from(gr.pair) < ch);
                pair[g] = gr.pair;
                off[g] = gr.c;
            }
            let mut a = [[vdupq_n_f64(0.0); G]; T];
            for t in 0..T {
                for g in 0..G {
                    a[t][g] = load(accs.as_ptr().add(t * ch + off[g]), pair[g]);
                }
            }
            let mut p = ad.as_ptr().add(lo * ch);
            for _ in lo..hi {
                let mut x = [vdupq_n_f64(0.0); G];
                for g in 0..G {
                    x[g] = load(p.add(off[g]), pair[g]);
                }
                for t in 0..T {
                    for g in 0..G {
                        a[t][g] = vfmaq_f64(a[t][g], x[g], x[g]);
                    }
                }
                p = p.add(ch);
            }
            for t in 0..T {
                for g in 0..G {
                    let q = accs.as_mut_ptr().add(t * ch + off[g]);
                    if pair[g] {
                        vst1q_f64(q, a[t][g]);
                    } else {
                        *q = vgetq_lane_f64::<0>(a[t][g]);
                    }
                }
            }
            T
        }
    }

    pub fn sample_peaks(
        src: &[f64],
        src_index: usize,
        ch: usize,
        frames: usize,
        peaks: &mut [f64],
    ) {
        let groups: Vec<Group> = (0..ch)
            .step_by(2)
            .map(|c| Group {
                c,
                pair: c + 1 < ch,
            })
            .collect();
        for chunk in groups.chunks(4) {
            unsafe {
                match chunk.len() {
                    1 => peak::<1>(src, src_index, ch, frames, chunk, peaks),
                    2 => peak::<2>(src, src_index, ch, frames, chunk, peaks),
                    3 => peak::<3>(src, src_index, ch, frames, chunk, peaks),
                    _ => peak::<4>(src, src_index, ch, frames, chunk, peaks),
                }
            }
        }
    }

    #[inline(never)]
    unsafe fn peak<const G: usize>(
        src: &[f64],
        src_index: usize,
        ch: usize,
        frames: usize,
        groups: &[Group],
        peaks: &mut [f64],
    ) {
        unsafe {
            let mut pair = [false; G];
            let mut p = [src.as_ptr(); G];
            let mut m = [vdupq_n_f64(0.0); G];
            for g in 0..G {
                let gr = groups[g];
                assert!(gr.c + usize::from(gr.pair) < ch);
                pair[g] = gr.pair;
                p[g] = src.as_ptr().add(src_index + gr.c);
            }
            for _ in 0..frames {
                for g in 0..G {
                    let x = vabsq_f64(load(p[g], pair[g]));
                    // |x| > max (false for NaN) -> max = |x|
                    let gt = vcgtq_f64(x, m[g]);
                    m[g] = vbslq_f64(gt, x, m[g]);
                    p[g] = p[g].add(ch);
                }
            }
            for g in 0..G {
                let gr = groups[g];
                let lanes = [vgetq_lane_f64::<0>(m[g]), vgetq_lane_f64::<1>(m[g])];
                for l in 0..(1 + usize::from(gr.pair)) {
                    // `max /= 1.0` is exact
                    if lanes[l] > peaks[gr.c + l] {
                        peaks[gr.c + l] = lanes[l];
                    }
                }
            }
        }
    }

    #[inline(always)]
    fn flush(v: f64) -> f64 {
        if v.abs() < f64::MIN_POSITIVE { 0.0 } else { v }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub fn filter<const G: usize>(
        groups: &[FGroup],
        b: &[f64; 5],
        a: &[f64; 5],
        v: &mut [[f64; 5]; 5],
        src: &[f64],
        src_index: usize,
        ch: usize,
        frames: usize,
        dst: &mut [f64],
    ) {
        unsafe {
            let [b0, b1, b2, b3, b4] = b.map(|x| vdupq_n_f64(x));
            let [_, a1, a2, a3, a4] = a.map(|x| vdupq_n_f64(-x)); // fma(-a, v, acc)
            let mut pair = [false; G];
            let mut ps = [src.as_ptr(); G];
            let mut pd = [dst.as_mut_ptr(); G];
            let mut v1 = [vdupq_n_f64(0.0); G];
            let mut v2 = [vdupq_n_f64(0.0); G];
            let mut v3 = [vdupq_n_f64(0.0); G];
            let mut v4 = [vdupq_n_f64(0.0); G];
            let mut v0 = [vdupq_n_f64(0.0); G];
            let mut full = [false; G];
            for g in 0..G {
                let gr = groups[g];
                assert!(gr.c + usize::from(gr.pair) < ch);
                pair[g] = gr.pair;
                full[g] = gr.pair && gr.used[0] && gr.used[1];
                ps[g] = src.as_ptr().add(src_index + gr.c);
                pd[g] = dst.as_mut_ptr().add(gr.c);
                let st = |k: usize| -> float64x2_t {
                    let l0 = if gr.used[0] { v[gr.ci[0]][k] } else { 0.0 };
                    let l1 = if gr.used[1] { v[gr.ci[1]][k] } else { 0.0 };
                    vsetq_lane_f64::<1>(l1, vdupq_n_f64(l0))
                };
                v1[g] = st(1);
                v2[g] = st(2);
                v3[g] = st(3);
                v4[g] = st(4);
            }
            for _ in 0..frames {
                for g in 0..G {
                    let x = load(ps[g], pair[g]);
                    // v0 = x - a1*v1 - a2*v2 - a3*v3 - a4*v4: chained fmsub
                    let mut n0 = vfmaq_f64(x, a1, v1[g]);
                    n0 = vfmaq_f64(n0, a2, v2[g]);
                    n0 = vfmaq_f64(n0, a3, v3[g]);
                    n0 = vfmaq_f64(n0, a4, v4[g]);
                    // y = round(b1*v1); then fma b0*v0, b2*v2, b3*v3, b4*v4
                    let mut y = vmulq_f64(b1, v1[g]);
                    y = vfmaq_f64(y, b0, n0);
                    y = vfmaq_f64(y, b2, v2[g]);
                    y = vfmaq_f64(y, b3, v3[g]);
                    y = vfmaq_f64(y, b4, v4[g]);
                    if full[g] {
                        vst1q_f64(pd[g], y);
                    } else {
                        let gr = groups[g];
                        if gr.used[0] {
                            *pd[g] = vgetq_lane_f64::<0>(y);
                        }
                        if gr.used[1] {
                            *pd[g].add(1) = vgetq_lane_f64::<1>(y);
                        }
                    }
                    v0[g] = n0;
                    v4[g] = v3[g];
                    v3[g] = v2[g];
                    v2[g] = v1[g];
                    v1[g] = n0;
                    ps[g] = ps[g].add(ch);
                    pd[g] = pd[g].add(ch);
                }
            }
            for g in 0..G {
                let gr = groups[g];
                for l in 0..2 {
                    if !gr.used[l] {
                        continue;
                    }
                    let (s0, s1, s2, s3, s4) = if l == 0 {
                        (
                            vgetq_lane_f64::<0>(v0[g]),
                            vgetq_lane_f64::<0>(v1[g]),
                            vgetq_lane_f64::<0>(v2[g]),
                            vgetq_lane_f64::<0>(v3[g]),
                            vgetq_lane_f64::<0>(v4[g]),
                        )
                    } else {
                        (
                            vgetq_lane_f64::<1>(v0[g]),
                            vgetq_lane_f64::<1>(v1[g]),
                            vgetq_lane_f64::<1>(v2[g]),
                            vgetq_lane_f64::<1>(v3[g]),
                            vgetq_lane_f64::<1>(v4[g]),
                        )
                    };
                    let ci = gr.ci[l];
                    v[ci][0] = s0;
                    v[ci][4] = flush(s4);
                    v[ci][3] = flush(s3);
                    v[ci][2] = flush(s2);
                    v[ci][1] = flush(s1);
                }
            }
        }
    }
}
