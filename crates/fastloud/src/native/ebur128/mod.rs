// SPDX-License-Identifier: LGPL-2.1-or-later
//! Port of `libavfilter/ebur128.c` (FFmpeg n9.0.2), bit-identical to the
//! reference build (`-Os`, clang, arm64 and x86_64; see docs/decisions.md D9, D20 and
//! docs/loudnorm-algorithm.md section 2).
//!
//! Based on libebur128 by Jan Kokemueller (MIT licence, see the header of the
//! original file); the FFmpeg adaptation is LGPL-2.1-or-later.
//!
//! This is a faithful scalar port: same evaluation order as the C code, and a
//! multiply-add ([`Madd::madd`]) exactly where clang emitted
//! `fmadd`/`fmsub` in the arm64 `ebur128.o`. Every such place is marked `FMA`
//! below and the places where clang did *not* fuse a product with a sum are
//! marked `no FMA`. On x86_64 nothing is fused, neither by clang nor by `madd`. The comments `ebur128.c:<line>` refer to the C source.
//!
//! What is not part of the ported subset: the unused momentary/true-peak
//! getters and the planar/other sample type entry points (loudnorm only uses
//! `add_frames_double`), and `ff_thread_once` (replaced by a `OnceLock`).
//!
//! Where work is independent (for later optimisation, nothing is done here):
//! channels in `filter` (as long as no two channels share a filter state,
//! which holds for every default channel map) and in `calc_gating_block`; the
//! 3 s / 400 ms windows only read `audio_data`.

// Index loops, `% n != 0`, `-1.0 * v` and the duplicated early returns are kept
// exactly as in the C source so that the two can be compared side by side.
#![allow(
    clippy::needless_range_loop,
    clippy::manual_is_multiple_of,
    clippy::neg_multiply,
    clippy::if_same_then_else
)]

use std::sync::OnceLock;

use super::madd::Madd;
use super::{Ebur128Api, libm};

mod deferred;
mod gating;
mod kernels;
use kernels::{FGroup, SumPlan};

/// `AVERROR(EINVAL)` on Darwin/Linux.
const AVERROR_EINVAL: i32 = -22;

// ---- ebur128.h: channel types and modes -------------------------------------

const FF_EBUR128_UNUSED: i32 = 0;
const FF_EBUR128_MP110: i32 = 4; // = LEFT_SURROUND
const FF_EBUR128_MM110: i32 = 5; // = RIGHT_SURROUND
const FF_EBUR128_DUAL_MONO: i32 = 6;
const FF_EBUR128_MP060: i32 = 9;
const FF_EBUR128_MM060: i32 = 10;
const FF_EBUR128_MP090: i32 = 11;
const FF_EBUR128_MM090: i32 = 12;

const MODE_M: i32 = super::mode::M;
const MODE_S: i32 = super::mode::S;
const MODE_I: i32 = super::mode::I;
const MODE_LRA: i32 = super::mode::LRA;
const MODE_SAMPLE_PEAK: i32 = super::mode::SAMPLE_PEAK;

// ---- constants the compiler folded at build time ----------------------------
//
// The reference object contains these as literals (`ebur128.o`, `__literal8`),
// not as libm calls. They are fixed here as bit patterns; the unit tests check
// that the local libm still reproduces them.

/// `pow(10.0, G / 20.0)`, G = 3.999843853973347 (ebur128.c:110, folded).
const VH_BITS: u64 = 0x3ff9_5b9b_16bf_11c6;
/// `pow(Vh, 0.4996667741545416)` (ebur128.c:111, folded).
const VB_BITS: u64 = 0x3ff4_23b8_8ee2_3b99;
/// `pow(10.0, (-70.0 + 0.691) / 10.0)` = `histogram_energy_boundaries[0]` (ebur128.c:206, folded).
const BOUNDARY0_BITS: u64 = 0x3e7f_791e_c6e1_d5b7;
/// `RELATIVE_GATE_FACTOR = pow(10.0, -10.0 / 10.0)` (ebur128.c:61, folded).
const RELATIVE_GATE_FACTOR_BITS: u64 = 0x3fb9_9999_9999_999a;
/// `MINUS_20DB = pow(10.0, -20.0 / 10.0)` (ebur128.c:62, folded).
const MINUS_20DB_BITS: u64 = 0x3f84_7ae1_47ae_147b;

// ---- histogram tables (ebur128.c:199-217) ------------------------------------

struct Tables {
    /// `histogram_energies[1000]`
    energies: [f64; 1000],
    /// `histogram_energy_boundaries[1001]`
    boundaries: [f64; 1001],
}

/// `init_histogram` (ebur128.c:204-217), run once like `ff_thread_once`.
fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut t = Tables {
            energies: [0.0; 1000],
            boundaries: [0.0; 1001],
        };
        t.boundaries[0] = f64::from_bits(BOUNDARY0_BITS);
        for i in 0..1000 {
            // pow(10.0, ((double) i / 10.0 - 69.95 + 0.691) / 10.0), clang: __exp10
            t.energies[i] = libm::exp10(((i as f64 / 10.0 - 69.95) + 0.691) / 10.0);
        }
        for i in 1..1001 {
            t.boundaries[i] = libm::exp10(((i as f64 / 10.0 - 70.0) + 0.691) / 10.0);
        }
        t
    })
}

/// The BS.1770 K-weighting filter coefficients `(b, a)` for `samplerate`
/// (`ebur128_init_filter`, ebur128.c:106-154). `K*K + x` terms are fused.
fn init_filter_coefficients(samplerate: u64) -> ([f64; 5], [f64; 5]) {
    let sr = samplerate as f64;

    let mut f0 = 1681.974450955533_f64;
    let mut q = 0.7071752369554196_f64;
    let vh = f64::from_bits(VH_BITS);
    let vb = f64::from_bits(VB_BITS);

    let mut k = libm::tan(std::f64::consts::PI * f0 / sr);

    let mut pb = [0.0_f64; 3];
    let mut pa = [1.0_f64, 0.0, 0.0];
    let rb = [1.0_f64, -2.0, 1.0];
    let mut ra = [1.0_f64, 0.0, 0.0];

    // a0 = 1.0 + K / Q + K * K                       FMA(K, K, 1.0 + K/Q)
    let a0 = k.madd(k, 1.0 + k / q);
    // (Vh + Vb*K/Q + K*K) / a0                       FMA(K, K, Vh + (Vb*K)/Q)
    pb[0] = k.madd(k, vh + (vb * k) / q) / a0;
    // 2.0 * (K*K - Vh) / a0                          FMA(K, K, -Vh), then 2.0*x, /a0
    pb[1] = (2.0 * k.madd(k, -vh)) / a0;
    // (Vh - Vb*K/Q + K*K) / a0                       FMA(K, K, Vh - (Vb*K)/Q)
    pb[2] = k.madd(k, vh - (vb * k) / q) / a0;
    // 2.0 * (K*K - 1.0) / a0                         FMA(K, K, -1.0)
    pa[1] = (2.0 * k.madd(k, -1.0)) / a0;
    // (1.0 - K/Q + K*K) / a0                         FMA(K, K, 1.0 - K/Q)
    pa[2] = k.madd(k, 1.0 - k / q) / a0;

    f0 = 38.13547087602444;
    q = 0.5003270373238773;
    k = libm::tan(std::f64::consts::PI * f0 / sr);

    // the common denominator 1.0 + K/Q + K*K is computed once by clang
    let d = k.madd(k, 1.0 + k / q);
    ra[1] = (2.0 * k.madd(k, -1.0)) / d;
    ra[2] = k.madd(k, 1.0 - k / q) / d;

    // Polynomial products. The source is `x*y + z*w (+ u*v)`; clang forms
    // fma(x, y, round(z*w)) and then fma(u, v, previous). Because rb[] and
    // pa[0]/ra[0] are exact small constants most products are exact, but the
    // structure is kept identical to the reference.
    let mut b = [0.0_f64; 5];
    let mut a = [0.0_f64; 5];
    b[0] = pb[0] * rb[0];
    b[1] = pb[0].madd(rb[1], pb[1] * rb[0]);
    b[2] = pb[2].madd(rb[0], pb[0].madd(rb[2], pb[1] * rb[1]));
    b[3] = pb[1].madd(rb[2], pb[2] * rb[1]);
    b[4] = pb[2] * rb[2];

    a[0] = pa[0] * ra[0];
    a[1] = pa[0].madd(ra[1], pa[1] * ra[0]);
    a[2] = pa[2].madd(ra[0], pa[0].madd(ra[2], pa[1] * ra[1]));
    a[3] = pa[1].madd(ra[2], pa[2] * ra[1]);
    a[4] = pa[2] * ra[2];
    (b, a)
}

/// `ebur128_energy_to_loudness` (ebur128.c:368-371): `10 * log10(e) - 0.691`,
/// compiled as `fmadd(log10(e), 10, -0.691)` (FMA).
#[inline]
fn energy_to_loudness(energy: f64) -> f64 {
    libm::log10(energy).madd(10.0, -0.691)
}

/// `find_histogram_index` (ebur128.c:373-389).
fn find_histogram_index(t: &Tables, energy: f64) -> usize {
    let mut index_min: usize = 0;
    let mut index_max: usize = 1000;
    loop {
        let index_mid = (index_min + index_max) / 2;
        if energy >= t.boundaries[index_mid] {
            index_min = index_mid;
        } else {
            index_max = index_mid;
        }
        if index_max - index_min == 1 {
            break;
        }
    }
    index_min
}

/// `FFEBUR128State` + `FFEBUR128StateInternal` (ebur128.h:106-111, ebur128.c:64-93).
pub struct Ebur128 {
    mode: i32,
    channels: u32,
    samplerate: u64,
    // ---- FFEBUR128StateInternal ----
    /// Filtered audio data (ring buffer, interleaved).
    audio_data: Vec<f64>,
    /// Size of audio_data in frames.
    audio_data_frames: usize,
    /// Current index for audio_data (in samples, i.e. frames * channels).
    audio_data_index: usize,
    /// Frames needed for the next gating block (400 ms first, then 100 ms).
    needed_frames: usize,
    channel_map: Vec<i32>,
    /// Samples in 100 ms (rounded).
    samples_in_100ms: usize,
    b: [f64; 5],
    a: [f64; 5],
    v: [[f64; 5]; 5],
    block_energy_histogram: Box<[u64; 1000]>,
    short_term_block_energy_histogram: Box<[u64; 1000]>,
    short_term_frame_counter: usize,
    sample_peak: Vec<f64>,
    window: u64,
    tables: &'static Tables,
    // ---- optimisation state (not part of the C struct) ----
    /// Use the NEON kernels (aarch64 only; tests switch it off to cover the scalar path).
    simd: bool,
    /// Channels taking part in the window sums (`channel_map[c] != UNUSED`).
    sum_plan: SumPlan,
    /// Lane plan of the K-filter; `None` if two channels share a filter state.
    filter_plan: Option<Vec<FGroup>>,
    /// Prefix cache: `pfx_acc[c]` is the chain `fma(s, s, acc)` over the ring
    /// slots `[0, pfx_q)` as they are now (`pfx_q == 0`: empty, `pfx_acc` zero).
    pfx_q: usize,
    pfx_acc: Vec<f64>,
    tmp_acc: Vec<f64>,
    /// Incremented whenever the ring contents or the channel map change.
    version: u64,
    /// Last short-term window: `(version, audio_data_index, frames_per_block, sum)`.
    memo: Option<(u64, usize, usize, f64)>,
    /// Deferred short-term windows (A1b), off unless [`Ebur128::set_deferred`].
    dq: deferred::Queue,
    /// Running 400 ms gating-block chains (`gating.rs`).
    rows: gating::Rows,
    /// Gating-block energies in computation order (tests only).
    #[cfg(test)]
    gate_log: Vec<u64>,
    /// Gating blocks taken from the running chains (tests only).
    #[cfg(test)]
    gate_hits: usize,
    /// Use the running gating chains (tests switch them off to compare).
    gate_rows: bool,
}

impl Ebur128 {
    /// `ff_ebur128_init` (ebur128.c:219-299). `None` where the C code returns NULL.
    ///
    /// Not representable in C either: `samplerate` so small that
    /// `(samplerate + 5) / 10 == 0` divides by zero there; returns `None` here.
    pub fn new(channels: u32, samplerate: u64, window: u64, mode: i32) -> Option<Self> {
        if channels == 0 {
            return None; // av_calloc(0, ..) fails in the C code
        }
        // ebur128_init_channel_map (ebur128.c:156-202)
        let channel_map = init_channel_map(channels as usize);

        let samples_in_100ms = ((samplerate + 5) / 10) as usize;
        if samples_in_100ms == 0 {
            return None;
        }
        let window = if (mode & MODE_S) == MODE_S {
            window.max(3000)
        } else if (mode & MODE_M) == MODE_M {
            window.max(400)
        } else {
            return None;
        };
        let mut audio_data_frames = (samplerate.wrapping_mul(window) / 1000) as usize;
        if audio_data_frames % samples_in_100ms != 0 {
            // round up to multiple of samples_in_100ms
            audio_data_frames =
                audio_data_frames + samples_in_100ms - (audio_data_frames % samples_in_100ms);
        }
        let audio_data = vec![0.0_f64; audio_data_frames * channels as usize];
        let (b, a) = init_filter_coefficients(samplerate);

        let mut this = Self {
            mode,
            channels,
            samplerate,
            audio_data,
            audio_data_frames,
            audio_data_index: 0,
            // the first block needs 400ms of audio data
            needed_frames: samples_in_100ms * 4,
            channel_map,
            samples_in_100ms,
            b,
            a,
            v: [[0.0; 5]; 5],
            block_energy_histogram: Box::new([0; 1000]),
            short_term_block_energy_histogram: Box::new([0; 1000]),
            short_term_frame_counter: 0,
            sample_peak: vec![0.0; channels as usize],
            window,
            tables: tables(),
            simd: cfg!(target_arch = "aarch64"),
            sum_plan: SumPlan::default(),
            filter_plan: None,
            pfx_q: 0,
            pfx_acc: vec![0.0; channels as usize],
            tmp_acc: vec![0.0; channels as usize],
            version: 0,
            memo: None,
            dq: deferred::Queue::default(),
            rows: gating::Rows::default(),
            #[cfg(test)]
            gate_log: Vec::new(),
            #[cfg(test)]
            gate_hits: 0,
            gate_rows: true,
        };
        this.update_plans();
        Some(this)
    }

    /// Recompute the channel plans and drop everything derived from the map.
    fn update_plans(&mut self) {
        let ch = self.channels as usize;
        let map = &self.channel_map;
        self.sum_plan = SumPlan::new(ch, |c| map[c] != FF_EBUR128_UNUSED);
        self.filter_plan = kernels::plan_filter(ch, |c| filter_state_index(map[c]));
        self.pfx_q = 0;
        self.pfx_acc.iter_mut().for_each(|x| *x = 0.0);
        self.version += 1;
        self.memo = None;
        // a channel that becomes used is missing in the running gating chains
        self.rows.clear();
    }

    /// `ff_ebur128_set_channel` (ebur128.c:445-457).
    pub fn set_channel(&mut self, channel_number: u32, value: i32) -> i32 {
        if channel_number >= self.channels {
            return 1;
        }
        if value == FF_EBUR128_DUAL_MONO && (self.channels != 1 || channel_number != 0) {
            return 1;
        }
        // pending windows are weighted with the map they were queried under
        self.flush_deferred();
        self.channel_map[channel_number as usize] = value;
        self.update_plans();
        0
    }

    /// `ebur128_filter_double` = `EBUR128_FILTER(double, 1.0)` (ebur128.c:317-366).
    ///
    /// `src` is the interleaved input; `src_index` and `stride` count elements
    /// exactly like the C code (`srcs[c][src_index + i*stride]` with
    /// `srcs[c] = src + c`).
    fn filter(&mut self, src: &[f64], src_index: usize, frames: usize, stride: usize) {
        self.filter_ring(src, src_index, frames, stride);
        let ch = self.channels as usize;
        let base = self.audio_data_index;
        if frames > 0 && self.gate_rows && (self.mode & MODE_I) == MODE_I {
            self.advance_gating(base / ch, base / ch + frames);
        }
    }

    /// The body of `filter`: sample peaks and the K-filter into the ring.
    fn filter_ring(&mut self, src: &[f64], src_index: usize, frames: usize, stride: usize) {
        let ch = self.channels as usize;
        let base = self.audio_data_index; // `audio_data = st->d->audio_data + audio_data_index`

        if frames > 0 {
            // Deferred windows still need the old values of the slots about
            // to be overwritten.
            if self.dq.has_chains() {
                self.advance_chains(base / ch, base / ch + frames);
            }
            // The ring slots [base/ch, base/ch + frames) are rewritten: any
            // cached prefix reaching into them is stale.
            if base / ch < self.pfx_q {
                self.pfx_q = 0;
                self.pfx_acc.iter_mut().for_each(|x| *x = 0.0);
            }
            self.version += 1;
        }

        if (self.mode & MODE_SAMPLE_PEAK) == MODE_SAMPLE_PEAK {
            if stride == ch {
                kernels::sample_peaks(self.simd, src, src_index, ch, frames, &mut self.sample_peak);
            } else {
                self.sample_peaks_strided(src, src_index, frames, stride);
            }
        }

        #[cfg(target_arch = "aarch64")]
        if self.simd
            && stride == ch
            && frames > 0
            && let Some(plan) = &self.filter_plan
        {
            kernels::filter_neon(
                plan,
                &self.b,
                &self.a,
                &mut self.v,
                src,
                src_index,
                ch,
                frames,
                &mut self.audio_data[base..],
            );
            return;
        }
        self.filter_scalar(src, src_index, frames, stride);
    }

    /// The sample-peak scan for an arbitrary stride (never used by loudnorm).
    fn sample_peaks_strided(
        &mut self,
        src: &[f64],
        src_index: usize,
        frames: usize,
        stride: usize,
    ) {
        for c in 0..self.channels as usize {
            let mut max = 0.0_f64;
            for i in 0..frames {
                let v = src[c + src_index + i * stride];
                if v > max {
                    max = v;
                } else if -v > max {
                    max = -1.0 * v;
                }
            }
            max /= 1.0;
            if max > self.sample_peak[c] {
                self.sample_peak[c] = max;
            }
        }
    }

    /// Scalar K-filter, literal port of the C loop.
    fn filter_scalar(&mut self, src: &[f64], src_index: usize, frames: usize, stride: usize) {
        let ch = self.channels as usize;
        let base = self.audio_data_index;
        // independent per channel as long as the filter states `v[ci]` differ
        for c in 0..ch {
            let mut ci = self.channel_map[c] - 1;
            if ci < 0 {
                continue;
            } else if ci == FF_EBUR128_DUAL_MONO - 1 {
                ci = 0; // dual mono
            }
            // C indexes v[5][5] unchecked here; only ci 0..=4 are defined.
            let ci = ci as usize;
            assert!(ci < 5, "channel map value out of range (undefined in C)");

            let [b0, b1, b2, b3, b4] = self.b;
            let [_, a1, a2, a3, a4] = self.a;
            let [mut v0, mut v1, mut v2, mut v3, mut v4] = self.v[ci];
            for i in 0..frames {
                let x = src[c + src_index + i * stride] / 1.0;
                // v0 = x - a1*v1 - a2*v2 - a3*v3 - a4*v4: four chained FMA (fmsub)
                v0 = (-a1).madd(v1, x);
                v0 = (-a2).madd(v2, v0);
                v0 = (-a3).madd(v3, v0);
                v0 = (-a4).madd(v4, v0);
                // y = b0*v0 + b1*v1 + b2*v2 + b3*v3 + b4*v4:
                // t = round(b1*v1); then FMA chain b0*v0, b2*v2, b3*v3, b4*v4
                let mut y = b1 * v1;
                y = b0.madd(v0, y);
                y = b2.madd(v2, y);
                y = b3.madd(v3, y);
                y = b4.madd(v4, y);
                self.audio_data[base + i * ch + c] = y;
                v4 = v3;
                v3 = v2;
                v2 = v1;
                v1 = v0;
            }
            // v[ci][0] is stored by the C code too (value of the last v0);
            // note v1..v4 hold the shifted state after the loop.
            if frames > 0 {
                self.v[ci][0] = v0;
            }
            // denormal flush of the state, once per filter() call (ebur128.c:360-363)
            self.v[ci][4] = flush(v4);
            self.v[ci][3] = flush(v3);
            self.v[ci][2] = flush(v2);
            self.v[ci][1] = flush(v1);
        }
    }

    /// `ebur128_calc_gating_block` (ebur128.c:391-443).
    ///
    /// The summation order (ring-slot order, per channel one sequential FMA
    /// chain) is part of the result.
    fn calc_gating_block(&mut self, frames_per_block: usize, optional_output: Option<&mut f64>) {
        let ch = self.channels as usize;
        let idx = self.audio_data_index;
        if optional_output.is_none()
            && let Some(sum) = self.take_gating(idx / ch, frames_per_block)
        {
            #[cfg(test)]
            self.gate_log.push(sum.to_bits());
            if sum >= self.tables.boundaries[0] {
                let i = find_histogram_index(self.tables, sum);
                self.block_energy_histogram[i] = self.block_energy_histogram[i].wrapping_add(1);
            }
            return;
        }
        let sum = match (optional_output.is_some(), self.memo) {
            (true, Some((v, i, f, s)))
                if v == self.version && i == idx && f == frames_per_block =>
            {
                s
            }
            _ => {
                let s = self.window_sum(frames_per_block, ch);
                if optional_output.is_some() {
                    self.memo = Some((self.version, idx, frames_per_block, s));
                }
                s
            }
        };
        #[cfg(test)]
        if optional_output.is_none() {
            self.gate_log.push(sum.to_bits());
        }
        if let Some(out) = optional_output {
            *out = sum;
        } else if sum >= self.tables.boundaries[0] {
            let idx = find_histogram_index(self.tables, sum);
            self.block_energy_histogram[idx] = self.block_energy_histogram[idx].wrapping_add(1);
        }
    }

    /// Extend the cached prefix chain to the ring slots `[0, p)`.
    fn extend_prefix(&mut self, p: usize) {
        let ch = self.channels as usize;
        if self.pfx_q > p {
            // the window head moved back (ring reset): start over
            self.pfx_q = 0;
            self.pfx_acc.iter_mut().for_each(|x| *x = 0.0);
        }
        kernels::accumulate_squares(
            self.simd,
            &self.audio_data,
            ch,
            &self.sum_plan,
            self.pfx_q,
            p,
            &mut self.pfx_acc,
        );
        self.pfx_q = p;
    }

    /// The per-channel chains and the weighted channel sum of
    /// `ebur128_calc_gating_block` (ebur128.c:391-443), without the output.
    ///
    /// Per channel one sequential FMA chain in ring-slot order. The wrapped
    /// branch (`[0, p)` then `[N - (fpb - p), N)`) and a chronological window that
    /// starts at slot 0 begin with the chain over `[0, p)`, which is identical for
    /// every window in the same ring cycle: it comes from the prefix cache and only
    /// the remainder is evaluated here, starting from the cached accumulators.
    fn window_sum(&mut self, frames_per_block: usize, ch: usize) -> f64 {
        let p = self.audio_data_index / ch;
        let mut tmp = std::mem::take(&mut self.tmp_acc);
        if p == 0
            && frames_per_block == self.audio_data_frames
            && self.pfx_q == self.audio_data_frames
        {
            // [0, 0) then [0, N): the whole ring from slot 0, which the prefix
            // cache already holds (still valid: no slot was written since)
            tmp.copy_from_slice(&self.pfx_acc);
        } else if self.audio_data_index < frames_per_block * ch {
            // window wraps around the ring end
            self.extend_prefix(p);
            tmp.copy_from_slice(&self.pfx_acc);
            let start = self
                .audio_data_frames
                .wrapping_sub(frames_per_block - self.audio_data_index / ch);
            kernels::accumulate_squares(
                self.simd,
                &self.audio_data,
                ch,
                &self.sum_plan,
                start,
                self.audio_data_frames,
                &mut tmp,
            );
        } else if p == frames_per_block {
            // chronological window starting at slot 0: exactly the prefix chain
            self.extend_prefix(p);
            tmp.copy_from_slice(&self.pfx_acc);
        } else {
            tmp.iter_mut().for_each(|x| *x = 0.0);
            kernels::accumulate_squares(
                self.simd,
                &self.audio_data,
                ch,
                &self.sum_plan,
                p - frames_per_block,
                p,
                &mut tmp,
            );
        }
        let sum = self.weighted_sum(&tmp, frames_per_block);
        self.tmp_acc = tmp;
        sum
    }

    /// The tail of `ebur128_calc_gating_block` (ebur128.c:425-442): channel
    /// weights, sum in channel order, division by the block length.
    fn weighted_sum(&self, tmp: &[f64], frames_per_block: usize) -> f64 {
        let ch = self.channels as usize;
        let mut sum = 0.0_f64;
        for c in 0..ch {
            if self.channel_map[c] == FF_EBUR128_UNUSED {
                continue;
            }
            let mut channel_sum = tmp[c];
            let m = self.channel_map[c];
            if m == FF_EBUR128_MP110
                || m == FF_EBUR128_MM110
                || m == FF_EBUR128_MP060
                || m == FF_EBUR128_MM060
                || m == FF_EBUR128_MP090
                || m == FF_EBUR128_MM090
            {
                channel_sum *= 1.41;
            } else if m == FF_EBUR128_DUAL_MONO {
                channel_sum *= 2.0;
            }
            sum += channel_sum;
        }
        sum /= frames_per_block as f64;
        sum
    }

    /// `ebur128_energy_in_interval` (ebur128.c:577-585).
    fn energy_in_interval(&mut self, interval_frames: usize, out: &mut f64) -> i32 {
        if interval_frames > self.audio_data_frames {
            return AVERROR_EINVAL;
        }
        self.calc_gating_block(interval_frames, Some(out));
        0
    }

    /// `ebur128_energy_shortterm` (ebur128.c:587-592).
    fn energy_shortterm(&mut self, out: &mut f64) -> i32 {
        self.energy_in_interval(self.samples_in_100ms * 30, out)
    }

    /// `ff_ebur128_add_frames_double` = `ebur128_add_frames_planar_double`
    /// (ebur128.c:459-513) with the interleaved wrapper (ebur128.c:515-523).
    /// `src` holds `frames * channels` interleaved samples.
    pub fn add_frames(&mut self, src: &[f64], frames: usize) {
        let ch = self.channels as usize;
        assert!(src.len() >= frames * ch);
        let stride = ch;
        let mut frames = frames;
        let mut src_index = 0usize;
        while frames > 0 {
            if frames >= self.needed_frames {
                let needed = self.needed_frames;
                self.filter(src, src_index, needed, stride);
                src_index += needed * stride;
                frames -= needed;
                self.audio_data_index += needed * ch;
                // calculate the new gating block
                if (self.mode & MODE_I) == MODE_I {
                    self.calc_gating_block(self.samples_in_100ms * 4, None);
                }
                if (self.mode & MODE_LRA) == MODE_LRA {
                    self.short_term_frame_counter += needed;
                    if self.short_term_frame_counter == self.samples_in_100ms * 30 {
                        // If the interval does not fit the ring (impossible for
                        // window >= 3000) the C code skips the histogram update.
                        let mut st_energy = 0.0_f64;
                        if self.dq.is_on() {
                            self.defer_hist_add();
                        } else if self.energy_shortterm(&mut st_energy) == 0
                            && st_energy >= self.tables.boundaries[0]
                        {
                            let idx = find_histogram_index(self.tables, st_energy);
                            self.short_term_block_energy_histogram[idx] =
                                self.short_term_block_energy_histogram[idx].wrapping_add(1);
                        }
                        self.short_term_frame_counter = self.samples_in_100ms * 20;
                    }
                }
                // 100ms are needed for all blocks besides the first one
                self.needed_frames = self.samples_in_100ms;
                // reset audio_data_index when buffer full
                if self.audio_data_index == self.audio_data_frames * ch {
                    self.audio_data_index = 0;
                }
            } else {
                self.filter(src, src_index, frames, stride);
                self.audio_data_index += frames * ch;
                if (self.mode & MODE_LRA) == MODE_LRA {
                    self.short_term_frame_counter += frames;
                }
                self.needed_frames -= frames;
                frames = 0;
            }
        }
    }

    /// `ff_ebur128_loudness_global` (ebur128.c:569-572).
    pub fn loudness_global(&mut self, out: &mut f64) -> i32 {
        gated_loudness(&[&*self], out)
    }

    /// `ff_ebur128_relative_threshold` (ebur128.c:550-567).
    pub fn relative_threshold(&mut self, out: &mut f64) -> i32 {
        if (self.mode & MODE_I) != MODE_I {
            return AVERROR_EINVAL;
        }
        let mut relative_threshold = 0.0;
        if calc_relative_threshold(&[&*self], &mut relative_threshold) == 0 {
            *out = -70.0;
            return 0;
        }
        *out = energy_to_loudness(relative_threshold);
        0
    }

    /// `ff_ebur128_loudness_shortterm` (ebur128.c:594-606).
    pub fn loudness_shortterm(&mut self, out: &mut f64) -> i32 {
        let mut energy = 0.0_f64;
        let error = self.energy_shortterm(&mut energy);
        if error != 0 {
            return error;
        } else if energy <= 0.0 {
            *out = f64::NEG_INFINITY;
            return 0;
        }
        *out = energy_to_loudness(energy);
        0
    }

    /// `ff_ebur128_loudness_range` (ebur128.c:708-711).
    pub fn loudness_range(&mut self, out: &mut f64) -> i32 {
        // reads the short-term histogram: pending updates first
        self.flush_deferred();
        loudness_range_multiple(&[Some(&*self)], out)
    }

    /// `ff_ebur128_sample_peak` (ebur128.c:713-724).
    pub fn sample_peak(&mut self, channel_number: u32, out: &mut f64) -> i32 {
        if (self.mode & MODE_SAMPLE_PEAK) != MODE_SAMPLE_PEAK {
            return AVERROR_EINVAL;
        } else if channel_number >= self.channels {
            return AVERROR_EINVAL;
        }
        *out = self.sample_peak[channel_number as usize];
        0
    }

    /// The maximum window duration in ms (`st->d->window`).
    pub fn window_ms(&self) -> u64 {
        self.window
    }

    /// `st->samplerate`.
    pub fn samplerate(&self) -> u64 {
        self.samplerate
    }
}

/// Filter state index `ci` of a channel type (`None` for `UNUSED`).
fn filter_state_index(map: i32) -> Option<usize> {
    let mut ci = map - 1;
    if ci < 0 {
        return None;
    } else if ci == FF_EBUR128_DUAL_MONO - 1 {
        ci = 0;
    }
    Some(ci as usize)
}

/// `v = fabs(v) < DBL_MIN ? 0.0 : v` (ebur128.c:360-363); NaN is kept.
#[inline]
fn flush(v: f64) -> f64 {
    if v.abs() < f64::MIN_POSITIVE { 0.0 } else { v }
}

/// `ebur128_init_channel_map` (ebur128.c:156-202).
fn init_channel_map(channels: usize) -> Vec<i32> {
    use super::channel::*;
    let mut map = vec![0_i32; channels];
    if channels == 4 {
        map[0] = LEFT;
        map[1] = RIGHT;
        map[2] = LEFT_SURROUND;
        map[3] = RIGHT_SURROUND;
    } else if channels == 5 {
        map[0] = LEFT;
        map[1] = RIGHT;
        map[2] = CENTER;
        map[3] = LEFT_SURROUND;
        map[4] = RIGHT_SURROUND;
    } else {
        for (i, m) in map.iter_mut().enumerate() {
            *m = match i {
                0 => LEFT,
                1 => RIGHT,
                2 => CENTER,
                3 => UNUSED,
                4 => LEFT_SURROUND,
                5 => RIGHT_SURROUND,
                _ => UNUSED,
            };
        }
    }
    map
}

/// `ebur128_calc_relative_threshold` (ebur128.c:525-548). Returns the (C `int`,
/// wrapping) count of blocks above the absolute threshold.
fn calc_relative_threshold(sts: &[&Ebur128], relative_threshold: &mut f64) -> i32 {
    let mut above_thresh_counter: i32 = 0;
    *relative_threshold = 0.0;
    for st in sts {
        let t = st.tables;
        for j in 0..1000 {
            let h = st.block_energy_histogram[j];
            // no FMA: products are rounded first, then summed sequentially
            *relative_threshold += (h as f64) * t.energies[j];
            // `int += unsigned long`: wraps in 32 bits
            above_thresh_counter = above_thresh_counter.wrapping_add(h as i32);
        }
    }
    if above_thresh_counter != 0 {
        *relative_threshold /= above_thresh_counter as f64;
        *relative_threshold *= f64::from_bits(RELATIVE_GATE_FACTOR_BITS);
    }
    above_thresh_counter
}

/// `ebur128_gated_loudness` (ebur128.c:550-596 area, "ebur128_gated_loudness").
fn gated_loudness(sts: &[&Ebur128], out: &mut f64) -> i32 {
    for st in sts {
        if (st.mode & MODE_I) != MODE_I {
            return AVERROR_EINVAL;
        }
    }
    let mut relative_threshold = 0.0;
    if calc_relative_threshold(sts, &mut relative_threshold) == 0 {
        *out = f64::NEG_INFINITY;
        return 0;
    }
    let t = sts[0].tables;
    let mut gated_loudness = 0.0_f64;
    let mut above_thresh_counter: u64 = 0;
    let start_index = if relative_threshold < t.boundaries[0] {
        0
    } else {
        let mut s = find_histogram_index(t, relative_threshold);
        if relative_threshold > t.energies[s] {
            s += 1;
        }
        s
    };
    for st in sts {
        for j in start_index..1000 {
            let h = st.block_energy_histogram[j];
            // FMA: gated += hist * energy
            gated_loudness = (h as f64).madd(t.energies[j], gated_loudness);
            above_thresh_counter = above_thresh_counter.wrapping_add(h);
        }
    }
    if above_thresh_counter == 0 {
        *out = f64::NEG_INFINITY;
        return 0;
    }
    gated_loudness /= above_thresh_counter as f64;
    *out = energy_to_loudness(gated_loudness);
    0
}

/// `ff_ebur128_loudness_range_multiple` (ebur128.c:608-706), EBU TECH 3342.
/// `None` entries correspond to NULL states.
pub fn loudness_range_multiple(sts: &[Option<&Ebur128>], out: &mut f64) -> i32 {
    for st in sts.iter().flatten() {
        if (st.mode & MODE_LRA) != MODE_LRA {
            return AVERROR_EINVAL;
        }
    }
    let t = tables();
    let mut hist = [0_u64; 1000];
    let mut stl_size: u64 = 0;
    let mut stl_power = 0.0_f64;
    for st in sts.iter().flatten() {
        for j in 0..1000 {
            let h = st.short_term_block_energy_histogram[j];
            hist[j] = hist[j].wrapping_add(h);
            stl_size = stl_size.wrapping_add(h);
            // no FMA: rounded product, then sequential add
            stl_power += (h as f64) * t.energies[j];
        }
    }
    if stl_size == 0 {
        *out = 0.0;
        return 0;
    }

    stl_power /= stl_size as f64;
    let stl_integrated = f64::from_bits(MINUS_20DB_BITS) * stl_power;

    let index = if stl_integrated < t.boundaries[0] {
        0
    } else {
        let mut i = find_histogram_index(t, stl_integrated);
        if stl_integrated > t.energies[i] {
            i += 1;
        }
        i
    };
    stl_size = 0;
    for h in hist.iter().skip(index) {
        stl_size = stl_size.wrapping_add(*h);
    }
    if stl_size == 0 {
        *out = 0.0;
        return 0;
    }

    // FMA: (size_t)((stl_size - 1) * 0.1 + 0.5), likewise 0.95
    let n1 = (stl_size - 1) as f64;
    let percentile_low = n1.madd(0.1, 0.5) as usize;
    let percentile_high = n1.madd(0.95, 0.5) as usize;

    let mut cum: usize = 0;
    let mut j = index;
    while cum <= percentile_low {
        cum = cum.wrapping_add(hist[j] as usize);
        j += 1;
    }
    let l_en = t.energies[j - 1];
    while cum <= percentile_high {
        cum = cum.wrapping_add(hist[j] as usize);
        j += 1;
    }
    let h_en = t.energies[j - 1];
    *out = energy_to_loudness(h_en) - energy_to_loudness(l_en);
    0
}

impl Ebur128Api for Ebur128 {
    fn init(channels: u32, samplerate: u64, window_ms: u64, mode: i32) -> Option<Self> {
        Ebur128::new(channels, samplerate, window_ms, mode)
    }
    fn set_channel(&mut self, channel_number: u32, value: i32) -> i32 {
        Ebur128::set_channel(self, channel_number, value)
    }
    fn add_frames_double(&mut self, src: &[f64], frames: usize) {
        self.add_frames(src, frames)
    }
    fn loudness_global(&mut self, out: &mut f64) -> i32 {
        Ebur128::loudness_global(self, out)
    }
    fn loudness_shortterm(&mut self, out: &mut f64) -> i32 {
        Ebur128::loudness_shortterm(self, out)
    }
    fn loudness_range(&mut self, out: &mut f64) -> i32 {
        Ebur128::loudness_range(self, out)
    }
    fn relative_threshold(&mut self, out: &mut f64) -> i32 {
        Ebur128::relative_threshold(self, out)
    }
    fn sample_peak(&mut self, channel_number: u32, out: &mut f64) -> i32 {
        Ebur128::sample_peak(self, channel_number, out)
    }
    fn set_deferred(&mut self, on: bool) -> bool {
        Ebur128::set_deferred(self, on);
        on
    }
    fn queue_shortterm(&mut self) {
        Ebur128::queue_shortterm(self)
    }
    fn queue_range(&mut self) {
        Ebur128::queue_range(self)
    }
    fn pop_answer(&mut self) -> Option<Option<f64>> {
        Ebur128::pop_answer(self)
    }
    fn flush_deferred(&mut self) {
        Ebur128::flush_deferred(self)
    }
}

#[cfg(test)]
mod tests {
    use super::super::cref_impl::CRef;
    use super::*;
    use std::os::raw::c_ulong;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TOTAL: AtomicU64 = AtomicU64::new(0);
    thread_local! {
        static COMPARISONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    fn count() {
        COMPARISONS.with(|c| c.set(c.get() + 1));
        TOTAL.fetch_add(1, Ordering::Relaxed);
    }
    fn comparisons() -> u64 {
        COMPARISONS.with(|c| c.get())
    }
    thread_local! {
        /// Run the Rust side with the portable scalar kernels.
        static FORCE_SCALAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    fn with_scalar<T>(f: impl FnOnce() -> T) -> T {
        FORCE_SCALAR.with(|c| c.set(true));
        let t = f();
        FORCE_SCALAR.with(|c| c.set(false));
        t
    }

    macro_rules! require_oracle {
        () => {
            if !fastloud_cref::AVAILABLE {
                eprintln!("fastloud_cref oracle not available: skipping");
                return;
            }
        };
    }

    // ---- deterministic PRNG ----------------------------------------------------

    struct Rng(u64);
    impl Rng {
        fn new(seed: u64) -> Self {
            Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
        }
        fn next_u64(&mut self) -> u64 {
            // xorshift64*
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        /// uniform in [-1, 1)
        fn unit(&mut self) -> f64 {
            ((self.next_u64() >> 11) as f64) / ((1u64 << 52) as f64) - 1.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next_u64() % n
        }
    }

    // ---- signal generation -----------------------------------------------------

    #[derive(Clone, Copy, Debug)]
    enum Sig {
        Noise(f64),
        Sine(f64, f64), // frequency, amplitude
        Silence,
        Denormal,     // values around 1e-310 (denormal range)
        Tiny,         // normal but ~1e-300: squares underflow
        BurstSilence, // noise burst, then digital silence (state decays through denormals)
        Loud,         // |x| up to 1000 (clipped range)
        Square,       // full-scale +-1.2 square wave
        Dc(f64),
        Program,  // piecewise random levels incl. silence (gating, LRA)
        Impulses, // sparse full-scale impulses
    }

    struct SigGen {
        sig: Sig,
        rng: Rng,
        rate: f64,
        n: u64,
        level: f64,
        seg_left: u64,
    }

    impl SigGen {
        fn new(sig: Sig, rate: u64, seed: u64) -> Self {
            SigGen {
                sig,
                rng: Rng::new(seed),
                rate: rate as f64,
                n: 0,
                level: 0.0,
                seg_left: 0,
            }
        }

        fn fill(&mut self, out: &mut Vec<f64>, frames: usize, ch: usize) {
            out.clear();
            out.reserve(frames * ch);
            for _ in 0..frames {
                let n = self.n;
                self.n += 1;
                if let Sig::Program = self.sig {
                    if self.seg_left == 0 {
                        self.seg_left =
                            (self.rate * (0.3 + 3.0 * (self.rng.unit() * 0.5 + 0.5))) as u64 + 1;
                        let r = self.rng.below(10);
                        self.level = if r == 0 {
                            0.0
                        } else {
                            // -75 .. -3 dBFS
                            10f64.powf((-75.0 + 72.0 * (self.rng.unit() * 0.5 + 0.5)) / 20.0)
                        };
                    }
                    self.seg_left -= 1;
                }
                for c in 0..ch {
                    let x = match self.sig {
                        Sig::Noise(a) => a * self.rng.unit(),
                        Sig::Sine(f, a) => {
                            a * (2.0 * std::f64::consts::PI * f * n as f64 / self.rate
                                + 0.37 * c as f64)
                                .sin()
                        }
                        Sig::Silence => 0.0,
                        Sig::Denormal => {
                            let m = 1e-310 * (0.1 + 0.9 * (self.rng.unit() * 0.5 + 0.5));
                            if self.rng.below(2) == 0 { m } else { -m }
                        }
                        Sig::Tiny => 1e-300 * self.rng.unit(),
                        Sig::BurstSilence => {
                            if n < (self.rate * 0.15) as u64 {
                                0.9 * self.rng.unit()
                            } else {
                                0.0
                            }
                        }
                        Sig::Loud => 1000.0 * self.rng.unit(),
                        Sig::Square => {
                            let period = (self.rate / 997.0).max(2.0);
                            if ((n as f64 / period * 2.0) as u64) % 2 == 0 {
                                1.2
                            } else {
                                -1.2
                            }
                        }
                        Sig::Dc(a) => a,
                        Sig::Program => {
                            // slightly different level per channel
                            self.level * (1.0 - 0.15 * c as f64) * self.rng.unit()
                        }
                        Sig::Impulses => {
                            if self.rng.below(5000) == 0 {
                                1.0
                            } else if self.rng.below(7) == 0 {
                                -0.5
                            } else {
                                0.0
                            }
                        }
                    };
                    out.push(x);
                }
            }
        }
    }

    // ---- chunking --------------------------------------------------------------

    #[derive(Clone, Debug)]
    enum Chunks {
        Fixed(usize),
        /// random sizes in [0, max] (0 included: a no-op add_frames call)
        Random(usize, u64),
        /// the first call has `first` frames, then fixed `rest`
        FirstThen(usize, usize),
    }

    impl Chunks {
        fn sizes(&self, total: usize) -> Vec<usize> {
            let mut v = Vec::new();
            let mut left = total;
            match *self {
                Chunks::Fixed(n) => {
                    while left > 0 {
                        let c = n.min(left);
                        v.push(c);
                        left -= c;
                    }
                }
                Chunks::Random(max, seed) => {
                    let mut r = Rng::new(seed);
                    while left > 0 {
                        let c = (r.below(max as u64 + 1) as usize).min(left);
                        v.push(c);
                        left -= c;
                    }
                }
                Chunks::FirstThen(first, rest) => {
                    let c = first.min(left);
                    v.push(c);
                    left -= c;
                    while left > 0 {
                        let c = rest.min(left);
                        v.push(c);
                        left -= c;
                    }
                }
            }
            v
        }
    }

    // ---- the differential harness ---------------------------------------------

    struct Case {
        name: String,
        ch: u32,
        rate: u64,
        window: u64,
        mode: i32,
        /// extra `set_channel` calls applied to both (value must be legal for ci < 5)
        set_channels: Vec<(u32, i32)>,
        /// `set_channel` calls applied (to both) before add_frames call number `k`
        mid_sets: Vec<(usize, u32, i32)>,
    }

    impl Case {
        fn new(ch: u32, rate: u64) -> Self {
            Case {
                name: format!("ch{ch}@{rate}"),
                ch,
                rate,
                window: 0,
                mode: super::super::mode::I
                    | super::super::mode::S
                    | super::super::mode::LRA
                    | super::super::mode::SAMPLE_PEAK,
                set_channels: vec![],
                mid_sets: vec![],
            }
        }
        fn dual_mono(mut self) -> Self {
            self.name.push_str("+dualmono");
            self.set_channels
                .push((0, super::super::channel::DUAL_MONO));
            self
        }
    }

    const SENTINEL: u64 = 0xDEAD_BEEF_0BAD_F00D;

    fn cmp_getter(
        what: &str,
        ctx: &str,
        r: &mut Ebur128,
        c: &mut CRef,
        f: impl Fn(&mut dyn GetterObj, &mut f64) -> i32,
    ) {
        let mut ro = f64::from_bits(SENTINEL);
        let mut co = f64::from_bits(SENTINEL);
        let rs = f(r, &mut ro);
        let cs = f(c, &mut co);
        assert_eq!(rs, cs, "{what}: status differs ({ctx})");
        assert_eq!(
            ro.to_bits(),
            co.to_bits(),
            "{what}: rust {ro:e} ({:#018x}) != C {co:e} ({:#018x}) ({ctx})",
            ro.to_bits(),
            co.to_bits()
        );
        count();
    }

    /// Lets one closure drive both implementations.
    trait GetterObj {
        fn g_global(&mut self, o: &mut f64) -> i32;
        fn g_short(&mut self, o: &mut f64) -> i32;
        fn g_range(&mut self, o: &mut f64) -> i32;
        fn g_rel(&mut self, o: &mut f64) -> i32;
        fn g_peak(&mut self, ch: u32, o: &mut f64) -> i32;
    }
    impl<T: Ebur128Api> GetterObj for T {
        fn g_global(&mut self, o: &mut f64) -> i32 {
            self.loudness_global(o)
        }
        fn g_short(&mut self, o: &mut f64) -> i32 {
            self.loudness_shortterm(o)
        }
        fn g_range(&mut self, o: &mut f64) -> i32 {
            self.loudness_range(o)
        }
        fn g_rel(&mut self, o: &mut f64) -> i32 {
            self.relative_threshold(o)
        }
        fn g_peak(&mut self, ch: u32, o: &mut f64) -> i32 {
            self.sample_peak(ch, o)
        }
    }

    // ---- white-box comparison of the C internal state --------------------------
    //
    // `struct FFEBUR128StateInternal` layout of the reference object (offsets
    // read from the arm64 disassembly of ebur128.o): audio_data 0x00,
    // audio_data_frames 0x08, audio_data_index 0x10, needed_frames 0x18,
    // channel_map 0x20, samples_in_100ms 0x28, b[5] 0x30, a[5] 0x58, v[5][5]
    // 0x80, block_energy_histogram 0x148, short_term_block_energy_histogram
    // 0x150, short_term_frame_counter 0x158, sample_peak 0x160, window 0x168.
    // `unsigned long` has 32 bits on Windows; the offsets are the same there,
    // because each such field is followed by padding.
    // This sees things the public getters cannot (e.g. the denormal flush of
    // the filter state, the raw K-filtered ring buffer).

    unsafe fn c_field<T: Copy>(c: &mut CRef, off: usize) -> T {
        unsafe {
            let st = c.0.as_ptr() as *const u8;
            let d = *(st.add(16) as *const *const u8);
            *(d.add(off) as *const T)
        }
    }

    fn c_slice<'a, T>(c: &mut CRef, off: usize, n: usize) -> &'a [T] {
        unsafe {
            let p: *const T = c_field(c, off);
            std::slice::from_raw_parts(p, n)
        }
    }

    /// The cached prefix chain must equal the literal per-channel chain over the
    /// current ring contents.
    fn check_prefix_cache(r: &Ebur128) {
        let ch = r.channels as usize;
        for c in 0..ch {
            if r.channel_map[c] == FF_EBUR128_UNUSED {
                continue;
            }
            let mut acc = 0.0_f64;
            for i in 0..r.pfx_q {
                let s = r.audio_data[i * ch + c];
                acc = s.madd(s, acc);
            }
            assert_eq!(
                acc.to_bits(),
                r.pfx_acc[c].to_bits(),
                "prefix cache ch {c} q {}",
                r.pfx_q
            );
        }
    }

    /// `full` also compares the whole ring buffer (expensive).
    fn compare_internals(r: &Ebur128, c: &mut CRef, ctx: &str, full: bool) {
        let ch = r.channels as usize;
        unsafe {
            assert_eq!(
                c_field::<usize>(c, 0x08),
                r.audio_data_frames,
                "audio_data_frames ({ctx})"
            );
            assert_eq!(
                c_field::<usize>(c, 0x10),
                r.audio_data_index,
                "audio_data_index ({ctx})"
            );
            assert_eq!(
                c_field::<c_ulong>(c, 0x18),
                r.needed_frames as c_ulong,
                "needed_frames ({ctx})"
            );
            assert_eq!(
                c_field::<c_ulong>(c, 0x28),
                r.samples_in_100ms as c_ulong,
                "samples_in_100ms ({ctx})"
            );
            assert_eq!(
                c_field::<usize>(c, 0x158),
                r.short_term_frame_counter,
                "short_term_frame_counter ({ctx})"
            );
            assert_eq!(
                c_field::<c_ulong>(c, 0x168),
                r.window as c_ulong,
                "window ({ctx})"
            );
            for k in 0..5 {
                assert_eq!(
                    c_field::<f64>(c, 0x30 + 8 * k).to_bits(),
                    r.b[k].to_bits(),
                    "b[{k}] ({ctx})"
                );
                assert_eq!(
                    c_field::<f64>(c, 0x58 + 8 * k).to_bits(),
                    r.a[k].to_bits(),
                    "a[{k}] ({ctx})"
                );
            }
            for i in 0..5 {
                for j in 0..5 {
                    let cv = c_field::<f64>(c, 0x80 + 8 * (5 * i + j));
                    assert_eq!(cv.to_bits(), r.v[i][j].to_bits(), "v[{i}][{j}] ({ctx})");
                }
            }
            assert_eq!(
                c_slice::<i32>(c, 0x20, ch),
                &r.channel_map[..],
                "channel_map ({ctx})"
            );
            assert_eq!(
                c_slice::<c_ulong>(c, 0x148, 1000),
                r.block_energy_histogram.map(|n| n as c_ulong),
                "block histogram ({ctx})"
            );
            assert_eq!(
                c_slice::<c_ulong>(c, 0x150, 1000),
                r.short_term_block_energy_histogram.map(|n| n as c_ulong),
                "short-term histogram ({ctx})"
            );
            let cp = c_slice::<f64>(c, 0x160, ch);
            for k in 0..ch {
                assert_eq!(
                    cp[k].to_bits(),
                    r.sample_peak[k].to_bits(),
                    "sample_peak[{k}] ({ctx})"
                );
            }
            if full || r.audio_data_frames * ch <= 200_000 {
                check_prefix_cache(r);
            }
            if full {
                let ca = c_slice::<f64>(c, 0x00, r.audio_data_frames * ch);
                for (i, (x, y)) in ca.iter().zip(r.audio_data.iter()).enumerate() {
                    assert_eq!(x.to_bits(), y.to_bits(), "audio_data[{i}] ({ctx})");
                }
            }
        }
        count();
    }

    /// Compare every getter of both implementations, bitwise (status + value).
    fn compare_all(r: &mut Ebur128, c: &mut CRef, ch: u32, ctx: &str) {
        cmp_getter("global", ctx, r, c, |o, v| o.g_global(v));
        cmp_getter("shortterm", ctx, r, c, |o, v| o.g_short(v));
        cmp_getter("range", ctx, r, c, |o, v| o.g_range(v));
        cmp_getter("relative_threshold", ctx, r, c, |o, v| o.g_rel(v));
        // one past the last channel exercises the error status
        for k in 0..=ch {
            cmp_getter("sample_peak", ctx, r, c, |o, v| o.g_peak(k, v));
        }
    }

    /// Run one case. Returns the number of add_frames calls.
    fn run_case(case: &Case, sig: Sig, seed: u64, total_frames: usize, chunks: &Chunks) -> usize {
        let ch = case.ch as usize;
        let mut r = Ebur128::init(case.ch, case.rate, case.window, case.mode)
            .unwrap_or_else(|| panic!("rust init failed: {}", case.name));
        let mut c = CRef::init(case.ch, case.rate, case.window, case.mode)
            .unwrap_or_else(|| panic!("C init failed: {}", case.name));
        for &(n, v) in &case.set_channels {
            assert_eq!(
                Ebur128Api::set_channel(&mut r, n, v),
                Ebur128Api::set_channel(&mut c, n, v),
                "set_channel status"
            );
        }
        r.simd = !FORCE_SCALAR.with(|f| f.get());
        compare_internals(&r, &mut c, &format!("{} init", case.name), true);
        let mut sg = SigGen::new(sig, case.rate, seed);
        let mut buf = Vec::new();
        let sizes = chunks.sizes(total_frames);
        let mut fed = 0usize;
        for (k, &n) in sizes.iter().enumerate() {
            for &(at, chn, val) in &case.mid_sets {
                if at == k {
                    assert_eq!(
                        Ebur128Api::set_channel(&mut r, chn, val),
                        Ebur128Api::set_channel(&mut c, chn, val),
                        "mid set_channel status"
                    );
                }
            }
            sg.fill(&mut buf, n, ch);
            r.add_frames_double(&buf, n);
            c.add_frames_double(&buf, n);
            fed += n;
            let ctx = format!(
                "{} {:?} {:?} call {k} fed {fed} chunk {n}",
                case.name, sig, chunks
            );
            compare_all(&mut r, &mut c, case.ch, &ctx);
            compare_internals(&r, &mut c, &ctx, false);
        }
        compare_internals(&r, &mut c, &format!("{} final", case.name), true);
        sizes.len()
    }

    fn secs(rate: u64, s: f64) -> usize {
        (rate as f64 * s) as usize
    }

    fn report(name: &str, start: std::time::Instant, before: u64) {
        eprintln!(
            "{name}: {} comparisons bit-identical, {:.1}s",
            comparisons() - before,
            start.elapsed().as_secs_f64()
        );
    }

    // ---- constants and tables --------------------------------------------------

    #[test]
    fn folded_constants_match_local_libm() {
        // Informational sanity check: the literals folded by clang equal what
        // this machine's libm computes.
        assert_eq!(
            f64::from_bits(VH_BITS).to_bits(),
            libm::pow(10.0, 3.999843853973347 / 20.0).to_bits()
        );
        assert_eq!(
            f64::from_bits(VB_BITS).to_bits(),
            libm::pow(f64::from_bits(VH_BITS), 0.4996667741545416).to_bits()
        );
        assert_eq!(
            f64::from_bits(BOUNDARY0_BITS).to_bits(),
            libm::pow(10.0, (-70.0 + 0.691) / 10.0).to_bits()
        );
        assert_eq!(
            f64::from_bits(RELATIVE_GATE_FACTOR_BITS).to_bits(),
            libm::pow(10.0, -10.0 / 10.0).to_bits()
        );
        assert_eq!(
            f64::from_bits(MINUS_20DB_BITS).to_bits(),
            libm::pow(10.0, -20.0 / 10.0).to_bits()
        );
        // PI*f0 literal in the object: 0x40b4a4141dbaf1ba
        assert_eq!(
            (std::f64::consts::PI * 1681.974450955533).to_bits(),
            0x40b4_a414_1dba_f1ba
        );
        assert_eq!(
            (std::f64::consts::PI * 38.13547087602444).to_bits(),
            0x405d_f397_63fa_798b
        );
    }

    // `tan` decides the last bits, so the literals hold for Apple's libm only;
    // elsewhere the differential tests below compare with the local ebur128.o.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn coefficients_match_documented_reference() {
        // docs/loudnorm-algorithm.md 2.2 (values computed by the reference ebur128.o)
        let (b, a) = init_filter_coefficients(48000);
        let want_b = [
            f64::from_bits(0x3ff88fdf15b33df8),
            f64::from_bits(0xc0170c3b8c5ab1a6),
            f64::from_bits(0x40203bdba24c3a28),
            f64::from_bits(0xc0145a9af9d411a6),
            f64::from_bits(0x3ff32c9df0a5fdf9),
        ];
        let want_a = [
            1.0,
            f64::from_bits(0xc00d721661272cde),
            f64::from_bits(0x4014592263b53b9d),
            f64::from_bits(0xc0090d682c6af982),
            f64::from_bits(0x3fe734e94558fdaa),
        ];
        assert_eq!(b.map(f64::to_bits), want_b.map(f64::to_bits));
        assert_eq!(a.map(f64::to_bits), want_a.map(f64::to_bits));
        let (b, a) = init_filter_coefficients(192000);
        let want_b = [
            f64::from_bits(0x3ff927d7b96b2bd5),
            f64::from_bits(0xc018c456d496088c),
            f64::from_bits(0x40224a1e97e9b5a5),
            f64::from_bits(0xc018034d9b4fe8c6),
            f64::from_bits(0x3ff7a5c546deec49),
        ];
        let want_a = [
            1.0,
            f64::from_bits(0xc00f5b90a1430e58),
            f64::from_bits(0x40170c88791139ca),
            f64::from_bits(0xc00e1f6c20c94bb8),
            f64::from_bits(0x3fed87af4216e6f9),
        ];
        assert_eq!(b.map(f64::to_bits), want_b.map(f64::to_bits));
        assert_eq!(a.map(f64::to_bits), want_a.map(f64::to_bits));
    }

    // ---- differential tests ----------------------------------------------------

    const RATES: [u64; 7] = [8000, 22050, 32000, 44100, 48000, 96000, 192000];

    /// All sample rates for one channel configuration, a rotating mix of
    /// signals and chunkings, ~7.5 s each (crosses the first 3 s window, the
    /// first short-term histogram entries and two ring wraps at 3 s).
    fn matrix(case_for: impl Fn(u64) -> Case, sigs: &[Sig], seed: u64) {
        require_oracle!();
        let t0 = std::time::Instant::now();
        let before = comparisons();
        for (ri, &rate) in RATES.iter().enumerate() {
            let case = case_for(rate);
            for (si, &sig) in sigs.iter().enumerate() {
                let s100 = (rate / 10) as usize;
                let chunks = match (ri + si) % 4 {
                    0 => Chunks::Random(2 * s100, seed + si as u64),
                    1 => Chunks::Fixed(s100),
                    2 => Chunks::FirstThen(secs(rate, 3.0), s100),
                    _ => Chunks::Random(3000, seed + 77 + si as u64),
                };
                // short random chunks are costly at high rates (every call
                // re-evaluates the 3 s window): keep those runs shorter
                let total = match chunks {
                    Chunks::Random(max, _) if max < s100 => secs(rate, 3.4).min(400_000),
                    _ => secs(rate, 7.5),
                };
                run_case(&case, sig, seed ^ (rate << 8) ^ si as u64, total, &chunks);
            }
        }
        report("matrix", t0, before);
    }

    const MIX: [Sig; 4] = [
        Sig::Program,
        Sig::Noise(0.2),
        Sig::Sine(1000.0, 0.3),
        Sig::Loud,
    ];

    #[test]
    fn matrix_ch1() {
        matrix(|r| Case::new(1, r), &MIX, 101);
    }
    #[test]
    fn matrix_ch1_dual_mono() {
        matrix(|r| Case::new(1, r).dual_mono(), &MIX, 102);
    }
    #[test]
    fn matrix_ch2() {
        matrix(|r| Case::new(2, r), &MIX, 103);
    }
    #[test]
    fn matrix_ch3() {
        matrix(|r| Case::new(3, r), &MIX, 104);
    }
    #[test]
    fn matrix_ch4() {
        matrix(|r| Case::new(4, r), &MIX, 105);
    }
    #[test]
    fn matrix_ch5() {
        matrix(|r| Case::new(5, r), &MIX, 106);
    }
    #[test]
    fn matrix_ch6_5_1() {
        matrix(|r| Case::new(6, r), &MIX, 107);
    }
    #[test]
    fn matrix_ch7() {
        matrix(|r| Case::new(7, r), &MIX, 108);
    }
    #[test]
    fn matrix_ch8() {
        matrix(|r| Case::new(8, r), &MIX, 109);
    }

    /// Every signal type on a few configurations, at 48 kHz and 8 kHz.
    #[test]
    fn signal_types() {
        require_oracle!();
        let t0 = std::time::Instant::now();
        let before = comparisons();
        let sigs = [
            Sig::Noise(1e-6),
            Sig::Noise(1e-3),
            Sig::Noise(0.05),
            Sig::Noise(1.0),
            Sig::Sine(50.0, 0.5),
            Sig::Sine(997.0, 1.0),
            Sig::Sine(7000.0, 0.01),
            Sig::Silence,
            Sig::Denormal,
            Sig::Tiny,
            Sig::BurstSilence,
            Sig::Loud,
            Sig::Square,
            Sig::Dc(0.5),
            Sig::Dc(-1e-9),
            Sig::Program,
            Sig::Impulses,
        ];
        for (k, &sig) in sigs.iter().enumerate() {
            for &(ch, rate) in &[
                (1u32, 8000u64),
                (2, 48000),
                (6, 8000),
                (6, 44100),
                (8, 8000),
            ] {
                let case = Case::new(ch, rate);
                let s100 = (rate / 10) as usize;
                let chunks = if k % 2 == 0 {
                    Chunks::Fixed(s100)
                } else {
                    Chunks::Random(s100 * 2, k as u64)
                };
                let total = if rate == 8000 {
                    secs(rate, 9.0)
                } else {
                    secs(rate, 4.5)
                };
                run_case(&case, sig, 1000 + k as u64, total, &chunks);
            }
        }
        report("signal_types", t0, before);
    }

    /// Denormal filter states: a burst followed by long silence at 8 kHz makes
    /// the state decay through the denormal range; the flush at every
    /// add_frames call boundary must behave exactly like C for any chunking.
    #[test]
    fn denormal_state_flush() {
        require_oracle!();
        let t0 = std::time::Instant::now();
        let before = comparisons();
        for &(ch, rate) in &[(1u32, 8000u64), (2, 8000), (5, 8000), (2, 22050)] {
            for chunks in [
                Chunks::Fixed(1),
                Chunks::Fixed(7),
                Chunks::Fixed(13),
                Chunks::Fixed(160),
                Chunks::Fixed(1000),
                Chunks::Random(50, 5),
                Chunks::Random(5000, 6),
            ] {
                let tiny = matches!(
                    chunks,
                    Chunks::Fixed(1) | Chunks::Fixed(7) | Chunks::Fixed(13) | Chunks::Random(50, _)
                );
                if tiny && (ch > 2 || rate != 8000) {
                    continue; // every call evaluates the whole window: keep the cost down
                }
                let case = Case::new(ch, rate);
                let total = match chunks {
                    Chunks::Fixed(1) => secs(rate, 3.3),
                    Chunks::Fixed(7) | Chunks::Fixed(13) | Chunks::Random(50, _) => secs(rate, 6.0),
                    _ => secs(rate, 8.0),
                };
                let total = if rate > 8000 {
                    total.min(secs(rate, 6.0))
                } else {
                    total
                };
                run_case(&case, Sig::BurstSilence, 4242, total, &chunks);
            }
        }
        // noise burst, long denormal input, silence again
        for &rate in &[8000u64, 48000] {
            let case = Case::new(2, rate);
            run_case(
                &case,
                Sig::Denormal,
                99,
                secs(rate, 5.0),
                &Chunks::Random(1000, 3),
            );
        }
        report("denormal_state_flush", t0, before);
    }

    /// Chunk sizes 1, 7, 1536, 19200, 576000 and random (incl. 0), on 2 ch.
    #[test]
    fn chunk_sizes() {
        require_oracle!();
        let t0 = std::time::Instant::now();
        let before = comparisons();
        // tiny chunks only at 8 kHz (cost per call ~ window size)
        for chunks in [Chunks::Fixed(1), Chunks::Fixed(7)] {
            let case = Case::new(2, 8000);
            let case6 = Case::new(6, 8000);
            run_case(&case, Sig::Program, 7, secs(8000, 3.6), &chunks);
            run_case(&case6, Sig::Noise(0.1), 8, secs(8000, 3.6), &chunks);
        }
        let case = Case::new(2, 48000);
        for chunks in [
            Chunks::Fixed(1536),
            Chunks::Fixed(19200),
            Chunks::Fixed(4800),
            Chunks::Fixed(76800),
            Chunks::Fixed(576_000),
            Chunks::FirstThen(576_000, 19200),
            Chunks::FirstThen(100_000, 4801),
            Chunks::Random(40_000, 11),
            Chunks::Random(1_000_000, 12),
        ] {
            run_case(&case, Sig::Program, 21, secs(48000, 16.0), &chunks);
        }
        // 576000 frames in one call at the 192 kHz window size
        let case = Case::new(6, 192000);
        run_case(
            &case,
            Sig::Noise(0.1),
            22,
            576_000 * 2 + 12345,
            &Chunks::Fixed(576_000),
        );
        report("chunk_sizes", t0, before);
    }

    /// set_channel statuses and custom channel maps; modes and windows; odd rates.
    #[test]
    fn set_channel_modes_windows_rates() {
        require_oracle!();
        use super::super::channel as chn;
        use super::super::mode as md;
        let t0 = std::time::Instant::now();
        let before = comparisons();

        // statuses of set_channel (incl. invalid arguments)
        for ch in [1u32, 2, 6] {
            let mut r =
                Ebur128::init(ch, 48000, 0, md::I | md::S | md::LRA | md::SAMPLE_PEAK).unwrap();
            let mut c =
                CRef::init(ch, 48000, 0, md::I | md::S | md::LRA | md::SAMPLE_PEAK).unwrap();
            for n in 0..=ch + 1 {
                for v in [
                    chn::UNUSED,
                    chn::LEFT,
                    chn::RIGHT,
                    chn::CENTER,
                    chn::LEFT_SURROUND,
                    chn::RIGHT_SURROUND,
                    chn::DUAL_MONO,
                ] {
                    assert_eq!(
                        Ebur128Api::set_channel(&mut r, n, v),
                        Ebur128Api::set_channel(&mut c, n, v),
                        "set_channel({n},{v}) ch={ch}"
                    );
                    count();
                }
            }
        }

        // custom maps: weights (Ls/Rs 1.41), UNUSED, DUAL_MONO, duplicate filter states
        let maps: Vec<(u32, Vec<(u32, i32)>)> = vec![
            (2, vec![(0, chn::LEFT_SURROUND), (1, chn::RIGHT_SURROUND)]),
            (2, vec![(0, chn::UNUSED)]),
            (3, vec![(0, chn::CENTER), (1, chn::CENTER), (2, chn::LEFT)]),
            (6, vec![(3, chn::LEFT_SURROUND), (0, chn::UNUSED)]),
            (8, vec![(6, chn::LEFT), (7, chn::RIGHT), (3, chn::CENTER)]),
            (1, vec![(0, chn::DUAL_MONO)]),
            (1, vec![(0, chn::CENTER)]),
            (4, vec![(0, chn::DUAL_MONO), (1, chn::UNUSED)]),
        ];
        for (k, (ch, sets)) in maps.into_iter().enumerate() {
            let mut case = Case::new(ch, 48000);
            case.name = format!("map{k}");
            case.set_channels = sets;
            run_case(
                &case,
                Sig::Program,
                300 + k as u64,
                secs(48000, 7.0),
                &Chunks::Random(30000, k as u64),
            );
        }

        // modes (getters must return identical -EINVAL statuses) and windows
        let modes = [
            md::M,
            md::S,
            md::I,
            md::LRA,
            md::SAMPLE_PEAK,
            md::I | md::S,
            md::I | md::SAMPLE_PEAK,
            md::S | md::SAMPLE_PEAK,
            md::LRA | md::SAMPLE_PEAK,
            md::I | md::S | md::LRA | md::SAMPLE_PEAK,
        ];
        for (k, &mode) in modes.iter().enumerate() {
            for window in [0u64, 400, 3000, 3001, 5000, 1234, 10_000] {
                let mut case = Case::new(2, 44100);
                case.mode = mode;
                case.window = window;
                case.name = format!("mode{mode:#x}/win{window}");
                run_case(
                    &case,
                    Sig::Program,
                    500 + k as u64,
                    secs(44100, 7.0),
                    &Chunks::Random(30000, k as u64 + window),
                );
            }
        }
        // init failure: mode 0 (neither M nor S) returns NULL
        assert!(Ebur128::init(2, 48000, 0, 0).is_none());
        // (the reference C code itself segfaults on this path, observed; not compared)

        // odd sample rates (rounding of samples_in_100ms and the ring size)
        for rate in [
            11025u64, 12345, 16000, 24000, 44101, 47999, 88200, 176400, 64003,
        ] {
            let mut case = Case::new(2, rate);
            case.name = format!("oddrate{rate}");
            run_case(
                &case,
                Sig::Program,
                rate,
                secs(rate, 7.0),
                &Chunks::Random(rate as usize / 5, rate),
            );
        }
        report("set_channel_modes_windows_rates", t0, before);
    }

    /// loudnorm's call pattern at 192 kHz: 3 s in one call, then 100 ms chunks.
    fn loudnorm_pattern(
        ch: u32,
        sig: Sig,
        seconds: f64,
        set: &[(u32, i32)],
        seed: u64,
        tail: usize,
    ) {
        let rate = 192_000u64;
        let mut case = Case::new(ch, rate);
        case.set_channels = set.to_vec();
        let total = secs(rate, seconds) + tail;
        let n = run_case(&case, sig, seed, total, &Chunks::FirstThen(576_000, 19_200));
        eprintln!("loudnorm pattern ch{ch}: {n} add_frames calls");
    }

    #[test]
    fn loudnorm_pattern_192k_5_1_60s() {
        require_oracle!();
        let t0 = std::time::Instant::now();
        let before = comparisons();
        loudnorm_pattern(6, Sig::Program, 62.0, &[], 900, 7_000);
        report("loudnorm_pattern_192k_5_1_60s", t0, before);
    }

    #[test]
    fn loudnorm_pattern_192k_other() {
        require_oracle!();
        let t0 = std::time::Instant::now();
        let before = comparisons();
        loudnorm_pattern(2, Sig::Program, 20.0, &[], 901, 0);
        loudnorm_pattern(
            1,
            Sig::Program,
            12.0,
            &[(0, super::super::channel::DUAL_MONO)],
            902,
            100,
        );
        loudnorm_pattern(8, Sig::Noise(0.05), 8.0, &[], 903, 19_199);
        loudnorm_pattern(2, Sig::Loud, 6.0, &[], 904, 1);
        loudnorm_pattern(6, Sig::BurstSilence, 8.0, &[], 905, 0);
        report("loudnorm_pattern_192k_other", t0, before);
    }

    /// Several minutes at 48 kHz in AAC-like frame sizes.
    #[test]
    fn long_48k_stereo_4min() {
        require_oracle!();
        let t0 = std::time::Instant::now();
        let before = comparisons();
        let case = Case::new(2, 48000);
        run_case(
            &case,
            Sig::Program,
            1234,
            secs(48000, 240.0),
            &Chunks::Fixed(1536),
        );
        report("long_48k_stereo_4min", t0, before);
    }

    #[test]
    fn long_48k_5_1_3min_random_chunks() {
        require_oracle!();
        let t0 = std::time::Instant::now();
        let before = comparisons();
        let case = Case::new(6, 48000);
        run_case(
            &case,
            Sig::Program,
            4321,
            secs(48000, 180.0),
            &Chunks::Random(8192, 55),
        );
        report("long_48k_5_1_3min_random_chunks", t0, before);
    }

    // ---- scalar kernels, lane plans, prefix cache ------------------------------

    /// The portable scalar kernels (what non-aarch64 builds run) against C.
    #[test]
    fn scalar_path_matrix() {
        require_oracle!();
        with_scalar(|| {
            let t0 = std::time::Instant::now();
            let before = comparisons();
            for ch in [1u32, 2, 3, 5, 6, 8] {
                for (k, &rate) in [8000u64, 44100, 48000].iter().enumerate() {
                    let case = Case::new(ch, rate);
                    let s100 = (rate / 10) as usize;
                    let chunks = match k {
                        0 => Chunks::Random(30_000, 7 + ch as u64),
                        1 => Chunks::FirstThen(secs(rate, 3.0), s100),
                        _ => Chunks::Random(2 * s100, 9),
                    };
                    run_case(
                        &case,
                        Sig::Program,
                        600 + ch as u64,
                        secs(rate, 7.5),
                        &chunks,
                    );
                }
            }
            run_case(
                &Case::new(6, 192_000),
                Sig::Program,
                611,
                secs(192_000, 7.0),
                &Chunks::FirstThen(576_000, 19_200),
            );
            report("scalar_path_matrix", t0, before);
        });
    }

    /// Channel maps that exercise the lane plans: unused channels inside pairs,
    /// permuted (distinct) filter states, shared filter states (scalar filter
    /// fallback), dual mono; with scalar and NEON kernels.
    #[test]
    fn lane_plans_custom_maps() {
        require_oracle!();
        use super::super::channel as chn;
        let maps: Vec<(u32, Vec<(u32, i32)>)> = vec![
            (
                6,
                vec![
                    (0, chn::RIGHT_SURROUND),
                    (1, chn::CENTER),
                    (2, chn::LEFT),
                    (3, chn::UNUSED),
                    (4, chn::RIGHT),
                    (5, chn::LEFT_SURROUND),
                ],
            ),
            (6, vec![(0, chn::UNUSED), (1, chn::UNUSED)]),
            (
                6,
                vec![(1, chn::UNUSED), (2, chn::UNUSED), (4, chn::UNUSED)],
            ),
            (6, vec![(3, chn::CENTER), (2, chn::UNUSED)]),
            (7, vec![(3, chn::LEFT_SURROUND), (6, chn::RIGHT_SURROUND)]),
            (
                8,
                vec![
                    (5, chn::UNUSED),
                    (6, chn::LEFT_SURROUND),
                    (7, chn::RIGHT_SURROUND),
                ],
            ),
            (3, vec![(0, chn::UNUSED)]),
            (3, vec![(2, chn::UNUSED)]),
            (5, vec![(1, chn::UNUSED), (3, chn::UNUSED)]),
            (4, vec![(0, chn::DUAL_MONO)]),
            (4, vec![(0, chn::CENTER), (1, chn::CENTER)]),
            (2, vec![(0, chn::LEFT_SURROUND), (1, chn::LEFT_SURROUND)]),
            (1, vec![(0, chn::DUAL_MONO)]),
        ];
        for scalar in [false, true] {
            let t0 = std::time::Instant::now();
            let before = comparisons();
            for (k, (ch, sets)) in maps.iter().cloned().enumerate() {
                let mut case = Case::new(ch, 8000);
                case.name = format!("lanemap{k}{}", if scalar { "-scalar" } else { "" });
                case.set_channels = sets;
                let go = || {
                    run_case(
                        &case,
                        Sig::Program,
                        700 + k as u64,
                        secs(8000, 30.0),
                        &Chunks::Random(30_000, k as u64 + 1),
                    )
                };
                if scalar {
                    with_scalar(go);
                } else {
                    go();
                }
            }
            report("lane_plans_custom_maps", t0, before);
        }
    }

    /// `set_channel` between add_frames calls (prefix cache, memo and lane plans
    /// must be dropped), tiny rate so that many ring cycles are crossed.
    #[test]
    fn set_channel_mid_stream() {
        require_oracle!();
        use super::super::channel as chn;
        for scalar in [false, true] {
            let t0 = std::time::Instant::now();
            let before = comparisons();
            for (k, ch) in [2u32, 6, 7].into_iter().enumerate() {
                let mut case = Case::new(ch, 8000);
                case.name = format!("midset{ch}");
                case.mid_sets = vec![
                    (5, 1, chn::UNUSED),
                    (9, 0, chn::LEFT_SURROUND),
                    (14, 1, chn::RIGHT),
                    (22, 1, chn::UNUSED),
                    (23, 1, chn::RIGHT),
                    (40, 0, chn::LEFT),
                ];
                let chunks = Chunks::Random(9000, 3 + k as u64);
                let go = || {
                    run_case(
                        &case,
                        Sig::Program,
                        800 + k as u64,
                        secs(8000, 40.0),
                        &chunks,
                    )
                };
                if scalar {
                    with_scalar(go);
                } else {
                    go();
                }
            }
            report("set_channel_mid_stream", t0, before);
        }
    }

    /// Long runs over many ring cycles with chunk sizes around the ring size
    /// (8 kHz: ring = 24000 frames), queries after every call and several times
    /// per state.
    #[test]
    fn ring_cycles_chunk_patterns() {
        require_oracle!();
        for scalar in [false, true] {
            let t0 = std::time::Instant::now();
            let before = comparisons();
            let ring = 24_000usize;
            let patterns = [
                Chunks::Fixed(1),
                Chunks::Fixed(800),
                Chunks::Fixed(ring),
                Chunks::Fixed(ring - 1),
                Chunks::Fixed(ring + 1),
                Chunks::Fixed(3 * ring),
                Chunks::FirstThen(ring, 800),
                Chunks::FirstThen(5 * ring + 17, 800),
                Chunks::Random(100_000, 77),
                Chunks::Random(1_000, 78),
            ];
            for (k, chunks) in patterns.iter().enumerate() {
                for &ch in &[1u32, 2, 6, 7] {
                    let tiny = matches!(chunks, Chunks::Fixed(1));
                    if tiny && ch > 2 {
                        continue;
                    }
                    let case = Case::new(ch, 8000);
                    let total = if tiny { 6_000 } else { secs(8000, 70.0) };
                    let go = || run_case(&case, Sig::Program, 900 + k as u64, total, chunks);
                    if scalar {
                        with_scalar(go);
                    } else {
                        go();
                    }
                }
            }
            report("ring_cycles_chunk_patterns", t0, before);
        }
    }

    /// Repeated getter calls on an unchanged state and denormal/silence content
    /// across ring cycles on the lane kernels.
    #[test]
    fn repeated_queries_and_silence() {
        require_oracle!();
        let rate = 8000u64;
        for &ch in &[2u32, 6] {
            let mut r = Ebur128::init(ch, rate, 0, 0x1f).unwrap();
            let mut c = CRef::init(ch, rate, 0, 0x1f).unwrap();
            let mut sg = SigGen::new(Sig::BurstSilence, rate, 5);
            let mut buf = Vec::new();
            let mut rng = Rng::new(ch as u64);
            for k in 0..80 {
                let n = 1 + rng.below(9000) as usize;
                sg.fill(&mut buf, n, ch as usize);
                r.add_frames_double(&buf, n);
                c.add_frames_double(&buf, n);
                for q in 0..3 {
                    let ctx = format!("ch{ch} call {k} query {q}");
                    compare_all(&mut r, &mut c, ch, &ctx);
                }
                compare_internals(&r, &mut c, &format!("ch{ch} call {k}"), false);
            }
        }
    }

    /// NEON kernels against the scalar kernels without the C oracle: all channel
    /// counts, random channel maps, NaN/Inf/denormal input, bitwise (NaN == NaN).
    #[test]
    fn simd_equals_scalar_kernels() {
        use super::super::channel as chn;
        let eq = |a: f64, b: f64| a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan());
        let mut rng = Rng::new(31337);
        let t0 = std::time::Instant::now();
        for ch in 1u32..=9 {
            for trial in 0..6 {
                let rate = 8000u64;
                let mk = || Ebur128::init(ch, rate, 0, 0x1f).unwrap();
                let (mut a, mut b) = (mk(), mk());
                a.simd = true;
                b.simd = false;
                if trial > 0 {
                    for k in 0..ch {
                        let v = [
                            chn::UNUSED,
                            chn::LEFT,
                            chn::RIGHT,
                            chn::CENTER,
                            chn::LEFT_SURROUND,
                            chn::RIGHT_SURROUND,
                        ][rng.below(6) as usize];
                        // duplicate states are allowed: they select the scalar filter fallback
                        a.set_channel(k, v);
                        b.set_channel(k, v);
                    }
                }
                let mut buf = Vec::new();
                for call in 0..40 {
                    let n = if call == 0 {
                        24_000 + 5
                    } else {
                        1 + rng.below(5000) as usize
                    };
                    buf.clear();
                    for _ in 0..n * ch as usize {
                        let x = match rng.below(2000) {
                            0 => f64::NAN,
                            1 => f64::INFINITY,
                            2 => -f64::INFINITY,
                            3 => 1e-310,
                            4 => -0.0,
                            _ => 0.3 * rng.unit(),
                        };
                        buf.push(x);
                    }
                    // NaN poisons the recursion forever; use clean data after a few calls
                    if call > 3 {
                        buf.iter_mut().for_each(|x| {
                            if !x.is_finite() {
                                *x = 0.1;
                            }
                        });
                    }
                    a.add_frames_double(&buf, n);
                    b.add_frames_double(&buf, n);
                    let (mut oa, mut ob) = (0.0, 0.0);
                    a.loudness_shortterm(&mut oa);
                    b.loudness_shortterm(&mut ob);
                    assert!(eq(oa, ob), "shortterm ch{ch} trial {trial} call {call}");
                    assert_eq!(a.audio_data_index, b.audio_data_index);
                    for (i, (x, y)) in a.audio_data.iter().zip(&b.audio_data).enumerate() {
                        assert!(
                            eq(*x, *y),
                            "audio_data[{i}] ch{ch} trial {trial} call {call}"
                        );
                    }
                    for i in 0..5 {
                        for j in 0..5 {
                            assert!(
                                eq(a.v[i][j], b.v[i][j]),
                                "v[{i}][{j}] ch{ch} trial {trial} call {call}"
                            );
                        }
                    }
                    for k in 0..ch as usize {
                        assert!(eq(a.sample_peak[k], b.sample_peak[k]), "peak {k}");
                    }
                    assert_eq!(a.block_energy_histogram[..], b.block_energy_histogram[..]);
                    check_prefix_cache_nan(&a);
                }
            }
        }
        eprintln!(
            "simd_equals_scalar_kernels: {:.1}s",
            t0.elapsed().as_secs_f64()
        );
    }

    fn check_prefix_cache_nan(r: &Ebur128) {
        let ch = r.channels as usize;
        for c in 0..ch {
            if r.channel_map[c] == FF_EBUR128_UNUSED {
                continue;
            }
            let mut acc = 0.0_f64;
            for i in 0..r.pfx_q {
                let s = r.audio_data[i * ch + c];
                acc = s.madd(s, acc);
            }
            assert!(
                acc.to_bits() == r.pfx_acc[c].to_bits() || (acc.is_nan() && r.pfx_acc[c].is_nan())
            );
        }
    }

    /// Without the LRA mode nothing evaluates the 3 s window at the ring end, so a
    /// cached prefix survives the ring reset and must be invalidated when the
    /// slots it covers are rewritten.
    #[test]
    fn prefix_cache_without_lra_over_ring_cycles() {
        require_oracle!();
        use super::super::mode as md;
        for scalar in [false, true] {
            let t0 = std::time::Instant::now();
            let before = comparisons();
            for (k, mode) in [md::S, md::S | md::SAMPLE_PEAK, md::I | md::S, md::M | md::S]
                .into_iter()
                .enumerate()
            {
                for &ch in &[1u32, 2, 6] {
                    let mut case = Case::new(ch, 8000);
                    case.mode = mode;
                    case.name = format!("nolra{k}-ch{ch}");
                    let chunks = match (k + ch as usize) % 4 {
                        0 => Chunks::Random(7000, 40 + k as u64),
                        1 => Chunks::Random(60_000, 41 + k as u64),
                        2 => Chunks::Fixed(30_011),
                        _ => Chunks::FirstThen(24_000, 25_000),
                    };
                    let go = || {
                        run_case(
                            &case,
                            Sig::Program,
                            950 + k as u64,
                            secs(8000, 60.0),
                            &chunks,
                        )
                    };
                    if scalar {
                        with_scalar(go);
                    } else {
                        go();
                    }
                }
            }
            report("prefix_cache_without_lra_over_ring_cycles", t0, before);
        }
    }

    // ---- micro-benchmark (run: cargo test --release -p fastloud bench_ebur128 -- --ignored --nocapture)

    /// 192 kHz, 120 s: one 576000-frame call, then 19200-frame calls with
    /// `loudness_shortterm` after each. Prints the minimum over several runs of
    /// the time spent in `add_frames` with all modes (filter + 400 ms blocks +
    /// LRA windows), in `add_frames` with `M|SAMPLE_PEAK` only (filter), and in
    /// `loudness_shortterm`.
    #[test]
    #[ignore]
    fn bench_ebur128() {
        use super::super::mode as md;
        let rate = 192_000u64;
        for ch in [6u32, 2, 1] {
            let mut rng = Rng::new(5);
            let mut big = Vec::new();
            for _ in 0..576_000 * ch as usize {
                big.push(0.1 * rng.unit());
            }
            let small: Vec<f64> = big[..19_200 * ch as usize].to_vec();
            let secs_total = 120usize;
            let calls = secs_total * 10 - 30;
            let mut best_full = f64::MAX;
            let mut best_filter = f64::MAX;
            let mut best_short = f64::MAX;
            let mut chk = 0u64;
            for _rep in 0..5 {
                let mode = md::I | md::S | md::LRA | md::SAMPLE_PEAK;
                let mut e = Ebur128::init(ch, rate, 0, mode).unwrap();
                let t = std::time::Instant::now();
                e.add_frames_double(&big, 576_000);
                let mut ta = t.elapsed().as_secs_f64();
                let mut ts = 0.0;
                for _ in 0..calls {
                    let t = std::time::Instant::now();
                    e.add_frames_double(&small, 19_200);
                    ta += t.elapsed().as_secs_f64();
                    let t = std::time::Instant::now();
                    let mut o = 0.0;
                    e.loudness_shortterm(&mut o);
                    ts += t.elapsed().as_secs_f64();
                    chk = chk.wrapping_add(o.to_bits());
                }
                best_full = best_full.min(ta);
                best_short = best_short.min(ts);
                let mut e = Ebur128::init(ch, rate, 0, md::M | md::SAMPLE_PEAK).unwrap();
                let t = std::time::Instant::now();
                e.add_frames_double(&big, 576_000);
                for _ in 0..calls {
                    e.add_frames_double(&small, 19_200);
                }
                best_filter = best_filter.min(t.elapsed().as_secs_f64());
            }
            eprintln!(
                "BENCH ch{ch}: add_frames(all modes) {:.1} ms, filter only {:.1} ms, shortterm x{calls} {:.1} ms (chk {chk:x})",
                best_full * 1e3,
                best_filter * 1e3,
                best_short * 1e3
            );
        }
    }
}
