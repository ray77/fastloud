// SPDX-License-Identifier: LGPL-2.1-or-later
//! The system libm functions the reference C code calls, declared explicitly
//! so neither rustc nor LLVM substitutes its own implementation.
//!
//! Check which functions an FFmpeg object really calls with
//! `nm -m work/ffmpeg/build-n9.0.2/<lib>/<file>.o | grep undefined`: clang
//! rewrites e.g. `pow(10., x)` to `__exp10(x)` for Apple targets (and only
//! there, see [`exp10`]), and the port must call the function the object calls.

mod sys {
    unsafe extern "C" {
        pub fn log10(x: f64) -> f64;
        pub fn exp(x: f64) -> f64;
        pub fn pow(x: f64, y: f64) -> f64;
        pub fn tan(x: f64) -> f64;
        pub fn sin(x: f64) -> f64;
        pub fn cos(x: f64) -> f64;
        #[cfg(target_vendor = "apple")]
        pub fn __exp10(x: f64) -> f64;
    }
}

#[inline]
pub fn log10(x: f64) -> f64 {
    unsafe { sys::log10(x) }
}
#[inline]
pub fn exp(x: f64) -> f64 {
    unsafe { sys::exp(x) }
}
#[inline]
pub fn pow(x: f64, y: f64) -> f64 {
    unsafe { sys::pow(x, y) }
}
#[inline]
pub fn tan(x: f64) -> f64 {
    unsafe { sys::tan(x) }
}
#[inline]
pub fn sin(x: f64) -> f64 {
    unsafe { sys::sin(x) }
}
#[inline]
pub fn cos(x: f64) -> f64 {
    unsafe { sys::cos(x) }
}
/// `pow(10., x)` as the reference object computes it.
///
/// Apple targets: clang rewrites the call to `__exp10(x)`. Elsewhere it keeps
/// `pow(10., x)`: LLVM regards glibc's `exp10` as unreliable (its
/// `TargetLibraryInfo` disables it on Linux), and gcc needs `-ffast-math` for
/// the rewrite. The two differ in the last bit for some arguments; CI checks
/// the symbols of the Linux reference objects.
#[inline]
pub fn exp10(x: f64) -> f64 {
    #[cfg(target_vendor = "apple")]
    unsafe {
        sys::__exp10(x)
    }
    #[cfg(not(target_vendor = "apple"))]
    unsafe {
        sys::pow(10.0, x)
    }
}
