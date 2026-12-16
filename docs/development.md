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

## Layout

```
crates/fastloud-ffi   bindgen bindings to libavformat/-codec/-util/-filter/swresample
crates/fastloud       library: pipeline, backends (chain.rs), mux, probe, benchmark
  src/native/         own engine: ebur128, loudnorm (+ libavfilter framing), resample (aresample/swresample)
crates/fastloud-cref  sub-stage oracle: FFmpeg's compiled ebur128.o from work/ffmpeg (tests/diagnostics only)
crates/fastloud-cli   program `fastloud`
tools/pcmdiff         bitwise PCM comparison (streaming, SHA-256, localization of deviations)
scripts/ffref.py      reference comparison FastLoud vs. ffmpeg CLI
scripts/synth.py      synthetic edge-case suite (calls ffref.py)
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

Not yet implemented (Readme §6): `demux`, `mux`, GPU backends, non-strict mode.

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
