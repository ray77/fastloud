# Decisions (Decision Log)

Each decision with date, rationale and consequence. Append new entries at the bottom.

## D1 – License LGPL-2.1-or-later (2026-12-13)
A Rust port of `af_loudnorm.c` / `ebur128.c` (LGPL-2.1+) is a derived work. FastLoud is therefore
licensed under LGPL-2.1-or-later (`LICENSE`). Direct porting of the FFmpeg code is allowed; keep the attribution in the
source files. Every new dependency must be LGPL-compatible.

## D2 – Pinned FFmpeg state: n9.0.2 (2026-12-13)
`third_party/FFmpeg` is a Git submodule at tag `n9.0.2`, commit `946fcce07b6dcd0331c8cc609192aeff5e1924f8`.
This corresponds exactly to the installed Homebrew version (libavcodec 63.1.102, libavfilter 12.1.102, …),
so reference outputs of the `ffmpeg` program are directly comparable. Stage 1 links against the
Homebrew libraries (via pkg-config, replaceable through `PKG_CONFIG_PATH`); a dedicated minimal
FFmpeg build follows later.

## D3 – Definition of "1:1 like FFmpeg" (reference pipeline) (2026-12-13)
The reference is the `ffmpeg` CLI n9.0.2 with **`-ar <input rate>`**:

```
ffmpeg -i IN -map 0 -c copy -c:a <codec> -b:a <bitrate> -ar <rate> -filter:a:N loudnorm=... OUT
```

Rationale: in dynamic mode loudnorm works internally at 192 kHz. Without `-ar` the CLI picks the
encoder rate closest to 192 kHz – 48 kHz for AC3, but **96 kHz for AAC**, 192 kHz for PCM.
FastLoud keeps the input rate by default (D5), which corresponds to `-ar <input rate>`.

Filter chain (identical to the CLI, see `docs/ffmpeg-cli-audio-path.md`):
`abuffer → [auto aresample] → loudnorm → [auto aresample] → aformat → abuffersink`.
libavfilter inserts the converters itself with default options. Important for the later own engine:
swresample computes the upsampling 48→192 kHz internally in **float (FLTP)**, the downsampling in **double (DBLP)**.

## D4 – Two-pass recipe (2026-12-13)
Like the common FFmpeg recipe: pass 1 `print_format=json`, pass 2 with
`measured_I/measured_LRA/measured_TP/measured_thresh/offset` = **exactly the strings printed by pass 1**
(rounded to `%.2f`) and `linear=true`. If the condition for linear mode is not met
(`measured_LRA > LRA` or the true peak would be exceeded), loudnorm silently falls back to dynamic –
for feature films (LRA 15–22 LU) with `LRA=11` this is the normal case. Non-finite measured values
(digital silence, `-inf`) ⇒ pass 2 runs without measured values (single-pass behavior), with a warning.
The default is `--passes 2`.

## D5 – Default output codec = source codec (2026-12-13)
Without `--codec`: same codec (encoder by codec ID), same bitrate, same channel assignment,
same sample rate as the source. Decision of the project owner.

## D6 – Timestamps and container (2026-12-13)
* Like the CLI without `-copyts`: all timestamps shifted by `-start_time`, chapters likewise.
* Copied streams: codec parameters, time base, disposition, metadata, codec tag rule as in `streamcopy_init`.
* Re-encoded audio streams: metadata of the source **without** stale mkvmerge statistics tags
  (`BPS`, `DURATION`, `NUMBER_OF_FRAMES`, `NUMBER_OF_BYTES`, `_STATISTICS_*`) – the CLI copies them
  unchecked even though they are wrong after re-encoding. Tag `encoder` = `FastLoud <ver> (lavc <encoder>)`.
* Unknown/non-muxable streams (e.g. data) are dropped with a warning.
  * **Addendum 2026-12-16:** `avformat_query_codec` alone does not decide this for Matroska. It answers "no" for
    every attachment (subtitle fonts) and for video codecs stored by FOURCC (PNG cover pictures), so FastLoud
    dropped both, with a warning, although the ffmpeg CLI copies them. Now they are copied; a cover picture becomes
    a video track, as with the CLI. Found and checked with `scripts/passthrough.py`.
* Matroska files are never byte-identical (random UIDs, date) – what is compared are packet data,
  timestamps, parameters, tags and chapters (`scripts/ffref.py`).

## D7 – Pipeline architecture stage 1 (2026-12-13)
Demux thread → one worker thread per selected audio track (decode → loudnorm graph → encode) →
mux thread. Video/subtitles/attachments go directly to the muxer without decoding. All queues are bounded
(worker 48 packets, muxer 256) ⇒ backpressure, constant memory. The muxer only buffers until all
encoders are initialized (parameters are only fixed after the first decoded frame, as in the CLI).
Multiple audio tracks are already processed in parallel.

Taken over exactly from the CLI (`crates/fastloud/src/timing.rs`, `pipeline.rs`) after the synthetic
suite had shown deviations in packetization and timestamps:
* Decoder timestamps like `audio_ts_process()` (ffmpeg_dec.c): sample-accurate, smoothed pts in `1/rate`.
* The encoder is only opened at the **first filtered frame** (`enc_open`, ffmpeg_enc.c): format, rate,
  layout from the frame; for encoders without variable frame size `frame_size = nb_samples` of the first frame
  (relevant e.g. for FLAC); `bits_per_raw_sample = min(decoder, bytes×8)`; flags `FRAME_DURATION`,
  `GLOBAL_HEADER` (mkv), `thread_count = 0`.
* Frames are split into `frame_size` as in the CLI's sync queue (sync_queue.c); every frame carries
  `duration` – otherwise the duration of the last AC3/E-AC3 packet is wrong.

Known deviations from the CLI (deliberate, without influence on the comparison cases):
* Format change in the middle of the stream ⇒ error (the CLI rebuilds the graph and loses the loudnorm state in the process).
* Downmix side data is not passed to `abuffer`; relevant only for channel remix, which FastLoud does not do.

Former deviation (found 2026-12-15, gone since D30): the audio timestamps differed if an audio track ends well before the other
streams (test file `work/clips/testmovie2-ashort.mkv`: track a:0 truncated after 60 s, video 126 s). Since D30 packet data and
timestamps of all streams are identical. What remains is how ffprobe describes the shortened track: no channel layout for the CLI's
file, `5.1(side)` for FastLoud's. The CLI writes the first packet of that track only after 106 s of the other streams (byte 58 M of
65 M), so ffprobe finds no frame of it at the start of the file. FastLoud writes the packets in dts order (D15). Why the CLI holds the
track back so long was not looked into.

Cases in which the CLI already fails and FastLoud fails identically (intended, 1:1):
* Input < 3 s with FLAC: loudnorm outputs everything as one frame, FLAC rejects the block size.
* Two-pass with measured loudness > 0 LUFS: `measured_I` lies outside [-99, 0].

## D8 – Validation principle (2026-12-13)
A result counts as correct only if `scripts/ffref.py` reports "identical" against the CLI
(statistics strings, PCM SHA-256, packet data and timestamps of all streams, tags, chapters;
since D30, before only the audio timestamps).
For bit-exact localization of deviations: `fastloud pcm` + `pcmdiff`.

## D9 – Bit-exact means: as the reference build computed (2026-12-13)
The bits depend not only on the C source: clang fuses `a*b+c` within an expression into FMA;
the window sums, K filter, Gaussian smoothing and limiter envelopes are fused in the Homebrew binary,
the histogram sums are not (docs/loudnorm-algorithm.md §5). Homebrew builds FFmpeg through
its compiler shim effectively with `-Os` (the shim replaces all `-O*`). Decision:
* Reference = FFmpeg n9.0.2 on arm64/macOS as built by Homebrew (system libm).
* `scripts/build-ffmpeg.sh` builds the same state with `-Os` and symbols into `work/ffmpeg/n9.0.2`;
  verified bit-identical to Homebrew (loudnorm PCM, plain decode, aresample 192 kHz; FastLoud against
  these libraries: ffref identical). It serves for profiling and as a sub-stage oracle.
* Other platforms/compilers get their own reference set before "bit-identical" is
  claimed there.

## D10 – Path to the own engine (2026-12-13)
* Port instead of link: `ebur128.c`, `af_loudnorm.c` and the two swresample kernels in use
  are ported from the pinned FFmpeg (LGPL-2.1+) to Rust, with a provenance note.
  sdroege/ebur128 (MIT) only as a comparison, not as a basis (flush-to-zero, baked tables).
* Order: sub-stage oracle → faithful scalar port → verification → only then optimize
  (docs/optimization-plan.md). No optimization step without a renewed bit comparison.
* Independently of that and immediately: encoder/decoder per stream in their own threads (bit-neutral, M5).

## D11 – Native chain and backend choice (2026-12-13)
* `--backend native` computes with the Rust ports from `fastloud::native`: ebur128, loudnorm
  (including the libavfilter semantics around the filter: `ff_inlink_consume_samples`, EOF,
  pts/duration) and aresample/swresample for float/double formats. Every port is secured bit for bit
  by a differential test against the compiled C code.
* Format negotiation stays with libavfilter: for every conversion step the graph
  `abuffer → aformat → abuffersink` is configured and the negotiated format is read. Computation
  is native if the port covers the combination, otherwise through exactly this graph
  (integer formats s16/s32, layout changes). Thus only the *how*, never the *what* of the
  conversion can differ.
* `auto` remains `reference` until `native` is "identical" on clips, the synthetic suite and whole films
  and has been measured.
* **Addendum 2026-12-13:** Bit equality is achieved (all three films identical, M6). `native` is
  not yet faster, though (chain ≈ 4–9% slower, up-resampler ≈ 2.8×, M6). `auto` picks the
  fastest bit-identical backend and therefore stays `reference` until `native` is measurably faster.
* **Addendum 2026-12-14:** After stage 5 `native` is identical on excerpts, suite and all three
  films and 7.3× (chain) or 5.5–6.9× (e2e against FFmpeg) faster (M7). The CLI therefore picks `native` with `auto`
  (default); `reference` remains selectable. The library (`Backend::default()`) stays
  `Reference` until its own selection logic (stage 9) decides there (superseded by D27).
* `native-cref` (Cargo feature `cref`) is diagnostics only: Rust loudnorm on top of FFmpeg's compiled
  ebur128, conversion through libavfilter. With it, integration errors can be separated from port errors.

## D12 – Pass 2 replays the input measurement of pass 1 (2026-12-14)
* If pass 2 is dynamic, loudnorm's `r128_in` sees exactly the same input as in pass 1 (same
  decoder, same up-conversion, same chunks, same `r128_in` configuration). Pass 1 therefore
  records every `InMeasure` and the four input results of `uninit()` (`InTrace`,
  keyed by channel count, layout, rate, `dual_mono`, dynamic start); pass 2 replays them
  (`InSource::Replay`): no `InMeter` stage, no ebur128 work on the input side. Nothing is
  recomputed, only values are taken over that pass 1 computed with the same sequence of operations.
* Safeguard: every decoded frame is hashed before the chain (FNV-1a over u64 words, 4 lanes;
  sample count, format, channels, rate, raw bytes). Pass 2 compares frame by frame; a deviation,
  a different frame count, a different chunk count/size in loudnorm or missing chunks result in
  `Error::ReplayMismatch`, `normalize()` (and `pcm --two-pass` into a file) logs a warning
  and repeats pass 2 without replay.
* Replay is not used with a linear start of pass 2, with a differing key, with the reference
  backend, in single-pass runs and with `pcm` to stdout (a fallback could not
  take back what has been written). `FASTLOUD_REPLAY=0` switches it off.
  `FASTLOUD_TEST_CORRUPT_REPLAY=1` (test only) forces a deviation at the 3rd frame.

## D13 – Multiple audio tracks one after another as default (2026-12-14)
* Decision of the project owner after M9: track by track needs ~22–27% less CPU time at
  12–22% more wall time. `--tracks sequential` is the default, `--tracks parallel` remains selectable
  (`normalize` and `analyze`; library: `CommonOptions::tracks`).
* Flow with n > 1 selected tracks: pass 1 runs per track individually (the demuxer discards all other
  streams). Pass 2 encodes tracks 1 … n−1 each into a packet spool (`spool.rs`) and lets the
  output container only plan, not write; the last run encodes track n and muxes the
  spooled packets in lockstep with the demuxer (timestamp comparison), plus video, subtitles
  etc. as before. With one track nothing changes (no spool).
* The spool stores every packet as the encoder delivered it: payload, pts/dts, duration,
  flags, time base and all side data (e.g. FLAC `NEW_EXTRADATA` with STREAMINFO/MD5 in the last
  packet). Codec parameters and time base stay in memory. Placed next to the output file
  (`.<name>.fastloud-<pid>-<n>.spool`, same file system), deleted on exit in every case.
  Space requirement = encoded size of tracks 1 … n−1 (AC3 384 kbit/s: ~170 MB per hour and track).
* Result equal to parallel mode: packets, order in the container, timestamps,
  stream headers; the Matroska file differs only in the random UIDs (which
  also differ between two parallel runs).
* D12 per track: a deviation during replay repeats only the affected run.
* Fixed on the side: with `--audio` in descending order (e.g. `1,0`) the packets went
  to the wrong worker in parallel pass 2.

## D14 – No GPU part in the default path (stage 7) (2026-12-15)
* Feasibility test after A1b (decision 2026-12-14), measured in M11 (feature `gpu-probe`,
  `native/resample/gpu_probe.rs`, Metal). In the strict path only the up-resampler
  48 → 192 kHz is a candidate: FFmpeg computes it in float32, everything else (K filter, sums, loudnorm,
  limiter, down-resampler) in double, and Apple GPUs have no FP64.
* Resampler result: bit-identical on real audio; Metal flushes fp32 subnormals to 0, so it is only
  usable with an input check and fallback to the CPU. The kernel is 12× faster than one NEON thread,
  but a dispatch per frame costs 215–224 µs and is thus slower than the CPU; faster only from
  ~8 frames (0.26 s of audio) per dispatch, good from 64 (2 s). This lengthens buffering and latency of the
  pipeline like A1b.
* Weight: the resampler thread is 82% busy, the critical path is the loudnorm thread
  (99.6%, M11). A GPU would therefore not shorten the wall time; at most it saves the CPU time
  of the up-resampler (per track in both passes, 0.50 s per 120 s; ~15% of the e2e CPU time), minus
  copies and checking, and it ties in Metal code for macOS only.
* Peak search (`detect_peak`, 31% of the loudnorm thread) is order-independent, but interlocked with
  the limiter state and called per 100 ms frame; not measured on the GPU. First the
  SIMD prefilter on the CPU (plan #7, class A without fallback path).
* Question (b), non-strict float32 path: not built. It would deviate from FFmpeg and belongs to class C
  (plan §5); only again with a non-strict mode.
* Decision: no GPU part in the default and strict path. The probe stays as feature `gpu-probe`
  (macOS, not in the default build, ignored test) for repetition. Revisit when the
  up-resampler becomes the critical path: then first measure the CPU variant (plan #6, channels on two
  threads, bit-identical without checking), afterwards GPU with batches ≥ 64 frames and subnormal check.
  Stage 7 is thereby closed.

## D15 – Burst-wise stages: queue by samples, hold-back in the muxer (2026-12-15)
* With A1b the input meter releases its frames in bursts (per ring revolution, ~3 s of audio). Behind
  the queue of 4 frames it waited for loudnorm after every burst, the stages ran
  alternately instead of side by side: A1b saved 10–12% CPU time, but cost 6–9% wall time (M11).
* A stage can demand a sample limit instead of a frame limit for its output queue
  (`Stage::out_budget`, `chain/pipe.rs`). One frame always fits into an empty queue; a
  waiting sender is released as soon as the receiver is gone. The delayed input meter uses
  720,000 samples (one ring revolution at 192 kHz plus a quarter). Flow control only, no computation
  changed.
* Consequence: the live audio now lagged behind the demuxer by up to ~13 s (before ~9 s). libavformat
  (`av_interleaved_write_frame`) waits for a packet of each stream only until the buffered packets
  span `max_interleave_delta` (10 s), and then writes the oldest anyway. The order
  of the packets in the container thus depended on timing (2 excerpt checks MISMATCH, order
  different from run to run; PCM and packet data equal).
* Therefore the mux thread holds back copied and spooled packets (`Holdback`, `pipeline.rs`) until
  every track encoded in this run has reached their point in time (dts, otherwise pts, `av_compare_ts`)
  or is finished. libavformat thus gets the pure dts order every time, as with the FFmpeg CLI,
  whose audio lags behind by far less than 10 s. Verified: 4 runs with the same
  packet order, equal to the state before A1b and the FFmpeg CLI (acceptance `b8c481d`).
* Cost: memory for up to one ring revolution of 192 kHz frames per track and for the held-back
  video/subtitle packets of the delay (M11).

## D16 – Up-resampler on two threads only in the analysis (2026-12-15)
* #6 splits the channels of the up-conversion (48 → 192 kHz) across two resamplers in two threads.
  Bit-identical without checking: the state of a resampler depends only on the frame sizes, every channel
  is computed on its own (M13).
* Gain and cost (M13): the stage becomes 1.6–1.7× faster, but e2e only 6% at 8–11% more
  CPU time. The extra cost shrinks only with the gain (bundled jobs); presumably more work
  on the efficiency cores.
* Decision of the project owner: split only if no down-conversion follows behind loudnorm,
  i.e. in the analysis (pass 1, `analyze`). In pass 2 and in the single-pass run encoder and
  down-resampler are the limit, there only the CPU time would remain. Result: −4–5% wall time for +5% CPU time
  (versus −6% / +10% in both passes). Yardstick as in D13: CPU time counts too.
* `FASTLOUD_UP_SPLIT=0` switches the split off entirely; serial (`FASTLOUD_THREADS=0`) it is off.
* Revisit: split the down-resampler only when the encoder is no longer the limit; pass 1 of the
  next track alongside pass 2 of the previous one (encoder-bound) instead of more threads per stage.

## D17 – Output rule: AC3 fallback and downmix before loudnorm (2026-12-15)
* Without `--codec` the codec of the source stays (bitrate and rate of the source). FFmpeg decodes
  TrueHD and DTS (also DTS-HD MA; DTS:X and Atmos objects are dropped in the process), but has only
  experimental encoders for them, which the ffmpeg CLI refuses without `-strict experimental`. FastLoud
  writes such tracks as AC3 at 640 kbit/s (maximum rate of AC3) instead of aborting.
* If the chosen encoder cannot store the layout (7.1 or 6.1 in AC3/E-AC3), the signal is downmixed to 5.1(side) before
  loudnorm, in both passes. This way loudnorm measures and limits the channels that are delivered.
  The ffmpeg CLI, by contrast, with `-ac 6` / `-channel_layout` downmixes only after loudnorm (in the
  down-resampler); then the 5.1 would no longer meet loudness and true peak.
  The reference is therefore `-af aresample=ochl=5.1(side),loudnorm=...`. Matrix of libswresample:
  SL = SL + 0.7071·BL, SR = SR + 0.7071·BR; the side channels of the 7.1 remain the surround channels.
* If the encoder does not accept the source rate (96 kHz in AC3), the nearest one is taken, as the
  ffmpeg CLI chooses without `-ar` (for 88.2–192 kHz: 48 kHz). A layout known only via the channel count
  (PCM in Matroska) is guessed as in the ffmpeg CLI (8 channels → 7.1).
* `--codec` and `--bitrate` take precedence, e.g. `--codec flac` or `--codec aac`, to keep 7.1.
* Implementation: the native path leaves a downmix to libswresample, in one step with the
  up-conversion like the `aresample` of the reference (anyway the route for s16/s32 sources such as
  DTS-HD MA and TrueHD). No own rematrix port.
* Decision of the project owner: AC3 at 640 kbit/s as the fallback, 7.1 mixed down to 5.1 before loudnorm.

## D18 – Batch mode and an optional added night track (2026-12-15)
* `fastloud batch` normalizes files and folders with one set of options into an output folder.
  `--jobs N` runs N files at the same time; the default is one (`0` = one per four cores).
  Measured in M14: two jobs save 22% wall time for 21% more CPU time, the trade of D13, where CPU
  time weighs more. Outputs are written under a hidden temporary name and renamed when complete; an
  existing output is skipped, so an interrupted run resumes. No output may replace an input file
  (compared by device and inode, see D19), in line with the rule that source files are never modified.
* `--add-track` keeps every source audio track unchanged (stream copy) and adds the normalized
  track after all other streams, titled "Night mode" (or the given text), without the default and
  forced flags, with the language of its source. Without the option the normalized track replaces
  the source track as before.
* The added track is the same track the replace mode writes: no separate night preset. With film
  material (measured loudness range 11–22 LU on testmovie1–5) loudnorm cannot work linearly at
  LRA 7 and falls back to its dynamic mode, which narrows the loudness range like a night mode.
  Verified packet-identical to the replace output (and so to the FFmpeg reference), with the source
  tracks packet-identical to the input, in sequential and parallel track mode.
* Decision of the project owner: the night track is optional and carries the normal loudnorm result.
* Decision of the project owner (2026-12-16): one night track from one source track, everything
  selectable. `--add-track` without `--audio` therefore uses only the default audio track (before:
  one added track per source track). `--audio` also takes languages (first track in that language;
  639-1, 639-2/B and 639-2/T codes are equal) and `default`, because an index means a different
  track in every file of a batch. `--add-default` moves the default flag from the source audio to
  the added track. A missing language is an error, never a silent fallback to another track.

## D19 – Outputs never touch the input; bounded muxer buffers (2026-12-15)
* A review pointed out two risks; both were confirmed and fixed.
* Same file: the check compared resolved paths only. An output that was a hard link to the input
  passed it, and with `-y` the muxer truncated the shared file while it was still being read (a
  20 s test copy ended up 6 s long). The check now compares device and inode on Unix (the
  resolved path elsewhere), and every `normalize` run, batch or not, writes to a hidden
  `.<name>.fastloud-part.<ext>` next to the output and renames it when complete. The output path
  is never opened for writing, so even an undetected link cannot destroy the input, and an
  interrupted run leaves no partial file.
* Muxer: copied streams wait in the muxer until every encoded stream has caught up, so the file
  gets plain dts order (see `Holdback`). An encoded stream that ended early or has a long gap made
  this queue grow to the end of the file. Now the oldest held packet goes out anyway once the held
  packets span more than 30 s or take more than 512 MiB (the ffmpeg CLI's muxer stops waiting
  after 10 s); the encoded audio normally lags by a few seconds, so regular files keep their
  order. Before the header is written (an encoded stream has produced no frame yet) the muxer
  buffers at most 1 GiB and then fails, like the ffmpeg CLI's "Too many packets buffered".
* Checked with a file whose audio ends after 30 s of 120 s video: stream data identical to the
  previous build, file decodes cleanly.
* Default stream (found by the whole-film acceptance of testmovie5): the ffmpeg CLI marks the
  first stream of a media type as default when the output has several streams of that type and
  none is marked (fftools `set_dispositions`, attached pictures skipped). FastLoud copied the flags
  only, so a film whose two subtitle streams were both non-default differed in that flag (audio
  PCM, packet data and timestamps were identical). The muxer now applies the same rule before
  writing the header; a clip with the flags cleared reproduces the old difference and passes now.

## D20 – Native engine on x86_64: bit-identical to the x86_64 build on the same CPU (2026-12-16)
* D9 applied to a second platform: the reference on x86_64 is FFmpeg n9.0.2 as clang builds it there
  (`scripts/build-ffmpeg.sh`, with nasm), **on the same machine**. A single x86_64 reference does not
  exist: libswresample picks its resampler kernels by CPU, and SSE, AVX and FMA3 give different bits.
* Consequence: files normalized on arm64 and x86_64, or on x86_64 CPUs of different families, can differ
  in the last bits, exactly as the output of the FFmpeg CLI does.
* Multiply-adds of the C code go through `native::madd::Madd`: fused on arm64 (clang contracts),
  product and sum rounded separately on x86_64 (no FMA in the baseline). Kernels that FFmpeg wrote in
  assembly or with intrinsics state fusion explicitly instead.
* Resampler: `native/resample/x86.rs` ports `x86/resample.asm` (common and linear, float and double; SSE,
  AVX, FMA3), chosen from `av_get_cpu_flags()` like `swri_resample_dsp_x86_init`. Each kernel exists as a
  scalar model and with `std::arch` intrinsics. FMA4 (AMD Bulldozer family, float only) has the scalar
  model only and could not be compared with FFmpeg.
* The assembly loads whole vectors and so reads up to 7 samples behind the filter window. The port
  reproduces that, with `padless = 7` and the memory layout of the input buffer: in linear mode with a
  filter length that is not a multiple of the vector length, the last filter row multiplies those samples
  with a tap that is not zero (e.g. 96000 → 48001 Hz). Only behind the last channel's buffer, where FFmpeg
  reads unrelated heap memory, does the port read zeros.
* NaN: compared bit for bit with FFmpeg on x86_64 too, as on arm64. Which of two NaN operands survives
  depends on their order, which LLVM may swap, so the additions and FMAs of the kernels are inline asm
  with fixed operands (as for the last addition of the NEON double kernel). Only the kernel tests against
  the scalar models accept any NaN for a NaN.
* libm: `pow(10., x)` is `__exp10(x)` on Apple targets and stays `pow` elsewhere; the port calls the same.
  CI checks the symbols of the reference objects.

## D21 – Library interface for programs: cancelling, overall progress, backend choice (2026-12-16)
(D20 is the x86_64 engine, decided in parallel.)
* Cancelling: `CommonOptions::cancel` holds a `CancelToken` (a shared flag). Every stage that loops over
  packets or frames checks it once per round; the demuxer also passes it to libav* as the interrupt callback, because
  a single `av_read_frame` can read the rest of the file when the only wanted track ended early. No
  stage is woken up separately: the pipeline always moves, so each one reaches its next check soon
  (6–80 ms in the tests). What counts is the moment of the final rename: cancelled before it, the run
  returns `Error::Cancelled` and leaves no trace; afterwards it has succeeded.
* `Error::Cancelled` used to mean "another stage failed" and could reach the caller. That case is now
  `Error::StageFailed`, so a program that treats `Cancelled` as "the user wanted it" cannot hide a failure.
* Overall fraction: equal shares for every run (pass, in sequential mode pass and track). Measured on
  testmovie1–5 the passes take 1 : 0.9–1.4. Weights per track would need the decoding cost (TrueHD 7.1 against AC3), which
  is not known beforehand. Within a run the fraction is the demuxer's position minus the audio not yet
  delivered by the last stage (encoder, or loudnorm in the analysis), divided by the duration. The demuxer alone
  reported 100 % while up to 13 s of audio were still in the pipeline; for a short file that was nearly all the work.
* After the end of the input the demuxer thread keeps reporting (phase `finishing`) until the last
  thread has ended. 1 % is kept back for the completion of the file: the fraction is 1 only in the last
  report (phase `done`), after the rename.
* A rerun without replay (D12) starts at the fraction the failed attempt had reached and spreads the rest of
  that run's share over the whole rerun. It neither goes back nor stands still, it only gets slower.
* `Backend::auto()` holds the choice the CLI made by itself so far. `Backend::default()` stays
  `Reference` (D11); changing it is up to the project owner (superseded by D27).
* CLI: `--progress json` writes JSON lines to stderr, so stdout keeps the report of `--json` alone. An
  own file descriptor or file would keep messages and progress apart, but is harder to set up for the
  starting program than skipping lines without `{`.

## D22 – Self-contained build with a static FFmpeg (2026-12-16)
* `STATIC=1 scripts/build-ffmpeg.sh` builds n9.0.2 as static libraries with the settings that decide the
  bits (clang, `-Os`, D9). Everything optional stays off (`--disable-autodetect`) except:
  * libopus: the rule "codec stays the source codec" (D5) needs it for Opus tracks; FFmpeg's own Opus encoder is experimental.
  * zlib and bzip2: Matroska tracks, mostly subtitles, can be stored compressed with either. Without
    them the demuxer cannot unpack such tracks. Both come with macOS.
* Left out: LAME, so an MP3 track becomes AC3 at 640 kbit/s (D17) instead of staying MP3. LAME is LGPL and could be added
  like libopus; that is up to the project owner.
* No `--enable-gpl`, `--enable-version3` or `--enable-nonfree`; the script stops unless configure itself
  reports "LGPL version 2.1 or later". `fastloud devices` shows this for the linked FFmpeg (Homebrew's is "GPL version 3 or later").
* The switch is `FASTLOUD_FFMPEG_STATIC=<prefix>`, read by the build script of `fastloud-ffi`.
  `PKG_CONFIG_ALL_STATIC=1` was tried first and works with `PKG_CONFIG_PATH` on the static FFmpeg. But it switches every
  crate of a program that uses pkg-config, and without the right path it fails with linker errors, or links
  shared libraries where no archive exists. The own switch searches only the given prefix and fails with a clear message. A
  Cargo feature was not used: features add up over all crates of a program and cannot carry a path.
* The static FFmpeg is not built by Cargo. That would add minutes and more tools to every fresh build, for a
  result that changes only with the pinned version.
* The default build stays dynamic.
* Checked on macOS arm64: the CLI and an external program with a path dependency on `fastloud` link only
  `/usr/lib` and `/System`, and both normalize with `/opt/homebrew` and `/usr/local` blocked (`sandbox-exec`); the dynamic
  CLI fails there. `scripts/synth.py` against the ffmpeg 9.0.2 CLI gives 141 PASS, 6 XFAIL and 0 MISMATCH for the static and
  for the dynamic program, `scripts/passthrough.py` passes with both. Wall and CPU time are the same within 1.5 % (medians of 9
  and 21 runs on two clips, on a busy machine).

## D23 – Committed FFmpeg bindings, bindgen only as a tool (2026-12-16)
* `crates/fastloud-ffi/src/bindings.rs` is generated from the headers of n9.0.2 by `tools/bindings` and committed.
  Before, the build script ran bindgen. That made every program that uses the library need libclang, and it could fail in
  the user's own dependency tree: bindgen 0.73 accepts `syn` 2 and 3 and `prettyplease` 0.2 and 0.3, and Cargo can pick
  a pair that does not compile (E0277), because FastLoud's `Cargo.lock` does not apply there.
* One file for all 64-bit targets. Generated for macOS arm64 and x86_64, Linux x86_64 and arm64 (glibc) and Windows x86_64
  (mingw), it differed only in what comes from the system headers: `va_list`, `FILE`, the numbers of anonymous
  enums, and `unsigned long` in `AVIOContext`. The functions with the first two are left out, the enums renumbered, and
  `AVIOContext`, of which only pointers are used, is opaque. Not checked: the MSVC target. There C enums are `int`, i.e. other
  aliases of the same size.
* Safety net: the file checks size and field offsets of every struct at compile time, and CI compares it with a fresh one.
* The build script now refuses FFmpeg libraries of another major version. Before, "63 or newer" was enough, because the
  bindings always came from the same headers. Within a major version FFmpeg only appends to public structs, so 9.1
  fits; it has not been tested, and bit-identity is only claimed for 9.0.2 (D2).
* A Cargo feature that runs bindgen was not added: nobody needs it, and features add up over a whole program.

## D24 – Cargo does not fetch the FFmpeg submodule (2026-12-16)
* Cargo checks out the submodules of a git dependency. For FastLoud that was FFmpeg's whole repository, more than
  400 MB, for a build that does not use it. With `update = none` in `.gitmodules` Cargo skips it.
* Price: a plain `git submodule update --init` and `git clone --recurse-submodules` skip it, too. `--checkout` overrides that;
  the CI job, `scripts/build-ffmpeg.sh` (message) and the docs say so.
* A program that wants FFmpeg inside therefore cannot build it from Cargo's checkout. The guide uses a clone of its own,
  whose result can be kept anywhere (`FASTLOUD_FFMPEG_STATIC`). Letting the build script of the crate download or build
  FFmpeg was rejected: network access and minutes of C compilation do not belong into `cargo build`.

## D25 – `fastloud` as a public library: interface, guide, check (2026-12-16)
* The library is meant for anyone; the way to it is a git dependency on a release tag. The guide is `docs/library.md`, separate
  from the notes for people who work on FastLoud itself.
* Public is what rustdoc shows: `normalize`, `analyze`, `probe::probe`, their options and results, `CancelToken`,
  `Backend`, `Error`, and three functions about the linked FFmpeg. Everything has documentation (`missing_docs`). The other modules stay `pub`
  for the CLI, benchmark and tests, but are `#[doc(hidden)]` and come without any promise. Making them private would need
  a second crate for the CLI's diagnostic commands.
* `#[non_exhaustive]` is on all enums and on everything that is returned, so fields and variants can be added in a patch version.
  It is not on the options (`CommonOptions`, `EncodeOptions`, `LoudnormParams`, `AddedTrack`): outside of the crate it would
  forbid `CommonOptions { cancel, ..Default::default() }`, the form that is easiest to read. The guide asks for
  `..Default::default()` instead, which has the same effect. `Progress` got a `Default` so that programs can still
  make one in their tests.
* The example in the guide is compiled as a doctest, and `scripts/external.py` builds and runs it as a program with its own
  `Cargo.lock`, as a path or git dependency, with shared or static FFmpeg. A workspace member would not have
  shown the problems behind D23 and D24. CI runs the git variant.

## D26 – Windows: MSVC and a static FFmpeg (2026-12-16)
* Way: Rust's MSVC toolchain with FFmpeg 9.0.2 built by `cl.exe` through FFmpeg's own `--toolchain=msvc`, static,
  with the same parts as D22. Libraries made with mingw-w64 need its C runtime and libgcc and do not fit into an MSVC program.
  vcpkg has an FFmpeg port, but it is at 9.1; only zlib, bzip2 and opus come from there.
* `-O2` instead of `-Os`: `cl.exe` optimizes nothing with `-Os` alone, and `-O2` is FFmpeg's default for it. The reference is
  the `ffmpeg` program of the same build, as on the other platforms.
* `fastloud-ffi` reads the `.pc` files of the static prefix itself on Windows, because pkg-config is rarely installed there.
* The committed bindings (D23) fit the MSVC target. Compared with a set generated for it, only the enums differ: `int` for MSVC,
  `unsigned int` for clang elsewhere, the same size and calling convention. Uniform aliases also keep code that was written on
  one platform compiling on the other.
* `sha2-asm` supports no Windows target. `sha2` without it uses the SHA instructions of the CPU if there are any.
* Replacing an output: `std::fs::rename` replaces on Windows, too, but fails while another program has the old file open. The
  check comes before the first pass, so that it costs nobody a finished run.
* Result on Windows Server 2025 in CI: both backends are bit-identical to the `ffmpeg` program of the same build (141 PASS,
  6 XFAIL, 0 MISMATCH each), so the suite with `--backend native` is a gate there, as on the other platforms.

## D27 – The library runs the native engine by default (2026-12-16)
* `Backend::default()` is `Native`, decided by the project owner. This replaces the last point of the addendum of 2026-12-14 in D11 and
  the point about `Backend::default()` in D21. The reason to wait is gone: the native engine is bit-identical to FFmpeg 9.0.2
  in the synthetic suite on macOS arm64, Linux x86_64 and Windows x86_64 (141 PASS, 6 XFAIL, 0 MISMATCH each; D20, D26),
  and whoever did not read the guide got an engine that is many times slower, for the same result.
* `Backend::Reference` stays selectable, in the library and with `--backend reference`: to compare with, and to tell a deviation
  of the engine from one of the platform.
* `Backend::auto()` now returns the same as `Backend::default()`, and a test keeps it that way. It stays for two reasons: programs
  and `--backend auto` use it, and it is the place for a choice at run time, should a backend ever run only on some
  computers (a GPU, D14). Programs need not call it, and the guide no longer does.
* Nothing compares the native engine with itself because of this. The differential tests call FFmpeg's compiled code directly
  (`LoudnormGraph`, `fastloud-cref`), `scripts/ffref.py` compares with the `ffmpeg` program, the CLI always sets the backend, and the
  tests of the pipeline name the one they mean.
* Checked by changing a copy of the native engine on purpose. One constant off in the last digit makes the tests fail: 22 for the loudness
  measurement (`ebur128`), 8 for the gain (`loudnorm`), 16 for the resampler; unchanged, all 157 pass. `scripts/synth.py` does not see such
  a change, because rounding to the encoder's 32-bit input hides it. With 0.0001 LU it reports 31 MISMATCH in 44 runs with
  `native` and with `auto`, and none with `reference`.

## D28 – Ctrl-C in the CLI (2026-12-16)
* Before, Ctrl-C killed the CLI, and hidden part and spool files stayed next to the output. Now the first Ctrl-C cancels the
  `CancelToken` (D21) that every run of the CLI gets, and the ordinary way out of the library cleans up. A second one ends the
  program at once, because the first one has no effect while a read hangs.
* Exit code 130, also for SIGTERM: one code for "cancelled" is simpler for a calling program than 130 and 143.
* A file that was completed before the signal took effect counts as done. `batch` therefore returns 130 only if some file was left out.
* Own handler (`crates/fastloud-cli/src/interrupt.rs`) instead of the crate `ctrlc`. Its licence (MIT or Apache-2.0) would fit, but:
  * it needs a thread and, on Unix, a pipe, because its callback may do anything. Here an atomic flag is all there is to set,
    which a signal handler may do itself;
  * it also takes over a SIGINT that was ignored at the start, so that Ctrl-C would hit background jobs of a shell script;
  * `libc` and `windows-sys` are in the program anyway, so there is no new dependency.
* Only the CLI does this. A signal handler belongs to the whole process, so the library, which runs inside other programs, never
  installs one. Within the CLI it is installed by the commands that hand the token on; `probe` and `devices` end as before.
* Not covered: closing the terminal window (SIGHUP, `CTRL_CLOSE_EVENT`) still kills the program.
* Checked by `crates/fastloud-cli/tests/interrupt.rs` with the real program and real signals: a single file with two tracks in pass 1 and in both
  runs of pass 2, with and without an existing output; `batch` with one and two files at a time, and its rerun; the second signal
  while a read hangs; an ignored signal. On Windows the test sends Ctrl-Break, because Ctrl-C cannot be sent to another
  process group; the second signal has no test there. When this was written, the Windows part had only been cross-built, not run.

## D29 – A stage that stops closes its input queue first (2026-12-16)
* Error: a cancelled run could hang forever. So could a run that failed in the middle, without any cancelling: full disk, encoder
  error, or nobody reading the output of `fastloud pcm IN -` any more. The code is in `main` since 2026-12-14, when the input meter
  became a stage of its own (A1).
* Cause: a stage of the native chain whose output nobody takes any more ends and calls `finish`. That of loudnorm waits for the state of
  the input meter, the stage before it. The meter could be waiting itself: for room in the queue between the two, which was full, and
  which loudnorm still held open. Whether it was full depended on the speed of the stages and on the place in the file, because the meter
  releases 3 s at a time (D15).
* Fix: the input queue belongs to the function that feeds the stage (`feed_all` in `chain/pipe.rs`), so it is closed on every way out
  before `finish` runs. Then the meter finds it closed and ends, too. Dropping it at the one `return` that was wrong would have
  been enough, but the next one would be just as easy to miss.
* The rule behind it: before waiting for a thread, let go of everything that thread may be waiting for. All places where threads wait for
  each other were checked for it:
  * `Worker::run` broke it, too. After a panic in an audio worker, its encoder thread went on waiting for frames, because the worker still
    held the other end of the queue, and the run hung instead of returning `Error::Panic`. Fixed.
  * Without fault: `Pipe::finish` and `Drop` (both ends are closed before joining), the split up-conversion and loudnorm's output meter (their
    queues are closed before joining, and the helper threads wait for nothing but work), the encoder, spool and mux threads (each owns its
    receiver and drops it on every way out), and `run_demux`, also when the progress callback panics. The meter without deferred
    queries (`FASTLOUD_DEFER=0`) had the same error in a queue that counts frames, and the same fix covers it.
* Tests: two in `chain/pipe.rs` that do not depend on timing and hang every time without the fix; a run whose output fails after 3, 4, … 10 s
  of audio, which hung at five of these eight places; an encoder that cannot be opened; and `full_disk`, the real program with a limit
  on the file size. The panic in a worker was only checked by hand. A test of a run that takes minutes now fails instead of holding
  up the others, and the test step of the CI ends after 20 minutes.
* Checked on an Apple M1 under full load, with Ctrl-C at random moments: 21 of 116 runs hung before, none of 1334 now.

## D30 – Broken timestamps are repaired like in the ffmpeg CLI (2026-12-17)
* Error: FastLoud handed the timestamps of copied packets to libavformat as they came from the demuxer, only shifted to 0. The muxer rejects
  a packet whose dts goes back or lies after its pts, so one video frame that jumps back by 200 ms ended the run with
  `writing packet of stream 0: Invalid argument`. The CLI processes such files, because it repairs the timestamps on the way. Files whose
  first frames have no dts came out with other start times than from the CLI and with missing pts.
* Fix (`crates/fastloud/src/packet_ts.rs`): the same three steps as in the CLI.
  * Every packet that is read (`ts_fixup`, `ts_discontinuity_process`, `ist_dts_update`): shift to 0, clock wrap, and jumps. In formats whose
    clock may jump (MPEG-TS) jumps are closed up, in all others a timestamp that is off by more than 30 h is dropped. The dts is estimated along the way.
  * Copied packets (`of_streamcopy`): a missing dts becomes the estimated one, audio gets pts = dts, and copying starts with a key packet.
  * Every packet before the muxer, encoded ones included (`mux_fixup_ts`): `av_rescale_delta` for copied audio, a pts before the dts and a dts that
    goes back are replaced. FastLoud warns once per stream where this happens.
* Order at the muxer: libavformat chooses the offset that avoids negative timestamps when every stream has sent a packet, from the packets it has at that
  moment. The muxer thread passed on the audio packet first and then the video packets that had waited for it, so libavformat did not know the negative ones yet. Now
  the waiting packets go first.
* Sequential tracks (D13): a pass that only encodes one track skips all other packets. For MPEG-TS it reads them, because a clock jump found in one stream moves
  the others, too.
* What the CLI cannot process fails here, too: Matroska does not store packets without a pts (`Can't write packet with unknown timestamp`).
* Check: `ffref.py` now compares pts, dts and duration of all output streams; before it was the audio streams only, which is why this went unnoticed. `synth.py` has
  five new files (video jumps back; all tracks jump; first frame late; no timestamps, where both fail; MPEG-TS with clock jumps). The version before the fix
  fails or differs in the four that the CLI can process.

## D31 – MPEG-TS and MPEG-PS as output (2026-12-19)
* Error: `.ts` and `.m2ts` were refused with `mpegts cannot store ac3`, `.mpg` and `.vob` likewise. With MP2 audio a `.mpg` was written, but
  without its video, after a warning (`dropping stream`).
* Cause: FastLoud asks libavformat whether a muxer can store a codec (`avformat_query_codec`) and took only 1 for a yes. The MPEG muxers have no
  list of codecs. For them libavformat says yes to the default codec and answers with an error code for every other one. Now only 0, a
  definite no, rules a codec out. If it does not work after all, writing the header fails, like in the CLI, which does not ask at all.
* `max_delay`: the CLI sets it to 0.7 s (`-muxdelay`), FastLoud had left it unset, which means 0 for MPEG-TS. Then the clock starts together with the
  first packet, and a player has no time to fill its buffers. The timestamps were 1.4 s lower than the CLI's. Only the MPEG, HLS and RTP
  muxers read the value.
* Copied audio: the CLI's `av_rescale_delta` state starts at 0, that of the port (D30) started as unknown. A copied track that starts within a
  fraction of a frame from 0 then came out 0.5 ms off, for its first packets or as a whole. It only shows where the output clock is finer than
  milliseconds.
* Text subtitles (SRT, ASS) end up in MPEG files as data that no player recognizes, also with the CLI. FastLoud copies them like the CLI does and warns.
* Check: `ffref.py` identical for TS (MPEG-2, H.264 and H.265 video; AC3, E-AC3 and AAC audio), M2TS (H.264, AC3), MPG and VOB (MPEG-2, AC3). In
  `synth.py` there are four more runs: the file with clock jumps as TS, and one whose timestamps go back as TS and MPG, whose muxers do not
  even take two packets with the same dts, also with a copied audio track. Two real excerpts (testmovie1 and 4) are identical as TS, too;
  the second one, with a copied TrueHD track, showed the 0.5 ms. 23 output formats were tried before and after with AC3 audio: only TS,
  M2TS, MPG and VOB went from refused to written.
* Not comparable: MPEG-4 Part 2 video in TS. ffmpeg cannot read back the hashes of its own file there, so `ffref.py` stops.

## D32 – Film mode: an alternative to loudnorm (2026-12-20)
* Reason: loudnorm was written for streams and files at streaming level. Films exceed its `LRA` target, so it runs in dynamic mode: every 100 ms a
  new gain from the loudness of the last 3 s. A quiet scene is lifted by 10 dB and more, and when the next one is loud, the gain has to
  fall by as much within a moment. That can be heard, with FFmpeg as well as here, since both do the same bit for bit. It is how loudnorm
  works and stays as it is; the film mode (`normalize_film`, `--film`) is a second way next to it, with code of its own (`film.rs`, `film/`, `chain/film.rs`).
* Pass 1 measures loudness (BS.1770) in blocks of 100 ms, and the energy of the centre channel against all channels but the LFE. Then the gain of
  the whole film is worked out:
  * Dialogue: the loudness of the parts in which the centre has more than 80 % of the energy over 3 s, gated like a programme. This is an estimate:
    no speech is recognized, and an effect that only comes from the centre counts, too. Without a centre channel the mid signal of left and right
    takes its place, with 96.5 %. If such parts are less than 5 % of the audible time, and for mono, the loudness of the whole programme counts.
  * One gain brings the dialogue to the target. The default of -19 LUFS is close to where loudnorm puts the dialogue of testmovie1, 2 and 5
    with a target of -16 LUFS (-19.4, -20.1 and -17.9).
  * Scenes more than 3 LU above the dialogue keep a third of what is above that. Scenes more than 2 LU below it are lifted by 60 % of the rest, by 6 dB at most.
    What lies more than 25 LU below it is background noise and takes over the lift around it.
  * The loudness is that of the 3 s around a block, and the gain is smoothed (standard deviation 1 s for the cut, 4 s for the lift), so it is already
    halfway down when a loud scene begins.
* Pass 2 applies this gain and limits the true peak (fourfold oversampling, default -2 dBTP). The limiter works on all channels together in
  steps of 1 ms and looks 38 ms ahead. The frames keep their sizes and timestamps.
* The decoder leaves out the dynamic range compression stored in AC3 and E-AC3 tracks (`drc_scale` 0). FFmpeg applies it by default, and loudnorm
  mode does so, too, to match the CLI. Two compressions on top of each other would pump again.
* Own meter instead of the ported one: the film mode needs the blocks and the share of the centre, and there is no reference to match bit by bit. A test
  keeps it within 0.05 LU of the port.
* The values were chosen by ear on excerpts of testmovie1, 2 and 5 from several variants, then put into the program. Not adjustable so far: the 3 LU,
  the 3:1 and the smoothing. Fields can be added to `FilmParams` without breaking programs.
* Limits: it cannot run in one pass, and `--backend` does not apply. Short jumps from quiet to loud still cause large changes, only earlier and more
  evenly. Measurements: [`measurements.md`](measurements.md#film-mode-2026-12-20).
