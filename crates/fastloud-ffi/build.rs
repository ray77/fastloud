// SPDX-License-Identifier: LGPL-2.1-or-later
//! Links the FFmpeg libraries. They are located with pkg-config (set
//! PKG_CONFIG_PATH to use a custom FFmpeg build instead of the system one).
//!
//! `FASTLOUD_FFMPEG_STATIC=<prefix>` links the static FFmpeg installed there
//! (`STATIC=1 scripts/build-ffmpeg.sh`), so that the program needs no FFmpeg
//! where it runs. This also holds for other programs that depend on the crate
//! `fastloud`. Unlike `PKG_CONFIG_ALL_STATIC=1` with `PKG_CONFIG_PATH`, which
//! works too, it leaves the other crates of the program alone and never falls
//! back to another FFmpeg.

use std::env;
use std::path::Path;

/// Library, oldest version, first version that does not fit. `src/bindings.rs`
/// is made from FFmpeg 9.0.2. Within a major version FFmpeg only adds to its
/// structs, so the bindings also fit later 9.x releases, but no other major.
const LIBS: &[(&str, &str, &str)] = &[
    ("libavformat", "63.1", "64"),
    ("libavcodec", "63.1", "64"),
    ("libavutil", "61.1", "62"),
    ("libswresample", "7.1", "8"),
    ("libavfilter", "12.1", "13"),
];

/// Makes pkg-config see the static FFmpeg in `prefix` and nothing else.
fn use_static(prefix: &Path) {
    let lib = prefix.join("lib");
    for (name, ..) in LIBS {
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
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed=FASTLOUD_FFMPEG_STATIC");

    let static_prefix = env::var_os("FASTLOUD_FFMPEG_STATIC").filter(|p| !p.is_empty());
    if let Some(p) = &static_prefix {
        use_static(Path::new(p));
    }

    for (lib, from, until) in LIBS {
        let mut config = pkg_config::Config::new();
        config.range_version(*from..*until);
        if static_prefix.is_some() {
            config.statik(true);
        }
        let l = config.probe(lib).unwrap_or_else(|e| {
            panic!(
                "FastLoud needs FFmpeg 9.x ({lib} >= {from}, < {until}) and pkg-config to find it. \
                 Set PKG_CONFIG_PATH, or FASTLOUD_FFMPEG_STATIC for a static FFmpeg; \
                 see docs/library.md.\n{e}"
            )
        });
        println!(
            "cargo:rustc-env=FASTLOUD_{}_VERSION={}",
            lib.trim_start_matches("lib").to_uppercase(),
            l.version
        );
    }
}
