// SPDX-License-Identifier: LGPL-2.1-or-later
//! Writes `crates/fastloud-ffi/src/bindings.rs` from the headers of FFmpeg
//! n9.0.2 (found with pkg-config), so that programs that use FastLoud need
//! neither bindgen nor libclang. One file serves all 64-bit targets: what
//! depends on the platform's C library is left out.
//!
//! ```text
//! cargo run -p bindings [-- [--check] [--out FILE] [CLANG_ARGS...]]
//! ```
//!
//! `--check` compares instead of writing. Other arguments go to clang, e.g.
//! `--target=x86_64-unknown-linux-gnu` to look at another platform.

use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};

/// The libraries of n9.0.2. Generating from others would change the file
/// without anyone asking for it.
const LIBS: &[(&str, &str)] = &[
    ("libavformat", "63.1.102"),
    ("libavcodec", "63.1.102"),
    ("libavutil", "61.1.102"),
    ("libswresample", "7.1.102"),
    ("libavfilter", "12.1.102"),
];

const HEAD: &str = "// SPDX-License-Identifier: LGPL-2.1-or-later
// Generated from the headers of FFmpeg n9.0.2 by `cargo run -p bindings`. Do not edit.
";

fn generate(clang_args: &[String]) -> Result<String> {
    let mut includes = Vec::new();
    for (lib, version) in LIBS {
        let l = pkg_config::Config::new()
            .cargo_metadata(false)
            .env_metadata(false)
            .probe(lib)?;
        ensure!(
            l.version == *version,
            "{lib} {} found, but the bindings are made from {version} (FFmpeg n9.0.2); \
             set PKG_CONFIG_PATH",
            l.version
        );
        includes.extend(l.include_paths);
    }
    let code = bindgen::Builder::default()
        .header(concat!(env!("CARGO_MANIFEST_DIR"), "/wrapper.h"))
        .clang_args(includes.iter().map(|p| format!("-I{}", p.display())))
        .clang_args(clang_args)
        .allowlist_function("(av|avformat|avcodec|avfilter|avio|avutil|swr|swresample)_.*")
        .allowlist_type("(AV|Swr|SWR).*")
        .allowlist_var("(AV[A-Z]*|FF|SWR|LIBAV[A-Z]*|LIBSWR[A-Z]*)_.*")
        // Not the same everywhere: `va_list`, `FILE`, the build's
        // avconfig.h, and `unsigned long` in AVIOContext.
        .blocklist_function("av_vlog|av_log_(default_callback|format_line2?|set_callback)")
        .blocklist_function("av_vbprintf|avio_vprintf|av_hex_dump|av_pkt_dump2")
        .blocklist_var("AV_HAVE_.*")
        .blocklist_type("AVIOContext|va_list|FILE|fpos_t|_iobuf|_IO_.*|__([a-z].*|FILE)")
        .raw_line("#[repr(C)]\npub struct AVIOContext {\n    _opaque: [u8; 0],\n}")
        // `rust-version` of the workspace
        .rust_target(bindgen::RustTarget::stable(90, 0).expect("a known Rust version"))
        .default_enum_style(bindgen::EnumVariation::Consts)
        .prepend_enum_name(false)
        .derive_default(true)
        // compile-time checks that the structs have the size and the
        // offsets the C compiler gave them
        .layout_tests(true)
        .generate_comments(false)
        .disable_header_comment()
        .generate()
        .context("bindgen")?
        .to_string();
    Ok(format!("{HEAD}\n{}", renumber(&code)))
}

/// Numbers the anonymous C enums (`_bindgen_ty_N`) in the order of the file.
/// bindgen also counts those in the system headers, which differ.
fn renumber(code: &str) -> String {
    const NAME: &str = "_bindgen_ty_";
    let mut seen: Vec<&str> = Vec::new();
    let mut parts = code.split(NAME);
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        // `Struct__bindgen_ty_1` counts within its struct
        let anonymous = !out.ends_with('_');
        out.push_str(NAME);
        let digits = part.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
        let (number, rest) = part.split_at(digits);
        if anonymous {
            let i = seen.iter().position(|n| *n == number).unwrap_or_else(|| {
                seen.push(number);
                seen.len() - 1
            });
            out.push_str(&(i + 1).to_string());
        } else {
            out.push_str(number);
        }
        out.push_str(rest);
    }
    out
}

fn main() -> Result<()> {
    let mut check = false;
    let mut out = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/fastloud-ffi/src/bindings.rs"
    ));
    let mut clang = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--check" => check = true,
            "--out" => out = args.next().context("--out needs a file")?.into(),
            _ => clang.push(a),
        }
    }
    let new = generate(&clang)?;
    if !check {
        std::fs::write(&out, new).with_context(|| out.display().to_string())?;
        println!("wrote {}", out.display());
        return Ok(());
    }
    compare(&out, &new)
}

fn compare(file: &Path, new: &str) -> Result<()> {
    let old = std::fs::read_to_string(file).with_context(|| file.display().to_string())?;
    if let Some((n, (a, b))) = old
        .lines()
        .zip(new.lines())
        .enumerate()
        .find(|(_, (a, b))| a != b)
    {
        bail!(
            "{} is out of date, first at line {}:\n- {a}\n+ {b}",
            file.display(),
            n + 1
        );
    }
    ensure!(
        old == new,
        "{} is out of date: other length",
        file.display()
    );
    println!("{} is up to date", file.display());
    Ok(())
}
