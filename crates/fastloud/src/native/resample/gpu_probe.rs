// SPDX-License-Identifier: LGPL-2.1-or-later
//! GPU feasibility probe (docs/optimization-plan.md, after A1b; Readme stage 7).
//!
//! The only stage of the strict path that FFmpeg computes in single precision
//! is the 48 -> 192 kHz up-sampling (`auto_aresample_0`, "Using fltp
//! internally", docs/ffmpeg-cli-audio-path.md): every output sample is an
//! independent 32-tap dot product with a fixed operation order (four lanes of
//! fused multiply-adds, then `(a0 + a1) + (a2 + a3)`; filter.rs). Apple GPUs
//! have no FP64, but they do have fused fp32 multiply-add, so this is the one
//! place where a GPU could reproduce the reference bit for bit.
//!
//! The probe runs that kernel on Metal (fast math off) and on the NEON kernel
//! of the pipeline, compares every output bit, and measures both: one big
//! dispatch and dispatches of pipeline-sized batches. Not part of the build:
//!
//! ```text
//! cargo test --release -p fastloud --features gpu-probe gpu_probe -- --ignored --nocapture
//! ```

use std::time::Instant;

use metal::{CompileOptions, Device, MTLResourceOptions, MTLSize};

use super::filter::{ResampleContext, resample_common_float, resample_init};

const SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct Params {
    uint n;          // outputs per channel in this dispatch
    uint d0;         // index of the first output (walk position)
    uint fl;         // filter_length
    uint x8;         // filter_length & ~7
    uint x4;         // filter_length & ~3
    uint alloc;      // filter_alloc
    uint pc;         // phase_count (index advances by 1 per output, dst_incr_mod == 0)
    uint src_stride; // floats per channel in src
    uint dst_stride; // floats per channel in dst
};

// resample_common_float as in libswresample/aarch64/resample.S: lane l
// accumulates taps l, l+4, ... with fused multiply-adds (x8: taps 0-3 then
// 4-7 per step), then (a0 + a1) + (a2 + a3), then the scalar tail.
kernel void up(device const float* src  [[buffer(0)]],
               device const float* bank [[buffer(1)]],
               device float* dst        [[buffer(2)]],
               constant Params& p       [[buffer(3)]],
               uint2 gid                [[thread_position_in_grid]]) {
    uint k = gid.x;
    uint c = gid.y;
    if (k >= p.n) return;
    uint d = p.d0 + k;
    device const float* s = src + c * p.src_stride + d / p.pc;
    device const float* f = bank + p.alloc * (d % p.pc);
    float a0 = 0.0f, a1 = 0.0f, a2 = 0.0f, a3 = 0.0f;
    uint i = 0;
    if (p.x8 >= 8) {
        for (; i < p.x8; i += 8) {
            a0 = fma(s[i + 0], f[i + 0], a0);
            a1 = fma(s[i + 1], f[i + 1], a1);
            a2 = fma(s[i + 2], f[i + 2], a2);
            a3 = fma(s[i + 3], f[i + 3], a3);
            a0 = fma(s[i + 4], f[i + 4], a0);
            a1 = fma(s[i + 5], f[i + 5], a1);
            a2 = fma(s[i + 6], f[i + 6], a2);
            a3 = fma(s[i + 7], f[i + 7], a3);
        }
    } else if (p.x4 >= 4) {
        for (; i < p.x4; i += 4) {
            a0 = fma(s[i + 0], f[i + 0], a0);
            a1 = fma(s[i + 1], f[i + 1], a1);
            a2 = fma(s[i + 2], f[i + 2], a2);
            a3 = fma(s[i + 3], f[i + 3], a3);
        }
    }
    float val = i > 0 ? (a0 + a1) + (a2 + a3) : 0.0f;
    for (; i < p.fl; i++) {
        val = fma(s[i], f[i], val);
    }
    dst[c * p.dst_stride + k] = val;
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    n: u32,
    d0: u32,
    fl: u32,
    x8: u32,
    x4: u32,
    alloc: u32,
    pc: u32,
    src_stride: u32,
    dst_stride: u32,
}

/// 48 -> 192 kHz context starting at phase 0 of input sample 0.
fn ctx() -> ResampleContext<f32> {
    let mut c = resample_init::<f32>(192_000, 48_000).expect("resample_init");
    c.index = 0;
    c.frac = 0;
    assert_eq!(
        (c.phase_count, c.dst_incr_div, c.dst_incr_mod),
        (4, 1, 0),
        "walk is not d -> (d/4, d%4)"
    );
    c
}

struct Gpu {
    device: Device,
    queue: metal::CommandQueue,
    pso: metal::ComputePipelineState,
}

impl Gpu {
    fn new() -> Self {
        let device = Device::system_default().expect("no Metal device");
        let opts = CompileOptions::new();
        opts.set_fast_math_enabled(false);
        let lib = device
            .new_library_with_source(SHADER, &opts)
            .expect("compile shader");
        let f = lib.get_function("up", None).expect("kernel");
        let pso = device
            .new_compute_pipeline_state_with_function(&f)
            .expect("pipeline");
        let queue = device.new_command_queue();
        Gpu { device, queue, pso }
    }

    fn buffer<T>(&self, data: &[T]) -> metal::Buffer {
        self.device.new_buffer_with_data(
            data.as_ptr().cast(),
            std::mem::size_of_val(data) as u64,
            MTLResourceOptions::StorageModeShared,
        )
    }

    /// Outputs `[d0, d0 + n)` of every channel into `dst` (channel stride
    /// `dst_stride`); one command buffer, waited for.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        src: &metal::Buffer,
        bank: &metal::Buffer,
        dst: &metal::Buffer,
        c: &ResampleContext<f32>,
        ch: usize,
        src_stride: usize,
        dst_stride: usize,
        d0: usize,
        n: usize,
    ) {
        let fl = c.filter_length as u32;
        let p = Params {
            n: n as u32,
            d0: d0 as u32,
            fl,
            x8: fl & !7,
            x4: fl & !3,
            alloc: c.filter_alloc as u32,
            pc: c.phase_count as u32,
            src_stride: src_stride as u32,
            dst_stride: dst_stride as u32,
        };
        let cb = self.queue.new_command_buffer();
        let enc = cb.new_compute_command_encoder();
        enc.set_compute_pipeline_state(&self.pso);
        enc.set_buffer(0, Some(src), 0);
        enc.set_buffer(1, Some(bank), 0);
        enc.set_buffer(2, Some(dst), 0);
        enc.set_bytes(
            3,
            std::mem::size_of::<Params>() as u64,
            (&p as *const Params).cast(),
        );
        let w = self.pso.thread_execution_width();
        enc.dispatch_threads(MTLSize::new(n as u64, ch as u64, 1), MTLSize::new(w, 1, 1));
        enc.end_encoding();
        cb.commit();
        cb.wait_until_completed();
    }
}

/// Planar test input: a decoded clip if available, else synthetic program
/// material; always followed by a block of edge cases (denormals, zeros of
/// both signs, large values, alternating signs).
fn input(ch: usize, secs: usize) -> (Vec<Vec<f32>>, String) {
    let clip = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../work/clips/testmovie1-120s.mkv"
    );
    let mut planes: Vec<Vec<f32>> = vec![Vec::new(); ch];
    let mut what = String::from("synthetic");
    if std::path::Path::new(clip).exists() {
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-i",
                clip,
                "-map",
                "0:a:0",
                "-t",
                &secs.to_string(),
            ])
            .args([
                "-f",
                "f32le",
                "-c:a",
                "pcm_f32le",
                "-ac",
                &ch.to_string(),
                "-",
            ])
            .output();
        if let Ok(o) = out
            && o.status.success()
            && o.stdout.len() >= 4 * ch * 48_000
        {
            for (i, b) in o.stdout.as_chunks::<4>().0.iter().enumerate() {
                planes[i % ch].push(f32::from_le_bytes(*b));
            }
            what = format!("testmovie1 clip, {secs} s decoded");
        }
    }
    let mut z = 0x1234_5678_9ABC_DEF0_u64;
    let mut rnd = || {
        z ^= z << 13;
        z ^= z >> 7;
        z ^= z << 17;
        (z >> 40) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
    };
    if planes[0].is_empty() {
        for i in 0..secs * 48_000 {
            let level = if (i / 30_000) % 7 == 0 {
                0.0
            } else {
                0.5 / (1 + (i / 30_000) % 5) as f32
            };
            for p in planes.iter_mut() {
                p.push(level * rnd());
            }
        }
    }
    for i in 0..48_000 {
        for p in planes.iter_mut() {
            let r = rnd();
            p.push(match (i / 4000) % 6 {
                0 => r * 1e-39,                   // subnormal
                1 => r * f32::MIN_POSITIVE * 4.0, // near the subnormal range
                2 => {
                    if i % 2 == 0 {
                        0.0
                    } else {
                        -0.0
                    }
                }
                3 => r * 3.0e38, // overflow to inf in the sum
                4 => {
                    if i % 2 == 0 {
                        1.0
                    } else {
                        -1.0
                    }
                }
                _ => r,
            });
        }
    }
    (planes, what)
}

#[test]
#[ignore = "GPU feasibility probe, run on demand"]
fn gpu_probe_upsample_48k_192k() {
    let ch = 6;
    let (planes, what) = input(ch, 120);
    let len = planes[0].len();
    let c0 = ctx();
    let fl = c0.filter_length as usize;
    let n = (len - fl - 1) * 4; // outputs whose taps all lie in the input
    eprintln!("input: {what}; {ch} ch, {len} samples/ch, {n} outputs/ch, filter_length {fl}");

    // CPU: the pipeline's NEON kernel, all channels in one call, one thread
    let srcs: Vec<&[f32]> = planes.iter().map(|p| &p[..]).collect();
    let mut cpu = vec![vec![0.0f32; n]; ch];
    let mut best_cpu = f64::MAX;
    for _ in 0..3 {
        let mut c = ctx();
        let mut dsts: Vec<&mut [f32]> = cpu.iter_mut().map(|d| &mut d[..]).collect();
        let t = Instant::now();
        resample_common_float_multi_all(&mut c, &mut dsts, &srcs, n);
        best_cpu = best_cpu.min(t.elapsed().as_secs_f64());
    }
    // scalar cross-check of the NEON kernel on the first channel
    {
        let mut c = ctx();
        let mut d = vec![0.0f32; n];
        resample_common_float(&mut c, &mut d, &planes[0], n, false);
        assert!(
            d.iter()
                .zip(&cpu[0])
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
    }

    // GPU
    let gpu = Gpu::new();
    let mut flat = Vec::with_capacity(ch * len);
    for p in &planes {
        flat.extend_from_slice(p);
    }
    let src = gpu.buffer(&flat);
    let bank = gpu.buffer(&c0.filter_bank);
    let dst = gpu
        .device
        .new_buffer((ch * n * 4) as u64, MTLResourceOptions::StorageModeShared);
    gpu.run(&src, &bank, &dst, &c0, ch, len, n, 0, n); // warm-up (pipeline, page-in)
    let mut best_gpu = f64::MAX;
    for _ in 0..3 {
        let t = Instant::now();
        gpu.run(&src, &bank, &dst, &c0, ch, len, n, 0, n);
        best_gpu = best_gpu.min(t.elapsed().as_secs_f64());
    }
    let out = unsafe { std::slice::from_raw_parts(dst.contents() as *const f32, ch * n) };

    // bit comparison
    let mut diff = 0usize;
    let mut first = Vec::new();
    for g in 0..ch {
        for k in 0..n {
            let a = cpu[g][k];
            let b = out[g * n + k];
            if a.to_bits() != b.to_bits() {
                diff += 1;
                if first.len() < 8 {
                    first.push(format!(
                        "ch {g} out {k} (in {}): cpu {a:e} ({:08x}) gpu {b:e} ({:08x})",
                        k / 4,
                        a.to_bits(),
                        b.to_bits()
                    ));
                }
            }
        }
    }
    // outputs whose taps reach into the edge-case block
    let edge_from = (len - 48_000 - fl) * 4;
    let edge_diff = (0..ch)
        .map(|g| {
            (edge_from..n)
                .filter(|&k| cpu[g][k].to_bits() != out[g * n + k].to_bits())
                .count()
        })
        .sum::<usize>();
    eprintln!(
        "bit comparison: {diff} of {} outputs differ ({edge_diff} in the edge-case block)",
        ch * n
    );
    // kinds of differences
    let (mut sub_cpu, mut sub_gpu_only, mut nonfinite, mut other) =
        (0usize, 0usize, 0usize, 0usize);
    for g in 0..ch {
        for k in 0..n {
            let (a, b) = (cpu[g][k], out[g * n + k]);
            if a.to_bits() == b.to_bits() {
                continue;
            }
            if !a.is_finite() || !b.is_finite() {
                nonfinite += 1;
            } else if a.is_subnormal() {
                sub_cpu += 1;
            } else if b.is_subnormal() {
                sub_gpu_only += 1;
            } else {
                other += 1;
            }
        }
    }
    eprintln!(
        "  kinds: CPU result subnormal {sub_cpu}, GPU result subnormal {sub_gpu_only}, inf/NaN {nonfinite}, other {other}"
    );
    let min_tap = c0
        .filter_bank
        .iter()
        .filter(|v| **v != 0.0)
        .map(|v| v.abs())
        .fold(f32::MAX, f32::min);
    eprintln!("  smallest nonzero |filter tap| {min_tap:e}");
    for f in &first {
        eprintln!("  {f}");
    }

    // pipeline-sized dispatches: AC3 frames of 1536 input samples
    let mut lines = Vec::new();
    for frames in [1usize, 8, 64, 512] {
        let per = 1536 * 4 * frames;
        let batches = (n / per).min(200);
        let t = Instant::now();
        for b in 0..batches {
            gpu.run(&src, &bank, &dst, &c0, ch, len, n, b * per, per);
        }
        let dt = t.elapsed().as_secs_f64();
        let audio = (batches * per) as f64 / 192_000.0;
        lines.push(format!(
            "  batch {frames:>3} frames ({:>6.3} s audio): {:>8.1} us/dispatch, {:>7.4} s per 120 s audio",
            per as f64 / 192_000.0,
            dt / batches as f64 * 1e6,
            dt / audio * 120.0
        ));
    }
    let audio_s = n as f64 / 192_000.0;
    eprintln!(
        "time for {audio_s:.1} s of 6-ch audio: CPU NEON (1 thread) {best_cpu:.4} s, GPU one dispatch {best_gpu:.4} s ({:.1}x)",
        best_cpu / best_gpu
    );
    for l in &lines {
        eprintln!("{l}");
    }
    assert_eq!(diff - edge_diff, 0, "GPU output differs on regular input");
}

/// The pipeline's multi-channel float kernel (NEON on aarch64).
fn resample_common_float_multi_all(
    c: &mut ResampleContext<f32>,
    dsts: &mut [&mut [f32]],
    srcs: &[&[f32]],
    n: usize,
) {
    #[cfg(target_arch = "aarch64")]
    {
        super::neon::resample_common_float_multi(c, dsts, srcs, n, false);
    }
    #[cfg(not(target_arch = "aarch64"))]
    for (d, s) in dsts.iter_mut().zip(srcs) {
        resample_common_float(&mut *c, d, s, n, false);
    }
}
