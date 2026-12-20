# FastLoud – High Performance Audio Normalization

## Current Status

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/progress-dark.svg">
  <img alt="FastLoud vs. FFmpeg loudnorm: 4.3 to 18.3 times faster end to end than the FFmpeg CLI with bit-identical output, speed-up per milestone and status of the development stages" src="docs/img/progress-light.svg" width="100%">
</picture>

FastLoud's own engine reproduces FFmpeg loudnorm bit for bit – loudness statistics of both passes,
PCM SHA-256 of every normalized track, packet data of all output streams – and runs 4.3–18.3× faster
end to end than the FFmpeg CLI on five test films with 4.2–5.3× less CPU time (Apple M1, two passes
including re-encoding; the slowest case has two TrueHD 7.1 tracks among four).
Measurements and method: [`docs/measurements.md`](docs/measurements.md); the graphic is
generated from those numbers by `scripts/progress-graphic.py`.

## 1. Project Goal

Develop a standalone, cross-platform, high-performance tool in Rust for loudness normalization of audio and video files.

FastLoud specializes exclusively in:

- Demuxing
- Audio decoding
- Loudness analysis and normalization
- Audio encoding
- Muxing
- Passing through all unprocessed streams unchanged

The goal is a substantial speedup over FFmpeg loudnorm by consistently exploiting modern CPU and GPU technologies.

**Same input, same parameters, same output – just faster.**

First, the result must match the original FFmpeg loudnorm 1:1, so that every optimization can be verified reliably.

## 2. Technical Foundation

Use Rust as the primary programming language. C, assembly and native GPU shaders are permitted where sensible.

FastLoud does not require an external FFmpeg command-line program; instead it uses directly:

- `libavformat` – demuxing and muxing
- `libavcodec` – audio decoding and encoding
- `libavutil` – basic functions
- `libswresample` – resampling
- `libavfilter` – loudnorm reference implementation

In the long term, the own normalization engine should work without `libavfilter`.

FFmpeg components that are not needed should be excluded from the build.

Supported platforms are macOS, Windows and Linux on ARM64 and x86_64. Apple Silicon should be taken into account early on.

## 3. Loudnorm Compatibility

Use the original FFmpeg source code as the binding reference:

- https://github.com/FFmpeg/FFmpeg/blob/master/libavfilter/af_loudnorm.c
- https://github.com/FFmpeg/FFmpeg/blob/master/libavfilter/ebur128.c
- https://github.com/FFmpeg/FFmpeg/tree/master/libswresample
- https://ffmpeg.org/ffmpeg-filters.html#loudnorm

Pin a specific FFmpeg commit.

Adopt all parameters, default values and operating modes:

- Single-pass and two-pass
- Linear and dynamic normalization
- Integrated loudness
- Loudness range
- True peak
- K-weighting and gating
- Dynamic limiter
- JSON statistics
- Automatic normalization decisions

Support all sample rates, channel layouts and audio formats supported by the original filter.

First, an unmodified reference backend must work. After that, optimization and porting proceed step by step.

Within the same reference, hardware and build environment, the default mode must deliver bit-identical PCM results. Deviating approximation methods may only be added later as explicitly enabled options.

## 4. Performance Optimizations

Systematically investigate all ways to speed things up:

### CPU and Multithreading

- Parallel processing of independent audio channels and audio tracks
- Block-based parallelization
- Adaptive thread pools
- Use of all available CPU cores
- NEON, SVE, AVX2 and AVX-512
- Cache optimizations
- Avoiding redundant computations
- Optimized floating-point operations

Filter states, summation orders and time-dependent computations must be preserved in strict mode.

### GPU

Investigate suitable compute backends:

- Metal
- CUDA
- Vulkan Compute
- DirectCompute
- Optionally wgpu as a common abstraction

Particularly interesting GPU operations:

- Oversampling to 192 kHz
- Polyphase resampling
- FIR filters
- True-peak detection
- Block energy computation
- Maximum search
- Gain multiplication
- Parallel reductions

Investigate parallel IIR filter methods, prefix scans and state-based block transforms.

Keep in mind the lack of native FP64 support on Apple GPUs. Precision-critical operations may have to remain on the CPU.

The GPU may only be used automatically if it offers a demonstrable advantage and reaches the required accuracy.

### Further Optimizations

- Silent skipping while fully preserving filter states
- Combining several processing steps
- Avoiding unnecessary intermediate buffers
- Zero-copy
- Ring buffers and memory pools
- Unified memory on Apple Silicon
- Asynchronous GPU processing
- Double buffering
- Efficient PCM caching strategies for two-pass
- Avoiding unnecessary format conversions
- Optimizing frequently used sample rates and channel layouts

No optimization may be adopted without prior validation.

## 5. Processing Pipeline

Develop an efficient, parallel pipeline:

```text
Input
  |
Demuxer
  |
  +-- Video / Subtitles / Metadata ----------+
  |                                          |
  +-- Audio decoder                          |
         |                                   |
      FastLoud Engine                        |
      CPU / SIMD / GPU                       |
         |                                   |
      Audio encoder                          |
         |                                   |
         +-----------------------------------+
                            |
                          Muxer
                            |
                          Output
```

Demuxing, decoding, normalization, encoding and muxing should run concurrently as far as possible.

Use bounded queues with backpressure and controlled memory usage.

For two-pass processing, the complete analysis must be taken into account before the final normalization.

Video streams must not be decoded or re-encoded.

Preserve, as far as the target container supports it, all metadata, chapters, subtitles, attachments, HDR information, stream flags and audio-video synchronization.

Take into account the possible loss of object-based audio information for Dolby Atmos and DTS:X caused by audio re-encoding.

## 6. Usage and Integration

FastLoud should be available both as a CLI and as a standalone Rust library with a C ABI.

Example:

```bash
fastloud input.mkv output.mkv \
    --lufs -16 \
    --true-peak -1.5 \
    --lra 11 \
    --audio all \
    --codec aac \
    --bitrate 384k \
    --backend auto \
    --passes 2 \
    --strict
```

Without `--codec`, each normalized track keeps its source codec, bit rate and sample rate. Where
FFmpeg has no stable encoder for the source codec (TrueHD, DTS including DTS-HD MA), the track is
written as AC3 at 640 kbit/s. A channel layout the encoder cannot store (7.1 into AC3 or E-AC3) is
mixed down to 5.1(side) before loudnorm, in both passes, so the delivered channels are the measured
and limited ones; a sample rate it does not take (96 kHz into AC3) becomes the closest one it takes.
`--codec` and `--bitrate` override this (e.g. `--codec flac` keeps 7.1). The bit-identical reference
for such a track is `ffmpeg ... -af aresample=ochl=5.1(side),loudnorm=... -c:a ac3 -b:a 640k`.

`--audio` chooses the audio tracks: `all` (default), or a list with one track per entry – an index
(`0`), a language (`ger`, `de`: its first track) or `default` (the track marked as default, else
the first). Languages also work in batch mode, where the same index can be another language in
every file; a file without that language is reported as failed.

`--add-track` keeps the original audio tracks unchanged and adds the normalized track after all
other streams instead of replacing one. For film sound loudnorm narrows the loudness range (dynamic
mode), so the added track works as a night mode next to the full-range original. By default one
track is added, made from the default audio track; everything about it can be chosen:

| Option | Effect on the added track |
|---|---|
| `--audio 1`, `--audio ger` | source track (several or `all`: one added track each) |
| `--add-track="Night"` | title (default "Night mode", with `--film` "Film mode") |
| `--add-default` | becomes the default track instead of the original |
| `--codec`, `--bitrate`, `--sample-rate` | encoding (default as above) |
| `--lufs`, `--lra`, `--true-peak`, `--passes` | loudness targets and passes |

```bash
fastloud normalize film.mkv film-night.mkv --add-track="Night" --audio ger --lufs -16 --lra 7
```

`--film` is an alternative to loudnorm for films on loudspeakers, also in batch mode. loudnorm follows the loudness of the
last seconds, which can be heard as pumping when a quiet scene turns loud. The film mode gives the whole film one gain that
brings the dialogue to a target, turns loud scenes down and lifts quiet ones a little, slowly and ahead of time, and limits the
true peak. It always takes two passes. Its result has no counterpart in FFmpeg; without `--film` nothing changes.

| Option | Effect |
|---|---|
| `--dialogue -19` | loudness of the dialogue in LUFS (default -19, about as loud as loudnorm with `--lufs -16`) |
| `--lift 6` | lift quiet scenes by at most 6 dB (default; `0` = not at all) |
| `--true-peak -2` | maximum true peak in dBTP (default -2) |

```bash
fastloud film.mkv film-mode.mkv --film                  # replaces the audio tracks
fastloud film.mkv film-mode.mkv --film --add-track      # keeps them and adds the track "Film mode"
```

How it works and what it was tested with: D32 in [`docs/decisions.md`](docs/decisions.md).

Batch mode normalizes many files with the same options. Folders contribute their media files
(`-r` also searches sub-folders, which are mirrored below the output folder):

```bash
fastloud batch /media/films /media/extra.mkv --out-dir /media/normalized -r --suffix -loudnorm
```

Files run one after another by default; `--jobs N` runs N at the same time (`0` = one per four
cores), which saves wall time but costs more CPU time. Each output is written under a hidden
temporary name and renamed when it is complete; an existing output is skipped (`-y` overwrites),
so an interrupted run resumes where it stopped. No output may replace an input file. `--dry-run`
lists the planned files, `--json` prints a report per file.

Ctrl-C stops a run within a moment, in batch mode the whole batch. Temporary files are removed, an output that was there
before is unchanged, and finished files of a batch stay. A second Ctrl-C ends the program at once, without
cleaning up.

Further functions:

```bash
fastloud analyze input.mkv
fastloud demux input.mkv
fastloud mux video.mkv audio.flac
fastloud benchmark input.mkv
fastloud probe input.mkv
fastloud devices
```

**Use it in your own Rust program:** [`docs/library.md`](docs/library.md) is the guide to the crate `fastloud`, with
set-up, a complete example, progress, cancelling, FFmpeg built into the program, and Windows. Programs in other languages can start
the CLI and follow it with `--progress json` (one JSON object per line on stderr,
[`docs/development.md`](docs/development.md#progress-for-other-programs)). The CLI can also be built with
[FFmpeg inside](docs/development.md#self-contained-build-macos-arm64) (macOS arm64).

Implement automatic hardware detection, backend selection, progress display and machine-readable JSON output.

The strict compatibility mode is enabled by default.

## 7. Validation and Benchmarks

Build your own automated test and benchmark tools early on.

In particular, they should:

- Generate FFmpeg reference outputs
- Compare PCM data bit by bit
- Compare SHA-256 checksums
- Locate deviating samples
- Compare internal filter states
- Check LUFS, LRA and true peak
- Measure CPU and GPU performance
- Identify bottlenecks
- Analyze memory usage
- Check containers and unchanged streams
- Run regression tests automatically

Use synthetic test signals, official EBU test signals, music, speech and multi-hour films.

**The project folder `Samples/` contains films for testing.** Use them for real reference comparisons, regression tests, profiling and end-to-end benchmarks. The original files in `Samples/` must not be modified or overwritten. Store test results and generated media files separately.

Measure both the pure normalization engine and the complete media processing.

A targeted speedup factor of 5 to 10 is a research goal, not a guaranteed property. What counts are reproducible measurement results.

## 8. Agent Strategy – Opus and Sonnet

**Opus takes over complete project management, architecture, coordination and quality control.**

Sonnet agents should be used selectively and in parallel for independent tasks:

- Source code analyses
- Research of existing implementations
- Analysis of mathematical algorithms
- Identification of performance bottlenecks
- SIMD optimizations
- GPU shader development
- Analysis of compiler output
- Implementation of individual components
- Creation of test cases
- Code reviews
- Benchmark evaluation

However, prefer building specialized, reusable tools over repeated manual analyses by AI agents.

If a task is deterministic, automatable or recurring, a corresponding tool or script should be developed as a rule.

Examples:

- Automatic PCM difference analyzer
- Benchmark harness
- Performance profiler
- Automatic parameter sweep
- CPU/GPU kernel benchmark
- Regression test runner
- Filter state comparison
- Automatic comparison of different optimization variants
- Hardware and backend tester

Sonnet agents may develop and run these tools and analyze their results.

Opus reviews all relevant results, architecture decisions and code changes. Sonnet agents must not independently change fundamental algorithms, accuracy requirements or project goals.

No uncontrolled changes to the main branch. Carry out independent development tasks in isolation where possible.

**Opus decides, Sonnet contributes, tools measure and verify.**

## 9. Way of Working

Work largely autonomously and goal-oriented.

- Research existing algorithms and open-source projects.
- Avoid reinventing already optimized methods.
- Determine actual bottlenecks through profiling.
- Parallelize independent development tasks.
- Discard demonstrably inefficient approaches.
- Automate recurring investigations.
- Verify every single optimization.
- Document relevant decisions and measurement results.
- Do not ask unnecessary questions.
- Do not report made-up benchmark results.

Examine the following projects in particular:

- https://github.com/descriptinc/audiotools
- https://github.com/boris-kuz/jaxloudnorm
- https://github.com/adefossez/julius
- https://github.com/sdroege/ebur128

Observe all license terms.

## 10. Development Order

1. Build a working base program with the original loudnorm.
2. Develop automated reference tests and benchmark tools.
3. Analyze the actual bottlenecks.
4. Implement a standalone loudnorm engine with bit-identical results.
5. Optimize memory management and CPU processing.
6. Implement SIMD and multithreading.
7. Investigate and integrate GPU acceleration.
8. Develop adaptive hardware and backend selection.
9. Optimize end-to-end performance.
10. Create cross-platform builds and documentation.

Every development stage must remain functional and verifiable.

**FastLoud is not meant to become a general FFmpeg replacement, but an uncompromisingly specialized high-performance media tool for loudness normalization. Correctness before speed, measurements before assumptions, and automation before repeated manual analysis.**
