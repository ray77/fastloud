// SPDX-License-Identifier: LGPL-2.1-or-later
use std::io::Write;
use std::process::{Command, Stdio};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_pcmdiff"))
}

fn tmp(name: &str, data: &[u8]) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("pcmdiff-test-{}-{name}", std::process::id()));
    std::fs::write(&p, data).unwrap();
    p
}

#[test]
fn stdin_input_and_exit_codes() {
    let data: Vec<u8> = (0..4000u32)
        .flat_map(|i| (i as i16).to_le_bytes())
        .collect();
    let f = tmp("a.pcm", &data);
    let run = |input: &[u8]| {
        let mut c = bin()
            .args([
                "-",
                f.to_str().unwrap(),
                "--format",
                "s16le",
                "--channels",
                "2",
                "--json",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input).unwrap();
        let o = c.wait_with_output().unwrap();
        (
            o.status.code().unwrap(),
            serde_json::from_slice::<serde_json::Value>(&o.stdout).unwrap(),
        )
    };
    let (code, j) = run(&data);
    assert_eq!(code, 0);
    assert_eq!(j["identical"], true);
    let mut d2 = data.clone();
    d2[100] ^= 0x10;
    let (code, j) = run(&d2);
    assert_eq!(code, 1);
    assert_eq!(j["total_differing_samples"], 1);
    std::fs::remove_file(f).unwrap();
}

#[test]
fn usage_error_is_2() {
    let o = bin().args(["x", "y"]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    let o = bin()
        .args([
            "/nonexistent/a",
            "/nonexistent/b",
            "--format",
            "s16le",
            "--channels",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn hash_subcommand() {
    let f = tmp("h.bin", b"abc");
    let o = bin().args(["hash", f.to_str().unwrap()]).output().unwrap();
    let s = String::from_utf8(o.stdout).unwrap();
    assert!(s.contains("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
    assert!(s.contains("bytes:  3"));
    std::fs::remove_file(f).unwrap();
}
