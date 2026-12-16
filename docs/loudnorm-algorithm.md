# loudnorm / ebur128 / swresample: computational model (FFmpeg n9.0.2)

Purpose: a precise model of what FFmpeg computes, so we can decide which optimizations of the FastLoud engine
preserve bit-identity in the DEFAULT mode.

Tags: **[code]** = read in source (cited `file:line`, paths relative to `third_party/FFmpeg/`);
**[asm]** = verified in disassembly of the compiled objects (project build `work/ffmpeg/build-n9.0.2/libavfilter/{ebur128,af_loudnorm}.o`,
Apple clang 21, `-Os -fno-math-errno -fno-signed-zeros`; and, where stated, the Homebrew 9.0.2 dylibs in `/opt/homebrew/lib`);
**[run]** = computed by a scratch program linked against the project's `ebur128.o` (values below);
**[infer]** = deduced, not verified; **[model]** = back-of-envelope performance estimate.

Reference platform assumed throughout: **arm64 (Apple M-series), clang with default `-ffp-contract=on`, macOS libm**.
Section 5 explains why this choice is part of the specification (the C code is *not* a platform-independent
definition of the arithmetic: the compiler turns `a*b + c` into fused multiply-add).

Contents: 0 pipeline summary - 1 loudnorm - 2 ebur128 - 3 swresample - 4 dependencies and op counts -
5 bit-exactness constraints - 6 optimization opportunities.

---------------------------------------------------------------------------------------------------

## 0. Pipeline summary (dynamic mode, film case)

```
AC3 fltp 48k 5.1 --[auto_aresample_0: swr FLTP-internal, 48k->192k, NEON on arm64]--> dbl packed 192k
  --[loudnorm: dbl, 192k only (query_formats af_loudnorm.c:740-753)]--> dbl packed 192k
  --[auto_aresample_1: swr DBLP-internal, 192k->48k, C code]--> fltp 48k --> AC3 encoder
```
Linear mode (`init()` af_loudnorm.c:815-826 sets `LINEAR_MODE`): no 192 kHz constraint (`query_formats` returns before the
rate list), loudnorm runs at the input rate and, per sample, does only `dst = src * offset` (af_loudnorm.c:619-630).
Chunk invariance upstream: every swr output sample depends only on a fixed input window, and loudnorm re-chunks to
exact 3 s / 100 ms itself (activate, af_loudnorm.c:693-702), so upstream frame sizes do not influence values
(already confirmed by md5 in docs/ffmpeg-cli-audio-path.md section 3).

---------------------------------------------------------------------------------------------------

## 1. loudnorm (libavfilter/af_loudnorm.c)

### 1.1 Constants and buffers (config_input, af_loudnorm.c:757-803) [code]

`sr` = link sample rate (192000 in dynamic mode). `ch` = channels (6).
`frame_size(sr, ms) = round(sr * (ms/1000.0))`, then rounded up to even (`:133-137`).

| name | formula | at 192 kHz |
|---|---|---|
| 100 ms frame `F` | `frame_size(sr,100)` | 19200 |
| 3 s | `frame_size(sr,3000)` | 576000 frames |
| `buf_size` (raw-input ring) | `576000*ch` doubles (`:775`) | 3 456 000 doubles = 27.6 MB |
| `limiter_buf_size` | `frame_size(sr,210)*ch` (`:780`) | 40320 frames |
| `attack_length` | `frame_size(sr,10)` (`:799`) | 1920 (also hard-coded `1920` in detect_peak `:183,:203`... see 1.6) |
| `release_length` | `frame_size(sr,100)` (`:800`) | 19200 |
| `s->offset` | `pow(10, offset_dB/20)` (`:797`; in LINEAR init it is overwritten by `target_i - measured_i` *in dB* in `init()` `:823` **before** config_input converts it, i.e. final `offset = pow(10, (I_target - I_measured)/20)`) | |
| `s->target_tp` | `pow(10, TP_dB/20)` linear amplitude (`:798`) | |
| `index` | initial 1 (`:795`); `limiter_state = OUT` (`:796`) | |

`LoudNormContext` is zero-initialized (filter private context), so `env_index, env_cnt, peak_index, gain_reduction[],
prev_delta, prev_buf_index, prev_nb_samples` start at 0 (needed to port the quirks below literally).

Gaussian weights (`init_gaussian_filter` `:139-159`): `sigma=3.5`, `c1 = 1/(sigma*sqrt(2*M_PI))`, `c2 = 2*pow(sigma,2)`,
`w[i] = c1*exp(-(pow(i-10,2)/c2))` for i=0..20, `total += w[i]` (ascending), `adjust = 1/total`, `w[i] *= adjust`.
Values [run] (hex, symmetric `w[20-i]=w[i]`): w0=0x1.f9b153fc15b39p-10, w1=0x1.128d9d79a663ep-8, w2=0x1.12c0f7eac007ep-7,
w3=0x1.facd4b62e23b8p-7, w4=0x1.aec655ccf5b59p-6, w5=0x1.51733bb1fca28p-5, w6=0x1.e73e6b99f23acp-5, w7=0x1.4430cea9d97e8p-4,
w8=0x1.8d963c175abebp-4, w9=0x1.c1608953dc51cp-4, w10=0x1.d4193680f71f3p-4 (total before normalization 0x1.fea9d17ab8f92p-1).
These come from macOS libm `exp`/`sqrt`/`pow`; embed as constants (see 5.2).

### 1.2 State machine

`FrameType` enum (`:32-38`): FIRST_FRAME (default after init `:808`), INNER_FRAME, FINAL_FRAME, LINEAR_MODE.

**activate** (`:682-733`) [code]
* `frame_type != LINEAR_MODE`: `ff_inlink_consume_samples(in, n, n)` with `n = 576000` for FIRST, `19200` afterwards
  (`:696-702`). Exactly `n` samples are returned, except when the upstream already signalled EOF: then the remaining
  `0 < r < n` samples are returned as one short frame (`avfilter.c:1498-1504, 1546-1549`). Hence only the *last* INNER frame (or the very
  first frame for inputs shorter than 3 s) can be short.
* LINEAR_MODE: `ff_inlink_consume_frame` (any size).
* After a frame: if `ff_inlink_acknowledge_status` (EOF with empty queue, `avfilter.c:1464-1478`) -> `flush_frame()` (`:725-728`).

**filter_frame** (`:415-636`), order of operations for every frame type:
1. `ff_ebur128_add_frames_double(r128_in, src, in->nb_samples)` (`:448`) - **unconditional**, raw input samples. This includes the FINAL
   frame, whose `src` is a *re-read* of the last 556800 already-counted samples (see 1.5): they are fed to r128_in a second time.
   (Only the `uninit` statistics are affected, `input_i/lra/thresh`; gains are not, because no control decision follows.)
2. Short-input check (`:450-465`): if `frame_type == FIRST_FRAME && nb_samples < 576000` -> input shorter than 3 s: compute
   `global = loudness_global(r128_in)`; `true_peak = max over channels of sample_peak(r128_in)` (this is a *sample* peak; initial `true_peak`
   uninitialized but first channel assigns it via `c==0`); `offset = pow(10,(I - global)/20)`; `offset_tp = true_peak*offset`;
   `s->offset = offset_tp < target_tp ? offset : target_tp/true_peak`; `frame_type = LINEAR_MODE` (then falls into the LINEAR case below
   within the same call). If there is no complete 400 ms block, `global = -HUGE_VAL`, `offset = inf`, so `offset = target_tp/true_peak`.
3. Per-type work (below).

**FIRST_FRAME** (`:468-512`), `in->nb_samples == 576000`
1. `buf[0 .. 576000*ch) = src` (copy; `buf_index` ends at `576000*ch`).
2. `shortterm = loudness_shortterm(r128_in)` (3 s window; the ring was just reset so the window is the whole ring in slot order, see 2.6).
3. Branch: `if (shortterm < measured_thresh)` { `above_threshold=0`; `env_shortterm = shortterm <= -70 ? 0 : target_i - measured_i` }
   else { `above_threshold=1`; `env_shortterm = shortterm <= -70 ? 0 : target_i - shortterm` } (`:479-485`). Defaults: `measured_thresh=-70`,
   `measured_i=0` (`:113-119`); note `shortterm == -HUGE_VAL` (silence) satisfies `< -70`.
4. `delta[0..29] = pow(10., env_shortterm/20.)` (`:487-488`), `prev_delta = delta[index]` (index=1).
5. `buf_index = limiter_buf_index = 0`; for `n < 40320`: `limiter_buf[c] = buf[buf_index+c] * delta[index] * offset`
   (left-to-right: `(buf*delta)*offset`, two roundings, no fusion; `:494-503`). `buf_index` ends at `40320*ch`, `limiter_buf_index` wraps to 0.
6. `true_peak_limiter(dst, 19200, ch)` (frame_type is still FIRST here), then `add_frames(r128_out, dst, 19200)`; `out->nb_samples = 19200`;
   `frame_type = INNER_FRAME`.

**INNER_FRAME** (`:514-573`), `N = in->nb_samples` (19200, or less for the last frame), `idx = s->index`
1. `gain      = gaussian_filter(s, (idx+10) mod 30)`, `gain_next = gaussian_filter(s, (idx+11) mod 30)`.
   `gaussian_filter(i)`: `start = (i-10 > 0) ? i-10 : i+20`; `result = 0.; for k in 0..20: result += delta[(start+k) mod 30] * weights[k]`
   (`:161-171`). Compiled to a chain of `fmadd` starting from 0 [asm af_loudnorm.o: `fmadd d0,d1,d2,d0` loop, 21 iterations].
   So the window covers slots `idx .. idx+20` mod 30. Slot `idx` still holds the delta written 30 steps ago; slot `idx+k` holds the delta of
   step `m-30+k`. Gain used at step `m` is a Gaussian-smoothed average of the deltas from steps `m-30 .. m-10` (centre `m-20`).
   (The 9 newest deltas, `m-9..m-1`, are not part of the window.)
2. For `n = 0..N-1`, for each channel `c` (`:518-536`):
   `buf[prev_buf_index+c] = src[c];`  (store new input into the 3 s ring at the *write* head)
   `limiter_buf[limiter_buf_index+c] = buf[buf_index+c] * (gain + ((double)n/N) * (gain_next - gain)) * offset;`
   Evaluation [asm]: `r = (double)n/N` (fdiv), `g = fma(r, gain_next-gain, gain)`, then `(buf*g)*offset`. Then advance the three indices
   (`limiter_buf_index` wraps at `limiter_buf_size`; `prev_buf_index`, `buf_index` wrap at `buf_size`). The ramp `g` is identical for all channels.
   The read head `buf_index` is `40320` frames ahead of the write head (`prev_buf_index`), i.e. the sample read now was written `576000-40320 = 535680`
   frames ago. Each output sample therefore corresponds 1:1 to the input sample at the same stream position (no net delay except the final flush).
3. `limiter_buf_index += (19200 - N)*ch` (wrapped) (`:538-539`; zero for full frames).
4. `true_peak_limiter(dst, N, ch)` then `add_frames(r128_out, dst, N)`.
5. Control update (`:544-572`), all on r128_in state that already contains this frame:
   `lra = loudness_range(r128_in)` (**result unused**; dead computation), `global = loudness_global(r128_in)`,
   `shortterm = loudness_shortterm(r128_in)`, `relative_threshold = relative_threshold(r128_in)` (loudness in LUFS, -70 if no blocks).
   * `if (above_threshold == 0)`: { `if (shortterm > measured_thresh) prev_delta *= 1.0058;` `shortterm_out = loudness_shortterm(r128_out)`;
     `if (shortterm_out >= target_i) above_threshold = 1;` } (`:549-558`).
     **r128_out's 3 s window is only evaluated while `above_threshold == 0`.** `above_threshold` is never set back to 0.
   * `if (shortterm < relative_threshold || shortterm <= -70. || above_threshold == 0) delta[idx] = prev_delta;`
     else { `env_global = fabs(shortterm-global) < target_lra/2 ? shortterm-global : (target_lra/2) * ((shortterm-global)<0 ? -1 : 1);`
     `env_shortterm = target_i - shortterm;` `delta[idx] = pow(10., (env_global + env_shortterm)/20.);` } (`:560-566`)
   * `prev_delta = delta[idx]; idx = (idx+1) mod 30; prev_nb_samples = N`.
   (`shortterm`, `global` can be `-HUGE_VAL`; comparisons use IEEE semantics.)

**flush_frame** (`:638-680`): only if `frame_type == INNER_FRAME` (so an input that ended exactly after FIRST also flushes; `prev_nb_samples` is then 0).
`nb_samples = 576000 - prev_nb_samples - (19200 - prev_nb_samples) = 556800` always. It reads those frames from `buf` starting
`offset = (40320 - prev)*ch - (19200 - prev)*ch = 21120*ch` samples *before* `buf_index` (wrapped): these are exactly the 21120 frames
already pushed into the limiter but not yet output (110 ms lookahead) followed by the raw input still unprocessed in `buf`
(535680 frames), i.e. up to the end of the stream. `frame_type = FINAL_FRAME`, calls `filter_frame` recursively.

**FINAL_FRAME** (`:575-617`), `src` = the 556800 frames above:
1. `gain = gaussian_filter((idx+10) mod 30)` - one constant gain, no ramp, no further delta update.
2. `limiter_buf_index = 0; src_index = 0`; fill the *whole* limiter buffer from scratch: for 40320 frames `limiter_buf = src * gain * offset`
   (`(src*gain)*offset`). This **overwrites the 21120 pending frames, discarding the ramp gains and limiter envelope previously applied to them.**
3. `for i in 0 .. nb_samples/19200 - 1 (=29)`: `true_peak_limiter(dst, 19200)`; `dst += 19200*ch`; refill 19200 frames of `limiter_buf` from `src`
   (zeros once `src_index >= nb_samples*ch`; `src_index` stops advancing at the end; `:595-613`).
4. `add_frames(r128_out, dst_start, 556800)`. Output size = 556800 frames, so total output frames = total input frames (19200 + sum(INNER N) + 556800 = input length).
   The limiter state variables (`limiter_state, env_*, gain_reduction, attack_length, prev_smp`) carry over from the INNER phase.

**LINEAR_MODE** (`:619-630`): `dst[c] = src[c] * offset` (double multiply, no fusion); then `add_frames(r128_out, dst, N)` (statistics only).
`r128_in` was fed at the top. In LINEAR_MODE nothing the filter *returns* depends on r128_in/r128_out; they only feed `uninit` statistics (`:831-925`),
which are only printed if `print_format != none` (`:876-927`).

### 1.3 Per-sample order in the dynamic path (summary)
input double -> [r128_in K-filter etc., Sec. 2] -> `buf` ring (raw) -> *later* (535680 frames) `buf*g*offset` -> `limiter_buf` -> in-place envelope
multiplies by true_peak_limiter (possibly several, cumulative) -> hard clamp to +-target_tp (`:401-412`) -> `dst` -> [r128_out] -> swr 192k->48k.

### 1.4 Limiter, `true_peak_limiter` (`:236-413`) and `detect_peak` (`:173-234`) [code; port literally]
`ceiling = target_tp` (linear). `index = limiter_buf_index` at entry (**write head after the 100 ms chunk was just written; reading starts here = oldest data**).

**Pre-step** (`frame_type == FIRST_FRAME` only, `:247-274`): `max = max |x|` over the first 1920 frames of `limiter_buf` (all channels). If `max > ceiling`:
`gain_reduction[1] = ceiling/max; limiter_state = SUSTAIN;` multiply those 1920 frames by `gain_reduction[1]` (`buf[c] *= env`).

**Loop** `do { switch(state) ... } while (smp_cnt < nb_samples)`; `smp_cnt` counts processed output frames:
* **OUT**: `detect_peak(smp_cnt, nb_samples - smp_cnt)`. If found (`peak_delta != -1`): `env_cnt = 0; smp_cnt += peak_delta - attack_length;`
  `gain_reduction[0] = 1; gain_reduction[1] = ceiling/peak_value; state = ATTACK;`
  `env_index = peak_index - attack_length*ch` (+size if <0); `env_index += env_cnt*ch` (=0); (`if (env_index > size) env_index -= size` - note `>` not `>=`).
  If not found: `smp_cnt = nb_samples`. (`:279-299`)
* **ATTACK** (`:301-325`): `for (; env_cnt < attack_length; env_cnt++)`: per channel `env = gr[0] - ((double)env_cnt/(attack_length-1) * (gr[0]-gr[1]))`;
  `limiter_buf[env_index+c] *= env`. Compiled as `fma(-((double)env_cnt)/(attack_length-1), gr[0]-gr[1], gr[0])` [asm; `scvtf; fneg; fdiv; fsub; fmadd`].
  After each sample: `env_index += ch` (wrap `>=`), `smp_cnt++`; `if (smp_cnt >= nb_samples) { env_cnt++; break; }`.
  When the loop ran to completion with `smp_cnt < nb_samples`: `env_cnt=0; attack_length = 1920; state = SUSTAIN`.
  (If it stopped because the call's `nb_samples` was reached, the state stays ATTACK and resumes in the next call.)
* **SUSTAIN** (`:327-370`): `detect_peak(smp_cnt, nb_samples)` (**note: `nb_samples`, not `nb_samples - smp_cnt`**).
  No peak -> `state = RELEASE; gr[0] = gr[1]; gr[1] = 1; env_cnt = 0`. Peak with `gain_reduction = ceiling/peak_value < gr[1]` -> `state = ATTACK;
  attack_length = max(peak_delta, 2); gr[0] = gr[1]; gr[1] = new; env_cnt = 0`. Otherwise multiply `peak_delta` frames at `env_index` by constant `gr[1]`
  (stopping early when `smp_cnt >= nb_samples`, with `env_cnt++`).
* **RELEASE** (`:372-396`): `env = gr[0] + (((double)env_cnt/(release_length-1)) * (gr[1]-gr[0]))` -> `fma(ratio, gr[1]-gr[0], gr[0])` [asm]; same loop/stop rules;
  completed with `smp_cnt < nb_samples` -> `env_cnt = 0; state = OUT`.
* Finally (`:401-412`): for `nb_samples` frames starting at `limiter_buf_index`: `out[c] = buf[index+c]; if (fabs(out[c]) > ceiling) out[c] = ceiling * sign` where
  sign is `-1` iff `out[c] < 0`.

**detect_peak(offset, nb)** (`:173-234`): `index = limiter_buf_index + offset*ch + 1920*ch` (single wrap, `>= size`), i.e. it scans **1920 frames ahead** of the output position.
If `frame_type == FIRST_FRAME`: `prev_smp[c] = |buf[index + c - ch]|`. For `n = 0..nb-1`, for each channel `c`:
`this = |x[index+c]|`, `next = |x[index+c+ch]|` (wrapped reads); candidate iff `prev_smp[c] <= this && next <= this && this > ceiling && n > 0`.
A candidate is accepted iff `|x[index+c+i*ch]| <= this` for `i = 2..11` (so `this` is a local maximum over the preceding sample and 11 following ones).
**Quirk (must be reproduced):** a rejected candidate executes `continue`, which **skips** `prev_smp[c] = this` (`:211-212` vs `:227`), so `prev_smp[c]` stays stale.
On acceptance: `max_peak = max over all channels of |buf[index + c]|` (this inner read is **not wrapped**), `prev_smp[c] = |wrapped x|` for all channels,
`*peak_delta = n; s->peak_index = index; *peak_value = max_peak; return`. The inner `for (c...)` reuses the outer loop variable `c` (harmless because of the `return`).
After each sample: `index += ch` (wrap). If nothing is found `peak_delta = -1`.
Cost note: the scan itself is a pure function of the buffer contents and `prev_smp`; most samples exit at the first comparison.

Because the envelope is applied *in place* to `limiter_buf` and 21120 frames of lookahead stay in the buffer between calls, later calls multiply already-gained,
already-enveloped samples again (cumulative multiplications; order of multiplications per sample therefore matters for rounding).

### 1.5 Short inputs, EOF
* `N < 576000` (before the FIRST frame fills): see 1.2 step 2: switches to LINEAR_MODE with a peak/loudness derived static gain. `r128_in` is evaluated on the whole input; blocks only exist for N >= 76800 frames.
* N == 576000 exactly: FIRST (19200 out), then flush -> FINAL (556800 out) = N (with `prev_nb_samples = 0`).
* A last short INNER frame (`N < 19200`) is handled with the `limiter_buf_index` skip (1.2 step 3) and `prev_nb_samples = N`; the final flush length is unaffected (556800).
* Output *length* equals input length in all dynamic cases; output *timing* of frames: FIRST emits 19200 frames after having consumed 3 s.

### 1.6 Magic constants to carry over
`1920` appears literally (detect_peak look-ahead `:183`, FIRST pre-step `:251,:263`, ATTACK reset `:322`) and equals `attack_length` only at 192 kHz. Dynamic mode is only ever 192 kHz, so
treat the three as constants.

---------------------------------------------------------------------------------------------------

## 2. ebur128 (libavfilter/ebur128.c)

loudnorm creates two states with `mode = I | S | LRA | SAMPLE_PEAK` (`af_loudnorm.c:762,766`), `window = 0` -> `FFMAX(window, 3000)` (`ebur128.c:243`).
**Histogram mode** is the only mode in this FFmpeg copy (no block list exists): two `unsigned long[1000]` histograms (`:263-269`).

### 2.1 Sizes
`samples_in_100ms = (sr+5)/10 = 19200` (`:240`). `audio_data_frames = sr*3000/1000 = 576000` (already a multiple of 19200; `:249-255`).
`audio_data` = `calloc(576000 * ch)` doubles, **interleaved** (`audio_data[i*ch + c]`), **K-weighted (filtered) samples**, never the raw ones (`:344-354`).
For 5.1 the LFE column is never written (stays 0) because the channel is `UNUSED` (see 2.3). `needed_frames` starts at `4*19200 = 76800` (first 400 ms block), then 19200 (`:273, 487`).

### 2.2 K-weighting filter design (`ebur128_init_filter`, `:106-154`) [code]
```
f0=1681.974450955533 G=3.999843853973347 Q=0.7071752369554196
K  = tan(M_PI*f0/sr);  Vh = pow(10, G/20);  Vb = pow(Vh, 0.4996667741545416)
a0 = 1 + K/Q + K*K
pb = { (Vh + Vb*K/Q + K*K)/a0,  2*(K*K - Vh)/a0,  (Vh - Vb*K/Q + K*K)/a0 }          // shelving, numerator
pa = { 1, 2*(K*K - 1)/a0, (1 - K/Q + K*K)/a0 }                                      // shelving, denominator
f0=38.13547087602444 Q=0.5003270373238773  K = tan(M_PI*f0/sr)
ra = { 1, 2*(K*K-1)/(1+K/Q+K*K), (1-K/Q+K*K)/(1+K/Q+K*K) }                           // high-pass denominator
rb = { 1, -2, 1 }                                                                    // high-pass numerator
b[0..4] = conv(pb, rb)  (b0 = pb0*rb0; b1 = pb0*rb1+pb1*rb0; b2 = pb0*rb2+pb1*rb1+pb2*rb0; b3 = pb1*rb2+pb2*rb1; b4 = pb2*rb2)
a[0..4] = conv(pa, ra)  (analogous, a0 = 1)
```
One single 4th-order section (the two biquads are convolved). Libm calls: `tan` (x2), `pow` (x2). Several sub-expressions are fused by clang (`K*K - Vh`, `1.0+K/Q+K*K`, ...).
**Reference coefficients [run]** (computed by the project's compiled `ebur128.o` with the local macOS libm; hex doubles):

| sr | b0 | b1 | b2 | b3 | b4 |
|---|---|---|---|---|---|
| 48000  | 0x1.88fdf15b33df8p+0 | -0x1.70c3b8c5ab1a6p+2 | 0x1.03bdba24c3a28p+3 | -0x1.45a9af9d411a6p+2 | 0x1.32c9df0a5fdf9p+0 |
| 192000 | 0x1.927d7b96b2bd5p+0 | -0x1.8c456d496088cp+2 | 0x1.24a1e97e9b5a5p+3 | -0x1.8034d9b4fe8c6p+2 | 0x1.7a5c546deec49p+0 |

| sr | a1 | a2 | a3 | a4 |
|---|---|---|---|---|
| 48000  | -0x1.d721661272cdep+1 | 0x1.4592263b53b9dp+2 | -0x1.90d682c6af982p+1 | 0x1.734e94558fdaap-1 |
| 192000 | -0x1.f5b90a1430e58p+1 | 0x1.70c88791139cap+2 | -0x1.e1f6c20c94bb8p+1 | 0x1.d87af4216e6f9p-1 |

(a0 = 1.) Also obtained: 44100: b=[0x1.87e535fa6f45ap+0, -0x1.6d9c42fc9a2efp+2, 0x1.000f674686e35p+3, -0x1.3f4e0a1ebc461p+2, 0x1.2b48c43eb373ep+0],
a1..a4=[-0x1.d38fc33ad8ac1p+1, 0x1.40b5a5409e8f5p+2, -0x1.88159a2e7597dp+1, 0x1.68e87bd7f216bp-1];
96000: b=[0x1.8f496e848e912p+0, -0x1.82f4732ae2eb9p+2, 0x1.1953a0f5d6cdep+3, -0x1.6bba98db4105ep+2, 0x1.60d5b9e54ac5dp+0],
a1..a4=[-0x1.eb78e5e44decap+1, 0x1.61fa30701cef4p+2, -0x1.c57c32728275ep+1, 0x1.b402e0320573p-1]. These were produced from `work/ffmpeg/build-n9.0.2` (`-Os`) objects, not from the
Homebrew binary; the Homebrew dylib has the identical `ebur128_filter_double` machine code (checked), but the *design* code is not separately checked (see open items in 5.6).

### 2.3 Channel map (`ebur128_init_channel_map`, `:156-202`) and weights
By **position index**, independent of the actual layout: `ch==4`: L,R,Ls,Rs; `ch==5`: L,R,C,Ls,Rs; otherwise `i=0:L, 1:R, 2:C, 3:UNUSED, 4:Ls, 5:Rs, >=6:UNUSED`.
Enum values (ebur128.h:39-53): UNUSED=0, L=1, R=2, C=3, Ls=4(=Mp110), Rs=5(=Mm110). For 5.1 (and 5.1(side)): LFE (index 3) is **skipped everywhere**; for 7.1 indices 3,6,7 are skipped.
Per-channel weight: **1.41 only for Mp110/Mm110/Mp060/Mm060/Mp090/Mm090 (i.e. Ls, Rs)**, `DUAL_MONO` x2, else 1 (`:425-434`). The filter state index is `ci = map-1` (L..Rs -> v[0..4]).
`dual_mono` option: only for 1-channel input (`af_loudnorm.c:770-773`).

### 2.4 Filter implementation (`EBUR128_FILTER`, `:317-366`) [code + asm]
Called as `ebur128_filter(st, srcs, src_index, frames, stride)`; per call:
1. If SAMPLE_PEAK: for **every** channel (incl. LFE) `max = 0; for i: v = x; if (v > max) max = v; else if (-v > max) max = -v;` then `max /= 1.0; sample_peak[c] = max(sample_peak[c], max)` (`:324-338`). Pure max: order independent; NaN never wins.
2. For each used channel `c` (outer loop; per-channel states are independent), for `i = 0..frames-1` (inner loop, sequential recursion):
```
v0 = x - a1*v1 - a2*v2 - a3*v3 - a4*v4            // x = srcs[c][...] / 1.0
y  = b0*v0 + b1*v1 + b2*v2 + b3*v3 + b4*v4        -> audio_data[i*ch + c]
v4=v3; v3=v2; v2=v1; v1=v0
```
   Machine code [asm, both builds]: `v0 = fmsub(a4,v4, fmsub(a3,v3, fmsub(a2,v2, fmsub(a1,v1, x))))` i.e. `((((x - a1*v1) - a2*v2) - a3*v3) - a4*v4)` with **each step a fused `acc - a*v`** (single rounding);
   `y = fma(b4,v4, fma(b3,v3, fma(b2,v2, fma(b0,v0, b1*v1))))` i.e. **`t = round(b1*v1)`, then `fma(b0,v0,t)`, `fma(b2,v2,.)`, `fma(b3,v3,.)`, `fma(b4,v4,.)`**
   (clang's `fmuladd` formation takes the left `mul` of `a*b + c*d` as the fused one... here `b0*v0 + b1*v1` fuses `b0*v0` with the *rounded* product `b1*v1`; mirror of what the source suggests, so do not "re-derive" it).
   Recurrence latency: 4 dependent fmsub per sample (~16 cycles on M-series) per channel.
3. After the sample loop for that channel (once per `ebur128_filter` call, i.e. at each 100 ms/400 ms block boundary and at the end of each add_frames call): `v[ci][k] = fabs(v[ci][k]) < DBL_MIN ? 0.0 : v[ci][k]` for k=1..4 (denormal flush, `:360-363`).
   Effect: flushes only |state| < 2.2e-308, whose contribution to later outputs is < 1e-308 and to squared energies 0; it is not visible in any result except in exotic cases (state exactly decaying through digital silence); to be reproduced for strictness only at the same boundaries (see 1.2 chunking: 76800, 19200 x 26 inside the 3 s call).

### 2.5 `add_frames` chunking (`:460-513`)
`ff_ebur128_add_frames_double` sets `buf[c] = src + c`, stride = ch (interleaved). Loop: if `frames >= needed_frames`: filter `needed_frames` frames, `audio_data_index += needed_frames*ch`; then
(I mode) `calc_gating_block(st, 4*19200 = 76800, NULL)`; (LRA mode) `short_term_frame_counter += needed_frames; if (== 30*19200) { st_energy = energy_shortterm; if (st_energy >= boundary[0]) ++short_term_hist[find_index(st_energy)]; counter = 20*19200 }`;
`needed_frames = 19200`; `if (audio_data_index == 576000*ch) audio_data_index = 0` (ring reset). Else filter the remaining `frames`, `needed_frames -= frames`.
The 400 ms gating blocks are therefore produced every 100 ms after the first 400 ms; the short-term (LRA) histogram gets one entry every 1 s (first at 3 s, then every 10 blocks).
The first call from loudnorm feeds 576000 frames = 76800 + 26*19200 exactly; the later 19200-frame calls produce exactly one block each (when `N < 19200` the last partial call produces none until completed).

### 2.6 Block energies and `calc_gating_block` (`:391-443`) [code + asm]
Parameter `frames_per_block` = `76800` (400 ms momentary block, goes to the histogram) or `576000` (3 s short-term, `optional_output != NULL` -> returned as double).
```
sum = 0.0
for c in channels, skipping UNUSED:
    channel_sum = 0.0
    if (audio_data_index < frames_per_block*ch) {           // window wraps (or ends at ring start)
        for i = 0 .. audio_data_index/ch - 1:                              channel_sum += a[i][c]*a[i][c]
        for i = audio_data_frames - (frames_per_block - audio_data_index/ch) .. audio_data_frames - 1:  channel_sum += a[i][c]*a[i][c]
    } else {
        for i = audio_data_index/ch - frames_per_block .. audio_data_index/ch - 1:                       channel_sum += a[i][c]*a[i][c]
    }
    if map[c] in {Ls,Rs,...}: channel_sum *= 1.41   else if DUAL_MONO: *= 2.0
    sum += channel_sum                                       // channel order
sum /= (double) frames_per_block
```
* `channel_sum += a*a` is a **fused `fmadd(a,a,acc)`** [asm; this is the hot loop in M4], i.e. `acc = fma(a, a, acc)`; the accumulation is **one single sequential chain per channel**.
* **Summation order is by ring slot, not by time, in the wrapped case.** `audio_data_index` here is the write head *after* the new data. For the 3 s window
  (`frames_per_block == 576000 == audio_data_frames`) the condition `audio_data_index < frames_per_block*ch` is always true (the index is reset to 0 when it reaches the end), so the window is summed
  as: slots `[0, p)` ascending (the newest `p` samples), then slots `[p, 576000)` ascending (older samples), where `p = audio_data_index/ch`. For `p = 0` the whole ring ascending.
  For 400 ms blocks the same rule applies, but the wrapped branch is only taken when `p < 76800`, i.e. for blocks ending at ring positions 19200, 38400, 57600 (3 of 30 blocks per cycle; and `p=76800`, the second block, is chronological);
  when the ring reset happens, the block ending at slot 576000 is evaluated *before* the reset (`audio_data_index = 576000*ch` -> chronological branch).
* The 400 ms block energy goes to the histogram only if `sum >= histogram_energy_boundaries[0]` (absolute gate -70 LUFS: `10^((-70+0.691)/10) = 0x1.f791ec6e1d5b7p-24`):
  `++block_energy_histogram[find_histogram_index(sum)]` (`:440-442`). `find_histogram_index`: binary search `index_min=0,index_max=1000` over `histogram_energy_boundaries[0..1000]`, `energy >= boundaries[mid]` (`:373-389`).
* Short-term loudness (`ff_ebur128_loudness_shortterm`, `:617-629`): `energy = calc_gating_block(576000)`; if `energy <= 0` -> `-HUGE_VAL`; else `10*log10(energy) - 0.691` which compiles to **`fma(log10(energy), 10.0, -0.691)`** [asm: `fmadd d0,d0,d2,d1`].
  `ff_ebur128_loudness_shortterm` is evaluated on the *current* ring content, i.e. including the last 3 s of K-filtered audio ending at the most recent sample.

### 2.7 Histograms, gating, LRA
* Static tables (`init_histogram`, `:204-217`; `ff_thread_once`): `boundaries[0] = pow(10,(-70+0.691)/10)`; `boundaries[i] = pow(10, (i/10 - 70 + 0.691)/10)` for i=1..1000; `energies[i] = pow(10, (i/10 - 69.95 + 0.691)/10)`, i=0..999. 2001 libm `pow` results; embed as constants generated on the reference libm.
* `ebur128_calc_relative_threshold` (`:515-536`): `thr = sum_{j=0..999} hist[j]*energies[j]` (ascending), `cnt = sum hist[j]` (**int**); if `cnt != 0`: `thr /= (double)cnt; thr *= RELATIVE_GATE_FACTOR` (= `pow(10,-1)` = 0.1 as constant folded double 0x1.999999999999ap-4 [run]).
  Compiled as `fmul.2d` (products rounded) followed by strictly sequential scalar `fadd` in index order [asm both builds]: **no fusion** in these loops.
* `ff_ebur128_relative_threshold` returns `energy_to_loudness(thr)` (or -70 if `cnt == 0`) (`:580-594`): `10*log10(e) - 0.691` fused as above.
* `ebur128_gated_loudness` (`:538-578`): threshold as above; `start_index = 0` if `thr < boundaries[0]`, else `find_histogram_index(thr)`, `+1` if `thr > energies[start_index]`;
  `gated = sum_{j=start..999} hist[j]*energies[j]` / `count` -> `energy_to_loudness`. Empty -> `-HUGE_VAL`. Same sequential structure, but here clang **fused** the sum: `gated = fma(hist[j], energies[j], gated)` [asm `fmadd d0,d1,d2,d0`; stage-4 port: the unfused variant fails the differential tests].
* LRA (`ff_ebur128_loudness_range_multiple`, `:632-707`): short-term histogram: `stl_power = sum hist*en`/`stl_size`; `stl_integrated = MINUS_20DB * stl_power` (`pow(10,-2)` = 0x1.47ae147ae147bp-7 [run]);
  start index as above; `percentile_low = (size_t)((n-1)*0.1 + 0.5)`, `percentile_high = (size_t)((n-1)*0.95 + 0.5)` (both one `fmadd` [asm]; for realistic counts indistinguishable from unfused); cumulative scan to find `l_en`, `h_en`; `LRA = loud(h_en) - loud(l_en)` with fused `loud`.
  Histogram bin centres, not block energies, enter all gated sums (quantization to 0.1 LU).
* Only the integrated, relative-threshold and short-term values influence loudnorm's *control loop*; LRA and all `r128_out` histogram data only feed the final `uninit` statistics (`af_loudnorm.c:831-925`) (the `lra` computed per frame in INNER is dead).

---------------------------------------------------------------------------------------------------

## 3. swresample (libswresample/)

### 3.1 Configuration chosen by the default `aresample` [code]
* Defaults (`options.c:42-115`, see docs/ffmpeg-cli-audio-path.md): `filter_size=32`, `phase_shift=10` (phase_count 1024), `linear_interp=1`, `exact_rational=1`, `cutoff=0 -> 0.97` (`resample.c:188`), Kaiser, `kaiser_beta=9`, no dither.
* Internal format (`swresample.c:227-253`): input bytes/sample <= 4 (fltp) -> `FLTP`; dbl input -> `DBLP`.
* `resample_init` (`resample.c:184-278`): `factor = min(out*cutoff/in, 1)`; `filter_length = max(ceil(filter_size/factor),1)`, aligned to even; `exact_rational`: `av_reduce(out,in)`; if the reduced numerator `<= 1024` then `phase_count = numerator`.

| stage | in->out | internal | factor | filter_length | phase_count | filter_alloc | src_incr/dst_incr | index start |
|---|---|---|---|---|---|---|---|---|
| 1 | 48k->192k | FLTP | 1.0 (upsampling: `factor>1 -> 1`, `:58-59`; cutoff not used) | 32 | 4 (192000/48000 = 4/1) | 32 | 2^20 / 2^20 -> `dst_incr_div=1, dst_incr_mod=0, frac=0` | `-4*15 = -60` |
| 2 | 192k->48k | DBLP | 0.97*0.25 = 0.2425 | `ceil(32/0.2425)=132` (even) | 1 (48000/192000 = 1/4) | 136 | 2^18 / 2^20 -> `dst_incr_div=4, dst_incr_mod=0` | `-1*65 = -65` |

`FFALIGN(filter_length, 8)` gives `filter_alloc` (`:244`); bank rows are zero padded.
Other rates give other ratios [verified by the stage-4 port, test `derived_configuration`]:

| R | R->192k taps / phases | 192k->R taps / phases | function |
|---|---|---|---|
| 8000 | 32 / 24 | 792 / 1 | common |
| 11025 | 32 / 1024 | 576 / 147 | up: **linear**, down: common |
| 16000 | 32 / 12 | 396 / 1 | common |
| 22050 | 32 / 1024 | 288 / 147 | up: **linear**, down: common |
| 24000 | 32 / 8 | 264 / 1 | common |
| 32000 | 32 / 6 | 198 / 1 | common |
| 44100 | 32 / 640 | 144 / 147 | common (640 phases, `dst_incr_mod = 0`) |
| 48000 | 32 / 4 | 132 / 1 | common |
| 88200 | 32 / 320 | 72 / 147 | common |
| 96000 | 32 / 2 | 66 / 1 | common |
| 176400 | 32 / 160 | 36 / 147 | common |

`resample_linear` (`resample.c:389-390`) is only used when the reduced numerator exceeds 1024 (11025 and 22050 up: `phase_count` stays 1024 and `dst_incr_mod != 0`); it is **not** replaced by NEON code (only `resample_common`, `aarch64/resample_init.c:113-119`).

### 3.2 Filter bank (`build_filter`, `resample.c:41-174`) [code]
```
ph_nb = phase_count odd ? phase_count : phase_count/2 + 1        // only half of the phases are computed
center = (tap_count-1)/2
if factor == 1: sin_lut[ph] = sin(M_PI*ph/phase_count) * (center&1 ? 1 : -1)
for ph in 0..ph_nb-1:  s = sin_lut[ph]
  for i in 0..tap_count-1:
     x = M_PI * ((double)(i-center) - (double)ph/phase_count) * factor
     y = (x == 0) ? 1.0 : (factor == 1.0 ? s/x : sin(x)/x)
     w = 2.0*x/(factor*tap_count*M_PI);  y *= av_bessel_i0(kaiser_beta * sqrt(FFMAX(1 - w*w, 0)))       // Kaiser
     tab[i] = y;  s = -s;  if (!ph) norm += y                                                            // norm from phase 0 only, ascending
  coef[ph][i] = (float or double)( tab[i] * scale / norm )            // scale = 1 (filter_shift 0 for FLTP/DBLP); double math, then a plain cast for FLTP
  if phase_count even: coef[phase_count-ph][tap_count-1-i] = coef[ph][i]   // mirrored copy (exactly symmetric rows)
```
Then `filter_bank[phase_count]` row is filled (`:253-254`). Libm: `sin` (stage 2: one `sin` per tap; stage 1: only 3 `sin` for `sin_lut` plus divisions), `sqrt`; `av_bessel_i0` is plain polynomial/rational arithmetic (`libavutil/mathematics.c:257`).
`1 - w*w` is one `fnmadd` (fused); `av_bessel_i0` is **not** contracted (separate statements: plain `fmul`/`fadd` [asm `mathematics.o`]; the port matches libavutil's function over 200k arguments). The coefficient is `(float or double)(tab[i]*1.0/norm)`, `norm` from phase 0 only, unfused.
Results (derived by hand from the code):
* Stage 1 (float): phase 0 is **an exact delta**: `sin_lut[0] = sin(0)*1 = 0`, so `y = ±0/x = ±0` for all taps except `i = center = 15` where `y = 1.0`; `norm = I0(9)` (the Kaiser factor of the centre tap), coefficient = `I0(9)/I0(9) = 1.0`. Phase 4 = mirror of phase 0. Phase 2 (half sample) is exactly symmetric (copied), phase 3 = reversed phase 1.
  Consequently output samples `4m` equal `x[m]` (exactly, except `-0.0 -> +0.0` and `Inf/NaN` becoming NaN since `Inf*0`), and `4m+p` (p=1,2,3) interpolate at `m + p/4` using `x[m-15 .. m+16]`.
* Stage 2 (double): single phase, `factor = 0.2425`, 132 taps, non-symmetric index range `i-65 = -65..66`; output `j` = filtered input at position `4j` (zero algorithmic delay: centre tap `i=65`). The coefficients depend on libm `sin` bit-for-bit (double coefficients!) and on compiler fusion in `1-w*w` and in `av_bessel_i0`; the Rust port recomputes them bit-identically with the system `sin` (and `sqrt`, correctly rounded), verified against libswresample output.

### 3.3 Dot products [code + asm]
Output `j` of a channel: `filter = bank + filter_alloc*index`, `src = &in[sample_index]`; afterwards `frac += dst_incr_mod; index += dst_incr_div; if (frac >= src_incr) {frac -= src_incr; index++}; while (index >= phase_count) {sample_index++; index -= phase_count;}`.
(`resample_template.c:94-147`; stage 1: `index` cycles 0,1,2,3, `sample_index` +1 every 4 outputs; stage 2: `index` always 0, `sample_index += 4` per output.)
`resample_linear` is not used for 48k<->192k since `frac == 0 && dst_incr_mod == 0` (`resample.c:389`). Where it is used (11025/22050 up) it is plain C: per phase row two single fused float chains, then `fsub`, widening to double, `fmul` by `1/src_incr` (double), `fmadd` with `frac`, narrowing to float [asm `resample_dsp.o`].

**Stage 1, FLTP, arm64 NEON** (`aarch64/resample_init.c:40-96`, `aarch64/resample.S:36-50`): `x8_aligned_filter_length = 32 & ~7 = 32 >= 8` -> `ff_resample_common_apply_filter_x8_float_neon`:
`acc[0..3] = 0` (4 float lanes); 4 iterations over 8 taps: `acc = fma(src[4k..4k+3], f[4k..4k+3], acc)` then `acc = fma(src[4k+4..4k+7], f[4k+4..4k+7], acc)` (lane-wise `fmla`, single rounding),
i.e. lane `l` accumulates taps `l, l+4, l+8, ..., l+28` sequentially (the first fma is `round(s*f + 0)`). Final: `faddp; faddp` -> **`result = (acc0 + acc1) + (acc2 + acc3)`** in float. Output stored as float (`OUT(d,v) d = v`). No tail (32 is a multiple of 8). `FOFFSET = 0`.
**Stage 1 on x86** differs: `ff_resample_common_float_{sse,avx,fma3,fma4}` (`x86/resample_init.c:63-80`, `x86/resample.asm:170-215`): mmsize 4 (sse/fma4) or 8 (avx/fma3) lanes, `mulps+addps` (sse/avx, **unfused**) or `fmaddps` (fma3/fma4, fused),
lane `l` accumulates taps `l, l+W, l+2W, ...`; reduction `extractf128+addps` (AVX), `movhlps+addps`, `shufps+addps`. The result differs from NEON in the last bits.
The plain C reference (`resample_template.c:116-121`, used when no SIMD, e.g. `-cpuflags 0`): two accumulators `val` (even taps) and `val2` (odd taps), `val += src[i]*filter[i]` (fused by clang on arm64), result `val + val2`.

**Stage 2, DBLP**: **no** aarch64 SIMD for double (`aarch64/resample_init.c:113-119` only FLTP and S16P) -> C `resample_common_double` (`resample_template.c:94-147` with `TEMPLATE_RESAMPLE_DBL`): `val = 0 (FOFFSET), val2 = 0`; `for (i = 0; i+1 < 132; i += 2) { val += src[i]*f[i]; val2 += src[i+1]*f[i+1]; }` (no tail, 132 even); `dst = val + val2`.
[asm Homebrew `libswresample.7.dylib`: `fmadd d1,d2,d4,d1` (even), `fmadd d0,d3,d5,d0` (odd), final `fadd d0,d0,d1`] i.e. two **fused** chains of 66 elements each, in index order, then one add.
On x86 the DBLP path is `ff_resample_common_double_{sse2,avx,fma3}` (2 or 4 lanes), again a different order.

**Conversions around the resamplers** (`audioconvert.c:82-89`): fltp->(internal fltp) none; resampler output FLTP -> loudnorm's packed DBL: `(double)float` exact + interleave. loudnorm DBL packed -> DBLP: deinterleave only. DBLP -> FLTP (encoder): `(float)double`, round-to-nearest-even, no clipping/scaling. There is no dither (`dither_method=0`).

### 3.4 Buffering, delay, start/end [code]
* **Start:** `invert_initial_buffer` (`resample.c:457-502`, called at the head of `resample()` `swresample.c:510`) places the first input samples at positions `filter_length ..` and **mirrors** them: `x[-n] = x[+n]` for n=1..filter_length (even reflection around sample 0, sample 0 not duplicated). Then `index` is advanced by whole samples (`index += phase_count` while negative), so the first output is the filter centred on sample 0 (stage 1: 15 mirrored samples; stage 2: 65).
* **End:** `swr_convert(NULL input)` -> `resample_flush` (`resample.c:437-454`, `swresample.c:764-770`): appends `reflection = (min(in_buffer_count, filter_length)+1)/2` samples mirrored around the *end* (`x[N+j] = x[N-1-j]`, last sample duplicated, i.e. half-sample mirror), then outputs all windows that now fit.
  `in_buffer_count` at that moment is the number of not-yet-consumed input samples, which is `filter_length - 4 .. filter_length - 1` on arm64 (a window needs `filter_length` samples). On x86 `padless = 7` (`swresample.c:500`) holds back 7 more samples, so `reflection` and hence the tail can differ between x86 and arm64 [infer].
* A window is only produced when it lies entirely inside buffered data (`multiple_resample`: `delta_n` from `end_index = (1 + src_size - filter_length)*phase_count`, `resample.c:379-385`). Thus the number of output samples is exactly `4N` for stage 1 over a whole stream (verified in docs) and `~N/4` for stage 2 (round-up behaviour from the flush).
* Latency is zero in *sample alignment*: output sample `j` is centred at input position `j*in_rate/out_rate`.
* The aresample filter oversizes output buffers (`n_in*ratio+32`, one `fmadd`, `af_aresample.c:~255`), so `swr_convert` is never output-limited in steady state; chunking does not change values.
* Output frames at the sink carry `duration = nb_samples` (in `1/out_rate`), set by `ff_filter_frame` (avfilter.c:1103), not copied from the input; the first output pts uses `swr->outpts = 0` and `swr_next_pts` always takes the `min_compensation >= FLT_MAX` branch under default options.

---------------------------------------------------------------------------------------------------

## 4. Data dependencies and operation counts (per second of 5.1 audio)

### 4.1 Dependency structure
| stage | sequential (true dependencies) | independent |
|---|---|---|
| swr stage 1 (48k->192k) | none across outputs except the mirrored start/end; each output depends on 32 input samples | channels; every output; chunkable with 31-sample overlap |
| swr stage 2 (192k->48k) | none across outputs; 132 input samples each | channels; outputs; chunkable with 131-sample overlap |
| K-filter (per state) | 4th-order IIR state per channel (`v[ci][]`), through the whole stream; `v` flush at chunk boundaries | the 5 used channels (independent recurrences); r128_in vs r128_out |
| 400 ms / 3 s window sums | each *window* is one sequential fma chain per channel (order fixed in 2.6) | channels; different windows/blocks (they only read `audio_data`); weighting/`sum` over channels is cheap |
| histograms, gated loudness, relative threshold | bin counters are integers (order-free); the 1000-bin dot product is sequential but trivially small | - |
| **r128_in whole series** | none on loudnorm state: `add_frames(r128_in, raw src)` depends only on the *input signal* and the frame/chunk boundaries (576000, then 19200..., then a possibly short last frame, then the replayed 556800) | everything above |
| gain controller (`delta[30]`, `prev_delta`, `above_threshold`, `index`) | sequential over frames (one `pow` + trivial math per frame); depends on r128_in series and, **only while `above_threshold == 0`**, on `shortterm(r128_out)` | - |
| gaussian smoothing | reads `delta` slots written 10..30 steps earlier -> a 10-frame (1 s) slack between "delta computed" and "delta used" | the two `gaussian_filter` calls per frame |
| gain application | per sample, independent apart from ring indices | channels, samples |
| limiter | **strictly sequential state machine** (`limiter_state, env_*, gain_reduction[], prev_smp, attack_length`) in sample order; cumulative in-place multiplications on the 210 ms buffer | channels only inside a sample (but `detect_peak` couples channels through `max_peak`) |
| r128_out (K-filter, blocks, histogram, 3 s sums) | consumes limiter output; K-filter recurrence sequential per channel | feeds only statistics unless `above_threshold == 0` |

### 4.2 Operation counts at 192 kHz, 6 channels (5 used), per audio second [model]
Let `U = 5` used channels.

| item | count | note |
|---|---|---|
| swr stage 1 | 192000 outputs x 6 ch x 32 MAC = **36.9 M fma** (9.2 M 4-wide `fmla`) | 25% of outputs are phase-0 copies |
| swr stage 2 | 48000 x 6 x 132 = **38.0 M scalar fma**, two 66-long dependent chains per output | latency-bound (~4 cycles per dependent fma) |
| K-filter | 192000 x 5 x (4 fmsub + 1 fmul + 4 fmadd) = 8.6 M fma-class ops per state, **two states** (r128_in, r128_out); recurrence critical path 16 cycles/sample/channel -> 15.4 M cycles per state if channels run sequentially | |
| sample peak | 192000 x 6 compare/branch per state, x2 | ~1-2 ms |
| 400 ms blocks | 10/s x 76800 x 5 = **3.84 M fma per state** (x2 states = 7.7 M), 4-cycle chains | |
| 3 s short-term, r128_in | 10 calls/s x 576000 x 5 = **28.8 M serial-chain fma** (5 chains of 576000, 4-cycle latency -> ~115 M cycles = ~36 ms if run channel after channel) | every frame |
| 3 s short-term, r128_out | same 28.8 M, **only while above_threshold == 0** | up to the whole file in a pass 2 with `measured_thresh` set and a quiet input |
| 3 s LRA window (internal, 1/s) | 1 x 576000 x 5 = 2.9 M per state, x2 | |
| limiter + gain application | scan ~1.15 M samples x ~8 simple ops; ramp gain 192000 `fdiv`; envelope multiplies only while limiting; final clamp 1.15 M | a few ms |
| histogram code (global, thr, lra x ~5 loops of 1000 bins, per frame) | ~20 k ops/s | negligible |

**Comparison with the measurement** (docs/measurements.md M3/M4: 8.7x real time -> ~115 ms of CPU per audio second; libavfilter 80% = ~92 ms; libswresample 19% = ~22 ms):
at ~3.2-4 GHz the model gives: 3 s sums r128_in ~36 ms + r128_out ~36 ms (when active) + K-filters ~10 ms + 400 ms blocks ~10 ms + LRA windows ~7 ms + peak/limiter/misc ~5 ms = **~68 ms (above_threshold=1) to ~104 ms (=0)**; measured 92 ms lies in between and
confirms that the serial-chain window sums (`calc_gating_block`) are ~70-75% of libavfilter and ~55-65% of the total. swr: stage 2 ~(66-long chains, ~1-2 outputs in flight) ~10-15 ms + stage 1 ~3-5 ms + conversions ~2 ms = ~15-22 ms: consistent with 19%.
The M4 statement that r128_out is queried every frame should read "while `above_threshold == 0`" (`af_loudnorm.c:549-558`).

---------------------------------------------------------------------------------------------------

## 5. Bit-exactness constraints

### 5.1 Fixed evaluation orders (must be reproduced exactly)
1. **Window sums** (2.6): per channel one chain `acc = fma(a, a, acc)` from `acc = 0.0`, in *ring-slot ascending order* (`[0,p)` then `[p, N)` for the 3 s window; chronological or wrapped for 400 ms blocks), then `*1.41` (Ls/Rs, rounded), then `sum += channel_sum` in channel order (L,R,C,Ls,Rs; LFE skipped), then `/ (double)frames_per_block`.
   Squares may not be pre-rounded (`fma(a,a,acc)` is not `acc + round(a*a)`); a prefix-sum/difference scheme changes the bits.
2. K-filter recursion and output sum (2.4): exact fused-operation pattern given there, state shift, initial state 0, flush of `|v|<DBL_MIN` at each chunk end.
3. Energy -> loudness: `fma(log10(e), 10.0, -0.691)`; the `log10` is libm (5.3).
4. Histogram: integer counts (order free); the 1000-bin sums of the relative threshold and of LRA are *unfused* `round(hist*energy)` added sequentially (`unsigned long -> double` convert first), the gated-loudness sum is *fused* (2.7); `cnt` is `int` (wrapping); `/= (double)cnt`; `*= 0.1`(constant).
5. loudnorm formulas: `delta = pow(10., x/20.)` where `x = env_global + env_shortterm` evaluated as `(env_global + env_shortterm)/20.` (division, not multiplication by 0.05); `env_global` as written (`fabs`, compare against `target_lra/2.`, sign multiply); `prev_delta *= 1.0058` (no fusion).
   `gaussian_filter`: 21-step fma chain from 0 in slot order `start .. start+20 (mod 30)` (2.x). Gain ramp: `fma(n/N, gain_next-gain, gain)` where `n/N` is a division `(double)n/(double)N`; then `(buf*g)*offset` (two multiplications, this association).
   FIRST: `(buf*delta)*offset`. FINAL: `(src*gain)*offset`. LINEAR: `src*offset`.
6. Limiter: attack `fma(-(env_cnt/(attack_length-1.0)), gr0-gr1, gr0)` (with `-cnt` divided, equal to negating the quotient), release `fma(env_cnt/(release_length-1.0), gr1-gr0, gr0)`; in-place `buf[...] *= env` (single multiply per application); clamp `ceiling * (x<0 ? -1 : 1)`; `ceiling/peak_value` and `ceiling/max` plain divisions; `detect_peak` quirks of 1.4.
7. swr: stage 1 NEON order (3.3), stage 2 two-chain fused order (3.3); `float`/`double` coefficient tables bit-exact; start/end mirroring (3.4).
8. Sample peak is a pure max (no ordering issue); `max /= 1.0`.

### 5.2 libm calls (results can differ between libms) [code]
* `pow`: `pow(10., x/20.)` per control frame in loudnorm (`:488,:565`) - **every gain value**; `pow(10., (target_i-global)/20.)` (`:461`); at init `pow(10,offset/20)`, `pow(10,TP/20)` (`:797-798`), gaussian `pow(sigma,2.0)`, `pow(x,2.0)` (clang folds `pow(x,2.0)` to `x*x` [infer]); ebur128 `pow` in K-filter design (2) and 2001 table entries; swr: none per sample.
* `exp` (gaussian weights, 21 calls), `sqrt` (1; correctly rounded everywhere), `tan` (2 per state init), `sin` (swr filter design, stage 2: 132 + Bessel argument sqrt), `log10` (every `energy_to_loudness`, several per frame), `fabs` (exact, not libm).
* A different libm (glibc vs macOS libsystem_m, or Rust's `std` going through whichever libm is linked) can differ by 1 ulp in `pow/exp/log10/tan/sin`. Differences in `log10` or `pow(10,x/20)` change `delta` and hence **every output sample**; `sin` differences change the stage-2 coefficients (double).
  **Mitigation:** embed the static tables (gaussian weights, 2001 histogram constants, K-filter coefficients for each supported rate, swr coefficient banks) as bit-exact constants dumped from the reference build; for the runtime calls (`log10`, `pow`) call the macOS libm via FFI (or prove an exact implementation, e.g. correctly-rounded `pow`/`log10` agreeing with Apple's results on all inputs actually reached - not provable cheaply).
  Apple's libm `pow(10.0, y)` and `log10` are *not guaranteed* correctly rounded; keep calling the same function for identical inputs.

### 5.3 float <-> double conversions
* swr stage 1 computes in **float** (FLTP internal): inputs are the decoder's floats, coefficients `(float)(double_expr)`, accumulation in float (NEON `fmla` lanes), output float, then exact widening to double for loudnorm.
* loudnorm and ebur128 are **double** throughout; K-filter input `(double)(x/1.0)`.
* swr stage 2 is **double**; output narrowed by `(float)` (round to nearest even) before the encoder; no clip, no dither.
* `sample_peak` etc. stay double; `above_thresh_counter` is `int`; `unsigned long -> double` conversions in histogram sums.

### 5.4 Compiler contraction is part of the spec (arm64/clang)
The fused operations listed in 2.4, 2.6, 3.3, 1.2/1.4 come from clang's default `-ffp-contract=on` (within one expression) and apply to the arm64 Homebrew binary [asm]. A GCC build, an x86-64 baseline build (no FMA instructions), or an `-ffp-contract=off` build gives **different bits**
(`channel_sum += a*a` unfused, etc.). Also `-fno-signed-zeros` is in the FFmpeg flags: signed-zero distinctions are not guaranteed.
=> "Bit-identical to FFmpeg 9.0.2" must be defined as "bit-identical to the build for this platform": the Homebrew arm64 build, or on x86_64 the build there on the same CPU (D20). In Rust use an explicit multiply-add at exactly the places above (`native::madd::Madd`: fused on arm64, separate on x86_64; SIMD fma intrinsics in NEON code),
and never let the Rust compiler contract/reassociate (it does not by default).

### 5.5 Other state-dependent subtleties
* r128_in receives the FINAL replay (1.2 step 1) - stats quirk to reproduce for `input_i/lra/thresh`.
* Ring-reset timing and chunk boundaries (denormal flush, `needed_frames` bookkeeping) depend on the exact sequence of `add_frames` sizes: FIRST 576000, INNER 19200 each (last one possibly shorter), FINAL 556800; r128_out sizes: 19200 (FIRST), N (INNER), 556800 (FINAL).
* Short inputs: LINEAR_MODE via 1.2 step 2 (uses sample peak of r128_in and `global` from complete 400 ms blocks only).

### 5.6 Open items to verify before relying on this document
* Resolved by the stage-4 ports (differential tests against the project's `-Os` build, which is bit-identical to Homebrew, D9; plus whole-file comparisons against the Homebrew ffmpeg CLI): the design code (`ebur128_init_filter`, `build_filter`, `av_bessel_i0`), the gated-loudness (fused) and LRA (unfused) loops, the NEON stage-1 kernel and the C stage-2 kernel. Clang folded several `pow` calls of the design code into constants (`pow(10, G/20)`, `pow(Vh, ...)`, `RELATIVE_GATE_FACTOR`, `MINUS_20DB`); the port uses those bit patterns. `init_gaussian_filter` is constant-folded too (`x*x`, `c2 = 24.5`).
* x86 reference behaviour (padless=7, SSE/AVX/FMA3 reduction): resolved by the x86_64 port (D20), verified bit for bit against an x86_64 build under Rosetta (docs/development.md, "x86_64").
* The EOF tail of swr (`reflection` count) depends on `in_buffer_count` at flush; verified only as "4x input length" by the earlier md5 test.

---------------------------------------------------------------------------------------------------

## 6. Optimization opportunities (prioritized)

Baseline split used for shares: ~115 ms CPU per audio second (measured 8.7x realtime), of which (model, 4.2) ~36 ms r128_in 3 s windows, ~0-36 ms r128_out 3 s windows, ~20 ms K-filters+400 ms blocks+LRA windows, ~5 ms limiter/misc, ~22 ms swr, ~5 ms decode/encode/other.

**Class A: bit-exact by construction**

A1. **Pre-compute the entire r128_in series ahead of the control loop, in parallel threads (largest single win; ~30% of runtime).**
    *Why exact:* r128_in is a pure function of the input stream and the fixed chunk sequence; `shortterm_in[k]`, `global[k]`, `relative_threshold[k]` do not depend on any gain or limiter state (1.2 step 1; confirmed in 4.1).
    Run per-channel K-filters (5 independent recurrences, optionally in SIMD lanes) in a producer stage, store/stream the filtered ring, and compute the 3 s window sums for all frames `k` with one chain per (frame, channel) in the fixed slot order; windows and channels are independent -> threads x SIMD lanes, each lane running its own sequential fma chain (**keep each chain sequential**).
    Expected: 28.8 M serial fma/s -> throughput-bound (a few ms/s spread over cores).
A2. **Prefix-chain sharing between consecutive windows (any 3 s window sum, r128_in and r128_out; halves the work, ~15-18% of runtime).** For the 3 s window ending at ring position `p` the order is slots `[0,p)` then `[p,576000)`. The first part is the *same* chain (same elements, same order, same initial 0) as for every other window ending in the same ring cycle: keep one running accumulator per channel per cycle (cost: 1 fma/sample, can be done online while filtering). Only the second part (average 288000 elements, restarting from the carried accumulator) must be recomputed per window. Exact because the arithmetic sequence is literally identical.
A3. **Lane-parallel evaluation of the remaining serial chains.** Evaluate the 5 channels (and, for r128_in, many frames) as independent lanes; r128_out still obtains 5 chains x (2 NEON / 4 AVX2 f64 lanes). Turns a 4-cycle-latency-bound loop into throughput-bound: ~4-5x on the part that stays serial.
A4. **r128_out off the critical path.** (a) Once `above_threshold == 1`, `r128_out` influences no audio and no control decision; its K-filter, 400 ms blocks, histogram, 3 s LRA windows are needed only for the final statistics and can run on a worker thread fed with the limiter output (batched, any order of independent blocks) or be dropped entirely when no statistics are requested (that is class B, see B1). (b) During `above_threshold == 0` the controller needs only the boolean `shortterm_out >= target_i`; because deltas are consumed 10 frames later (4.1), the check can lag by up to 10 frames without changing any value if the flag flip is applied to the deltas retroactively before `delta[idx]` is *used* (speculate `above=0`, correct when the lagging check says 1). Together with A2/A3: removes ~0-36 ms (r128_out windows) plus most of ~10 ms (r128_out K-filter + blocks) from the serial path.
A5. **400 ms blocks for r128_in** (precompute in the same parallel stage as A1; 4-5% of runtime) and for r128_out (worker thread); block chains start at 0 per block, no sharing, but blocks are independent.
A6. **Resampler stage 2 (192k->48k double), ~10-15% of runtime:** data-parallel over channels and over output blocks (131-sample overlap), keeping the per-output order: two chains `val` (even taps), `val2` (odd taps), each a 66-step fma chain, `dst = val + val2`; vectorize with lanes = different outputs/channels (gathers with stride 4, or de-interleave). 4-8x on one core, plus threads.
A7. **Resampler stage 1 (48k->192k float), ~3-4%:** same freedom; replicate the NEON lane structure (4 float lanes, taps `l, l+4, ...`, `(a0+a1)+(a2+a3)`). Phase-0 outputs (25%) are exact copies of the input (identical to the computation for finite inputs; see B2 for signed zero/non-finite). Coefficients are constant tables.
A8. **Dead/avoidable work with identical results:** the per-frame `ff_ebur128_loudness_range(r128_in)` (result unused, ~1000-bin loops, negligible but free to drop); `loudness_global` and `relative_threshold` are pure functions of the histogram: compute once per frame and share the 1000-bin sums (negligible cost anyway).
A9. **Linear mode (pass 2 linear, 48 kHz, no 192 kHz stage):** per sample `dst = src*offset` is all that the audio needs: ~100% of the heavy work (K-filters, sums, sample peak of both states) is statistics-only (class B1 for dropping it).
A10. **Limiter** (~3-4%): the scan in `detect_peak` is a read-only pass over the lookahead region and can be done with SIMD/pre-filtering ("any |x| > ceiling in this region?" skip) as long as the state machine and the quirks (stale `prev_smp`, candidate rules, unwrapped inner read) are reproduced when a candidate exists. Per-channel `fabs` max over 1920+ frames is order-free.

**Class B: bit-exact under stated conditions**

B1. **Skip r128_out (and for linear mode also r128_in) entirely** when (i) `print_format == none` and no stats file (so `uninit` prints nothing, `af_loudnorm.c:876-927`), and (ii) `above_threshold == 1` (dynamic) or LINEAR_MODE. Condition (ii) in dynamic mode is data dependent: r128_out is needed until the flip. Saves up to ~40% of total runtime in pass 2 when stats are not requested. In pass 1 the output statistics (`output_i`, `target_offset = target_i - i_out`) are printed and used by users, so r128_out must be computed (but can be asynchronous, A4).
B2. **Phase-0 copies in stage 1:** exact if the input is finite and you accept `-0.0 -> +0.0` (reference gives `+0.0` for `-0.0` input; `Inf -> NaN`). Normalising `-0.0` to `+0.0` makes it bit-exact; keep the multiply for non-finite inputs or flag them.
B3. **Approximate-then-certify for the boolean `shortterm_out >= target_i`** (A4b alternative): compute the window energy with any fast method (prefix sums, running sums) and a rigorous error bound (`n*eps` relative ~6.4e-11 -> 2.8e-10 dB); decide immediately when `|loudness_approx - target_i| > 1e-7`, otherwise compute the exact chain. The decision is then identical to the reference. Only the boolean is needed from r128_out in the control loop.
B4. **Denormal flush** (2.4 step 3) can be performed lazily only if the audio data are provably not in the denormal range (energies are unaffected either way, see 2.4); keep it for strict mode.
B5. **GPU/other precision:** only valid where the reference arithmetic is reproducible: IEEE double with explicit fma (f64 on GPU, fixed lane order) for A1-A3/A6; float32 stage 1 needs the exact NEON lane order; GPUs usually lack the required controllable fma/latency behaviour in f64 on Apple (Metal has no f64), so GPU offload is limited to non-strict mode.
B6. **Platform:** all of the above assume the arm64 reference. On x86 the reference output itself changes (no FMA in generic builds, AVX/FMA3 resampler summation, different libm), so a bit-exact claim needs a platform-specific reference (5.4; for x86_64 see D20).

**Class C: only for a non-strict mode**
C1. Running/prefix sums or sliding-window updates for all window energies (O(1) per frame instead of O(576000)): reorders/rounds differently (energies differ by ~1e-10 relative -> tiny loudness differences -> different `pow` argument -> different gains in the last bits). Largest speedup (r128 windows -> ~0).
C2. float32 K-filter/limiter or float resampler for stage 2; symmetric-tap folding in the resamplers; polyphase decimation with fewer taps; combined 48k->192k->48k bypass (the cascade is not an identity: both stages low-pass).
C3. Fused two-stage resampling (skip materializing 192 kHz), time-domain or FFT convolution, (not C, but listed here for completeness: dropping the never-read LFE column from `audio_data` is class A and only saves memory bandwidth.)
C4. Replace log10/pow by faster approximations, or drop the 0.1 LU histogram quantization (changes semantics).

### Summary of expected shares (of ~115 ms/s audio, model)
| optimization | share addressed | exactness |
|---|---|---|
| A1 + A2 + A3 (window sums r128_in, shared prefix, lanes/threads) | ~30% (in) + ~0-30% (out) | A (+B3 for the out-side flag) |
| B1/A4 (r128_out / stats-only work) | up to ~45% in pass 2 without stats; ~15-35% async in pass 1 | B/A |
| K-filter lanes + 400 ms blocks + LRA windows (A3, A5) | ~20% | A |
| swr stage 2 + 1 (A6, A7) | ~19% | A |
| limiter scan (A10) | ~3-4% | A |
| prefix/sliding sums (C1), float DSP (C2) | remaining hot loops | C |
