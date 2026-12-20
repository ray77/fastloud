# Measurement results

Only values that were actually measured. Hardware, unless stated otherwise: Apple M1 (8 cores, 16 GB),
macOS, FFmpeg 9.0.2 (Homebrew), release build. Times are wall-clock times of single runs (no statistics
over repetitions) – to be read as orders of magnitude only, until the benchmark harness exists.

## M1 – Baseline FFmpeg CLI (2026-12-13)
Source: `testmovie1.mkv`, German AC3 5.1 track, first 600 s.

| Run | Time | Real-time factor |
|---|---|---|
| decode only (`-f null`) | 0.82 s | ≈ 730× |
| loudnorm analysis (`I=-16:TP=-1.5:LRA=11`, `-f null`) | 56.0 s (user 54.0 s) | ≈ 10.7× |

⇒ loudnorm accounts for ≈ 98% of the run time and runs practically on a single core. Decoding is not a bottleneck.

## M2 – Bit comparison FastLoud stage 1 vs. FFmpeg CLI (2026-12-13)
2-minute excerpts (stream copy) of the three samples, `scripts/ffref.py`.

| Clip | Tracks | Mode | Result |
|---|---|---|---|
| testmovie2 (from 20:00) | 2× AC3 5.1, 3× ASS | 2-pass, I=-16/LRA=11/TP=-1.5 (dynamic) | identical (11/11 checks) |
| testmovie1 (from 10:00) | 1× AC3 5.1, chapters | 2-pass, dynamic | identical (8/8) |
| testmovie1 | | 2-pass, I=-24/LRA=25/TP=-2 (**linear**) | identical (8/8) |
| testmovie3 (from 15:00) | 2× AC3 5.1, SRT + PGS, chapters | 2-pass, dynamic | identical (11/11) |
| testmovie3 | | 1-pass, dynamic | identical (9/9) |

Synthetic suite (`scripts/synth.py`, 39 cases, 125 runs, each up to 20 s): mono/stereo/5.1/7.1,
22.05/44.1/48/96 kHz, AC3/E-AC3/AAC/FLAC/PCM s16/s24/Opus, MKV and MP4, silence, 0.5/2.9/3.0/3.1 s,
−60 LUFS, overdriven (TP +4.3 dBTP), linear mode, multi-track with video/SRT/chapters; each 1- and 2-pass
with the loudnorm default targets and I=-16/LRA=11/TP=-1.5:
**119 identical, 6 expected failures (CLI fails identically), 0 deviations** (2026-12-13, after the
fixes in D7; the first run showed 69 deviations in packetization/timestamps, PCM and statistics
were already identical everywhere back then).

Additionally `fastloud pcm` against `ffmpeg ... -c:a pcm_f64le/pcm_f32le -ar 48000`: SHA-256 identical.

Run times from the same runs (2 min of audio, same machine):

| Clip | FastLoud pass 1 / pass 2 | FFmpeg pass 1 | FFmpeg pass 2 (+ PCM hash output) |
|---|---|---|---|
| testmovie1 dynamic | 11.0 / 16.4 s | 10.8 s | 18.9 s |
| testmovie2 (2 tracks in parallel) | 12.6 / 15.6 s | 13.4 s | 23.8 s |
| testmovie1 linear | 10.7 / 2.2 s | 11.6 s | 1.3 s |

As expected, stage 1 is as fast as FFmpeg (same filter code). Conspicuous and noted for stage 3:
the **linear pass is slower in FastLoud** (2.2 s vs. 1.3 s, incl. `--hash-pcm`).

## M3 – Whole film: testmovie1 (2026-12-13)
`testmovie1.mkv`, 2:08:44 (7724.7 s), HEVC + 1× AC3 5.1 384 kbit/s, 36 chapters;
`scripts/ffref.py --lufs -16 --lra 11 --tp -1.5 --passes 2`.

Result: pass 1 and pass 2 statistics, **PCM SHA-256 of the whole film**, packet data of all streams,
audio timestamps, dispositions/tags and all 36 chapters **identical**. The only deviation in the first
run: global `creation_time` tag (the CLI removes `creation_time`, `company_name`, `product_name`,
`product_version`); fixed and verified on an excerpt with these tags.

| Run | Time | Real-time factor |
|---|---|---|
| FastLoud pass 1 (analysis) | 703.4 s | 11.0× |
| FastLoud pass 2 (normalization + mux) | 891.5 s | 8.7× |
| FastLoud total | 1594.9 s (26.6 min) | 4.8× |
| ffmpeg pass 1 | 687.2 s | 11.2× |
| ffmpeg pass 2 (+ second loudnorm instance for the PCM hash, in parallel) | 961.6 s | 8.0× |

Caveat: during FastLoud pass 1 the synthetic suite ran in parallel for about 10 min. The numbers
only confirm the order of magnitude (stage 1 ≈ FFmpeg); reliable benchmarks will follow with the harness.

## M4 – First profile of the dynamic mode (2026-12-13)
`/usr/bin/sample` (6 s, 1 ms interval) on `fastloud pcm` (testmovie1-120s, I=-16/LRA=11/TP=-1.5),
Homebrew libraries without symbols, attribution by library and disassembly. Another process was running
in parallel (full-film validation) – shares, not absolute times.

| Area | Share of CPU samples |
|---|---|
| libavfilter (loudnorm + ebur128) | 80.0% |
| libswresample (48→192 kHz float, 192→48 kHz double) | 18.8% |
| libavcodec (AC3 decode) | ≈ 0% |

The hottest loop in libavfilter (disassembly `ldr d3; fmadd d2,d3,d3,d2` with stride = channel count) is
`ebur128_calc_gating_block` (ebur128.c:391–431): sequential sum of squares per channel over the window.
In dynamic mode, loudnorm calls `ff_ebur128_loudness_shortterm` for the input per 100 ms frame
(af_loudnorm.c:546), and for the output only as long as `above_threshold == 0` (af_loudnorm.c:549–558;
correction 2026-12-13, see docs/loudnorm-algorithm.md) – each time recomputing 3 s × 192,000 × channels
multiply-adds, with a single serial dependency chain (latency-bound).

Consequences for stage 3/4 (still to be verified):
* Can be accelerated bit-exactly: channels are independent accumulators ⇒ SIMD across channels, order per channel unchanged.
* The input window sums depend only on the (known) input signal ⇒ they can be computed ahead of time and in parallel
  across threads; only the output side is bound to the sequential gain chain.
* Running sums (prefix sums) would be faster but change the rounding ⇒ only as a non-strict option.

## M5 – Baseline benchmarks and profile with symbols (2026-12-13)
Tools: `fastloud benchmark`, `scripts/bench.py` (raw data `work/bench/20261213-183023-baseline-engine`,
`…-184311-baseline-e2e`, `…-185624-baseline-linear`), `scripts/profile.py` with a custom FFmpeg build
(`scripts/build-ffmpeg.sh`, `-Os` like Homebrew, with symbols; bit-identical to Homebrew, see D9).
Apple M1 (4 performance + 4 efficiency cores), 1 warm-up + 3 measurement runs each, median.
**Caveat:** Other programs of the user were running (load 1.6–5.9, ~60% CPU free); spread mostly
< 5%, individual outliers up to 42%. Orders of magnitude are reliable, single percentages are not.

### Stages (120 s of audio in memory, AC3 5.1 48 kHz, I=-16/LRA=11/TP=-1.5)
| Stage | testmovie1 | testmovie2 | testmovie3 | Share of `chain` |
|---|---|---|---|---|
| decode (AC3) | 0.13 s | 0.17 s | 0.19 s | – |
| up (fltp 48k → dbl 192k) | 0.74 s | 0.75 s | 0.76 s | 6% |
| loudnorm (dynamic, 192k) | 9.17 s | 9.54 s | 9.81 s | 77% |
| down (dbl 192k → fltp 48k) | 1.85 s | 2.34 s* | 1.89 s | 16% |
| chain (= up + loudnorm + down) | 12.08 s | 12.46 s | 12.21 s | 100% (≈ 10× real time) |
| ffmpeg CLI decode + chain | 12.65 s | 12.59 s | 12.20 s | FastLoud ±3% |

\* Outlier (spread 42%). Custom FFmpeg build versus Homebrew: ±1–9%, within the noise.
Linear mode (testmovie1, I=-24/LRA=25/TP=-2): stage `linear` 1.14 s (≈ 105× real time).

### End to end (`fastloud IN OUT`, 2 passes, source codec AC3)
| Clip | FastLoud (pass 1 + 2) | ffmpeg CLI (pass 1 + 2) |
|---|---|---|
| testmovie1 (1 audio track), dynamic | 25.6 s (10.7 + 14.9) | 25.2 s (11.0 + 14.1) |
| testmovie2 (2 audio tracks) | 26.6 s (12.0 + 14.6) | 26.7 s |
| testmovie3 (2 audio tracks) | 27.3 s (12.4 + 14.9) | 27.7 s |
| testmovie1, linear (I=-24/LRA=25/TP=-2) | 12.7 s (10.7 + **1.94**) | 12.1 s (10.8 + **1.25**) |

* Pass 2 (dynamic) is more expensive than pass 1: with `measured_thresh` the 3-s short-term measurement of
  the output stays active longer (`above_threshold == 0`), profile below: 44% instead of 37%.
* **Linear pass 2 1.94 s vs. 1.25 s:** the filter work is equally fast (ffmpeg `-f null` 1.23 s,
  FastLoud decode + linear 1.23 s). The ffmpeg CLI encodes in a separate thread (AC3 encode
  ≈ 0.6 s / 120 s, fully overlapped); FastLoud decodes, filters and encodes per stream
  sequentially in one thread. ⇒ Encoder in its own thread (bit-neutral).
* Multiple audio tracks already run in parallel (2 cores for testmovie2/testmovie3).

### Profile with symbols (share of busy samples)
| Function | Pass-1-like (chain) | Pass 2 dynamic | Pass 2 linear |
|---|---|---|---|
| `ebur128_calc_gating_block` (window sums of squares, total) | 55.0% | 59.4% | 48.8% |
| – of which 3-s short-term (`ff_ebur128_loudness_shortterm`, incl.) | 36.7% | 43.7% | ~0 |
| – of which 400-ms blocks and 3-s LRA windows (in `add_frames`) | ~18% | ~16% | ~49% |
| `ebur128_filter_double` (K-filter, input and output) | 16.4% | 14.0% | 45.5% |
| `resample_common_double` (192k → 48k, C) | 15.1% | 13.6% | – |
| Up-conversion 48k → 192k (NEON) | 5.7% | 4.1% | – |
| Limiter (`true_peak_limiter`, `detect_peak`) | 3.5% | 2.6% | – |
| Format conversions, `filter_frame`, rest | ~4% | ~4% | ~5% |

Confirms the model calculation in docs/loudnorm-algorithm.md §4.2: the serial FMA chains of the
window sums are the bottleneck, followed by the K-filter and the back-conversion. In linear mode the
entire loudnorm work is pure statistics (audio = input × constant).

## M6 – Stage 4: `native` versus `reference` and FFmpeg (2026-12-13)
Binary: frozen from commit 50e7e88 (`work/verify/fastloud-50e7e88`), both backends from the same
binary. Raw data `work/bench/20261213-203124-stage4-native`, logs `work/verify/`.

### Bit comparison (ffref, `--backend native`)
| Check | Result |
|---|---|
| 3 excerpts, 2 passes dynamic (I=-16/LRA=11/TP=-1.5) | identical |
| testmovie1 linear (I=-24/LRA=25/TP=-2), testmovie2 1 pass (I=-14/LRA=5/TP=-1) | identical |
| synthetic suite (`synth.py`) | 119 identical, 6 expected deviations (XFAIL), 0 errors |
| **whole films**: testmovie1 (1 audio track), testmovie2 and testmovie3 (2 audio tracks each) | **identical** – pass 1 and pass 2 statistics and PCM SHA-256 of every audio track, packet data of all output streams, audio timestamps, dispositions/tags/codecs, chapters, global tags |

Cross-check `--backend reference` with the same binary: excerpts and suite also identical.
The film run times (three films and FFmpeg in parallel) are **not** a speed measurement.

### Speed (120 s of audio, stages in memory; 1 warm-up + 3 measurement runs each)
**Caveat:** Measurement under load – macOS `mediaanalysisd` kept ~2 cores busy, load 3.4 at the start
and up to 19 at the end (the script had waited 30 min in vain for load < 1.5). Therefore the
**minimum** of the three runs is given; medians spread up to 40%. Only differences that point in the same
direction across all clips and runs are reliable.

| Stage (minimum, s) | testmovie1 ref / native | testmovie2 ref / native | testmovie3 ref / native | Trend native |
|---|---|---|---|---|
| up (fltp 48k → dbl 192k) | 0.754 / 2.077 | 0.740 / 2.153 | 0.757 / 2.075 | **≈ 2.8× slower** |
| loudnorm (dynamic, 192k) | 9.726 / 8.904 | 9.346 / 9.321 | 9.614 / 8.663 | on par to ~10% faster |
| down (dbl 192k → fltp 48k) | 2.152 / 2.105 | 1.862 / 2.112 | 1.857 / 2.123 | ≈ 13% slower |
| chain | 12.448 / 12.929 | 12.023 / 13.063 | 12.303 / 13.307 | ≈ 4–9% slower |
| e2e (2 passes, AC3) | 25.641 / 26.745 | 26.938 / 32.478 | 26.533 / 27.869 | within the noise, rather slower |

ffmpeg CLI decode + chain (median): 11.99 / 12.50 / 12.94 s – on par with `reference`, as in M5.

* `up`: The native upsampler reproduces the computation order of the NEON kernel of libswresample
  (4 tracks, two `fmla` each, `(a0+a1)+(a2+a3)`) in scalar code; libswresample uses real
  NEON assembly. With `std::arch` intrinsics in the same order this can be fixed bit-neutrally.
* `loudnorm`: The plain port is already as fast as the C code without any optimization.
* Conclusion: Stage 4 delivers bit equality, no speed-up yet (as planned: port faithfully first,
  optimize afterwards). `auto` therefore stays `reference` (D11).

## M7 – Stage 5: optimized `native` engine (2026-12-14)
Binary: `work/verify/fastloud-1e244b2` (commit 1e244b2, SHA-1 d79b170c…), all variants from the
same binary; `serial` = the same binary with `FASTLOUD_THREADS=0` (no pipeline threads, no
`r128_out` worker). Raw data `work/bench/20261214-115757-stage5`, logs `work/verify/*-1e244b2*`.
Included (D11, `docs/loudnorm-algorithm.md` §6): NEON resampler (A6/A7), ebur128 with channel lanes
and 3-s prefix cache (A2/A3), chain as a thread pipeline with `r128_out` on its own worker (A4a).

**Correction:** A first run (`work/bench/20261214-101211-stage5`, logs `*-fbaacc7*`) ran
by mistake with the build of fbaacc7 (without threads); it is valid only for fbaacc7 and matches
the `serial` column below. Since then `scripts/freeze-bin.sh` only freezes binaries directly after
a build of the clean HEAD.

### Bit comparison (ffref against FFmpeg 9.0.2)
| Check | Result |
|---|---|
| 3 excerpts, 2 passes dynamic (I=-16/LRA=11/TP=-1.5), `native` | identical |
| testmovie1 linear (I=-24/LRA=25/TP=-2), testmovie2 1 pass (I=-14/LRA=5/TP=-1), `native` | identical |
| testmovie3 2 passes with `FASTLOUD_THREADS=0` | identical |
| synthetic suite, `native` | 119 identical, 6 XFAIL (deliberate rejections), 0 errors |
| **whole films** (testmovie1, testmovie2, testmovie3), `native` | **identical** (all check points as in M6) |
| commit eb2a270 (`auto` = `native`), suite and 5 excerpt checks without `--backend` | identical (suite 119 / 6 XFAIL / 0 errors) |

### Speed (120 s of audio; 1 warm-up + 3 measurement runs, median)
Load at the start 1.47 (target ≤ 1.5), at the end 3.24; spread of the three runs mostly < 1%.

| Stage (median, s) | reference | native | serial | Factor native/ref |
|---|---|---|---|---|
| up (fltp 48k → dbl 192k) | 0.74 | 0.58 | 0.58 | 1.28× |
| loudnorm (dynamic, 192k) | 9.19–9.36 | 1.50–1.53 | 1.74–1.76 | 6.1× |
| down (dbl 192k → fltp 48k) | 1.85–1.86 | 0.54 | 0.54 | 3.4× |
| chain | 11.81–11.89 | 1.60–1.62 | 2.87–2.89 | **7.3–7.4×** |

Against the FFmpeg CLI (same recipe as ffref; wall and CPU time, median):

| Excerpt | ffmpeg decode+chain | native decode+chain | ffmpeg e2e (2 passes) | native e2e | serial e2e | CPU s e2e ffmpeg / native / serial |
|---|---|---|---|---|---|---|
| testmovie1 (1 track 5.1) | 11.94 | 1.75 (**6.8×**) | 24.57 | 3.57 (**6.9×**) | 5.90 (4.2×) | 25.8 / 7.8 / 6.8 |
| testmovie2 (2 tracks) | 11.92 | 1.77 (**6.7×**) | 26.02 | 4.70 (**5.5×**) | 6.61 (3.9×) | 55.0 / 22.9 / 15.1 |
| testmovie3 (2 tracks) | 11.92 | 1.78 (**6.7×**) | 26.50 | 4.74 (**5.6×**) | 6.66 (4.0×) | 54.8 / 22.7 / 15.4 |

* `reference` is on par with the FFmpeg CLI as in M5/M6 (e2e 24.4 / 25.6 / 25.7 s).
* Without threads `native` is 4.1× (chain) and 3.9–4.2× (e2e) faster; the threads bring another
  1.8× in the chain at ~2 cores. The critical path is now the loudnorm thread
  (1.5 s ≈ chain time 1.6 s): `r128_in`, limiter and the 3-s window determine the run time.
* The goal from Readme §1 (5–10× compared to FFmpeg) has been reached on this machine (M1) and these excerpts:
  e2e 5.5–6.9×, with 2.4–3.3× less CPU time than FFmpeg.
* Open: With threads the CPU time rises noticeably for two tracks (22.9 instead of 15.1 CPU s, for one
  track 7.8 instead of 6.8). Presumably stages then run on the efficiency cores (~10 threads on 4P+4E);
  check with a profile before adding more threads.

## M8 – Stage 5: `r128_in` as its own stage (A1) and pass 2 replay (D12) (2026-12-14)
Binaries: `m7` = `work/verify/fastloud-eb2a270` (state M7), `a1` = `fastloud-ed3ba0c` (SHA-1 8775b631…,
`r128_in` one pipeline stage before loudnorm), `d12` = `fastloud-b1828e1` (SHA-1 dc27f321…, additionally D12:
pass 2 replays the input measurement from pass 1), `d12off` = the same with `FASTLOUD_REPLAY=0`, `ref` =
`fastloud-b1828e1 --backend reference`. Raw data `work/bench/20261214-164612-m8`, logs
`work/verify/{accept,film,bench}-{ed3ba0c,b1828e1}*`, profile `work/profile/20261214-171001-m8-tm2-threads`.

### Bit comparison (ffref against FFmpeg 9.0.2)
| Check | ed3ba0c (A1) | b1828e1 (A1 + D12) |
|---|---|---|
| synthetic suite | 119 identical, 6 XFAIL, 0 errors | 119 identical, 6 XFAIL, 0 errors |
| 6 excerpt checks as in M7 (incl. `FASTLOUD_THREADS=0`) | identical | identical |
| testmovie2 2 passes with `FASTLOUD_REPLAY=0` | – | identical |
| testmovie1 2 passes with `FASTLOUD_TEST_CORRUPT_REPLAY=1` (forced hash error in frame 3) | – | identical; warning, pass 2 reruns without replay |
| **whole films** (testmovie1, testmovie2, testmovie3) | **identical** | **identical** (pass 2 with replay) |

The SHA-1 of the binaries was the same before and after each acceptance.

### Speed (120 s of audio; 1 warm-up + 3 measurement runs, median)
Load at the start 1.48, at the end 3.36; range of the three runs mostly < 1%, e2e up to 2%.

| Stage (median, s) | ref | m7 | a1 | d12 | d12off |
|---|---|---|---|---|---|
| up | 0.74 | 0.58 | 0.58–0.59 | 0.58–0.60 | 0.57–0.59 |
| loudnorm (dynamic, 192k) | 9.20–9.25 | 1.50–1.52 | 1.08–1.09 | 1.07–1.08 | 1.08 |
| down | 1.86 | 0.54 | 0.54–0.56 | 0.55–0.56 | 0.55–0.56 |
| chain | 11.81–11.88 | 1.60–1.62 | 1.20–1.21 | 1.20–1.22 | 1.20–1.21 |
| Factor chain against ref | 1 | 7.3–7.4× | **9.8–9.9×** | 9.7–9.9× | 9.8–9.9× |

The stages `chain`/`loudnorm` run a pass without a pass-1 track, D12 has no effect there (d12 ≈ a1).

e2e (`fastloud IN OUT`, 2 passes, all tracks) against the FFmpeg CLI, wall time in s and factor against FFmpeg:

| Excerpt | ffmpeg | m7 | a1 | d12 | d12off |
|---|---|---|---|---|---|
| testmovie1 (1 track 5.1) | 24.48 | 3.55 (6.9×) | 2.62 (9.3×) | **2.31 (10.6×)** | 2.68 (9.1×) |
| testmovie2 (2 tracks) | 26.16 | 4.63 (5.7×) | 4.60 (5.7×) | **3.78 (6.9×)** | 4.70 (5.6×) |
| testmovie3 (2 tracks) | 26.01 | 4.78 (5.4×) | 4.69 (5.5×) | **3.78 (6.9×)** | 4.76 (5.5×) |

CPU seconds e2e (median):

| Excerpt | ffmpeg | m7 | a1 | d12 | d12off |
|---|---|---|---|---|---|
| testmovie1 | 25.6 | 7.7 | 9.1 | 7.8 | 9.3 |
| testmovie2 | 55.3 | 22.4 | 29.5 | 23.3 | 29.4 |
| testmovie3 | 54.9 | 22.7 | 29.8 | 23.6 | 29.8 |

* A1 shortens the chain by 25% (1.60 → 1.20 s) and e2e with one track by 26%, but costs
  ~0.7 CPU s more per chain run (own thread, handovers). With two tracks A1 brings almost nothing for e2e
  (4.63 → 4.60 s) at +7 CPU s: two tracks × two passes then occupy ~6 cores on 4P+4E; the run is
  limited by the CPU, no longer by a single thread.
* D12 saves `r128_in` entirely in pass 2: e2e −12% (1 track) and −18–19% (2 tracks), CPU time back
  at the level of M7. With `FASTLOUD_REPLAY=0`, `d12off` corresponds to state `a1`.
* Result against the FFmpeg CLI: e2e **6.9–10.6×** faster with 2.3–3.3× less CPU time.

### Profile (whole film testmovie2, pass 1, `b1828e1`, 20 s from second 5)
One thread per stage per track; busy time and self-time shares (`sample`, split by thread):

| Thread (per track) | busy | largest shares |
|---|---|---|
| InMeter (`r128_in`) | 94–97% | window sums (`acc_sq`, 3-s window every 100 ms) 73–75%, `memmove` 10%, K-filter 7–9%, `madvise` 3% |
| loudnorm (+ `r128_out` handover) | 67–72% | `filter_frame` (gain) 31–33%, `memmove` 30–32%, `detect_peak` 18%, limiter 9–10%, `madvise` 7–8% |
| up / down (one thread each) | 56–60% | resampler core 55%, `swr_convert` 21%, `memmove` 14–15% |
| `r128_out` worker | 38–41% | sums of squares 57–60%, K-filter 29–34% |
| Decoder/demux | 9–28% | libavcodec, `content_hash` (pass-1 track for D12) 9–10% |

* The critical path is now the InMeter thread; almost all of its time is the serial chains of the
  3-s windows. Each window query is its own independent chain → can be distributed across several threads
  (A1b) without changing the summation order.
* Copies (`memmove`) and releases of large buffers (`madvise`) together cost ~17% of the total
  CPU time, 38% in the loudnorm thread. They do not change any computation and are the next lever for
  CPU time (two tracks are CPU-bound).

## M9 – Stage 5: copies and buffer swaps reduced (B1) (2026-12-14)
Binaries: `d12` = `work/verify/fastloud-b1828e1` (state M8), `b1` = `fastloud-7234c34` (SHA-1 1bd14ed9…),
`ref` = `fastloud-7234c34 --backend reference`. B1: The framer queues frame references instead of copies and
reads a chunk that is exactly one frame in place; loudnorm writes directly into output frames from
an `AVBufferPool`; the `r128_out` worker gets a frame reference; the resampler reuses its
output buffers, packed frames come from the pool. No computation changed. Raw data
`work/bench/20261214-190319-m9`, logs `work/verify/{accept,film,bench}-7234c34*`, profile
`work/profile/20261214-192635-m9-tm2-threads`.

### Bit comparison (ffref against FFmpeg 9.0.2, `7234c34`)
| Check | Result |
|---|---|
| synthetic suite | 119 identical, 6 XFAIL, 0 errors |
| 8 excerpt checks as in M8 (incl. `FASTLOUD_THREADS=0`, `FASTLOUD_REPLAY=0`, forced hash error) | identical |
| **whole films** (testmovie1, testmovie2, testmovie3) | **identical** |

The SHA-1 of the binary was the same before and after the acceptance. Unit tests: 106 passed (new: buffer pool).

### Speed (120 s of audio; 1 warm-up + 3 measurement runs, median)
Load at the start 1.46, at the end 6.43. `d12` ran 7–10% slower in M9 than in M8 (same binary); the
values are therefore comparable only within M9.

| Stage (median, s) | testmovie1 d12 | testmovie1 b1 | testmovie2 d12 | testmovie2 b1 | testmovie3 d12 | testmovie3 b1 |
|---|---|---|---|---|---|---|
| up | 0.59 | 0.54 | 0.59 | 0.49 | 0.59 | 0.52 |
| loudnorm (dynamic, 192k) | 1.19 | 1.19 ¹ | 1.14 | 0.94 | 1.13 | 0.97 |
| down | 0.62 | 0.55 | 0.56 | 0.55 | 0.57 | 0.56 |
| chain | 1.33 | **1.13** | 1.33 | **1.07** | 1.28 | **1.12** |
| chain CPU s | 4.20 | 3.46 | 4.21 | 3.42 | 4.16 | 3.51 |
| Factor chain against ref | 9.0× | **10.7×** | 9.2× | **11.5×** | 9.4× | **10.8×** |

¹ Spread 1.06–1.31 s (for d12 1.18–1.27 s).

e2e (`fastloud IN OUT`, 2 passes, all tracks), wall time in s, factor against FFmpeg, CPU seconds:

| Excerpt | ffmpeg | d12 | b1 | CPU s ffmpeg / d12 / b1 |
|---|---|---|---|---|
| testmovie1 (1 track 5.1) | 25.90 | 2.59 (10.0×) | **2.26 (11.5×)** | 26.8 / 8.2 / 7.3 |
| testmovie2 (2 tracks) | 28.34 | 4.17 (6.8×) | **3.26 (8.7×)** | 58.5 / 23.0 / 19.8 |
| testmovie3 (2 tracks) | 26.05 | 4.05 (6.4×) | **3.49 (7.5×)** | 54.7 / 23.6 / 20.1 |

* B1 shortens the chain by 13–20% and lowers its CPU time by 16–19%; e2e −13% (1 track) and
  −14–22% (2 tracks) with 11–15% less CPU time.
* Result against the FFmpeg CLI: e2e **7.5–11.5×** faster with 2.7–3.7× less CPU time.
* Intermediate step: The first version (`2a7f850`) made `up` slower (0.58 → 0.67 s) because
  interleaving the channels went through an iterator; the direct loop (`7234c34`) brought 0.48 s.

### Track by track instead of both tracks at the same time (e2e, 2 passes, 1 warm-up + 3 runs, median)
`--audio all` against `--audio 0` and `--audio 1` one after the other (each single run demuxes and muxes the whole
file, the other track is copied; the sum therefore slightly overestimates a true track-by-track mode).
Measured directly after the bench, load only from the runs themselves.

| Excerpt / binary | all tracks: wall / CPU s | track 0 + track 1: wall / CPU s | Difference wall / CPU |
|---|---|---|---|
| testmovie2 d12 | 4.12 / 23.8 | 2.34 + 2.29 = 4.63 / 17.5 | +12% / −27% |
| testmovie2 b1 | 3.48 / 20.0 | 2.08 + 2.04 = 4.12 / 15.2 | +18% / −24% |
| testmovie3 d12 | 4.08 / 23.5 | 2.35 + 2.36 = 4.71 / 17.6 | +15% / −25% |
| testmovie3 b1 | 3.53 / 19.9 | 2.20 + 2.10 = 4.30 / 15.6 | +22% / −22% |

* One after the other needs ~22–27% less CPU time; presumably because two simultaneous tracks with
  five stage threads each overload the 4 P cores (E cores, handovers, waiting) – not measured individually. Wall time rises by 12–22% because a single
  track does not fill the cores: its critical path is the InMeter thread.
* The shorter this critical path becomes (A1b), the closer track by track also gets to the
  simultaneous run in wall time.

### Profile (whole film testmovie2, pass 1, `7234c34`, 20 s from second 5)
| Thread (per track) | busy M8 → M9 | largest shares M9 |
|---|---|---|
| InMeter (`r128_in`) | 94–97% → 96% | window sums (`acc_sq`) 79%, K-filter 9%, `memmove` 7–8%, sample peak 3% |
| loudnorm (+ `r128_out` handover) | 67–72% → 53–54% | `filter_frame` (gain) 46–49%, `detect_peak` 23–25%, limiter 14%, `memmove` 12–13% (before 30%), `madvise` – (before 8%) |
| up / down | 56–60% → 48–51% | resampler core 67%, `swr_convert` 19%, `multiple_resample` 5%, `memmove` 5–6% (before 14–15%) |
| `r128_out` worker | 38–41% → 41% | sums of squares 63–64%, K-filter 25–28%, sample peak 7–9% |
| Decoder/demux | 9–28% → 11–31% | libavcodec, `content_hash` 8–9% |

* `memmove` drops across all threads from 14.1% to 6.7% of the busy time, `madvise` (before 2.8%)
  no longer appears in the profile.
  The remainder in the InMeter is the assembly of chunks across frame boundaries; this copy stays because
  splitting `add_frames` would shift the denormal flush points of the K-filter.
* The critical path remains the InMeter thread (96% busy, of which 79% window sums of the
  3-s queries); loudnorm is now idle almost half of the time.

## M10 – Track by track as default (D13) (2026-12-14)
Binary `work/verify/fastloud-1a9d19b` (commit `fd3e212`; the file name carries the hash from before the
history rewrite; SHA-1 7f5e92de…). Acceptance before the measurement: synthetic suite 119 identical /
6 XFAIL / 0 errors, 8 excerpt checks identical, whole films (testmovie1, testmovie2, testmovie3)
identical, plus 5 track-mode checks (both modes, `--audio 1,0`, 1 pass) identical, no
spool file left over. Logs `work/verify/{accept,film,bench}-tracks-1a9d19b*`, `film-1a9d19b-*`.

### Sequential vs. concurrent (e2e `normalize`, 2 passes, `-I -16 --lra 11 --true-peak -1.5`)
Excerpts: 1 warm-up + 3 runs each, modes alternating, median. Whole film: 1 run each. The script
waited 30 min for load < 1.5; the machine stayed at load 3–4 because of foreign processes (start 4.16).
The values are comparable only within M10.

| Input | sequential: wall / CPU s | concurrent: wall / CPU s | Wall | CPU time |
|---|---|---|---|---|
| testmovie2 120 s (2 tracks) | 3.86 / 14.3 | 3.39 / 18.9 | +14% | −25% |
| testmovie3 120 s (2 tracks) | 4.02 / 14.6 | 3.50 / 19.3 | +15% | −24% |
| testmovie1 120 s (1 track) | 2.15 / 7.0 | 2.17 / 7.0 | ±0 | ±0 |
| testmovie2, whole film (2 tracks) | 195.3 / 757 | 160.7 / 1021 | +21% | −26% |

* Confirms D13: sequential saves a quarter of the CPU time and costs 14–21% wall time. With one
  track both modes are equal (no spool).
* The real mode is below the estimate from M9 (sum of two single runs 4.12 / 4.30 s), because
  demux and mux run only once; different target values and load, so only roughly comparable.

## M11 – Stage 5: deferred window queries (A1b), running 400 ms chains, queue by samples (2026-12-15)
Binaries: `tracks` = `work/verify/fastloud-1a9d19b` (state M10, commit `fd3e212`), `a1b` =
`fastloud-7dfffb1` (A1b with D15), `gating` = `fastloud-b8c481d` (additionally running 400 ms chains;
SHA-1 4a65e73c…), `ref` = `fastloud-b8c481d --backend reference`. What has changed:
* A1b: The 3 s window queries of the input meter run deferred and interleaved (plan §4,
  state M9). Before any ring block is overwritten, every open chain advances over exactly that
  block; the measured values of a chunk are fixed at the end of the ring cycle. `FASTLOUD_DEFER=0`
  switches this off.
* 400 ms chains: The sums of squares of up to four open gating blocks run along directly after each
  write into the ring (`native/ebur128/gating.rs`); `calc_gating_block` takes over the finished
  sum. Each chain keeps its start value and order.
* D15: queue by samples behind the deferred input meter, holding back copied and spooled packets
  in the muxer.
No calculation changed. Raw data `work/bench/20261215-085711-m11c` (first run
`work/bench/20261214-234732-m11`), logs `work/verify/{tests,accept,synth,film,bench-m11}-b8c481d*`,
profile `work/profile/20261215-092329-m11c-tm2`. All runs under `caffeinate -i` (see below).

### Bit comparison (ffref vs. FFmpeg 9.0.2, `b8c481d`)
| Check | Result |
|---|---|
| workspace tests | 115 passed, 5 ignored (new: gating chains, budget queue, hold-back in the muxer) |
| synthetic suite | 119 identical, 6 XFAIL, 0 errors |
| 8 excerpt checks as in M8 | identical |
| **whole films** (testmovie1, testmovie2, testmovie3) | **identical** |
| `FASTLOUD_DEFER=0` testmovie3 1 pass, testmovie3 1 pass, testmovie2 `--tracks parallel` | identical |
| packet order in the container, 4 runs testmovie2 1 pass | 4× equal (`8475291e51c7`), equal to the state before A1b |

Cross-checks with deliberately introduced errors: The gating-chain test detects 4 of 5 (the
fifth, "no reset on a position jump", is equivalent: the chain is always taken out before the
ring overflow); the budget-queue tests 3 of 3 (two of them as hangs); the hold-back test
3 of 3.

### First run (2026-12-14, 23:47): A1b slower instead of faster
First bench with A1b (`3c32a05`, at that time a queue of 4 frames) against `tracks`, load at start 1.4:

| e2e (median, s) / CPU s | tracks | A1b `3c32a05` | A1b + 400 ms chains (interim state) |
|---|---|---|---|
| testmovie1 | 2.01 / 6.8 | 2.15 / 6.0 | 2.11 / 5.7 |
| testmovie2 | 3.64 / 13.9 | 3.94 / 12.4 | 3.90 / 11.8 |
| testmovie3 | 3.83 / 14.3 | 4.09 / 12.7 | 4.07 / 12.1 |

A1b saved 10–12% CPU time but cost 6–9% wall time; `FASTLOUD_DEFER=0` was faster on the same
binary (testmovie1 2.06–2.10 vs. 2.24 s). Cause: The input meter releases its frames in
bursts (~3 s of audio per ring cycle); behind a queue of 4 frames it blocks until
loudnorm has worked off the burst, so the two stages run alternately. Cross-check with a
queue of 256 frames (wall time, s):

| Excerpt | Queue 4, deferred | Queue 4, immediate | Queue 256, deferred | Queue 256, immediate |
|---|---|---|---|---|
| testmovie1 | 2.15–2.17 | 1.91–1.92 | 1.71–1.72 | 1.85–1.87 |
| testmovie2 | 3.93–4.08 | 3.47–3.69 | 3.02–3.08 | – |
| testmovie3 | 4.08–4.33 | – | 3.46–3.73 | 3.97–4.03 |

From this D15: queue by samples (720,000) instead of by frames; same wall time as queue 256
(testmovie1 1.71–1.72 s, testmovie2 3.03–3.21 s, testmovie3 3.19–3.44 s), without giving up the memory limit.
With the larger queue the packet order in the container diverged (D15) – only after the
hold-back in the muxer is the acceptance fully identical again.

Three runs that night took 304–973 s instead of 2–4 s: The Mac went into maintenance sleep despite
running processes (`pmset -g log`, 00:38–00:54 and 01:02–01:18). The runs are discarded; all
further measurements run under `caffeinate -i`.

### Speed (120 s audio; 1 warm-up + 3 measurement runs, median)
Load at start 3.71, at end 4.77: foreign processes (CleanMyMac HealthMonitor ~1.1 cores, Spotlight
`mds_stores` ~0.6, Jump Desktop ~0.6). `tracks` therefore ran ~5% slower than in the first run; the
values are comparable only within this run.

| Stage (median, s) | testmovie1 tracks / a1b / gating | testmovie2 tracks / a1b / gating | testmovie3 tracks / a1b / gating |
|---|---|---|---|
| loudnorm (input meter + loudnorm, 192k) | 0.98 / 0.71 / **0.67** | 0.97 / 0.70 / **0.66** | 0.97 / 0.70 / **0.67** |
| chain | 1.09 / 0.79 / **0.76** | 1.12 / 0.78 / **0.79** | 1.15 / 0.79 / **0.76** |
| chain CPU s | 3.45 / 3.14 / **2.82** | 3.57 / 3.18 / **2.96** | 3.64 / 3.19 / **2.85** |
| factor chain vs. ref (gating) | **15.9×** | **16.0×** | **15.8×** |

e2e (`fastloud IN OUT`, 2 passes, all tracks, track by track as since D13), wall time in s, factor vs.
FFmpeg, CPU seconds:

| Excerpt | ffmpeg | tracks | a1b | gating | CPU s ffmpeg / tracks / a1b / gating |
|---|---|---|---|---|---|
| testmovie1 (1 track 5.1) | 25.17 | 2.12 (11.9×) | 1.81 (13.9×) | **1.86 (13.6×)** | 26.4 / 7.2 / 6.7 / **6.5** |
| testmovie2 (2 tracks) | 27.17 | 4.00 (6.8×) | 3.35 (8.1×) | **3.23 (8.4×)** | 57.1 / 15.1 / 14.3 / **13.2** |
| testmovie3 (2 tracks) | 26.90 | 4.14 (6.5×) | 3.48 (7.7×) | **3.39 (7.9×)** | 56.5 / 15.4 / 14.3 / **13.3** |

* Compared with M10 (`tracks`): chain −29–34% wall time and −17–22% CPU time; e2e −12% (1 track) and
  −18–19% (2 tracks) wall time at −10–13% CPU time.
* Result against the FFmpeg CLI: e2e **7.9–13.6×** faster at **4.1–4.3×** less CPU time.
  Two tracks sequentially are thus about as fast as concurrently in M9 (3.23 / 3.39 s vs.
  3.26 / 3.49 s, different load), at roughly a third less CPU time (13.2 vs. 19.8 CPU s).
* Compared with `a1b`, the 400 ms chains mainly save CPU time (chain −7–11%, e2e −3–8%); the
  wall time of testmovie1 is within the scatter (gating 1.77–1.93 s, a1b 1.80–1.81 s).
* Compared with the first run, the variants with budget queue need 11–13% more e2e
  CPU time, the unchanged `tracks` 5% more. Part of this is presumably the price of the
  overlap (more threads running at once); not measured separately.

### Deferred vs. immediate (`FASTLOUD_DEFER`, same binary `b8c481d`, e2e, 1 warm-up + 3 runs, median)
| Excerpt | deferred: wall / CPU s | immediate: wall / CPU s | Wall | CPU time |
|---|---|---|---|---|
| testmovie1 | 1.97 / 6.72 | 2.25 / 7.22 | −12% | −7% |
| testmovie2 | 3.47 / 13.49 | 3.98 / 14.50 | −13% | −7% |
| testmovie3 | 3.62 / 13.72 | 4.28 / 15.00 | −15% | −9% |

Measured directly after the bench (load at end 6.9). With D15, A1b is a gain in both wall and CPU time.

### Memory (peak RSS, e2e 2 passes, `/usr/bin/time -l`)
| Excerpt | M10 `1a9d19b` | A1b `3c32a05` (queue 4) | `b8c481d` |
|---|---|---|---|
| testmovie1 | 318.5 MB | 342.6 MB | 333.2 MB |
| testmovie2 | 329.4 MB | 349.8 MB | 347.2 MB |

A1b holds back up to one ring cycle of 192 kHz frames (+15–24 MB); the budget queue and the
hold-back in the muxer cost nothing measurable beyond that.

### Profile (whole film testmovie2, pass 1, `b8c481d`, 20 s starting at second 5, per thread)
Load during recording ~7 (foreign processes and end of the bench); under load `sample` also counts
runnable but preempted threads as busy – the shares are upper bounds.

| Thread | busy | largest shares (of all samples of the thread) |
|---|---|---|
| loudnorm | **99.6%** | gain loop `filter_frame` 42%, `detect_peak` 31%, limiter 18%, `memmove` 8% |
| up-resampler 48 → 192 kHz | 82% | core 55%, `swr_convert` 17%, `multiple_resample` 5% |
| input meter | 66% | K filter 20%, interleaved window chains 19%, `memmove` 6% |
| `r128_out` | 50% | K filter 24%, sums of squares 14%, sample peak 6% |
| decoder | 49% | libavcodec 38%, frame hash (D12) 5% |
| demuxer | 18% | mostly `swtch_pri` (waiting for space) |

* The critical path is now the loudnorm thread (gain application, peak search, limiter), no longer
  the input meter (M9: 96%, now 66%). For comparison, the interim state of the 400 ms chains with
  a queue of 4 frames (`work/profile/20261215-005524-m11-tm2-gating`): no thread above 55%
  busy – the stages waited on each other alternately (see above).
* The second-largest thread is the up-resampler (82%); it becomes the bottleneck as soon as loudnorm
  gets faster.

### GPU feasibility test (Readme stage 7, `gpu-probe`, 3 runs, `work/verify/gpu-probe-386def8`)
The only part of the strict path that FFmpeg computes in float32 is the up-resampler
48 → 192 kHz (`int_sample_fmt` FLTP for all inputs with ≤ 4 bytes/sample). The probe computes its
core (32 taps, fixed FMA order as in the C code) with Metal (without fast-math) and compares every
output bit with the NEON core of the pipeline. Input: 121 s of 6-channel audio from testmovie2 plus an
appended block of edge values (subnormals, extreme values).

* Bit comparison: 348,215 of 139,391,208 output values differ, all in the edge-value block (246,808
  of them are subnormal on the CPU, 101,407 others with a normal result, no Inf/NaN, never subnormal
  on the GPU). Metal flushes fp32 subnormals to 0. On the real audio the GPU is bit-identical; usable therefore only
  with an input check and fallback to the CPU.
* Time for 121 s of 6-channel audio: CPU NEON (1 thread) 0.395–0.398 s, GPU in one dispatch
  0.033 s (11.9–12.0×). Without copies into the Metal buffers (shared memory, source filled once);
  in the pipeline at least one copy per frame would be added.
* At pipeline size (AC3 frames of 1536 input samples, dispatch synchronous):

| Frames per dispatch | Audio per dispatch | µs per dispatch | s per 120 s of audio |
|---|---|---|---|
| 1 | 0.032 s | 215–224 | 0.81–0.84 |
| 8 | 0.256 s | 341–343 | 0.160–0.161 |
| 64 | 2.048 s | 1,059–1,088 | 0.062–0.064 |
| 512 | 16.384 s | 4,891–4,945 | 0.036 |

  Frame by frame the GPU is slower than the CPU (0.81 vs. 0.40 s); faster only from ~8 frames per
  dispatch. Decision: D14.

## M12 – Stage 5: gain ramp, peak prefilter and output clamp of loudnorm vectorized (#7) (2026-12-15)
Binaries: `gating` = `work/verify/fastloud-b8c481d` (state M11), `lim` = `fastloud-ffd1529`
(SHA-1 d02cc5b8…). What has changed (`native/limiter.rs`, `native/loudnorm.rs`):
* Gain loop (`INNER_FRAME`): `buf_index` always runs ahead of the read pointer `prev_buf_index` by the
  limiter buffer size (210 ms), so the read and write ranges of a frame do not overlap.
  Then a NEON core computes the ramp `fma((n0 + f) / nb, gain_next − gain, gain)` for two frames
  at once and multiplies per channel pair; writing the input back into the 3 s ring is
  a copy. Otherwise (or forced in the test) the old loop remains, value by value.
* `detect_peak`: prefilter per block of 32 frames. If no |x| lies above the ceiling, nothing can be
  detected in the block; the only effect is `prev_smp` = |last value| per channel. Blocks with a
  candidate run through the unchanged code.
* Output clamp of the limiter: NEON comparison and selection, ring piece by piece.
Same operations in the same order per value, no fast-math. Raw data `work/bench/*-m12`,
logs `work/verify/{tests,accept,synth,film,bench-m12}-ffd1529*`, profile `work/profile/*-m12-tm2`.

### Bit comparison (ffref vs. FFmpeg 9.0.2, `ffd1529`)
| Check | Result |
|---|---|
| workspace tests | 119 passed, 5 ignored (new: cores vs. scalar with NaN/±0/Inf/subnormals, peak prefilter vs. old code, forced fallback path) |
| synthetic suite | 119 identical, 6 XFAIL, 0 errors |
| 8 excerpt checks as in M8 | identical |
| **whole films** (testmovie1, testmovie2, testmovie3) | **identical** |
| heavy limiting on real audio: testmovie1 `-8 / 20 / -6` 2 passes, testmovie2 `-9 / 5 / -4` 1 pass | identical |
| testmovie3 `--tracks parallel` | identical |
| packet order in the container, 4 runs testmovie2 1 pass | 4× equal (`8475291e51c7`) |

Cross-checks with deliberately introduced errors (peak prefilter always skips, no
`prev_smp` in the skipped block, first instead of last frame for `prev_smp`, sign of the clamp,
index of the ramp): The existing loudnorm tests (comparison with the C code) detected 3 of 5; the
two `prev_smp` errors only take effect when the next block begins just above the ceiling. The new
test `detect_peak_prefilter_matches_scalar` (random buffers, peaks, NaN, start states, 1–8
channels) detects all three prefilter errors.

### Speed (120 s audio; 1 warm-up + 3 measurement runs, median)
Load at start 1.9 (film acceptance beforehand), at end 4.0. Raw data `work/bench/20261215-112707-m12`.

| Stage (median, s) | testmovie1 gating / lim | testmovie2 gating / lim | testmovie3 gating / lim |
|---|---|---|---|
| loudnorm (input meter + loudnorm, 192k) | 0.659 / **0.435** (1.51×) | 0.632 / **0.435** (1.45×) | 0.640 / **0.438** (1.46×) |
| chain | 0.714 / **0.633** | 0.693 / **0.653** | 0.703 / **0.635** |
| chain CPU s | 2.65 / **2.17** | 2.63 / **2.14** | 2.64 / **2.16** |
| up (48 → 192 kHz, unchanged) | 0.486 / 0.487 | 0.486 / 0.487 | 0.486 / 0.487 |

e2e (`fastloud IN OUT`, 2 passes, track by track), wall time in s (range), CPU seconds:

| Excerpt | ffmpeg | gating | lim | CPU s ffmpeg / gating / lim |
|---|---|---|---|---|
| testmovie1 (1 track 5.1) | 24.46 | 1.68 (1.67–1.71) | **1.41** (1.41–1.42) | 25.6 / 6.0 / **5.1** |
| testmovie2 (2 tracks) | 26.17 | 2.97 (2.97–2.97) | **2.76** (2.76–2.79) | 55.2 / 12.2 / **10.2** |
| testmovie3 (2 tracks) | 27.00 | 3.14 (3.14–3.14) | 3.22 (2.90–3.37) | 56.5 / 12.4 / **10.9** |

* loudnorm stage 1.45–1.51× faster, CPU time of the chain −18%, e2e −16–17% CPU time.
* e2e wall time: testmovie1 −16%, testmovie2 −7%; testmovie3 scatters widely (2.90–3.37 s, load rose to 4
  toward the end) and cannot be evaluated here – second measurement in M13.
* The chain gains less than the loudnorm stage: The up-resampler (0.49 s) is now the
  slowest stage and limits the throughput.

### Profile (whole film testmovie2, pass 1, `ffd1529`, 20 s starting at second 5, per thread)
`work/profile/20261215-113652-m12-tm2`, load ~4.

| Thread | busy | largest shares (of all samples of the thread) |
|---|---|---|
| up-resampler 48 → 192 kHz | **99.3%** | core 74.7%, `swr_convert` 13.6%, `multiple_resample` 5.3%, `memmove` 4.1% |
| input meter | 81.6% | K filter 23%, window chains 26%, sample peak 8% |
| decoder | 73.4% | libavcodec 60%, frame hash (D12) 6% |
| `r128_out` | 58.1% | K filter 25%, sums of squares 19%, sample peak 7% |
| loudnorm | 45.3% | `memmove` 17.9%, gain ramp 11.9%, limiter 7.7%, `detect_peak` 6.5% |
| demuxer | 11.6% | mostly waiting |

* loudnorm went from 99.6% (M11) to 45% busy; the rest of the thread is now mainly copying
  (chunk assembly, ring).
* The critical path is the up-resampler – next step #6 (channels on two threads).

## M13 – Stage 5: up-resampler on two threads (#6) (2026-12-15)
What has changed (`chain.rs`): For planar input (`fltp`/`dblp`) with a rate change to
packed `dbl` (the up-conversion before loudnorm in the thread chain), the channels from
⌈n/2⌉ on get their own resampler in a helper thread. The state of a resampler (`index`/`frac`,
buffer fill, output sizes, pts) depends only on the frame sizes, every channel is computed on its own;
both halves therefore deliver the same frames with exactly the samples of a single resampler.
The halves are written directly into the packed `dbl` frame (cast as in `out_convert`).
`FASTLOUD_UP_SPLIT=0` switches the split off; in serial mode (`FASTLOUD_THREADS=0`) it stays off.

### First state `064149a`: halves in lockstep – no gain
Acceptance fully identical (18 checks incl. whole films and `FASTLOUD_UP_SPLIT=0`), measurement
`work/bench/20261215-130529-m13` (load at start 1.8, at end 4.1):

| Median, s (CPU s) | testmovie1 lim / split | testmovie2 lim / split | testmovie3 lim / split |
|---|---|---|---|
| up | 0.487 / 0.446 | 0.765¹ / 0.450 | 0.487 / 0.443 |
| chain | 0.637 / 0.638 | 0.635 / 0.636 | 0.635 / 0.639 |
| e2e | 1.417 (5.10) / 1.478 (5.28) | 2.763 (10.17) / 2.843 (10.53) | 2.911 (10.43) / 3.021 (10.84) |

¹ one outlier (0.487–0.838 s).

The stage became only 8% faster, e2e 3–4% slower. Profile (`work/profile/20261215-131501-m13-tm2`):
main and helper thread each only 51–66% busy. Cause: For each input frame (~3,750 per 120 s) the
caller sent the job, computed its half and then waited for the helper thread – every frame paid
a wake-up. The chain remained unchanged because it no longer depends on the up-resampler.

### Second state: halves staggered
The helper thread may lag up to 8 jobs behind; its results are collected as soon as they are there
and merged when both halves of a frame are available (at the end, all). The merge
writes the packed frame row by row instead of in one pass per plane. First A/B comparison
(testmovie2, `benchmark`, 2 rounds, load ~3.5 due to Spotlight):

| Median, s | lim `ffd1529` | lockstep `064149a` | staggered |
|---|---|---|---|
| up | 0.486 / 0.486 | 0.445 / 0.449 | **0.295 / 0.309** |
| chain | 0.634 / 0.640 | 0.635 / 0.644 | 0.623 / 0.645 |
| e2e | 2.760 / 2.769 | 2.844 / 2.891 | **2.593 / 2.590** |

Profile of a single-pass run (testmovie2, `--passes 1`, `work/profile/20261215-131925-up2async-tm2-1pass`):
With the encoder, the critical thread is the AC3 encoder of libavcodec (99% busy), followed by the
down-resampler 192 → 48 kHz (88%, core `resample_common_double` 66%, `swr_convert` 18%); the
two halves of the up-resampler are 57–59% busy. Splitting the down-resampler in the same way
therefore only helps once the encoder no longer limits.

Acceptance `9bb87c8` fully identical (18 checks as above). Measurement `work/bench/20261215-144846-m13b`
(load 1.9 → 3.0), `lim` = `ffd1529`, `up2` = `9bb87c8`, split in both passes:

| Median, s (CPU s) | testmovie1 lim / up2 | testmovie2 lim / up2 | testmovie3 lim / up2 |
|---|---|---|---|
| up | 0.486 / 0.294 | 0.492 / 0.294 | 0.487 / 0.303 |
| chain | 0.634 / 0.621 | 0.636 / 0.621 | 0.654 / 0.624 |
| e2e | 1.420 (5.11) / 1.333 (5.54) | 2.755 (10.08) / 2.603 (11.18) | 2.899 (10.33) / 2.727 (11.43) |
| ffmpeg e2e | 24.45 (25.64) | 26.15 (55.27) | 25.93 (54.78) |

The stage is 1.6–1.7× faster, e2e 6% faster – but with 8–11% more CPU time.

### Where the additional CPU time comes from
Same binary, only `FASTLOUD_UP_SPLIT` toggled (testmovie2 e2e, 2 runs each): without split
2.78–2.81 s / 10.26–10.31 CPU s, with 2.63–2.67 s / 11.32–11.66 CPU s. The computing work is the same
apart from the merge; more jobs and wake-ups alone do not explain the difference:

| Attempt (testmovie2 e2e, load ~4.5) | Wall time s | CPU s |
|---|---|---|
| one job per frame, lead 8 (state `9bb87c8`) | 2.626 | 11.35 |
| one job per frame, lead 32 | 2.659 | 11.30 |
| jobs bundled to ≥ 2,048 samples, lead 8 | 2.661 | 11.22 |
| bundled ≥ 4,096, lead 4 / 8 | 3.002 / 2.967 | 11.70 / 11.42 |
| bundled ≥ 8,192, lead 4 | 2.883 | 11.04 |
| bundled ≥ 16,384, lead 2 (own binary, load ~3.5) | 2.91 | 10.47 |

Less CPU time came only together with more wall time: As soon as the halves run side by side less
often, both fall back to the state without split. Assumption (not measured directly on the M1): With more
threads computing at the same time, more work ends up on the efficiency cores, which need more CPU
seconds per unit of work. The bundling was removed again.

### Only in pass 1
With the encoder, the up-resampler is not the critical thread (profile above); there the
split brings hardly any wall time but costs the same CPU time. Counter-measurement, 2 runs each, load 5.5–6.7:

| e2e, s (CPU s) | testmovie1 | testmovie2 |
|---|---|---|
| without split | 1.44–1.46 (5.15–5.21) | 2.80–2.84 (10.36–10.40) |
| in both passes | 1.36–1.37 (5.65) | 2.64–2.66 (11.41–11.43) |
| only in pass 1 | 1.37–1.39 (5.41–5.57) | 2.69–2.71 (10.82–10.92) |

In both passes: −6% wall time for +10% CPU time; only in pass 1: −4–5% for +5%. Decision
by the project owner: only in pass 1 (D16).

### Acceptance `cffa03f` (split only in pass 1)
Bit comparison: tests 120 passed (5 ignored), synth suite 119 PASS / 6 XFAIL / 0 deviations,
all clips, additional cases (heavy limiting, `--tracks parallel`, `FASTLOUD_UP_SPLIT=0`) and the three
whole films identical (18 of 18); packet order equal in 4 of 4 runs.

Speed (`work/bench/20261215-191346-m13c`), median of 3 runs, e2e 2 passes, s (CPU s). The
run started under load (load 3.2, at end 5.2), so the absolute values are above M13b; only the
comparison within the run counts:

| e2e | without split `ffd1529` | only pass 1 `cffa03f` | ffmpeg |
|---|---|---|---|
| testmovie1 | 1.436 (5.14) | 1.426 (5.61) | 27.15 (28.02) |
| testmovie2 | 3.400 (11.20) | 3.109 (11.46) | 28.31 (58.05) |
| testmovie3 | 3.103 (11.07) | 2.973 (11.46) | 26.99 (56.44) |

−1 / −9 / −4% wall time at +9 / +2 / +4% CPU time; the calmer counter-measurement above (−4–5% for +5%)
remains the basis of D16.

## M14 – Output rule (D17), batch mode and night track (D18), safe outputs (D19) (2026-12-15/16)
Binaries: `work/verify/fastloud-dcbce5c` (D17), `fastloud-d01b5b2` (final state with D18/D19; the
batch default below was changed after this measurement and does not affect any output). Two new
films with 120 s clips like the others: testmovie4 (HEVC, 2× TrueHD Atmos 7.1, 2× AC3 5.1,
5,245.5 s) and testmovie5 (H.264, 2× DTS-HD MA 5.1, 4,091.2 s). FastLoud and the FFmpeg CLI write
TrueHD and DTS as AC3 640 kbit/s, 7.1 downmixed to 5.1 before loudnorm (D17). Logs
`work/verify/{synth,m14,films-final}-d01b5b2.log`, raw data `work/bench/20261215-225528-m14`.

### Bit comparison
| Check | Result |
|---|---|
| workspace tests (`d01b5b2`) | 125 passed, 5 ignored; clippy clean |
| synthetic suite (`dcbce5c`, `d01b5b2`) | 141 identical, 6 XFAIL, 0 errors (each) |
| 14 clip cases: testmovie1–5 with the default targets, extreme targets (`-24/25/-2`, `-14/5/-1` 1 pass), replay off, testmovie4 `--tracks parallel`, `--backend reference`, `FASTLOUD_THREADS=0`, single tracks, `--codec eac3 --bitrate 768k`, testmovie5 track 2 `--backend reference` | identical (`dcbce5c`, `0950995`, `d01b5b2`) |
| testmovie5 clip with the film's flags (no default subtitle stream) | `dcbce5c`: one flag differs; `d01b5b2`: identical |
| whole films testmovie1–4 (`dcbce5c`) | identical |
| whole film testmovie5 | `dcbce5c`: packet data identical, one flag differs (below); `d01b5b2`: identical incl. dispositions |
| whole films testmovie1–4 (`d01b5b2`, FastLoud only, against the stored FFmpeg packet hashes and the FFmpeg CLI's dispositions) | identical |

The whole-film runs of `dcbce5c` ran five films at once next to the FFmpeg references (load up to
97), so their times are no speed comparison: FastLoud 323 / 505 / 444 / 2,695 / 545 s for
testmovie1–5. The `d01b5b2` whole-film runs are not timed either: the machine slept for most of
them (power log: sleep after "Dark Wake Thermal Emergency", `caffeinate -i` did not prevent it).

### Default flag of copied streams
testmovie5 has two subtitle streams, neither marked default. The FFmpeg CLI marks the first stream
of a media type as default when the output has at least two streams of that type and none is
marked (`set_dispositions` in `fftools/ffmpeg_mux_init.c`; skipped with a manual `-disposition`);
FastLoud copied the flags unchanged. The whole-film output therefore differed in the default flag
of stream 3, with audio PCM, packet data and timestamps identical. The 120 s clips could not show
it: they had been cut with the FFmpeg CLI, which had already set the flag. The muxer now applies the
same rule (D19); a clip with the film's flags reproduces the difference with `dcbce5c` and passes
with `d01b5b2`.

### Batch mode and night track (D18)
* `batch -j 2` over four clips: packet hashes of every output equal to single `normalize` runs; a
  rerun skips the existing outputs; `--dry-run` lists them; outputs that would replace an input
  (same path, symbolic link, hard link) are refused before anything runs.
* `--add-track` on testmovie2 (2× AC3) and testmovie4 (TrueHD → AC3), `--tracks sequential` and
  `parallel`: every source audio track packet-identical to the input, every added track
  packet-identical to the track the replace mode writes; title "Night mode", not default, language
  of its source. With `--audio all`, testmovie4 gets four added tracks (two per language).

* Track choice (2026-12-16, branch `nighttrack`): testmovie2, 4 and 5 clips with `--add-track`
  alone, `--audio 1`, `--add-default` and `--tracks parallel`: each time exactly one added track,
  packet-identical to the same track of the replace mode, sources and video packet-identical to the
  input, default flag as requested (12 of 12). Normal mode against FFmpeg: testmovie1–5 clips and
  the testmovie5 clip without default subtitles identical. Workspace tests 127 passed, 5 ignored.

### Safe outputs and bounded buffers (D19)
* Hard link as output: on a scratch copy the old build truncated the shared file (20 s → 6 s);
  now refused, input unchanged, no part file left behind (test `never_writes_into_the_input`).
* testmovie4 clip with the AC3 track cut to 30 s (120 s video): stream data identical between
  `8ae46da` and `0950995`, decodes without errors; peak RSS 641–756 MB instead of 787–804 MB.
* Open: one run of that file failed once with "writing packet of stream 0: Invalid argument
  (code -22)", with the old and the new build, under heavy load; 21 later runs (4 of them in
  parallel) passed. Cause not found.

### Speed (`d01b5b2`)
`bench.py --e2e`, median of 3 runs after 1 warm-up, 2 passes, source codec (TrueHD/DTS → AC3),
s (CPU s). Load at start 1.9, at end 3.0:

| e2e | audio | FastLoud | FFmpeg CLI | faster | less CPU |
|---|---|---|---|---|---|
| testmovie1 | 1× AC3 5.1 | 1.329 (5.25) | 24.36 (25.54) | 18.3× | 4.9× |
| testmovie2 | 2× AC3 5.1 | 2.629 (10.49) | 26.21 (55.42) | 10.0× | 5.3× |
| testmovie3 | 2× AC3 5.1 | 2.738 (10.83) | 26.17 (55.28) | 9.6× | 5.1× |
| testmovie4 | 2× TrueHD 7.1, 2× AC3 5.1 | 9.919 (32.95) | 42.20 (173.50) | 4.3× | 5.3× |
| testmovie5 | 2× DTS-HD MA 5.1 | 3.741 (13.19) | 25.78 (55.03) | 6.9× | 4.2× |

testmovie1–3 match M13b/M13c; D17–D19 cost no measurable time. testmovie4 is the slowest: four
tracks, two of them TrueHD 7.1 (decoding alone takes 1.03 s per 120 s and track).

`fastloud batch` over the five clips (600 s of media, 11 tracks), `/usr/bin/time`, 3 runs each:

| jobs | wall s | CPU s |
|---|---|---|
| `-j 1` | 20.34–21.07 (median 20.37) | 72.0–72.3 |
| `-j 2` | 15.77–15.80 (15.79, −22%) | 86.8–87.3 (+21%) |
| `-j 3` | 15.90–16.84 (16.18, −21%) | 88.2–91.0 (+23%) |

`-j 1` equals the sum of the single runs (20.36 s). A third job brings nothing here: testmovie4
alone takes 9.9 s. Two jobs trade 22% wall time for 21% more CPU time – the same trade as D13,
where CPU time was given the greater weight; the default is therefore one job (`-j 0` = one per
four cores).

## Film mode (2026-12-20)

Commit `46dad89`, D32. Apple M1, FFmpeg 9.0.2. Whole films, first audio track, default values (dialogue -19 LUFS, lift 6 dB, true peak -2 dBTP).

| Film | dialogue found | gain | quiet scenes up to | loud scenes down to | limiter, at most | limiter over 0.5 dB | integrated before → after | LRA before → after |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| testmovie1 | -25.1 LUFS | +6.1 dB | +6.0 dB | -12.2 dB | -10.2 dB | 2.3 % | -17.7 → -17.6 LUFS | 22.1 → 12.4 LU |
| testmovie2 | -30.4 LUFS | +11.4 dB | +6.0 dB | -9.7 dB | -6.8 dB | 2.4 % | -24.5 → -16.5 LUFS | 16.6 → 9.8 LU |
| testmovie3 | -24.6 LUFS | +5.6 dB | +6.0 dB | -8.4 dB | -11.3 dB | 1.8 % | -18.6 → -17.4 LUFS | 23.3 → 15.1 LU |
| testmovie4 | -22.5 LUFS | +3.5 dB | +6.0 dB | -4.5 dB | -6.3 dB | 1.0 % | -20.3 → -17.8 LUFS | 14.4 → 9.8 LU |
| testmovie5 | -21.7 LUFS | +2.7 dB | +6.0 dB | -5.6 dB | -8.3 dB | 3.8 % | -20.1 → -18.0 LUFS | 15.7 → 14.2 LU |

The dialogue came from the centre channel in all five. The true peak of the output was -2.00 dBTP everywhere; after AC3 at the source's bit rate the
highest samples of testmovie1, 2 and 5 were at -0.6, -1.2 and -1.9 dBFS.

How far the gain moves within 5 s, measured as the energy of output against input (loudnorm: -16 LUFS, LRA 11, -1.5 dBTP):

| Film | loudnorm: most, more than 3 dB, more than 6 dB | film mode: most, more than 3 dB, more than 6 dB |
|---|---|---|
| testmovie1 | 15.2 dB, 23 %, 5.3 % of the time | 12.2 dB, 10 %, 2.2 % |
| testmovie2 | 9.2 dB, 12 %, 0.2 % | 9.8 dB, 5 %, 0.6 % |
| testmovie5 | 13.9 dB, 25 %, 7.0 % | 6.7 dB, 2 %, 0.0 % |

So the gain moves much less often, but a jump from quiet to loud can still take it down as far as with loudnorm (testmovie2).

Checks:
* Against the draft script (Python, loudness from FFmpeg's `ebur128` filter, given the same dialogue level): the gain measured in the finished files is
  0.00 dB off in the median for testmovie1, 2 and 5. It differs by more than 0.3 dB in 4 to 8 % of the 100 ms blocks, nearly always
  downwards, which is the limiter.
* Dialogue without a centre channel: the five films mixed down to stereo, the level from the mid signal (share 96.5 %) against the
  loudness of the parts found by the centre: 0.5 dB off at most.
* Input loudness against loudnorm's own measurement: testmovie1 -17.67 and -17.68 LUFS, LRA 22.05 and 21.90 LU, true peak 3.82 and 3.81 dBTP.
* loudnorm is unchanged: synthetic suite 151 PASS, 7 XFAIL, 0 MISMATCH; 120 s of each of the five films identical in `ffref.py`; `passthrough.py` passes.
* The tests of the film mode also pass as an x86_64 program under Rosetta.

Time for testmovie1 (2 h 9 min, one AC3 5.1 track, audio only), median of 3 runs, load at start 8.3 and 5.7 and falling, so the numbers only compare the two:

| | pass 1 | pass 2 | total | CPU time |
|---|---:|---:|---:|---:|
| film mode | 9.4 s | 44.6 s | 54.1 s | 105 s |
| loudnorm | 31.3 s | 49.5 s | 80.9 s | 328 s |

In pass 2 the AC3 encoder sets the pace. The film mode has no conversion to 192 kHz.
