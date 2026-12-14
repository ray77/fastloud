// SPDX-License-Identifier: LGPL-2.1-or-later
//! Interleaved 400 ms gating blocks (docs/optimization-plan.md, after A1b).
//!
//! Every 100 ms `add_frames` computes the gating block of the last 400 ms:
//! per channel one sequential FMA chain over the ring slots `[p - 4B, p)`
//! from zero (`calc_gating_block`, chronological branch; `B` = samples in
//! 100 ms). Done at that moment, each chain runs alone over 4B slots and is
//! latency-bound.
//!
//! The chain of the block ending at `e` only needs the slots `[e - 4B, e)`
//! in ascending order, and those are written in ascending order. So a chain
//! is started as soon as its first slot is written and advanced right after
//! every write; at any time up to four such chains (blocks ending 1-4 blocks
//! ahead) consume the same freshly written slots, in one loop
//! ([`kernels::accumulate_squares_multi`]). When the write position reaches
//! `e`, the chain of that block is complete; `calc_gating_block` takes its
//! sums instead of recomputing them. Same values, same order, same start
//! value: bit-identical, and without any delay.
//!
//! Blocks that wrap around the ring end (`p < 4B`) start with the newest slots
//! (`[0, p)`, then the old tail); they keep the prefix-cache path. A row is
//! only used if it covered its whole window: rows are dropped when the
//! channel plan changes or a write does not continue where they stopped.

use super::{Ebur128, kernels};

/// Running gating-block chains, ordered by their end slot.
#[derive(Debug, Default)]
pub(super) struct Rows {
    /// Slot up to which every row has consumed the ring.
    pos: usize,
    /// End slot of each row's window (`[end - 4B, end)`).
    ends: Vec<usize>,
    /// Accumulators, one row of `channels` entries per window.
    acc: Vec<f64>,
}

impl Rows {
    pub(super) fn clear(&mut self) {
        self.ends.clear();
        self.acc.clear();
    }
}

impl Ebur128 {
    /// After `filter` wrote the slots `[lo, hi)`: advance every running
    /// gating chain over them, starting new chains at block starts.
    pub(super) fn advance_gating(&mut self, lo: usize, hi: usize) {
        let ch = self.channels as usize;
        let b = self.samples_in_100ms;
        let fpb = 4 * b;
        let n = self.audio_data_frames;
        if self.rows.pos != lo {
            // ring wrap or anything unexpected: no row may skip slots
            self.rows.clear();
        }
        let mut a = lo;
        while a < hi {
            // rows that ended without being taken are stale
            while self.rows.ends.first().is_some_and(|&e| e <= a) {
                self.rows.ends.remove(0);
                self.rows.acc.drain(..ch);
            }
            if a % b == 0 && a + fpb <= n {
                self.rows.ends.push(a + fpb);
                self.rows.acc.extend(std::iter::repeat_n(0.0, ch));
            }
            let e = ((a / b + 1) * b).min(hi);
            if !self.rows.ends.is_empty() {
                kernels::accumulate_squares_multi(
                    self.simd,
                    &self.audio_data,
                    ch,
                    &self.sum_plan,
                    a,
                    e,
                    &mut self.rows.acc,
                );
            }
            a = e;
        }
        self.rows.pos = hi;
    }

    /// The energy of the gating block `[p - fpb, p)` if a row covered it
    /// completely (and drops that row).
    pub(super) fn take_gating(&mut self, p: usize, fpb: usize) -> Option<f64> {
        let ch = self.channels as usize;
        if fpb != 4 * self.samples_in_100ms
            || p < fpb
            || self.rows.pos != p
            || self.rows.ends.first() != Some(&p)
        {
            return None;
        }
        let sum = self.weighted_sum(&self.rows.acc[..ch], fpb);
        #[cfg(test)]
        {
            self.gate_hits += 1;
        }
        self.rows.ends.remove(0);
        self.rows.acc.drain(..ch);
        Some(sum)
    }
}

#[cfg(test)]
mod tests {
    //! Running gating chains against the per-block computation of the same
    //! port: every gating-block energy, in order, must be bit-identical.

    use super::Ebur128;
    use crate::native::{channel, mode};

    fn rng(z: &mut u64) -> f64 {
        *z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut x = *z;
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((x ^ (x >> 31)) >> 11) as f64 / (1u64 << 52) as f64 - 1.0
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        ch: u32,
        rate: u64,
        window: u64,
        md: i32,
        secs: f64,
        max_chunk: usize,
        sets: &[(usize, u32, i32)],
        simd: bool,
    ) {
        let ctx = format!(
            "ch {ch} rate {rate} window {window} mode {md} chunk {max_chunk} sets {sets:?} simd {simd}"
        );
        let mut a = Ebur128::new(ch, rate, window, md).unwrap();
        let mut b = Ebur128::new(ch, rate, window, md).unwrap();
        a.gate_rows = false;
        a.simd = simd;
        b.simd = simd;
        let total = (secs * rate as f64) as usize;
        let mut z = rate ^ (ch as u64) << 32 ^ max_chunk as u64;
        let mut buf = Vec::new();
        let (mut done, mut k, mut level) = (0usize, 0usize, 0.3);
        while done < total {
            for &(at, c, v) in sets {
                if at == k {
                    assert_eq!(a.set_channel(c, v), b.set_channel(c, v));
                }
            }
            let n = if max_chunk == 0 {
                if k == 0 {
                    3 * rate as usize
                } else {
                    ((rate + 5) / 10) as usize
                }
            } else {
                ((rng(&mut z) * 0.5 + 0.5) * max_chunk as f64) as usize
            }
            .min(total - done);
            if rng(&mut z) > 0.9 {
                level = if rng(&mut z) > 0.5 {
                    0.0
                } else {
                    10f64.powf(-4.0 * (rng(&mut z) * 0.5 + 0.5))
                };
            }
            buf.clear();
            for _ in 0..n * ch as usize {
                buf.push(level * rng(&mut z));
            }
            a.add_frames(&buf, n);
            b.add_frames(&buf, n);
            done += n;
            k += 1;
        }
        assert!(
            !a.gate_log.is_empty() || (md & mode::I) != mode::I,
            "{ctx}: no gating blocks"
        );
        assert_eq!(a.gate_hits, 0, "{ctx}");
        // with the 3 s ring, all but the 3 wrapped blocks per ring cycle (and
        // those right after a map change) come from the running chains
        if (md & mode::I) == mode::I && (md & mode::S) == mode::S {
            assert!(
                b.gate_hits * 10 >= b.gate_log.len() * 7,
                "{ctx}: only {} of {} blocks from running chains",
                b.gate_hits,
                b.gate_log.len()
            );
        }
        assert_eq!(a.gate_log.len(), b.gate_log.len(), "{ctx}");
        for (i, (x, y)) in a.gate_log.iter().zip(&b.gate_log).enumerate() {
            assert_eq!(x, y, "{ctx}: gating block {i} differs");
        }
        assert_eq!(
            a.block_energy_histogram[..],
            b.block_energy_histogram[..],
            "{ctx}"
        );
        assert_eq!(
            a.short_term_block_energy_histogram[..],
            b.short_term_block_energy_histogram[..],
            "{ctx}"
        );
    }

    #[test]
    fn running_gating_chains_equal_per_block_chains() {
        let ln = mode::I | mode::S | mode::LRA | mode::SAMPLE_PEAK;
        for simd in [true, false] {
            for ch in [1u32, 2, 3, 5, 6, 8] {
                run(ch, 48_000, 0, ln, 10.0, 0, &[], simd);
                run(ch, 44_100, 0, ln, 9.0, 20_000, &[], simd);
                run(ch, 48_000, 0, ln, 11.0, 400_000, &[], simd);
            }
            run(6, 192_000, 0, ln, 7.0, 0, &[], simd);
            run(2, 8_000, 0, ln, 5.0, 61, &[], simd);
            run(2, 48_000, 4000, ln, 10.0, 7_000, &[], simd);
            run(3, 44_100, 3050, ln, 10.0, 0, &[], simd);
            run(
                2,
                48_000,
                0,
                mode::I | mode::SAMPLE_PEAK,
                5.0,
                9_000,
                &[],
                simd,
            );
            run(
                1,
                48_000,
                0,
                ln,
                8.0,
                0,
                &[(0, 0, channel::DUAL_MONO)],
                simd,
            );
            // channel map changes while chains are running
            run(
                3,
                48_000,
                0,
                ln,
                10.0,
                3_000,
                &[
                    (40, 1, channel::UNUSED),
                    (90, 1, channel::RIGHT),
                    (130, 2, channel::LEFT_SURROUND),
                    // after the first ring cycle: the unused slots keep old values
                    (150, 1, channel::UNUSED),
                    (200, 1, channel::RIGHT),
                ],
                simd,
            );
        }
    }
}
