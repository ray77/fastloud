// SPDX-License-Identifier: LGPL-2.1-or-later
//! Links FFmpeg's compiled `libavfilter/ebur128.o` from the reference build
//! made by `scripts/build-ffmpeg.sh` (same compiler and flags as Homebrew,
//! see docs/decisions.md D9). Those functions are internal to libavfilter
//! (not exported by the dylib), so the object file is the only way to call
//! the exact reference code piece by piece.
//!
//! Build dir: `$FASTLOUD_FFMPEG_BUILD` or `<workspace>/work/ffmpeg/build-n9.0.2`;
//! libraries:  `$FASTLOUD_FFMPEG_PREFIX` or `<workspace>/work/ffmpeg/n9.0.2`.
//! If they are missing the build fails, so that differential tests can never
//! pass silently without comparing anything. Set `FASTLOUD_NO_ORACLE=1` to
//! build without the oracle (`AVAILABLE == false`; the differential tests
//! then skip themselves).

use std::path::PathBuf;

fn main() {
    let ws = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let build = std::env::var_os("FASTLOUD_FFMPEG_BUILD")
        .map(PathBuf::from)
        .unwrap_or_else(|| ws.join("work/ffmpeg/build-n9.0.2"));
    let prefix = std::env::var_os("FASTLOUD_FFMPEG_PREFIX")
        .map(PathBuf::from)
        .unwrap_or_else(|| ws.join("work/ffmpeg/n9.0.2"));
    println!("cargo:rerun-if-env-changed=FASTLOUD_FFMPEG_BUILD");
    println!("cargo:rerun-if-env-changed=FASTLOUD_FFMPEG_PREFIX");
    println!("cargo:rerun-if-env-changed=FASTLOUD_NO_ORACLE");
    println!("cargo::rustc-check-cfg=cfg(cref)");

    let objs = ["libavfilter/ebur128.o"];
    let paths: Vec<PathBuf> = objs.iter().map(|o| build.join(o)).collect();
    for p in &paths {
        println!("cargo:rerun-if-changed={}", p.display());
    }
    let libdir = prefix.join("lib");
    // On Windows FFmpeg is static and libavutil comes with `fastloud-ffi`.
    let windows = std::env::var_os("CARGO_CFG_WINDOWS").is_some();
    let avutil_found =
        windows || libdir.join("libavutil.dylib").exists() || libdir.join("libavutil.so").exists();
    if !paths.iter().all(|p| p.exists()) || !avutil_found {
        let msg = format!(
            "fastloud-cref: FFmpeg reference build not found (objects in {}, libraries in {}). \
             Run scripts/build-ffmpeg.sh, or set FASTLOUD_FFMPEG_BUILD/FASTLOUD_FFMPEG_PREFIX \
             (needed in git worktrees), or FASTLOUD_NO_ORACLE=1 to build without the oracle",
            build.display(),
            libdir.display()
        );
        if std::env::var_os("FASTLOUD_NO_ORACLE").is_some_and(|v| v != "0") {
            println!("cargo:warning={msg}; oracle disabled, differential tests skip");
            return;
        }
        panic!("{msg}");
    }
    let mut lib = cc::Build::new();
    for p in &paths {
        lib.object(p);
    }
    lib.compile("fastloud_cref_objs");
    if !windows {
        println!("cargo:rustc-link-search=native={}", libdir.display());
        println!("cargo:rustc-link-lib=dylib=avutil");
    }
    println!("cargo:rustc-cfg=cref");
}
