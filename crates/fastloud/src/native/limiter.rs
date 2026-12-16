// SPDX-License-Identifier: LGPL-2.1-or-later
//! Per-sample inner loops of the loudnorm port (af_loudnorm.c): the gain
//! ramp of INNER_FRAME, a pre-filter for the peak search and the output clamp
//! of the true-peak limiter, each as a portable scalar version and (aarch64)
//! a NEON version.
//!
//! Bit-exactness: every value goes through exactly the operations of the C
//! code (IEEE double division, multiply-add ([`Madd`]), multiplication,
//! comparison), in the same order; a NEON lane operation rounds like the
//! scalar one. Only the loop structure differs: the callers hand over
//! segments of the ring buffers that do not wrap, so the loops carry no index
//! checks and run over contiguous memory.

use super::madd::Madd;

/// Whether `|x| > ceiling` holds for any value (never for NaN).
pub fn any_above(v: &[f64], ceiling: f64) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        neon::any_above(v, ceiling)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        any_above_scalar(v, ceiling)
    }
}

pub fn any_above_scalar(v: &[f64], ceiling: f64) -> bool {
    v.iter().fold(false, |a, x| a | (x.abs() > ceiling))
}

/// INNER_FRAME gain of af_loudnorm.c for `dst.len() / ch` frames that are
/// frames `n0, n0 + 1, …` of a chunk of `nb` frames:
/// `dst = src * fma(n / nb, gain_next - gain, gain) * offset`, value by value
/// (`(src * ramp) * offset`).
#[allow(clippy::too_many_arguments)]
pub fn gain_ramp(
    dst: &mut [f64],
    src: &[f64],
    ch: usize,
    n0: usize,
    nb: usize,
    gain: f64,
    gain_next: f64,
    offset: f64,
) {
    assert!(ch > 0 && dst.len().is_multiple_of(ch) && src.len() >= dst.len());
    #[cfg(target_arch = "aarch64")]
    {
        neon::gain_ramp(dst, src, ch, n0, nb, gain, gain_next, offset)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        gain_ramp_scalar(dst, src, ch, n0, nb, gain, gain_next, offset)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn gain_ramp_scalar(
    dst: &mut [f64],
    src: &[f64],
    ch: usize,
    n0: usize,
    nb: usize,
    gain: f64,
    gain_next: f64,
    offset: f64,
) {
    let nbf = nb as f64;
    let d = gain_next - gain;
    for (f, (o, i)) in dst
        .chunks_exact_mut(ch)
        .zip(src.chunks_exact(ch))
        .enumerate()
    {
        let ramp = (((n0 + f) as f64) / nbf).madd(d, gain);
        for (o, &i) in o.iter_mut().zip(i) {
            *o = i * ramp * offset;
        }
    }
}

/// Output loop of `true_peak_limiter` (af_loudnorm.c): `dst = src`, but
/// `ceiling * (src < 0 ? -1 : 1)` where `|src| > ceiling`.
pub fn clamp(dst: &mut [f64], src: &[f64], ceiling: f64) {
    assert!(src.len() >= dst.len());
    #[cfg(target_arch = "aarch64")]
    {
        neon::clamp(dst, src, ceiling)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        clamp_scalar(dst, src, ceiling)
    }
}

pub fn clamp_scalar(dst: &mut [f64], src: &[f64], ceiling: f64) {
    for (o, &v) in dst.iter_mut().zip(src) {
        *o = v;
        if v.abs() > ceiling {
            *o = ceiling * (if v < 0. { -1. } else { 1. });
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use std::arch::aarch64::*;

    pub fn any_above(v: &[f64], ceiling: f64) -> bool {
        let (pairs, rest) = v.as_chunks::<2>();
        // SAFETY: NEON is part of the aarch64 baseline; loads stay in `pairs`.
        let mut hit = unsafe {
            let c = vdupq_n_f64(ceiling);
            let mut m = vdupq_n_u64(0);
            for p in pairs {
                let x = vabsq_f64(vld1q_f64(p.as_ptr()));
                // |x| > ceiling (false for NaN)
                m = vorrq_u64(m, vcgtq_f64(x, c));
            }
            vmaxvq_u32(vreinterpretq_u32_u64(m)) != 0
        };
        for x in rest {
            hit |= x.abs() > ceiling;
        }
        hit
    }

    #[allow(clippy::too_many_arguments)]
    pub fn gain_ramp(
        dst: &mut [f64],
        src: &[f64],
        ch: usize,
        n0: usize,
        nb: usize,
        gain: f64,
        gain_next: f64,
        offset: f64,
    ) {
        let frames = dst.len() / ch;
        let nbf = nb as f64;
        let d = gain_next - gain;
        let pairs = ch / 2;
        // SAFETY: every access is below `frames * ch <= dst.len() <= src.len()`.
        unsafe {
            let vnb = vdupq_n_f64(nbf);
            let vd = vdupq_n_f64(d);
            let vg = vdupq_n_f64(gain);
            let voff = vdupq_n_f64(offset);
            let sp = src.as_ptr();
            let dp = dst.as_mut_ptr();
            let frame = |f: usize, ramp: f64, vr: float64x2_t| {
                let b = f * ch;
                for k in 0..pairs {
                    let x = vld1q_f64(sp.add(b + 2 * k));
                    vst1q_f64(dp.add(b + 2 * k), vmulq_f64(vmulq_f64(x, vr), voff));
                }
                if ch % 2 == 1 {
                    *dp.add(b + ch - 1) = *sp.add(b + ch - 1) * ramp * offset;
                }
            };
            let mut f = 0;
            while f + 2 <= frames {
                // two frames' ramps at once: fma(n / nb, d, gain)
                let n = vcombine_f64(vdup_n_f64((n0 + f) as f64), vdup_n_f64((n0 + f + 1) as f64));
                let r = vfmaq_f64(vg, vdivq_f64(n, vnb), vd);
                frame(f, vgetq_lane_f64::<0>(r), vdupq_laneq_f64::<0>(r));
                frame(f + 1, vgetq_lane_f64::<1>(r), vdupq_laneq_f64::<1>(r));
                f += 2;
            }
            if f < frames {
                let ramp = (((n0 + f) as f64) / nbf).mul_add(d, gain);
                frame(f, ramp, vdupq_n_f64(ramp));
            }
        }
    }

    pub fn clamp(dst: &mut [f64], src: &[f64], ceiling: f64) {
        let n = dst.len();
        let (pairs, _) = dst.as_chunks_mut::<2>();
        // SAFETY: loads and stores stay below `pairs.len() * 2 <= n <= src.len()`.
        unsafe {
            let c = vdupq_n_f64(ceiling);
            let zero = vdupq_n_f64(0.0);
            let one = vdupq_n_f64(1.0);
            let minus = vdupq_n_f64(-1.0);
            let sp = src.as_ptr();
            for (k, p) in pairs.iter_mut().enumerate() {
                let x = vld1q_f64(sp.add(2 * k));
                let over = vcgtq_f64(vabsq_f64(x), c);
                let sign = vbslq_f64(vcltq_f64(x, zero), minus, one);
                vst1q_f64(p.as_mut_ptr(), vbslq_f64(over, vmulq_f64(c, sign), x));
            }
        }
        if n % 2 == 1 {
            let v = src[n - 1];
            dst[n - 1] = v;
            if v.abs() > ceiling {
                dst[n - 1] = ceiling * (if v < 0. { -1. } else { 1. });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values around a ceiling of 0.84 plus the special cases.
    fn values(seed: u64, n: usize) -> Vec<f64> {
        let mut s = seed | 1;
        let special = [
            0.0,
            -0.0,
            0.84,
            -0.84,
            f64::from_bits(0.84f64.to_bits() + 1),
            -f64::from_bits(0.84f64.to_bits() + 1),
            f64::NAN,
            -f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MIN_POSITIVE / 4.0,
            -f64::MIN_POSITIVE / 4.0,
            f64::MAX,
            -f64::MAX,
        ];
        (0..n)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                if s.is_multiple_of(5) {
                    special[(s >> 8) as usize % special.len()]
                } else {
                    ((s >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 2.2 * (1.0 + (i % 3) as f64)
                }
            })
            .collect()
    }

    fn bits(v: &[f64]) -> Vec<u64> {
        v.iter().map(|x| x.to_bits()).collect()
    }

    #[test]
    fn any_above_matches_scalar() {
        for seed in 1..200u64 {
            let v = values(seed, (seed as usize * 7) % 61);
            for ceiling in [0.84, 1.0, 2.5, 0.0, f64::INFINITY] {
                for lo in 0..v.len().min(3) {
                    let s = &v[lo..];
                    assert_eq!(
                        any_above(s, ceiling),
                        any_above_scalar(s, ceiling),
                        "seed {seed}"
                    );
                    // the definition itself
                    assert_eq!(
                        any_above_scalar(s, ceiling),
                        s.iter().any(|x| x.abs() > ceiling)
                    );
                }
            }
        }
        // exactly one value above, at every position
        for len in 1..12 {
            for at in 0..len {
                let mut v = vec![0.5; len];
                v[at] = -0.9;
                assert!(any_above(&v, 0.84));
                v[at] = f64::NAN;
                assert!(!any_above(&v, 0.84));
            }
        }
    }

    #[test]
    fn gain_ramp_matches_scalar() {
        for ch in 1..=8 {
            for seed in 1..40u64 {
                let frames = (seed as usize * 5) % 23;
                let src = values(seed * 31 + ch as u64, frames * ch + 3);
                let nb = 19 + (seed as usize % 4) * 4800;
                let n0 = (seed as usize * 97) % nb;
                for (g, gn, off) in [(1.2, 1.25, 0.9), (0.7, 0.3, 1.0), (1.0, 1.0, 1.7)] {
                    let mut a = vec![0.0; frames * ch];
                    let mut b = vec![0.0; frames * ch];
                    gain_ramp(&mut a, &src, ch, n0, nb, g, gn, off);
                    gain_ramp_scalar(&mut b, &src, ch, n0, nb, g, gn, off);
                    assert_eq!(bits(&a), bits(&b), "ch {ch} seed {seed}");
                    // against the formula as written in loudnorm.rs
                    for f in 0..frames {
                        let ramp = (((n0 + f) as f64) / (nb as f64)).madd(gn - g, g);
                        for c in 0..ch {
                            let want = src[f * ch + c] * ramp * off;
                            assert_eq!(b[f * ch + c].to_bits(), want.to_bits());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn clamp_matches_scalar() {
        for seed in 1..200u64 {
            let n = (seed as usize * 3) % 37;
            let src = values(seed, n + 2);
            for ceiling in [0.84, 1.0, 0.0, 2.5] {
                let mut a = vec![7.0; n];
                let mut b = vec![7.0; n];
                clamp(&mut a, &src, ceiling);
                clamp_scalar(&mut b, &src, ceiling);
                assert_eq!(bits(&a), bits(&b), "seed {seed}");
            }
        }
    }
}
