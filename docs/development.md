# FastLoud – Development

Project goal and requirements: [`../Readme.md`](../Readme.md). Decisions: [`decisions.md`](decisions.md).
Measurements: [`measurements.md`](measurements.md). CLI reference analysis: [`ffmpeg-cli-audio-path.md`](ffmpeg-cli-audio-path.md).

## State

| Stage (Readme §10) | Status |
|---|---|
| 1. Basic program with original loudnorm | **done** – reference backend via libavfilter; verified bit-identical to the CLI (whole film, 3 excerpts, 39 synthetic cases) |
| 2. Reference tests and benchmark tools | **done** – `scripts/ffref.py`, `scripts/synth.py`, `pcmdiff`, `fastloud benchmark`, `scripts/bench.py`, `scripts/profile.py`, `scripts/build-ffmpeg.sh` |
| 3. Bottleneck analysis | **done** – profile with symbols (M5), computation model `docs/loudnorm-algorithm.md`, research `docs/prior-art.md`, plan `docs/optimization-plan.md` |
| 4. Own bit-identical engine | **done** – `--backend native` (D11): Rust ports of ebur128, loudnorm (+ libavfilter framing) and aresample/swresample; 78 differential tests against the C code; ffref identical on 3 excerpts (dynamic, linear, 1 pass), all 39 synthetic cases and all three whole films (M6) |
| 5. Optimizations | **first round done** – NEON resampler, ebur128 with channel lanes and 3-s prefix cache, thread pipeline with `r128_out` worker; bit-identical on excerpts, suite and whole films; chain 7.3× faster than `reference`, e2e 5.5–6.9× faster than the FFmpeg CLI (M7). `auto` = `native` (D11). Then `r128_in` as its own stage (A1) and pass-2 replay of the input measurement (D12): chain 9.8× faster than `reference`, e2e 6.9–10.6× faster than the FFmpeg CLI (M8). Copies and buffer switches reduced (B1): chain 10.7–11.5× faster than `reference`, e2e 7.5–11.5× faster than the FFmpeg CLI (M9). Track by track as default (D13, M10). Delayed, interleaved window queries (A1b), running 400-ms chains, queue by samples and hold-back in the muxer (D15): chain 15.8–16.0× faster than `reference`, e2e 7.9–13.6× faster than the FFmpeg CLI at 4.1–4.3× less CPU time (M11). Gain ramp, peak prefilter and limiter clamp with NEON (#7): loudnorm stage 1.45–1.51× faster, e2e −16–17% CPU time (M12). Up-resampler on two threads in the analysis (#6, D16): e2e −4–5% wall time at +5% CPU time (M13) |
| 7. GPU | **examined** – feasibility test measured (M11): no GPU part in the default path (D14); probe as feature `gpu-probe` (macOS) |
| 6., 8.–10. | open – remaining SIMD work, backend selection, builds, docs |

## Prerequisites

* Rust ≥ 1.90 (tested 1.99.1)
* FFmpeg 9.0.x with shared libraries and pkg-config (macOS: `brew install ffmpeg pkg-config`)
* libclang for bindgen (macOS: Command Line Tools)
* Python 3 for the scripts (standard library only)

```bash
git clone --recurse-submodules https://github.com/ray77/fastloud.git
cargo build --release
```

Own FFmpeg instead of system FFmpeg: `PKG_CONFIG_PATH=/path/to/ffmpeg/lib/pkgconfig cargo build --release`.

## Self-contained build (macOS arm64)

By default `fastloud` loads FFmpeg's shared libraries from where they were at build time, e.g. from Homebrew.
A program that also runs on a Mac without them contains a static FFmpeg instead (D22):

```bash
STATIC=1 scripts/build-ffmpeg.sh      # about 2.5 minutes; installs to work/ffmpeg/n9.0.2-static
FASTLOUD_FFMPEG_STATIC="$PWD/work/ffmpeg/n9.0.2-static" cargo build --release
otool -L target/release/fastloud      # only /usr/lib and /System
target/release/fastloud devices       # "FFmpeg license: LGPL version 2.1 or later"
```

* This FFmpeg is the pinned source, built with the same compiler settings as the reference (clang, `-Os`, D9), plus
  zlib, bzip2 (both part of macOS) and libopus, and without any GPL part. The output is the same as with the
  shared libraries, with one exception: encoders from other external libraries are missing. That concerns
  **MP3** tracks: without LAME they are written as AC3 at 640 kbit/s (the fallback of D17, with a warning), while
  Homebrew's FFmpeg keeps them MP3. Network protocols are missing, too.
* Needed for building only: the submodule `third_party/FFmpeg`, opus with `libopus.a` (Homebrew's `opus` has it) and
  pkg-config.
* `FASTLOUD_FFMPEG_STATIC` is an absolute path. Unset it, and the next build is the normal one again.
  `PKG_CONFIG_ALL_STATIC=1` with `PKG_CONFIG_PATH` on the static FFmpeg works as well, but applies to every crate
  in the build that uses pkg-config, and with another FFmpeg on the path it fails when linking.
* **Oldest macOS:** FFmpeg is built for macOS 11.0 (`MACOSX_DEPLOYMENT_TARGET`), as Rust does by default.
  `libopus.a` is taken from the installed package, and Homebrew builds that for the macOS it is installed on.
  The linker warns "was built for newer 'macOS' version", and the program is only safe to use from that version on,
  although its header says 11.0. For older systems build opus yourself with the same
  `MACOSX_DEPLOYMENT_TARGET` and pass its prefix as `OPUS_PREFIX`.
* The scripts in [Validation](#validation) take the static program with `--fastloud PATH`; they still need an `ffmpeg` with
  libopus on the `PATH` to compare with. `cargo test` runs with the switch, too.
* Not covered: Intel Macs, Linux, Windows, code signing and notarization.

### What a release has to contain

Facts for the user to check, not legal advice. FastLoud and this FFmpeg are under the LGPL 2.1 or later; the engine is in
part a port of FFmpeg code, so FastLoud's own licence cannot simply be changed for a program that uses it.

With every binary:

| Item | Where it comes from |
|---|---|
| Notice that the program uses FastLoud and FFmpeg, both under the LGPL 2.1 or later, and that FastLoud modifies FFmpeg code (port to Rust); if the program shows copyright notices while running, FFmpeg's and FastLoud's belong there too | to be written |
| Text of the LGPL 2.1 | `LICENSE`, `third_party/FFmpeg/COPYING.LGPLv2.1` |
| Copyright notice and licence of opus (BSD, 3 clauses) | `COPYING` of the opus package |
| MIT notice of libebur128 (Jan Kokemüller) | head of `third_party/FFmpeg/libavfilter/ebur128.c` |
| Credit to the Independent JPEG Group: FFmpeg contains files from libjpeg, which asks for it when only executables are distributed | `third_party/FFmpeg/LICENSE.md`, head of `libavcodec/jrevdct.c` |
| Licences of the Rust crates and the Rust standard library (all MIT, Apache 2.0 or similar) | `cargo tree -e normal -f '{p} {l}'`; tools such as `cargo-about` collect the texts |
| The complete source that belongs to the binary: FastLoud at the released commit, FFmpeg n9.0.2, and `scripts/build-ffmpeg.sh` with the configure options; next to the download or, under the terms of the LGPL, as a written offer | this repository with its submodule; a link to FFmpeg's site alone is not enough, host the source yourself |

A program that is itself under the LGPL or GPL with published source needs nothing more. For a **closed-source program**,
e.g. a GUI, section 6 of the LGPL 2.1 adds two things:

* Its licence terms must allow users to modify the program for their own use and to reverse engineer it for
  debugging such modifications.
* Users must be able to replace the LGPL parts (FFmpeg *and* FastLoud) with a modified version. The ways to get there:

| Way | What it means |
|---|---|
| Start `fastloud` as a separate program | The simplest separation: ship the self-contained CLI inside the app bundle and follow it with `--progress json`. Users can replace that file. The items above are still needed for the CLI |
| Link everything statically | Also publish the program's own object files and the linker command, so that users can link it again: `cargo rustc --release -- -C save-temps --print link-args` yields both. Rust has no stable ABI, so this only works with the same compiler version and an unchanged interface of `fastloud`. Relinking this way has not been tried |
| FFmpeg as shared libraries in the app bundle | Needs an LGPL build: Homebrew's FFmpeg is under the GPL 3 (`fastloud devices` shows it), which does not fit a closed-source program. Covers FFmpeg only: the crate `fastloud` is linked statically into a Rust program in any case |

Not decided by the list: code signing can get in the way of replacing a part, and app stores have terms of
their own. Patents on codecs (e.g. AC3, E-AC3, AAC) are a separate subject that depends on the country.

Binaries contain paths of the machine they were built on, including the user name: from FFmpeg's `--prefix` and
from Rust's messages. Check with `strings -a target/release/fastloud | grep /Users/`, and build releases under a
neutral path or on a CI runner.

## Layout

```
crates/fastloud-ffi   bindgen bindings to libavformat/-codec/-util/-filter/swresample
crates/fastloud       library: pipeline, backends (chain.rs), mux, probe, progress, cancelling, benchmark
  examples/           gui_worker.rs: how a GUI runs the library
  src/native/         own engine: ebur128, loudnorm (+ libavfilter framing), resample (aresample/swresample)
crates/fastloud-cref  sub-stage oracle: FFmpeg's compiled ebur128.o from work/ffmpeg (tests/diagnostics only)
crates/fastloud-cli   program `fastloud`
tools/pcmdiff         bitwise PCM comparison (streaming, SHA-256, localization of deviations)
scripts/ffref.py      reference comparison FastLoud vs. ffmpeg CLI
scripts/synth.py      synthetic edge-case suite (calls ffref.py)
scripts/passthrough.py  streams that are not normalized vs. ffmpeg -c copy (attachments, compressed subtitles, chapters)
scripts/bench.py      benchmark harness: variants vs. ffmpeg CLI, history
scripts/profile.py    sampling profile (macOS sample / Linux perf) by library/function
third_party/FFmpeg    pinned FFmpeg source state n9.0.2 (submodule, reference only)
work/                 test results and generated media (not versioned)
Samples/              original test films (not versioned, never modify)
```

## Usage

```bash
fastloud input.mkv output.mkv --lufs -16 --true-peak -1.5 --lra 11   # 2 passes, source codec
fastloud input.mkv output.mkv --codec aac --bitrate 384k --passes 1
fastloud analyze input.mkv --lufs -16 --json
fastloud probe input.mkv
fastloud devices
fastloud pcm input.mkv out.f64 --audio 0 --format f64le --sample-rate 48000 --two-pass   # validation
fastloud input.mkv output.mkv --backend native          # own engine instead of libavfilter loudnorm
```

Backends (`--backend`, for `normalize`, `analyze`, `pcm`, `benchmark`): `reference` = FFmpeg's loudnorm
via libavfilter, `native` = own bit-identical engine (D11), `auto` (default) = `native`.
`FASTLOUD_THREADS=0` switches off the threads of the native chain (output identical, slower).
`FASTLOUD_REPLAY=0` switches off the replay of the input measurement of pass 1 in pass 2 (D12; output identical, slower).
`FASTLOUD_DEFER=0` switches off the delayed 3-s window queries in the input meter (A1b; output identical, slower).
Multiple audio tracks run one after another by default (`--tracks sequential`, D13: less CPU time,
temporary storage next to the output file); `--tracks parallel` processes all at the same time.
`native-cref` (only with `cargo build --features fastloud-cli/cref`) is a diagnostic backend: own
loudnorm on top of FFmpeg's compiled ebur128, conversion through libavfilter.
GPU feasibility test (D14, macOS only, not in the default build):
`cargo test --release -p fastloud --features gpu-probe gpu_probe -- --ignored --nocapture`.

Default values of the target parameters = loudnorm defaults (`I=-24`, `LRA=7`, `TP=-2`).
`--json` delivers a machine-readable report (statistics per pass and track, run times, PCM hash).
`--hash-pcm` computes the SHA-256 of the normalized PCM data, `--dump-pcm DIR` additionally writes it out.

### Progress for other programs

`--progress json` (for `normalize`, `batch` and `analyze`) makes FastLoud write its progress to stderr as
one JSON object per line, also when stderr is no terminal and with `-q`. Lines that do not start with `{` are
warnings and errors for people. stdout is left to the result, so `--json` can be used at the same time.

```bash
fastloud input.mkv output.mkv --lufs -16 --progress json --json 2>progress.jsonl >report.json
```

```json
{"type":"progress","input":"input.mkv","fraction":0.4,"phase":"processing","pass":1,"passes":2,"track":2,"tracks":2,"position":73.1,"duration":126.3,"elapsed":0.83}
```

| Field | Meaning |
|---|---|
| `type` | `progress`; in batch runs also `file` (below) |
| `input` | input file as given on the command line |
| `file`, `files` | batch only: number of the file (from 1) and how many there are |
| `fraction` | overall progress of this file, 0 to 1; never goes backwards, 1 only with phase `done` |
| `phase` | `processing`; `finishing` = the input of this run is read, the remaining stages work off their buffers; `done` = the output file is complete (last line, only on success) |
| `pass`, `passes`, `track`, `tracks` | the current run: pass, and with `--tracks sequential` the audio track |
| `position`, `duration` | how far this run has read the input, and its length in seconds (`null` if unknown) |
| `elapsed` | seconds since this run started |

A line comes at most every 200 ms, plus one at the end of every run. In a batch run every file that is dealt
with adds a line `{"type":"file","input":…,"output":…,"file":3,"files":10,"finished":4,"status":"ok","seconds":12.3}`
with `status` `ok`, `skipped` or `failed` (then also `error`); it replaces the result line for people. With
`--jobs` the lines of several files are interleaved. New fields and types may be added. The exit code is 0
only if everything succeeded.

Not yet implemented (Readme §6): `demux`, `mux`, GPU backends, non-strict mode.

## Using FastLoud from a Rust GUI

The crate `fastloud` is the whole program without the command line. A complete example with worker thread,
progress, cancelling and final report is [`gui_worker.rs`](../crates/fastloud/examples/gui_worker.rs):

```bash
FASTLOUD_NO_ORACLE=1 cargo run --release -p fastloud --example gui_worker -- input.mkv output.mkv
```

(`FASTLOUD_NO_ORACLE=1` only concerns the repository: examples are built with the test dependencies, which
otherwise want the reference build. A program that depends on `fastloud` does not need it.)

### Dependency

```toml
[dependencies]
fastloud = { path = "../FastLoud/crates/fastloud" }
# or: fastloud = { git = "https://github.com/ray77/fastloud", rev = "<commit>" }

# The audio engine is far too slow without optimization, also in debug builds of the GUI.
[profile.dev.package."*"]
opt-level = 3
```

Cargo finds the crate in the repository by its name. The crate is not on crates.io, and its API may still
change, so pin a commit. With `git`, Cargo also fetches the FFmpeg submodule, although the build does not
use it. The profile settings of this repository do not reach other projects; the output does not depend on them.

### Building against FFmpeg

`fastloud-ffi` generates its bindings at build time. It needs pkg-config, libclang and the FFmpeg 9.0
libraries with headers, as [above](#prerequisites). `PKG_CONFIG_PATH` selects another FFmpeg; in
`.cargo/config.toml` of the GUI it also applies when an IDE starts the build:

```toml
[env]
PKG_CONFIG_PATH = "/path/to/ffmpeg/lib/pkgconfig"
```

Built like this, the program loads FFmpeg's shared libraries from where they were at build time. FastLoud's
output is only checked against FFmpeg 9.0.2 (D2).

For a program that brings its FFmpeg along, build the static one as described in
[Self-contained build](#self-contained-build-macos-arm64) and set instead:

```toml
[env]
FASTLOUD_FFMPEG_STATIC = "/path/to/FastLoud/work/ffmpeg/n9.0.2-static"
```

Nothing else changes: FFmpeg, opus and the system frameworks reach the linker through the crate. What has to
accompany such a program is listed under [What a release has to contain](#what-a-release-has-to-contain).

### Running

```rust
use fastloud::{Backend, CancelToken, CommonOptions, EncodeOptions, LoudnormParams, Progress};

let cancel = CancelToken::new();        // keep a clone for the "Cancel" button
let common = CommonOptions {
    backend: Backend::auto(),           // not the default, see below
    cancel: cancel.clone(),
    ..Default::default()
};
let params = LoudnormParams { target_i: -16.0, ..Default::default() };
std::thread::spawn(move || {
    let progress = tx.clone();          // std::sync::mpsc::Sender
    let result = fastloud::normalize(
        &input, &output, &params, 2, &EncodeOptions::default(), &common,
        Some(&move |p: &Progress| { let _ = progress.send(Event::Progress(*p)); }),
    );
    let _ = tx.send(Event::Ended(result));
});
```

* **Backend:** `Backend::auto()` is what the CLI uses: the fastest backend with FFmpeg's exact output.
  `CommonOptions::default()` selects `Backend::Reference` (D11), FFmpeg's own loudnorm, with the same output
  at a fraction of the speed.
* **Threads:** `normalize` and `analyze` block until they are done, so call them on a thread of their own.
  They start their worker threads themselves (about 4 cores busy) and have ended all of them when they
  return. Several calls may run at the same time; that saves little time for more CPU time (D18).
  `probe::probe` only opens the file, but a slow network drive can make that take a while, too.
* **Progress:** the callback runs on the thread that called `normalize`, at most every 200 ms and once at the
  end of every run, and the pipeline waits for it: hand the report over and return. It may not borrow local
  variables, so move clones into it. Use `fraction` for the progress bar; it covers all passes and tracks,
  never goes backwards and is 1 only when the output file is complete (`Phase::Done`, the last report).
  `position` is what the demuxer has read in the current run, which is ahead of the result. A remaining time
  can be estimated as `elapsed_total * (1 - fraction) / fraction`.
* **Cancelling:** `cancel.cancel()` from any thread, also from the callback. `normalize` then returns
  `Error::Cancelled`, normally within 0.1 s, and has removed the unfinished output and the packet spools. A file
  that already existed under the output name is unchanged, because the new one replaces it only at the very end. A
  token stays cancelled: take a new one for every run. A read from a network drive that does not answer
  cannot be interrupted.
* **Errors:** every function returns `fastloud::Error`, whose text is meant for people (`Error::Av`: a libav*
  call failed; `Error::Invalid`: input or options do not work; `Error::Io`). After any error the output
  is as with cancelling: no partial file. `normalize` replaces an existing output file without asking,
  but refuses to write onto its input; asking is up to the GUI.
* **Messages:** notes such as "FFmpeg has no stable truehd encoder: writing ac3 …" go to the `log` crate at
  level `warn`; install a logger to show them. FFmpeg writes its own messages to stderr;
  `fastloud::set_av_log_level(16)` (`AV_LOG_ERROR`) limits them to errors, as the CLI does.
* **Results:** the reports (`PassReport`, `StreamResult`) and `Progress` implement `serde::Serialize`.

## Validation

```bash
python3 -I scripts/ffref.py work/clips/clip.mkv --lufs -16 --lra 11 --tp -1.5 --passes 2
```

Compares statistics (pass 1 and 2), PCM SHA-256, packet data of all output streams, audio timestamps,
tags/dispositions and chapters against the ffmpeg CLI. Report under `work/ref/<name>-<time>/report.json`.

Longer checks and measurements never run against `target/`, but against a frozen copy
that is guaranteed to match the commit:

```bash
B=$(scripts/freeze-bin.sh)     # builds the clean HEAD, creates work/verify/fastloud-<rev> (+ .txt)
python3 -I scripts/ffref.py work/clips/clip.mkv --passes 2 --fastloud "$B"
```

Generate synthetic edge cases and check all of them (result in `work/synth/summary.json`):

```bash
python3 -I scripts/synth.py            # generates work/synth/*.mkv and compares everything
python3 -I scripts/synth.py --no-generate --only flac,short
```

Check the streams that are passed through (generates a Matroska file with three audio tracks, zlib- and
bzip2-compressed subtitles, attachments, a cover picture and chapters, and compares with `ffmpeg -c copy`):

```bash
python3 -I scripts/passthrough.py --fastloud target/release/fastloud
```

Localize deviations:

```bash
fastloud pcm IN a.raw --format f64le --sample-rate 48000 ...
ffmpeg -i IN -map 0:a:0 -af loudnorm=... -ar 48000 -c:a pcm_f64le -f f64le b.raw
pcmdiff a.raw b.raw --format f64le --channels 6 --rate 48000 --show 10
```

With `--backend native` (or `--fastloud BIN`) both scripts check the own engine.

Differential tests of the ports against the compiled C code (they need the reference build from
`scripts/build-ffmpeg.sh`). If it is missing, the build of `fastloud-cref` aborts, so that no test
"passes" unnoticed without a comparison; `FASTLOUD_NO_ORACLE=1` deliberately builds without an oracle (the
differential tests then skip themselves). In Git worktrees set both paths:

```bash
export FASTLOUD_FFMPEG_BUILD=$PWD/work/ffmpeg/build-n9.0.2 FASTLOUD_FFMPEG_PREFIX=$PWD/work/ffmpeg/n9.0.2
cargo test --release --workspace        # among others native::ebur128, native::loudnorm, native::resample
```

Short test excerpts without re-encoding: `ffmpeg -ss 600 -t 120 -i Samples/X.mkv -map 0 -c copy work/clips/x-120s.mkv`.

## Continuous integration

`.github/workflows/ci.yml` runs on every push (and on pull requests from forks) on two fixed images:

| Job | Gate | Reported, not gating |
|---|---|---|
| macOS arm64 (`macos-26`) | fmt, clippy `-D warnings`, `cargo test --release --workspace`, synthetic suite with the default backend (`native`) | – |
| Linux x86_64 (`ubuntu-24.04`) | fmt, clippy `-D warnings`, all tests except `native::*`, synthetic suite with `--backend reference` | `native::*` tests and synthetic suite with `--backend native` (see below) |

Both jobs build FFmpeg from the pinned submodule with `scripts/build-ffmpeg.sh` (plus libopus for the
Opus case) and never use a packaged FFmpeg: package managers move on (Homebrew is at 9.1), and only
9.0.2 is the reference (D2). The install prefix and the oracle object `ebur128.o` are cached under the
pinned commit, the runner image and the hash of the build script, the cargo target directory under the
Rust version and `Cargo.lock`. The images and the Rust version are pinned on purpose: compiler and libm
decide the bits (D9). The real test films are not available in CI; tests that need them skip themselves.

### x86_64: the native engine is not bit-identical

Checked on 2026-12-16 with FFmpeg n9.0.2 built for `x86_64-apple-darwin` (clang, `-Os`, with nasm),
under Rosetta on an Apple M1. FFmpeg selects its resampler kernels by CPU, so every suite ran twice:
as a CPU without AVX (SSE kernels) and, with `ROSETTA_ADVERTISE_AVX=1`, as one with AVX2 and FMA3.
Each suite has 147 runs; XFAIL are the runs the FFmpeg CLI itself rejects.

| Synthetic suite on x86_64 | PASS | XFAIL | MISMATCH | ERROR |
|---|---:|---:|---:|---:|
| `reference`, SSE | 141 | 6 | 0 | 0 |
| `reference`, AVX2/FMA3 | 141 | 6 | 0 | 0 |
| `native`, SSE | 73 | 6 | 68 | 0 |
| `native`, AVX2/FMA3 | 79 | 6 | 62 | 0 |

* The pipeline (decoding, encoding, mux, timestamps, tags) is identical on x86_64: `reference` has no
  deviation, and outside `native::*` every test passes.
* `native` deviates wherever samples go through the 192 kHz path (dynamic mode, files shorter than 3 s).
  A few of these runs pass all the same: silence, or rounding to the output format hides the difference.
  Linear mode at the source rate passes, and the printed statistics agree in every run.
* The largest deviation in six cases measured (f64 PCM) is 1.5e-7, about -137 dBFS, for a float source (f32);
  AC3 5.1 reaches 1.8e-8, FLAC sources stay below 3e-12. Inaudible, but not bit-identical.
* 64 of the 94 `native::*` tests that ran fail (run as a CPU without AVX).
* `auto` selects `native` on every platform, so on x86_64 `--backend reference` is needed for output
  that is bit-identical to FFmpeg.

Causes. It is not the missing SIMD: the scalar kernels that run instead of NEON compute exactly what the
NEON kernels compute, and that is the arm64 reference.

| Where | arm64 reference = port | FFmpeg on x86_64 |
|---|---|---|
| `a*b + c` in `ebur128.c`, `af_loudnorm.c`, filter design in `resample.c` | fused by clang (one rounding, `mul_add`) | no FMA in the x86-64 baseline: product and sum rounded separately |
| `resample_common`, float | 4 lanes, fused, `(a0+a1)+(a2+a3)` | `x86/resample.asm`: SSE 4 lanes, AVX and FMA3 8 lanes folded to 4; fused only with FMA3; `(a0+a2)+(a1+a3)` |
| `resample_common`, double | 2 chains, fused | SSE2 2 lanes; AVX and FMA3 4 lanes folded to 2; fused only with FMA3 |
| `resample_linear` | one chain per filter row, interpolated in double | same lanes as above, interpolated per lane in the sample type before the horizontal sum |
| `pow(10, x)` | `__exp10` (clang for Apple targets) | macOS: the same; Linux: Apple clang 21 targeting Linux keeps `pow`, the port calls `exp10` (effect not tested) |

There is therefore no single x86_64 reference: FFmpeg's own output differs between CPUs with and
without AVX/FMA3.

That this list is complete on macOS x86_64 was checked with a throwaway prototype (not merged): product and
sum rounded separately in place of `mul_add`, plus a scalar model of the three `resample.asm` variants chosen
by `av_get_cpu_flags()`. With it `native` reaches 141 PASS, 6 XFAIL and no MISMATCH at both CPU levels. Of the
differential tests, eight (SSE) and eleven (FMA3) still fail: the kernel tests, which expect the arm64 summation
order, and five resampler tests whose first difference is the sign of a NaN. An x86_64 port also needs SIMD
kernels of its own, a run with AVX but without FMA3, and a check on Linux (glibc, `pow`); until then the CI job gates on `reference` there.

To repeat the check (needs `nasm`, and an x86_64 libopus for the Opus case):

```bash
NAME=n9.0.2-x86_64 CC="clang -arch x86_64" \
EXTRA_CONFIGURE="--enable-cross-compile --arch=x86_64 --target-os=darwin --enable-libopus" scripts/build-ffmpeg.sh
F=$PWD/work/ffmpeg
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_LIBDIR=$F/n9.0.2-x86_64/lib/pkgconfig PATH=$F/n9.0.2-x86_64/bin:$PATH
export FASTLOUD_FFMPEG_BUILD=$F/build-n9.0.2-x86_64 FASTLOUD_FFMPEG_PREFIX=$F/n9.0.2-x86_64
cargo test --release --workspace --target x86_64-apple-darwin --no-fail-fast
cargo build --release --target x86_64-apple-darwin
python3 -I scripts/synth.py --fastloud target/x86_64-apple-darwin/release/fastloud --backend native
```

Set `ROSETTA_ADVERTISE_AVX=1` for the AVX2/FMA3 runs.

## Benchmarks

`fastloud benchmark` measures the stages of an audio stream individually, on audio in memory
(`--seconds`, default 120 s), with a warm-up run and several measurement runs:

| Stage | measures |
|---|---|
| `decode` | demux + decoding |
| `up` | conversion to dbl/192 kHz (swresample, as before loudnorm) |
| `loudnorm` | loudnorm alone (dynamic, 192 kHz) |
| `down` | back-conversion to format/rate of the source |
| `chain` | the real chain `up + loudnorm + down`, = work per stream in the normalization pass |
| `linear` | loudnorm in linear mode (only if loudnorm would choose it with the targets) |
| `e2e` | `fastloud IN OUT` complete (all passes, encoder, mux), whole file; only with `--stages all` or `e2e` |

```bash
fastloud benchmark work/clips/testmovie1-120s.mkv --lufs -16 --lra 11 --true-peak -1.5
fastloud benchmark IN --stages all --repeat 3 --json
```

Report: median/min/max, real-time factor, cores used (CPU time/wall time), peak RSS,
load average at start. **Measure only on an otherwise quiet machine** (load < ~1.5), otherwise
the values scatter strongly.

`scripts/bench.py` compares binaries (e.g. two commits) with each other and with the ffmpeg CLI
(`--ffmpeg`, timing via `wait4`), stores raw data under `work/bench/<time>/` and appends every
measurement to `work/bench/history.jsonl` (Git revision, binary hash, host, load):

```bash
python3 -I scripts/bench.py work/clips/*.mkv --ffmpeg --lufs -16 --lra 11 --tp -1.5
python3 -I scripts/bench.py IN --variant alt=work/alt/fastloud --variant neu=target/release/fastloud
python3 -I scripts/bench.py IN --variant ref=BIN@reference --variant nat=BIN@native   # backends
python3 -I scripts/bench.py --history
```

## Profiling

```bash
python3 -I scripts/profile.py --duration 15 -- target/release/fastloud pcm IN /dev/null \
    --format f32le --sample-rate 48000 --lufs -16 --lra 11 --true-peak -1.5
```

Result under `work/profile/<time>/`: shares per library, self and inclusive time per function
(only "busy" samples; waiting threads are counted separately). Static
FFmpeg functions only appear with an FFmpeg build with symbols.
