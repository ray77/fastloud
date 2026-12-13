// SPDX-License-Identifier: LGPL-2.1-or-later
//! Integer helpers of libavutil that swresample and af_aresample rely on:
//! `av_reduce` (libavutil/rational.c:35), `av_rescale_rnd` / `av_rescale`
//! (libavutil/mathematics.c:58-139) and `ROUNDED_DIV` (libavutil/common.h).

/// `AV_NOPTS_VALUE`.
pub const AV_NOPTS_VALUE: i64 = i64::MIN;

/// `av_gcd` (mathematics.c:36): greatest common divisor of two non-negative values.
fn av_gcd(mut a: i64, mut b: i64) -> i64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// `av_reduce` (rational.c:35). Returns `(num, den, exact)`.
///
/// The C code mixes `int64_t` and `uint64_t` in a few expressions; all values
/// that occur here (sample rates, phase counts) stay far from overflow, the
/// wrapping operations only keep the arithmetic identical for pathological input.
pub fn av_reduce(mut num: i64, mut den: i64, max: i64) -> (i64, i64, bool) {
    let (mut a0n, mut a0d) = (0i64, 1i64);
    let (mut a1n, mut a1d) = (1i64, 0i64);
    let sign = (num < 0) ^ (den < 0);
    let gcd = av_gcd(num.wrapping_abs(), den.wrapping_abs());
    if gcd != 0 {
        num = num.wrapping_abs() / gcd;
        den = den.wrapping_abs() / gcd;
    }
    if num <= max && den <= max {
        a1n = num;
        a1d = den;
        den = 0;
    }
    while den != 0 {
        let mut x = (num as u64) / (den as u64);
        let next_den = num.wrapping_sub(den.wrapping_mul(x as i64));
        let a2n = (x as i64).wrapping_mul(a1n).wrapping_add(a0n);
        let a2d = (x as i64).wrapping_mul(a1d).wrapping_add(a0d);
        if a2n > max || a2d > max {
            if a1n != 0 {
                x = ((max - a0n) / a1n) as u64;
            }
            if a1d != 0 {
                x = x.min(((max - a0d) / a1d) as u64);
            }
            let lhs = (den as u64).wrapping_mul(
                2u64.wrapping_mul(x)
                    .wrapping_mul(a1d as u64)
                    .wrapping_add(a0d as u64),
            );
            let rhs = num.wrapping_mul(a1d) as u64;
            if lhs > rhs {
                let n = (x as i64).wrapping_mul(a1n).wrapping_add(a0n);
                let d = (x as i64).wrapping_mul(a1d).wrapping_add(a0d);
                a1n = n;
                a1d = d;
            }
            break;
        }
        a0n = a1n;
        a0d = a1d;
        a1n = a2n;
        a1d = a2d;
        num = den;
        den = next_den;
    }
    (if sign { -a1n } else { a1n }, a1d, den == 0)
}

/// `enum AVRounding` values used here.
pub const AV_ROUND_UP: u32 = 3;
pub const AV_ROUND_NEAR_INF: u32 = 5;

/// `av_rescale_rnd` (mathematics.c:58): `a * b / c` rounded as requested,
/// `i64::MIN` if the result does not fit (all of the C branches compute the
/// exact integer value, so 128-bit arithmetic is equivalent).
pub fn av_rescale_rnd(a: i64, b: i64, c: i64, rnd: u32) -> i64 {
    if c <= 0 || b < 0 || !(rnd <= 5 && rnd != 4) {
        return i64::MIN;
    }
    if a < 0 {
        // -(uint64_t)av_rescale_rnd(-FFMAX(a, -INT64_MAX), b, c, rnd ^ ((rnd >> 1) & 1))
        let r = av_rescale_rnd(-a.max(-i64::MAX), b, c, rnd ^ ((rnd >> 1) & 1));
        return (r as u64).wrapping_neg() as i64;
    }
    let r: i128 = if rnd == AV_ROUND_NEAR_INF {
        (c / 2) as i128
    } else if rnd & 1 != 0 {
        (c - 1) as i128
    } else {
        0
    };
    let v = (a as i128 * b as i128 + r) / c as i128;
    if v > i64::MAX as i128 {
        i64::MIN
    } else {
        v as i64
    }
}

/// `av_rescale` (mathematics.c:134).
pub fn av_rescale(a: i64, b: i64, c: i64) -> i64 {
    av_rescale_rnd(a, b, c, AV_ROUND_NEAR_INF)
}

/// `ROUNDED_DIV(a, b)` for `int64_t` (common.h).
pub fn rounded_div(a: i64, b: i64) -> i64 {
    (if a >= 0 { a + (b >> 1) } else { a - (b >> 1) }) / b
}
