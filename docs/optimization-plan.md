# Optimization plan (as of 2026-12-13, after stage 2/3)

Basis: measurements M5 (docs/measurements.md), computation model docs/loudnorm-algorithm.md,
research docs/prior-art.md. All percentages are measured profile shares; the speed-ups
below are **expectations**, not measurement results – they are measured only after implementation.

## 1. Starting point (measured)

* Chain per audio stream (dynamic): ≈ 10× real time on one M1 core, FastLoud = ffmpeg CLI (±3%).
* End to end 2 passes: FastLoud = ffmpeg CLI (±2%); 2:08 h film 26.6 min (M3).
* Time distribution of dynamic pass 2 (M5):

| Block | Share | serially bound? |
|---|---|---|
| 3-s window sums (input and output) | 44% | one FMA chain per window; windows independent of each other |
| 400-ms blocks + 3-s LRA windows | ~16% | ditto |
| K filter (IIR 4th order, input and output) | 14% | recursive per channel; channels independent |
| 192 → 48 kHz (swresample, double) | 14% | no (every output independent) |
| 48 → 192 kHz (swresample, float, NEON) | 4% | no |
| Limiter | 3% | yes, state machine |
| Rest (conversion, gain, decode, encode) | ~5% | encode today runs in the same thread |

* Linear mode: the audio output is `input × constant`; the entire loudnorm work
  (K filter + blocks) is statistics. The bottleneck in the end-to-end run there is the non-overlapped encoder.

## 2. What "bit-identical" concretely demands (D9)

The reference is FFmpeg 9.0.2 **as built** (arm64, clang, `-Os`, FMA contraction within
expressions). The own engine must reproduce:
* every summation order (window sums by ring-buffer slot, not by time),
* every fused and every non-fused multiply-add at exactly the same place
  (`f64::mul_add` explicitly in Rust, otherwise separate; Rust never contracts by itself),
* the same libm functions (`pow`, `log10`, `exp`, `tan`, `sin` from the system libm),
* the call sizes of `add_frames` (denormal flush at the end of the call), ring-buffer reset, special cases
  (short inputs, FINAL replay in `r128_in`), the limiter peculiarities (docs/loudnorm-algorithm.md §1.4),
* the swresample kernels: 48 → 192 kHz in float with NEON lane order, 192 → 48 kHz in double with
  two 66-term chains; coefficients as constants dumped from the reference build.

On x86_64 the reference itself is different (no contraction, SSE/AVX/FMA3 kernels by CPU, glibc libm on Linux);
the port reproduces the x86_64 build there (D20).

## 3. Stage 4 – own bit-identical engine (`--backend native`)

Approach: **first port faithfully, then optimize.** Every sub-stage is verified bit-exactly before the
next.

1. **Oracle for sub-stages:** test crate that links the object files of the own FFmpeg build
   (`work/ffmpeg/build-n9.0.2/libavfilter/ebur128.o` etc., `-Os` like Homebrew) and
   calls `ff_ebur128_*` directly (the functions are not exported in the dylibs).
   Differential tests on random, silent, denormal, 5.1/7.1/mono signals with varied
   call decomposition; dumps per stage (filtered samples, block energies, histograms, gain curve).
2. **ebur128 port** (K filter, blocks, short-term, histograms, LRA) scalar, with the FMA patterns from
   the disassembly; tables (histogram, K-filter coefficients per rate) against reference dumps.
3. **loudnorm port** (state machine, Gaussian smoothing, limiter) – at first with swresample from
   libswresample; comparison at filter level (PCM SHA-256) for dynamic/linear/short/all
   synthetic cases.
4. **swresample kernel port** for the two configurations in use (other rates/formats
   stay with libswresample).
5. Switch: `--backend native` becomes the default only when ffref, synth.py (39 cases) and all three
   films are identical; `reference` remains as a check path.

**State 2026-12-13:** steps 1–4 implemented (`crates/fastloud-cref`, `native::ebur128`,
`native::loudnorm` with libavfilter framing, `native::resample` for all float/double configurations
and rates 8–192 kHz, not just the two configurations). Differential tests against the C code: 78 tests,
bit-identical, including mutation tests of the FMA places. `--backend native` is integrated (D11)
and identical on all three films (M6). Step 5 (default) is postponed: `native` is still
≈ 4–9% slower (scalar up-sampler ≈ 2.8× slower than the NEON assembly of libswresample);
`auto` becomes `native` as soon as it is measurably faster.
Encoder thread (#1 below) is implemented as well.

## 4. Stage 5 – optimizations in measured order

Class A = bit-identical by construction (details: docs/loudnorm-algorithm.md §6).

| # | Measure | addresses | Class |
|---|---|---|---|
| 1 | Encoder (and decoder) per stream in its own thread; pipeline overlap | encode ≈ 0.6 s/120 s in pass 2; linear pass 2 1.94 → ~1.3 s (expectation) | A, independent of the backend, doable immediately |
| 1b | Native up-sampler with NEON intrinsics (`vfmaq_f64`) in exactly the track and sum order of the libswresample kernel; check down-sampler chain | `up` 2.1 s → ≤ 0.75 s, `down` 2.1 → ≤ 1.86 s per 120 s (M6); precondition for `native` not being slower | A |
| 2 | Compute `r128_in` completely in advance, in parallel (K filter, blocks, 3-s windows depend only on the input) | ~30% off the critical path | A |
| 3 | Shared prefix of the 3-s windows within the same ring revolution (identical chain `[0,p)`) | halves window work (~15–20%) | A |
| 4 | Channels as SIMD lanes (NEON f64×2) for K filter and chains, order unchanged per lane | latency → throughput for the serial chains | A |
| 5 | `r128_out` off the critical path: asynchronous, as soon as `above_threshold == 1`; before that up to 10 frames of delay allowed | up to ~30% | A |
| 6 | Resampler in parallel by block/by channel with overlap | ~18% | A |
| 7 | Limiter scan with SIMD prefilter | ~3% | A |
| 8 | Omit `r128_out` entirely if no statistics are needed and `above_threshold == 1` or linear | up to ~40% in pass 2 | B (condition) |

**State 2026-12-14 (M7):** implemented #1b (NEON resampler: `up` 0.58 s, `down` 0.54 s), #3 (prefix cache),
#4 (channel lanes for K filter, sums of squares, sample peak), #5 (`r128_out` on its own worker from
`above_threshold == 1`) and a thread pipeline up → loudnorm → down. Result: loudnorm 9.2 → 1.5 s,
chain 11.8 → 1.6 s (7.3×), e2e 5.5–6.9× faster than the FFmpeg CLI; everything bit-identical.
Still open: #1 (encoder/decoder threads), #2 (`r128_in` in advance – now the critical path in the
loudnorm thread), #6 across threads, #7, #8 (B).

**Profile 2026-12-14** (whole film testmovie2, pass 1, threads, `work/profile/*stage5-tm2-threads`): both
loudnorm threads are 97–100% busy, all others mostly wait. Shares in the loudnorm thread:
`r128_in.loudness_shortterm` (3-s window every 100 ms) 38%, `r128_in.add_frames` 18%, limiter 15%,
gain loop 14%, copies/`malloc` (large buffers → `madvise`) ~10%. From this:
* #2 (A1) as its own pipeline stage before loudnorm (measured values per chunk via a side channel,
  `r128_in` goes back to loudnorm at the end for the flush frame) – done (M8).
* After that the `r128_in` stage is the bottleneck (~56% of today's thread); the window sums are
  independent chains per window and could be distributed across several threads (A1b).
* Reuse buffers instead of allocating anew per chunk (saves `malloc`/`madvise` and copies).

**State 2026-12-14 (M8):** implemented #2 (A1: `r128_in` as its own stage, chain 1.60 → 1.20 s) and D12
(pass 2 replays the input measurement of pass 1, `r128_in` is dropped there). e2e 6.9–10.6× faster than
the FFmpeg CLI, everything bit-identical. Profile M8: the bottleneck is the InMeter thread (window sums ~74%);
two tracks are CPU-bound (~6 busy cores). Next steps by leverage:
* B1 reduce copies and buffer switches (`memmove`/`madvise` ~17% of CPU time, 38% in the loudnorm thread):
  framer FIFO with read position instead of shifting, buffer pool for the 192-kHz frames. Class A, lowers
  the CPU time and thereby helps mainly with several tracks.
* A1b distribute window queries across several threads (per query unchanged chain over a time-linear
  copy of the ring). Shortens the critical path for one track; costs some CPU.
* Then gain loop/`detect_peak` and limiter (#7).

**State 2026-12-14 (M9):** implemented B1 (frame references in the framer, buffer pool for the 192-kHz frames,
reused resampler buffers). Chain −13–20%, e2e 7.5–11.5× faster than the FFmpeg CLI at
2.7–3.7× less CPU time, everything bit-identical. Profile M9: InMeter thread 96% busy, of which 79%
window sums; loudnorm only 53% busy. Track by track instead of simultaneously: −22–27% CPU time,
+12–22% wall time (M9). Next step:
* A1b, changed approach: delayed, interleaved 3-s queries instead of more threads. Each query
  is the chain `[0, p)` (prefix cache) and then `[p, N)` over the still-old ring slots. These slots
  are overwritten only in the following steps; all open queries of a ring revolution read
  them in the same order. Instead of computing each chain alone immediately (latency-bound, one FMA chain
  per channel pair), before every overwrite of a 100-ms block each open chain advances over exactly this
  block – up to 30 independent chains in one loop, data loaded only once. Every single
  chain stays unchanged in order and start value (bit-identical, class A). Price: the measured values
  of a chunk are only fixed at the end of the ring revolution (up to 3 s later); the InMeter holds back the frames
  that long so that the queues stay bounded. The histogram queries (`global`,
  `relative_threshold`, `range`) are then recomputed per chunk in the old order. Expectation:
  less CPU time and a shorter critical path at the same time – also helps track by track.
* Then 400-ms blocks diagonally interleaved (4 chains per block, without delay) and gain/limiter (#7).
* After A1b (decision 2026-12-14): GPU feasibility test (Readme stage 7), measured instead of estimated.
  Questions: (a) Is there a GPU part in the strict path with a measurable advantage? Candidates only
  order-independent or float32-exact operations (peak maxima, resampler kernel in float32 with
  fixed FMA order, without fast-math). (b) What does a non-strict float32 path on Metal bring
  (K filter as a scan, window sums) for batch operation, and how far does it deviate from FFmpeg?
  Result: measurement including transfer costs against the CPU stages, decision as a D entry.


**State 2026-12-15 (M11):** implemented A1b (delayed, interleaved 3-s queries), running
400-ms chains and D15 (queue by samples behind the delayed input meter, hold-back in the
muxer for a time-independent packet order). Chain −29–34% against M10 (15.8–16.0× against
`reference`), e2e 7.9–13.6× faster than the FFmpeg CLI at 4.1–4.3× less CPU time, everything
bit-identical. GPU feasibility test measured, decision D14: no GPU part in the default path.
Profile M11: the critical path is now the loudnorm thread (99.6% busy: gain loop 42%,
`detect_peak` 31%, limiter 18%), behind it the up-resampler (82%) and the input meter (66%).
Next steps by leverage:
* #7 gain loop, `detect_peak` and limiter: SIMD prefilter for the peak search, gain application
  vectorized (operation unchanged per sample), reduce copies in the limiter buffer (`memmove` 8%).
* Then #6, as soon as the up-resampler is the limit: channels on two threads (bit-identical, CPU).
* Open from M11: known deviation for early-ending audio tracks (D7), memory of the held-back
  192-kHz frames (store as float32 instead of double where lossless).

**State 2026-12-15 (M12):** #7 implemented: gain ramp, peak prefilter (blocks of 32 frames without
a value above the ceiling are skipped) and output clamp of the limiter with NEON, same
operations per value. loudnorm stage 1.45–1.51× faster, chain −6–11% wall time and −18% CPU time, e2e
−16–17% CPU time; whole films bit-identical. Profile M12: loudnorm only 45% busy, critical
path is the up-resampler (99%). Next steps:
* #6 up-resampler: channels on two threads (own resampler per half; state depends only on
  the frame sizes), output directly into the packed frame.
* Then input meter (82%) and decoder (73%); in the loudnorm thread mainly `memmove`
  (18%, chunk assembly and ring) remains.

**State 2026-12-15 (M13):** #6 implemented: second half of the channels with its own resampler in a
helper thread, offset by up to 8 frames, merging directly into the packed frame; bit-identical.
Stage 1.6–1.7× faster, but in both passes only −6% e2e wall time at +8–11% CPU time. Therefore only
in the analysis (D16): −4–5% wall time, +5% CPU time. In pass 2 the AC3 encoder is the limit (99%),
behind it the down-resampler (88%). Next steps:
* Pass 1 of the next track alongside the encoder-bound pass 2 of the previous one (only with several tracks).
* Input meter and decoder in pass 1; `memmove` in the loudnorm thread; split the down-resampler only
  when the encoder is no longer the limit.

After that the remaining serial core: gain controller (1 `pow` per 100 ms), gain application, limiter,
`r128_out` until the switch. Whether the research goal of 5–10× is reached is decided by the measurement
after #1–#6 (Amdahl: the serial remainder determines the limit).

## 5. Later / non-strict only

* Class C (own switch, never default): running sums/prefix sums for windows, float32 DSP,
  FFT/polyphase oversampling, faster `log10`/`pow`. Measure how often `%.2f` statistics and PCM
  deviate from strict mode.
* GPU: measured (M11), no part in the default path (D14). Bit equality possible only for the
  float32 up-resampler (with subnormal check, batch ≥ 64 frames); float32 DSP on the GPU
  at most in non-strict mode.
* x86/Linux reference set, CI.

## 6. Risks

* Design-time code (K-filter design, swr filter bank, `av_bessel_i0`) could be contracted differently in the
  Homebrew binary than in the own build ⇒ check constants against Homebrew results (golden tests).
* libm: Rust calls the same system libm on macOS; other platforms ⇒ own reference set.
* Limiter and chunking peculiarities are easy to port wrongly ⇒ sub-stage oracle first.
