// SPDX-License-Identifier: LGPL-2.1-or-later
//! Generates raw bindings for the FFmpeg libraries FastLoud links against.
//! Libraries are located with pkg-config (set PKG_CONFIG_PATH to use a custom
//! FFmpeg build instead of the system one).
//!
//! `FASTLOUD_FFMPEG_STATIC=<prefix>` links the static FFmpeg installed there
//! (`STATIC=1 scripts/build-ffmpeg.sh`), so that the program needs no FFmpeg
//! where it runs. This also holds for other programs that depend on the crate
//! `fastloud`. Unlike `PKG_CONFIG_ALL_STATIC=1` with `PKG_CONFIG_PATH`, which
//! works too, it leaves the other crates of the program alone and never falls
//! back to another FFmpeg.

use std::env;
use std::path::{Path, PathBuf};

const LIBS: &[(&str, &str)] = &[
    ("libavformat", "63"),
    ("libavcodec", "63"),
    ("libavutil", "61"),
    ("libswresample", "7"),
    ("libavfilter", "12"),
];

/// Makes pkg-config see the static FFmpeg in `prefix` and nothing else.
fn use_static(prefix: &Path) {
    let lib = prefix.join("lib");
    for (name, _) in LIBS {
        let archive = lib.join(format!("{name}.a"));
        assert!(
            archive.exists(),
            "FASTLOUD_FFMPEG_STATIC: {} does not exist (an absolute path to the prefix of a \
             static FFmpeg is needed; STATIC=1 scripts/build-ffmpeg.sh makes one)",
            archive.display()
        );
        // the archives become part of the Rust library: link a rebuilt one
        println!("cargo:rerun-if-changed={}", archive.display());
    }
    // SAFETY: the build script has only this thread.
    unsafe {
        env::remove_var("PKG_CONFIG_PATH");
        env::set_var("PKG_CONFIG_LIBDIR", lib.join("pkgconfig"));
    }
}

fn main() {
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed=FASTLOUD_FFMPEG_STATIC");

    let static_prefix = env::var_os("FASTLOUD_FFMPEG_STATIC").filter(|p| !p.is_empty());
    if let Some(p) = &static_prefix {
        use_static(Path::new(p));
    }

    let mut include_paths = Vec::new();
    for (lib, major) in LIBS {
        let mut config = pkg_config::Config::new();
        config.atleast_version(major);
        if static_prefix.is_some() {
            config.statik(true);
        }
        let l = config
            .probe(lib)
            .unwrap_or_else(|e| panic!("pkg-config could not find {lib} >= {major}: {e}"));
        include_paths.extend(l.include_paths);
        println!(
            "cargo:rustc-env=FASTLOUD_{}_VERSION={}",
            lib.trim_start_matches("lib").to_uppercase(),
            l.version
        );
    }

    let bindings = bindgen::Builder::default()
        .header("wrapper.h")
        .clang_args(include_paths.iter().map(|p| format!("-I{}", p.display())))
        .allowlist_function("(av|avformat|avcodec|avfilter|avio|avutil|swr|swresample)_.*")
        .allowlist_type("(AV|Swr|SWR).*")
        .allowlist_var("(AV[A-Z]*|FF|SWR|LIBAV[A-Z]*|LIBSWR[A-Z]*)_.*")
        .default_enum_style(bindgen::EnumVariation::Consts)
        .prepend_enum_name(false)
        .derive_default(true)
        .layout_tests(false)
        .generate_comments(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("bindgen failed");

    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("bindings.rs");
    bindings
        .write_to_file(out)
        .expect("writing bindings failed");
}
