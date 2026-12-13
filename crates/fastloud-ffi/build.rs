// SPDX-License-Identifier: LGPL-2.1-or-later
//! Generates raw bindings for the FFmpeg libraries FastLoud links against.
//! Libraries are located with pkg-config (set PKG_CONFIG_PATH to use a custom
//! FFmpeg build instead of the system one).

use std::{env, path::PathBuf};

const LIBS: &[(&str, &str)] = &[
    ("libavformat", "63"),
    ("libavcodec", "63"),
    ("libavutil", "61"),
    ("libswresample", "7"),
    ("libavfilter", "12"),
];

fn main() {
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");

    let mut include_paths = Vec::new();
    for (lib, major) in LIBS {
        let l = pkg_config::Config::new()
            .atleast_version(major)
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
