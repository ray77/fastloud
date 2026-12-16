// SPDX-License-Identifier: LGPL-2.1-or-later
//! `a * b + c` as the reference compiler evaluates it (docs/decisions.md D9, D20).

/// Multiply-add of the compiled C code: clang contracts `a * b + c` within an
/// expression into one fused operation where the target has one in its
/// baseline (arm64: `fmadd`, one rounding). The x86_64 baseline has none, so
/// there product and sum are rounded separately.
///
/// Only for C code. Kernels written in assembly or with intrinsics fuse (or
/// not) as their source says and spell that out (`mul_add`, `vfmaq_f64`, ...).
pub trait Madd: Sized {
    fn madd(self, b: Self, c: Self) -> Self;
}

macro_rules! impl_madd {
    ($($t:ty),*) => {$(
        impl Madd for $t {
            #[inline(always)]
            fn madd(self, b: Self, c: Self) -> Self {
                #[cfg(target_arch = "x86_64")]
                {
                    self * b + c
                }
                #[cfg(not(target_arch = "x86_64"))]
                {
                    self.mul_add(b, c)
                }
            }
        }
    )*};
}
impl_madd!(f32, f64);

#[cfg(test)]
mod tests {
    use super::Madd;

    /// The product needs more bits than the type has, so that one and two
    /// roundings differ.
    #[test]
    fn rounds_like_the_reference_compiler() {
        let x = std::hint::black_box(1.0 + f64::EPSILON);
        let fused = f64::EPSILON * f64::EPSILON;
        let want = if cfg!(target_arch = "x86_64") {
            0.0
        } else {
            fused
        };
        assert_eq!(x.madd(x, -(1.0 + 2.0 * f64::EPSILON)), want);

        let x = std::hint::black_box(1.0 + f32::EPSILON);
        let fused = f32::EPSILON * f32::EPSILON;
        let want = if cfg!(target_arch = "x86_64") {
            0.0
        } else {
            fused
        };
        assert_eq!(x.madd(x, -(1.0 + 2.0 * f32::EPSILON)), want);
    }
}
