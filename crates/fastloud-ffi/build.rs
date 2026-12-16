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
//! back to another FFmpeg. For Windows targets this way needs no pkg-config.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};

const LIBS: &[(&str, &str)] = &[
    ("libavformat", "63"),
    ("libavcodec", "63"),
    ("libavutil", "61"),
    ("libswresample", "7"),
    ("libavfilter", "12"),
];

/// Checks that `prefix` holds a static FFmpeg.
fn check_static(prefix: &Path) {
    let lib = prefix.join("lib");
    for (name, _) in LIBS {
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
/// Returns the include paths.
fn link_pkg_config(static_prefix: Option<&Path>) -> Vec<PathBuf> {
    if let Some(prefix) = static_prefix {
        // SAFETY: the build script has only this thread.
        unsafe {
            env::remove_var("PKG_CONFIG_PATH");
            env::set_var("PKG_CONFIG_LIBDIR", prefix.join("lib/pkgconfig"));
        }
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
        set_version(lib, &l.version);
    }
    include_paths
}

/// Links the static FFmpeg in `prefix` for a Windows target. The `.pc` files
/// are read directly, because hardly any Windows machine has pkg-config.
/// What is not in the prefix is part of Windows or of the toolchain.
fn link_windows_static(prefix: &Path) -> Vec<PathBuf> {
    let lib = prefix.join("lib");
    println!("cargo:rustc-link-search=native={}", lib.display());
    let msvc = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc");
    let mut linked: Vec<String> = Vec::new();
    for name in LIBS.iter().map(|(l, _)| *l).chain(["libswscale"]) {
        let pc = lib.join(format!("pkgconfig/{name}.pc"));
        let text = std::fs::read_to_string(&pc)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", pc.display()));
        let field = |key: &str| text.lines().find_map(|l| l.strip_prefix(key));
        let version = field("Version:").unwrap_or_default().trim();
        if let Some((_, major)) = LIBS.iter().find(|(l, _)| *l == name) {
            let found: u32 = version.split('.').next().unwrap().parse().unwrap_or(0);
            assert!(
                found >= major.parse().unwrap(),
                "{name} >= {major} is needed, {} is {version}",
                pc.display()
            );
            set_version(name, version);
        }
        let flags = [field("Libs:"), field("Libs.private:")];
        for flag in flags.into_iter().flatten().flat_map(str::split_whitespace) {
            let Some(l) = flag.strip_prefix("-l").or(flag.strip_suffix(".lib")) else {
                continue; // search paths: everything is in the prefix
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
    vec![prefix.join("include")]
}

fn set_version(lib: &str, version: &str) {
    println!(
        "cargo:rustc-env=FASTLOUD_{}_VERSION={version}",
        lib.trim_start_matches("lib").to_uppercase()
    );
}

/// Gives C enums the same type on every platform. An enum without negative
/// values is `unsigned int` to clang, except for MSVC targets, where it is
/// `int` like all others. Code written on one platform would not compile on
/// the other; to the calling convention the two are the same.
fn unsigned_enums(code: &str) -> String {
    let tight = |s: &str| -> String { s.split_whitespace().collect() };
    // `pub const VALUE: Enum = -1;` => Enum has a negative value
    let mut negative: HashMap<String, bool> = HashMap::new();
    for stmt in code.split(';').map(tight) {
        if let Some((_, c)) = stmt.rsplit_once("pubconst")
            && let Some((ty, value)) = c.split_once(':').and_then(|(_, r)| r.split_once('='))
        {
            *negative.entry(ty.to_string()).or_default() |= value.starts_with('-');
        }
    }
    let mut out = String::with_capacity(code.len());
    for stmt in code.split_inclusive(';') {
        let t = tight(stmt);
        let ty = t
            .rsplit_once("pubtype")
            .and_then(|(_, d)| d.strip_suffix("=::std::os::raw::c_int;"));
        match ty.and_then(|ty| negative.get(ty)) {
            Some(false) => {
                let (head, tail) = stmt.rsplit_once("c_int").unwrap();
                out.extend([head, "c_uint", tail]);
            }
            _ => out.push_str(stmt),
        }
    }
    out
}

fn main() {
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed=FASTLOUD_FFMPEG_STATIC");

    let static_prefix = env::var_os("FASTLOUD_FFMPEG_STATIC").filter(|p| !p.is_empty());
    let static_prefix = static_prefix.as_deref().map(Path::new);
    if let Some(p) = static_prefix {
        check_static(p);
    }
    let include_paths = match static_prefix {
        Some(p) if env::var_os("CARGO_CFG_WINDOWS").is_some() => link_windows_static(p),
        p => link_pkg_config(p),
    };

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
    std::fs::write(out, unsigned_enums(&bindings.to_string())).expect("writing bindings failed");
}
