# What the ffmpeg CLI does on the audio / loudnorm path (FFmpeg n9.0.2)

Source: `/Users/domy/FastLoud/third_party/FFmpeg` (commit 946fcce07b6dcd0331c8cc609192aeff5e1924f8, HEAD verified).
Installed binary: `ffmpeg version 9.0.2` (Homebrew, arm64, `--enable-neon`, no libsoxr in configure line) -> matches the pin.
Paths are relative to the FFmpeg tree. Notation: **[code]** = read in source; **[run]** = confirmed by running the installed
`ffmpeg` on synthetic inputs in `/Users/domy/FastLoud/work/cli-analysis/` (`in_ac3.mkv`, `in2_ac3.mkv`, `in3.mkv`, 5.1(side) AC3 48 kHz fltp);
**[infer]** = deduced, not directly observed.

## 1. The filter chain the CLI builds (A-D)

Simple graph, graph_desc = the `-af` string (`fftools/ffmpeg_mux_init.c:433-436`; default would be `anull`).
Final graph for A-D, all **[run]** (`-v debug`, `-print_graphs_file`) and **[code]**:

```
abuffer -> auto_aresample_0 -> loudnorm -> auto_aresample_1 -> aformat(format_out_#0:0) -> abuffersink(out_#0:0)
```
(`auto_aresample_1` exists only when the post-loudnorm formats differ; see section 2. No atrim/trim, apad, asetnsamples, anull, extra aresample.)

* **abuffer** (`fftools/ffmpeg_filter.c:1959-2003`): args string `time_base=1/<sr>:sample_rate=<sr>:sample_fmt=<fmt>:channel_layout=<desc>`
  (`:1971-1981`; falls back to `:channels=N` when layout is unspec). Real value for the test input:
  `time_base=1/48000:sample_rate=48000:sample_fmt=fltp:channel_layout=5.1(side)` [run]. `time_base` is always `1/frame->sample_rate`
  for audio (`:2238-2239`). Then `av_buffersrc_parameters_set` passes only the *global* side data of the first frame plus
  AV_FRAME_DATA_DOWNMIX_INFO (`:1990-1993`, `:2262-2271`) - AC3 attaches DOWNMIX_INFO (`libavcodec/ac3dec.c:1697-1718`), visible as the
  "Mix levels: center 0.594604 surround 0.5" log from aresample [run].
* **Input trim** `insert_trim` (`:1530-1573`, used at `:1994-1998`) returns without inserting anything unless `-ss/-t/-to` given
  (`ffmpeg_demux.c:1140-1141`).
* **aformat** (`:1777-1799`): built from the *encoder's* supported configs (`ffmpeg_mux_init.c:934-955`, `avcodec_get_supported_config`),
  unless pinned by `-sample_fmt`/`-ar`/`-ac` (`:904-915`, `new_stream_audio` `ffmpeg_mux_init.c:781-818`). Arguments observed [run]:
  * pcm_f64le: `sample_fmts=dbl`;  pcm_f32le: `sample_fmts=flt`;  with `-ar 48000` additionally `sample_rates=48000`.
  * ac3: `sample_fmts=fltp:sample_rates=48000|44100|32000:channel_layouts=mono|stereo|3.0(back)|3.0|quad(side)|quad|4.0|5.0(side)|5.0|2 channels (FC+LFE)|2.1|4 channels (FL+FR+LFE+BC)|3.1|4.1|5.1(side)|5.1`
  * aac: `sample_fmts=fltp:sample_rates=96000|88200|64000|48000|44100|32000|24000|22050|16000|12000|11025|8000|7350` (no layout list).
  * `-f null -` (pass 1): default null-muxer codec is pcm_s16le -> `sample_fmts=s16`, so pass 1 has an extra dbl->s16 aresample after loudnorm [run].
* **-apad** only if `-apad` given (`:1802-1803`, `ffmpeg_mux_init.c:2023-2047`). **Output trim** only with `-ss/-t` (`:1806`).
* **abuffersink** (`:1739-1750`): created with NO arguments - accepts every sample format/rate/layout (`libavfilter/buffersink.c:326-350`;
  debug log lists all formats [run]). No `av_buffersink_set_frame_size`/min/max samples is ever called (grep of fftools: none).
  Frames are fetched with `av_buffersink_get_frame_flags(..., AV_BUFFERSINK_FLAG_NO_REQUEST)` (`:2780-2781`) -> sink returns frames exactly as produced
  (`buffersink.c:93-139`, `samples==0` path).
* **Graph options** (`:2060-2100`): `threads` is set only if `-filter_threads` is given or the user passed encoder `-threads`
  (`ffmpeg_mux_init.c:988-991`); otherwise left at default 0/auto, irrelevant (aresample/loudnorm have no slice threading) [infer].
  `thread_type` default (slice). `scale_sws_opts` only if user sws opts. `aresample_swr_opts` only if the user passed swr opts (`-dither_method` etc.)
  **or** the output codec is exactly-24-bit PCM, in which case `output_sample_bits=24` is injected (`:846-847`,
  `ffmpeg_mux_init.c:891-893`: `av_get_exact_bits_per_sample(codec_id)==24`). Not the case for pcm_f64le/f32le/ac3/aac.
  Auto conversion is enabled (`auto_conversion_filters=1`, `ffmpeg_opt.c:80`; `:2130-2131`). `max_buffered_frames` unset.
* Filtergraph is **reconfigured from scratch** (loudnorm state lost) whenever an input frame changes format, sample rate, channel layout,
  or the DOWNMIX_INFO side data (`:3064-3180`, `IFILTER_FLAG_REINIT` is on by default because `reinit_filters=-1` -> `!!-1`, `ffmpeg_demux.c:1589`).

## 2. Format negotiation and auto-inserted converters

* loudnorm `query_formats` (`libavfilter/af_loudnorm.c:735-755`): sample format **dbl only**; sample rate **{192000} on both input and output unless `frame_type==LINEAR_MODE`**.
  `frame_type` is decided in `init()` (`:805-829`) *before* negotiation: LINEAR_MODE only if `linear=1` (default 1) **and** all measured_* are non-default
  **and** `measured_I`-derived `offset_tp <= TP` **and** `measured_LRA <= LRA`. Otherwise it stays dynamic -> 192 kHz, even in "pass 2".
  (Also `filter_frame` flips to LINEAR_MODE at runtime for inputs shorter than 3 s, `:450-465`, after the 192k link is already negotiated.)
* Mismatch on a link -> `avfiltergraph.c:560-690`: mergers for channel layout / sample rate / sample format all name the conversion filter `aresample`
  (`libavfilter/formats.c:387-389, 426-450`); one instance per link (deduped by name), created with `graph->aresample_swr_opts` as its arg string
  (NULL by default) and named `auto_aresample_N`.
* Rate selection among a list: `reduce_formats` (`:980-1048`), then `swap_samplerates` (`:1057-1103`) moves the rate **nearest to the filter's single input rate** to the front; `pick_format` takes element 0 (`:801-935`).

Results [run, all `-v debug`/`-v verbose` "ch:6 chl:5.1(side) fmt:.. r:..Hz -> .." lines]:

| Case | auto_aresample_0 (before loudnorm) | auto_aresample_1 (after loudnorm) | output rate |
|---|---|---|---|
| A  pcm_f64le | fltp@48k -> **dbl@192k** | none (already dbl@192k) | **192000** |
| A -ar 48000 | same | dbl@192k -> dbl@48k | 48000 |
| B  pcm_f32le | same | dbl@192k -> flt@192k | **192000** |
| B -ar 48000 | same | dbl@192k -> flt@48k | 48000 |
| C  ac3 | same | dbl@192k -> fltp@**48000** (nearest of 48000/44100/32000 to 192000) | 48000 |
| D  aac | same | dbl@192k -> fltp@**96000** (nearest of aac list) | **96000** (yes, D is 96 kHz; 2813 frames x 1024 = 30 s at 96k) |
| E pass 1 (`-f null -`) | same | dbl@192k -> s16@192k | 192000 (discarded) |
| E pass 2 linear (pcm_f64le / ac3 / aac) | fltp@48k -> dbl@**48k** (format only) | dbl -> fltp@48k (ac3, aac stays 48k) / none for dbl | 48000 |

The channel layout stays 5.1(side) everywhere (it is in the ac3 list; aac has no list). A layout not in the ac3 list would add a rematrix inside
`auto_aresample_1` (clev/slev/lfe from DOWNMIX_INFO, `af_aresample.c:99-136`) - [infer], not tested.

## 3. libswresample behaviour in the auto converters

* Default swr options (`libswresample/options.c:42-115`): `filter_size=32 phase_shift=10 linear_interp=1 exact_rational=1 cutoff=0 (-> 0.97, resample.c:188)
  filter_type=kaiser kaiser_beta=9 engine=swr dither_method=0 (none) dither_scale=1 min_comp=FLT_MAX async=0 output_sample_bits=0`.
  The CLI sets none of them for A-D (section 1). `aresample` builds its SwrContext with `swr_alloc_set_opts2(... 0, ctx)` and no flags (`af_aresample.c:100-107`).
  No dither anywhere (`swri_dither_init` is a no-op with method 0; `swresample.c:343`). Timestamp compensation is off (`min_comp>=FLT_MAX`, `swr_next_pts` `:936-937`), so pts never changes the data.
* **Internal format is NOT always DBLP.** `swresample.c:227-253`: input bytes/sample <= 4 -> **FLTP** (`:249-250`); otherwise DBLP (`:251-252`).
  - `auto_aresample_0` (fltp in): **"Using fltp internally"** [run] -> the 48k->192k polyphase resampling is done in **single-precision float**, then widened to dbl.
  - `auto_aresample_1` (dbl in): **"Using dblp internally"** [run] -> 192k->48k/96k done in double, then narrowed to flt/fltp (plain cast).
  - Linear mode / no rate change / no remix: `full_convert` path (`swresample.c:343-350, 597`), a straight sample-format cast, no internal format.
* SIMD: **aarch64 NEON** (`libswresample/aarch64/resample_init.c`) replaces `resample_common` for **FLTP** and S16P (`:102-113`); DBLP uses the C path.
  The NEON kernel accumulates in 4/8-lane partial sums (different float summation order than C), so *fltp resampling is CPU-path dependent*:
  x86 asm/AVX or `-cpuflags 0` will not give the same bits as arm64 NEON [infer from code; not cross-tested].
  aarch64 audio_convert NEON only covers FLT/FLTP -> S16 (`aarch64/audio_convert_init.c`), so dbl->flt/fltp is the C cast (round-to-nearest-even, exact same values
  whether packed flt or planar fltp) [infer from code]. There is nothing in the packed-vs-planar choice that changes values; only the layout of the buffer differs.
* Chunk invariance **[run]**: output md5 of A is identical for the plain graph, `asetnsamples=n=1000`, `n=333` in front of loudnorm, and `-threads 1`
  (30 s test file, 5,760,000 samples out = exactly 4x input, including the flush tail). loudnorm re-chunks with `ff_inlink_consume_samples(3000 ms, then 100 ms)`
  (`af_loudnorm.c:682-700`), so upstream frame sizes do not matter.

## 4. Decoder setup and timestamps

* `dec_open` (`fftools/ffmpeg_dec.c:1520-1600`): `avcodec_parameters_to_context(ist->par)`; `get_format/get_buffer2/opaque` callbacks; `pkt_timebase = stream time_base` (`:1569`);
  option dict gets `threads=auto` unless set (`:1571-1572`); `flags |= AV_CODEC_FLAG_COPY_OPAQUE` (`:1592`), BITEXACT only with `-bitexact`;
  `apply_cropping` forced 0 (video). **No** `AV_CODEC_FLAG2_SKIP_MANUAL`, no `-drc_scale`/`-downmix` -> the AC3 decoder runs with defaults (`drc_scale=1.0`,
  `ac3dec_float.c:45`) and outputs fltp.
* Priming/padding is applied **inside libavcodec**: libavformat injects `AV_PKT_DATA_SKIP_SAMPLES` on the first packet from mkv CodecDelay
  (`matroskadec.c:2896-2901`, `libavformat/demux.c:1536-1556`, log "demuxer injecting skip 256" [run]); `decode.c:321-418` drops the samples, advances pts by the skipped
  duration (`:374-378`) and trims `discard_padding` (`:400-416`). Test: 384000 frame samples -> 383744 decoded [run]. A reimplementation that feeds the same packets (with side data) to
  `avcodec_send_packet` gets the same; one that strips side data or sets SKIP_MANUAL does not. `demux.c:907-919` also shifts `start_time` by `skip_samples`.
* Demux timestamps: `ts_fixup` adds `ifile->ts_offset = -ic->start_time` (no `-ss`, no `-copy_ts`) to pts/dts (`ffmpeg_demux.c:419-421`, `:2243-2276`), then discontinuity
  correction for AVFMT_TS_DISCONT formats only (`:228-314`; mkv is not TS_DISCONT, so large DTS errors are just dropped: `:260-278`).
* **pts regeneration** (`ffmpeg_dec.c:248-282`, `audio_samplerate_update` `:205-246`): per frame `av_rescale_delta(frame tb -> 1/sample_rate, nb_samples)` keeps pts
  sample-exact and contiguous (jitter absorbed; a gap > predicted resets the delta state `:262-268`); missing pts -> predicted from the previous frame; `frame->duration=nb_samples`,
  `time_base = 1/sample_rate`. Entering the graph: rescale to `ifp->time_base` (`ffmpeg_filter.c:3198-3200`), `av_buffersrc_add_frame_flags(PUSH)` (`:3210`).
  **No gap filling / silence insertion / async resampling** exists in this CLI (no `aresample=async` is added; `-async` is gone). Gaps only change timestamps.
* Output side: audio pts = `av_rescale_q(frame->pts, filter tb, tb_out) - ts_offset`, `tb_out = 1/frame->sample_rate` (`ffmpeg_filter.c:2395`, `:2723-2735`); `duration=nb_samples`.

## 5. Encoder setup

`ffmpeg_mux_init.c:1134-1550`, `ffmpeg_enc.c:185-360`. Before `avcodec_open2`:
* From user options (`-b:a 384k`, `-ar`, `-ac`, `-sample_fmt`, other `-codec opts`): `av_opt_set_dict2` (`:1371`); `thread_count=0` unless `-threads` given (`:1384-1386`).
* `AV_CODEC_FLAG_GLOBAL_HEADER` if the muxer has `AVFMT_GLOBALHEADER` (matroska: yes, `matroskaenc.c:3729`; raw pcm: no) (`:1480-1481`); `FIXED_FRAME_SIZE` only for AVFMT_FIXED_FRAMESIZE.
* From the **first filtered frame** (`enc_open`, `ffmpeg_enc.c:185-340`): `time_base = frame->time_base` (=`1/sample_rate`, `:219`), `sample_fmt = frame->format`, `sample_rate = frame->sample_rate`,
  `ch_layout = frame->ch_layout`, `bits_per_raw_sample = FFMIN(fd->bits_per_raw_sample(=0, graph not meta), bytes*8)`, `flags |= AV_CODEC_FLAG_FRAME_DURATION` (`:329`), `COPY_OPAQUE` if the
  encoder advertises it (ac3: yes), and `frame_size = first_frame->nb_samples` when the encoder is not VARIABLE_FRAME_SIZE (`:230-232`) - ac3/aac overwrite it in their init
  (`aacenc.c:1164` =1024; ac3 =1536). `bit_rate` = only what the user gave (no default from CLI).
* **Frame size enforcement is not libavcodec's job here**: `encode.c:480-520` errors on non-last frames of wrong size. The CLI creates a *scheduler sync queue* for any
  fixed-frame-size audio encoder (`ffmpeg_mux_init.c:2059-2125`, `nb_audio_fs`) and, after `enc_open` returns `frame_size`, `sq_frame_samples()` (`ffmpeg_sched.c:1832-1852`)
  makes `fftools/sync_queue.c:428-545` re-slice filter output into exact `frame_size` chunks (pts advanced per slice via `offset_audio`, `sync_queue.c:389-410`). Not used for PCM (variable frame size).
* **Last partial frame**: sync queue emits the short remainder unpadded; ac3 (no SMALL_LAST_FRAME) gets zero padding + `AV_PKT_DATA_SKIP_SAMPLES` discard_padding from
  `libavcodec/encode.c:156-198, 500-520, 251-264` (last packet duration trimmed to the real samples; in the 30 s test the last ac3 packet has duration 1024 [run]); aac (SMALL_LAST_FRAME) gets it as is.
  The CLI never pads or flushes silence itself. AAC at EOF yields one extra packet (2814 packets for 2813 frames) [run].
* Packets: `pkt->time_base = enc_ctx->time_base` (`ffmpeg_enc.c:660`), pts/dts from the encoder (ac3: `pts = frame pts - initial_padding(256)`, `ac3enc.c:2018`; aac `initial_padding=1024`).
  `ost->st->time_base = enc_ctx->time_base` in `of_stream_init` (`ffmpeg_mux.c:606-616`) but matroska's `write_header` overrides st->time_base to 1/1000; `mux_fixup_ts` (`ffmpeg_mux.c:138-186`)
  does `av_packet_rescale_ts(pkt, enc_tb, st->time_base)` (round-to-nearest) *after* the header is written, then forces DTS monotonic (`last_mux_dts`, +1 unless TS_NONSTRICT - mkv is NONSTRICT).
  Example [run]: first ac3 packet pts -256 samples -> -5 ms; 1280 -> 27 ms.
* Output stream metadata `encoder` tag = `Lavc<ver> <name>` unless bitexact (`ffmpeg_mux_init.c:1112-1131`).

## 6. Muxer, stream copy, interleaving

* `-c copy -c:a ac3` order: `-c copy` is the default for all streams, `-c:a` overrides audio only. Copy streams: `streamcopy_init` (`ffmpeg_mux_init.c:984-1110`) copies
  `ist->par` through a throwaway AVCodecContext (so `-codec` opts apply), copies `codec_tag` only if the muxer's tag table accepts it, `time_base` copied from the input stream (reduced via `av_add_q(.,{0,1})`),
  `avg_frame_rate`, `r_frame_rate`, SAR, **coded side data** (`:1052-1066`); `AC3 -> block_align = 0`. Packet timing in `of_streamcopy` (`ffmpeg_mux.c:455-495`): pts/dts shifted by `-of.start_time`
  (0 here), non-key first packets skipped for copied video, audio copy uses `av_rescale_delta` (`mux_fixup_ts`; irrelevant to C/D because audio is re-encoded).
* Metadata (`copy_meta`, `ffmpeg_mux_init.c:2979-3050`): global metadata copied from input #0 (minus `creation_time`, `company_name`, `product_name`, `product_version`; and `duration` if `-t`);
  per-stream metadata copied with DONT_OVERWRITE; chapters copied from the first input that has them with `-ss` offset math (`copy_chapters` `:2850-2890`; start/end shifted by `ifile->ts_offset`, i.e. by
  `-ic->start_time`); chapter metadata copied. Dispositions copied from the input stream; if a media type has >1 stream and none is default, the first becomes default (`set_dispositions` `:3051-3135`).
  Output *video* dispositions are masked to ATTACHED_PIC in `ost_add` (`:1217`) but `set_dispositions` then re-copies the input disposition (`:3051-3100`). Chapters/metadata verified preserved on `in3.mkv` [run].
* Muxer open (`of_open` `:3290-3440`): `max_delay = 0.7 s` (`:3410`, default in `ffmpeg_opt.c:140`), `shortest_buf_duration=10 s`; `avoid_negative_ts` is left at AUTO ->
  for matroska (no TS_NEGATIVE) = MAKE_NON_NEGATIVE (`libavformat/mux.c:413-421, 636-700`), but matroska sets `lowest_ts_allowed=-codec_delay` per audio track (`matroskaenc.c:2090-2103`),
  writes `CodecDelay` from `initial_padding` and `DiscardPadding` from SKIP_SAMPLES packet side data (`:2922-2931`). Raw pcm muxers: `AVFMT_NOTIMESTAMPS` (`pcmenc.c:37`) -> no ts processing, bytes are just concatenated.
* Interleaving: no private queue except (a) the packet **sync queue** created when there are streams that are not encoded A/V (video copy, subtitles) next to an encoder
  (`setup_sync_queues` `:2059-2160`, `sq_mux`, buffer 10 s, non-limiting so it only buffers/orders) and (b) the scheduler's mux thread; every packet goes through
  `av_interleaved_write_frame` (`ffmpeg_mux.c:231`). Order is by DTS in lavf's interleaver; equal-DTS ties follow thread arrival order [infer].
* Not reproducible by design: matroska writes a random SegmentUID and DateUTC and random TrackUIDs unless `-fflags +bitexact` (`matroskaenc.c:2616-2636, 3555-3560, 3596`), plus `Lavf63.1.102` MuxingApp/WritingApp.
  So byte-identical mkv is only achievable with bitexact; compare packets (pts/dts/duration/data), codec params and tags instead.

## 7. Pitfalls for a libav*-API reimplementation (would diverge from the CLI)

1. **Sample rate**: with dynamic loudnorm the graph runs at 192 kHz and the CLI picks the output rate by `swap_samplerates` (nearest to 192k): pcm without `-ar` -> 192000; ac3 -> 48000; **aac -> 96000**.
   Hard-coding 48000 or reusing the input rate is wrong. In linear mode (only if the pass-2 conditions hold) everything stays at 48 kHz.
2. **Two different swr internals**: fltp->dbl upsample is computed in *float* (FLTP internal) and, on arm64, through the NEON `resample_common` for float; 192k->out is DBLP/C double.
   Building your own swr context with `int_sample_fmt=DBLP`, or doing the up-sampling in your own code, changes the bits. Safest: insert the exact same `aresample` (no options) via libavfilter.
3. Do not chunk/pad your own: rely on the same filter graph. Do not call `av_buffersink_set_frame_size`. For ac3/aac, re-slice to exactly `frame_size` *after* the filter graph
   (first frame `enc_ctx->frame_size` is irrelevant), send the final short frame unpadded, and let libavcodec pad (ac3) so SKIP_SAMPLES/discard_padding side data and last-packet duration match.
4. **Encoder context parameters must come from the first filtered frame** (time_base `1/sr`, sample_fmt, sample_rate, ch_layout), `AV_CODEC_FLAG_FRAME_DURATION` set, `GLOBAL_HEADER` set for mkv,
   `thread_count=0`, bit_rate exactly as given. Different `AV_CODEC_FLAG_GLOBAL_HEADER` handling changes extradata/AAC ASC; different `bit_rate` changes everything.
5. **Skip/discard samples are applied by libavcodec using packet side data injected by libavformat**; use `avformat` to read, keep the packet side data, do not set SKIP_MANUAL, and keep pts shifting
   (`ts_offset = -start_time`) and `av_rescale_delta` sample-accurate pts regeneration (`ffmpeg_dec.c:248-282`) if output timestamps matter.
6. **Filtergraph reinit** on any change of sample_fmt/rate/layout/DOWNMIX_INFO resets loudnorm; a single long-lived graph does not. Mimic or reject such inputs.
7. **loudnorm two-pass**: pass-1 JSON values are printed with `%.2f` at filter *uninit* (graph free; `af_loudnorm.c:831, 880-925`); pass 2 must use those rounded strings. `offset=` is overwritten by
   `target_i - measured_i` when linear mode engages (`:815-829`); if the linear conditions fail the filter silently falls back to dynamic mode (192 kHz path) and uses the `offset=` value. Linear only engages when
   `measured_tp != 99 && measured_thresh != -70 && measured_lra != 0 && measured_i != 0 && offset_tp <= TP && measured_LRA <= LRA`. Default `linear=1`, so the rate path depends on measured values.
   Pass 1 should use the same graph (the s16 tail is irrelevant for the measurement but the 192 kHz path is the same).
8. **CPU-dependent bits**: arm64 NEON vs C vs x86 for the FLTP resample; always run with the same libswresample build/CPU flags the CLI used.
9. Matroska output includes random UIDs / DateUTC unless bitexact; stream-level `ENCODER` tags are copied from the input stream (DONT_OVERWRITE) and the encoder id is added only if absent (`ffmpeg_mux_init.c:1112-1131, 3045`; key-case interaction for non-lavc inputs not tested); chapter times are shifted by `-ic->start_time`.
10. Audio gaps are not filled; non-monotonic muxer DTS are silently bumped by 1 tick (`mux_fixup_ts`), which can alter pts in the output mkv in edge cases.
11. `-map 0 -c copy`: for copied ac3 `block_align=0`; video/subtitle side data and `codec_tag` rules above - copying `codecpar` blindly via `avcodec_parameters_copy` is close but not identical (tag rule, SAR, side data copy).
12. DRC: the AC3 decoder applies `drc_scale=1.0` dynamic range control by default; don't change decoder options.

## Appendix: reproducible checks (all under /Users/domy/FastLoud/work/cli-analysis/)

* `ffmpeg -v debug -i in_ac3.mkv -map 0:a:0 -af loudnorm=I=-16:TP=-1.5:LRA=11 -c:a {pcm_f64le|pcm_f32le|ac3|aac} ...` -> lines `auto-inserting filter 'auto_aresample_N'`,
  `Using fltp|dblp internally between filters`, `ch:6 chl:5.1(side) fmt:.. r:..Hz -> ..`, `format_out_#0:0 Setting 'sample_fmts'/'sample_rates'/'channel_layouts'`.
* `-print_graphs_file g.txt` dumps the final graph (abuffer -> auto_aresample_0 -> loudnorm -> [auto_aresample_1] -> format_out -> out).
* Pass 1 JSON (30 s synthetic): `input_i -28.18, input_tp -15.72, input_lra 10.20, input_thresh -38.98, target_offset 0.11`; pass 2 with those + `linear=true` gave
  `normalization_type: linear`, 48 kHz graph, no 192k stage.
