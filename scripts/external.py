#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""external — build and run the example of docs/library.md as a program of its own,
like somebody who uses the crate `fastloud` in another project.

The program lives outside of the workspace and has its own Cargo.lock, so Cargo
picks the newest fitting versions of all dependencies. Checks:
  * it builds without bindgen and without libclang,
  * `--git`: Cargo does not fetch the FFmpeg submodule,
  * it normalizes a generated WAV file to the target loudness,
  * cancelling leaves no files behind,
  * `--static`: it links no FFmpeg library and nothing from Homebrew; on Windows
    it runs with nothing but System32 on the PATH.

Usage:
  scripts/external.py [--git] [--static PREFIX] [--keep]
Python 3 standard library only.
"""

import argparse
import json
import math
import os
import re
import struct
import subprocess
import sys
import tempfile
import wave
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGET_I = -16.0  # what the example asks for
WINDOWS = sys.platform == "win32"


def run(cmd, **kw):
    return subprocess.run([str(c) for c in cmd], text=True, encoding="utf-8", **kw)


def fail(msg):
    sys.exit(f"FAIL: {msg}")


def example():
    """The complete program of the guide."""
    guide = (ROOT / "docs" / "library.md").read_text(encoding="utf-8")
    blocks = [b for b in re.findall(r"^```rust[^\n]*\n(.*?)^```", guide, re.S | re.M) if "fn main()" in b]
    if len(blocks) != 1:
        fail(f"docs/library.md has {len(blocks)} complete programs, expected 1")
    return blocks[0]


def dependency(git):
    if not git:
        return f'path = "{(ROOT / "crates" / "fastloud").as_posix()}"'
    rev = run(["git", "-C", ROOT, "rev-parse", "HEAD"], check=True, capture_output=True).stdout.strip()
    return f'git = "{ROOT.as_uri()}", rev = "{rev}"'


def tone(path, seconds):
    """Stereo, 48 kHz, 16 bit, louder and quieter in turns."""
    rate = 48000
    frames = bytearray()
    for n in range(int(seconds * rate)):
        t = n / rate
        v = 0.05 * (1.2 + math.sin(0.8 * math.pi * t)) * math.sin(2 * math.pi * 440 * t)
        frames += struct.pack("<hh", *(2 * [round(v * 32767)]))
    with wave.open(str(path), "wb") as w:
        w.setnchannels(2)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(frames)


def check_packages(app, env, git):
    meta = run(["cargo", "metadata", "--format-version", "1"], cwd=app, env=env, check=True, capture_output=True)
    packages = {p["name"]: p for p in json.loads(meta.stdout)["packages"]}
    bad = {"bindgen", "clang-sys"} & packages.keys()
    if bad:
        fail(f"the program needs {', '.join(sorted(bad))}")
    if git:
        checkout = Path(packages["fastloud"]["manifest_path"]).parents[2]
        if checkout == ROOT or not (checkout / "Cargo.toml").exists():
            fail(f"unexpected checkout {checkout}")
        ffmpeg = checkout / "third_party" / "FFmpeg"
        if ffmpeg.exists() and any(ffmpeg.iterdir()):
            fail("Cargo fetched the FFmpeg submodule")
        print("ok    Cargo skipped the FFmpeg submodule")
    print(f"ok    {len(packages)} packages, no bindgen")


def check_static(exe):
    tool = ["otool", "-L"] if sys.platform == "darwin" else ["ldd"]
    out = run(tool + [exe], check=True, capture_output=True).stdout
    libs = [line.split()[0] for line in out.splitlines()[sys.platform == "darwin":] if line.strip()]
    names = re.compile(r"lib(av(format|codec|util|filter)|swresample|opus)\b")
    bad = [x for x in libs if names.search(x)]
    if sys.platform == "darwin":
        bad += [x for x in libs if not x.startswith(("/usr/lib/", "/System/")) and x not in bad]
    if bad:
        fail("linked dynamically: " + ", ".join(bad))
    print(f"ok    {len(libs)} shared libraries, all from the system")


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--git", action="store_true", help="git dependency on the commit checked out here, instead of a path")
    ap.add_argument("--static", type=Path, metavar="PREFIX", help="set FASTLOUD_FFMPEG_STATIC to this static FFmpeg")
    ap.add_argument("--keep", action="store_true", help="keep the program and say where it is")
    a = ap.parse_args()

    tmp = tempfile.TemporaryDirectory(prefix="fastloud-external-", delete=not a.keep)
    app = Path(tmp.name)
    if a.keep:
        print(f"program: {app}")
    (app / "src").mkdir()
    (app / "src" / "main.rs").write_text(example(), encoding="utf-8")
    (app / "Cargo.toml").write_text(
        '[package]\nname = "external"\nversion = "0.1.0"\nedition = "2024"\n\n'
        f"[dependencies]\nfastloud = {{ {dependency(a.git)} }}\n\n"
        '[profile.dev.package."*"]\nopt-level = 3\n',
        encoding="utf-8",
    )
    # not from the surroundings: libclang must not be needed, artifacts stay here
    env = {k: v for k, v in os.environ.items() if k not in ("CARGO_TARGET_DIR", "FASTLOUD_FFMPEG_STATIC")}
    env["LIBCLANG_PATH"] = str(app / "no-libclang")
    if a.static:
        (app / ".cargo").mkdir()
        (app / ".cargo" / "config.toml").write_text(
            f"[env]\nFASTLOUD_FFMPEG_STATIC = {json.dumps(str(a.static.resolve()))}\n",
            encoding="utf-8",
        )

    if run(["cargo", "build"], cwd=app, env=env).returncode:
        fail("the program does not build")
    check_packages(app, env, a.git)
    exe = app / "target" / "debug" / ("external.exe" if WINDOWS else "external")
    if a.static and WINDOWS:
        # a DLL of FFmpeg or of its libraries would now be missing
        env["PATH"] = str(Path(os.environ["SystemRoot"]) / "System32")
    elif a.static:
        check_static(exe)

    files = app / "files"
    files.mkdir()
    source, output = files / "in.wav", files / "out.wav"
    tone(source, 20)
    r = run([exe, source, output], stdin=subprocess.DEVNULL, capture_output=True, env=env)
    m = re.search(r"-> (-?[\d.]+) LUFS", r.stdout)
    if r.returncode or not m or not output.exists():
        fail(f"normalizing: exit code {r.returncode}\n{r.stdout}{r.stderr}")
    if abs(float(m[1]) - TARGET_I) > 0.5:
        fail(f"{m[1]} LUFS instead of {TARGET_I}")
    if "100.0 % done" not in r.stdout:
        fail(f"no report at 100 %\n{r.stdout}")
    print(f"ok    normalized to {m[1]} LUFS" + (", without FFmpeg on the PATH" if a.static and WINDOWS else ""))

    output.unlink()
    tone(source, 300)
    r = run([exe, source, output], input="\n", capture_output=True, env=env)
    if r.returncode or "cancelled" not in r.stdout:
        fail(f"cancelling: exit code {r.returncode}\n{r.stdout}{r.stderr}")
    left = sorted(p.name for p in files.iterdir())
    if left != ["in.wav"]:
        fail(f"files after cancelling: {left}")
    print("ok    cancelled, no files left")
    print("PASS")


if __name__ == "__main__":
    main()
