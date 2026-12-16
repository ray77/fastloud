// SPDX-License-Identifier: LGPL-2.1-or-later
//! Links the FFmpeg libraries. They are located with pkg-config (set
//! PKG_CONFIG_PATH to use a custom FFmpeg build instead of the system one).
//!
//! `FASTLOUD_FFMPEG_STATIC=<prefix>` links the static FFmpeg installed there
//! (`STATIC=1 scripts/build-ffmpeg.sh`), so that the program needs no FFmpeg
//! where it runs. This also holds for other programs that depend on the crate
//! `fastloud`. Unlike `PKG_CONFIG_ALL_STATIC=1` with `PKG_CONFIG_PATH`, which
//! works too, it leaves the other crates of the program alone and never falls
//! back to another FFmpeg. For Windows targets this way needs no pkg-config.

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

/// Checks that `prefix` holds a static FFmpeg.
fn check_static(prefix: &Path) {
    let lib = prefix.join("lib");
    for (name, ..) in LIBS {
        let mut archive = lib.join(format!("{name}.a"));
        let msvc = lib.join(format!("{}.lib", name.trim_start_matches("lib")));
        if msvc.exists() {
            archive = msvc;
        }
        assert!(
            archive.exists(),
            "FASTLOUD_FFMPEG_STATIC: {} does not exist (an absolute path to the prefix of a \
             static FFmpeg is needed; STATIC=1 scripts/build-ffmpeg.sh makes one)",
            archive.display()
        );
        // the archives become part of the Rust library: link a rebuilt one
        println!("cargo:rerun-if-changed={}", archive.display());
    }
}

/// Finds the libraries with pkg-config, a static FFmpeg only in its prefix.
fn link_pkg_config(static_prefix: Option<&Path>) {
    if let Some(prefix) = static_prefix {
        // SAFETY: the build script has only this thread.
        unsafe {
            env::remove_var("PKG_CONFIG_PATH");
            env::set_var("PKG_CONFIG_LIBDIR", prefix.join("lib/pkgconfig"));
        }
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
        set_version(lib, &l.version);
    }
}

/// Links the static FFmpeg in `prefix` for a Windows target. The `.pc` files
/// are read directly, because hardly any Windows machine has pkg-config.
/// What is not in the prefix is part of Windows or of the toolchain.
fn link_windows_static(prefix: &Path) {
    let lib = prefix.join("lib");
    println!("cargo:rustc-link-search=native={}", lib.display());
    let msvc = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc");
    let mut linked: Vec<String> = Vec::new();
    for name in LIBS.iter().map(|(l, ..)| *l).chain(["libswscale"]) {
        let pc = lib.join(format!("pkgconfig/{name}.pc"));
        let text = std::fs::read_to_string(&pc)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", pc.display()));
        let field = |key: &str| text.lines().find_map(|l| l.strip_prefix(key));
        let version = field("Version:").unwrap_or_default().trim();
        if let Some((_, from, until)) = LIBS.iter().find(|(l, ..)| *l == name) {
            assert!(
                (numbers(from)..numbers(until)).contains(&numbers(version)),
                "FastLoud needs FFmpeg 9.x ({name} >= {from}, < {until}), {} is {version}",
                pc.display()
            );
            set_version(name, version);
        }
        let flags = [field("Libs:"), field("Libs.private:")];
        for flag in flags.into_iter().flatten().flat_map(str::split_whitespace) {
            // search paths (`-L…`, `-libpath:…`): everything is in the prefix
            let name = flag.strip_prefix("-l").or(flag.strip_suffix(".lib"));
            let Some(l) = name.filter(|_| !flag.starts_with("-libpath:")) else {
                continue;
            };
            if linked.iter().any(|x| x == l) || msvc && l == "m" {
                continue;
            }
            linked.push(l.to_string());
            let in_prefix = [format!("lib{l}.a"), format!("{l}.lib")]
                .iter()
                .any(|f| lib.join(f).exists());
            let kind = if in_prefix { "static" } else { "dylib" };
            println!("cargo:rustc-link-lib={kind}={l}");
        }
    }
}

/// "63.1.102" as numbers, so that 63.10 is more than 63.9.
fn numbers(version: &str) -> Vec<u32> {
    version.split('.').map(|n| n.parse().unwrap_or(0)).collect()
}

fn set_version(lib: &str, version: &str) {
    println!(
        "cargo:rustc-env=FASTLOUD_{}_VERSION={version}",
        lib.trim_start_matches("lib").to_uppercase()
    );
}

fn main() {
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed=FASTLOUD_FFMPEG_STATIC");

    let static_prefix = env::var_os("FASTLOUD_FFMPEG_STATIC").filter(|p| !p.is_empty());
    let static_prefix = static_prefix.as_deref().map(Path::new);
    if let Some(p) = static_prefix {
        check_static(p);
    }
    match static_prefix {
        Some(p) if env::var_os("CARGO_CFG_WINDOWS").is_some() => link_windows_static(p),
        p => link_pkg_config(p),
    }
}
