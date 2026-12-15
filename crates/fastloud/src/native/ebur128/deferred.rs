// SPDX-License-Identifier: LGPL-2.1-or-later
//! Deferred short-term windows (docs/optimization-plan.md, A1b).
//!
//! A short-term query at ring position `p` is, per channel, the sequential FMA
//! chain over the ring slots `[0, p)` followed by `[N - (fpb - p), N)`
//! (`calc_gating_block`, wrapped branch). The first part comes from the prefix
//! cache; the second part only reads slots that still hold *old* samples and
//! are overwritten later, in ascending order, by the next `add_frames` calls.
//!
//! Instead of running that remainder at once (one latency-bound FMA chain per
//! channel group), a deferred query keeps its accumulators as a pending chain.
//! Right before `filter` overwrites a run of slots, every pending chain is
//! advanced over exactly those slots, all chains in one loop
//! ([`kernels::accumulate_squares_multi`]). Every chain still sees the same
//! values in the same order from the same start value, so its result is
//! bit-identical; only the time at which it is known moves (at the latest to
//! the end of the ring cycle).
//!
//! What depends on such a result is queued in issue order and evaluated once
//! every pending chain is complete:
//! * the short-term histogram updates of `add_frames` (`HistAdd`),
//! * `loudness_range`, which reads that histogram (`Range`),
//! * `loudness_shortterm` answers (`Short`) and answers known at once (`Ready`).
//!
//! Nothing else reads the short-term histogram, so every queued step sees the
//! histogram exactly as the eager code would have. A pending chain can be
//! completed at any moment from the current ring contents ([`Ebur128::flush_deferred`]);
//! that happens before anything that would change the result: a channel map
//! change, an eager `loudness_range`, switching the mode off.

use std::collections::VecDeque;

use super::{Ebur128, energy_to_loudness, find_histogram_index, kernels};

/// A window energy: known now or the result of a pending chain.
#[derive(Clone, Copy, Debug)]
pub(super) enum Val {
    Now(f64),
    Chain(usize),
}

#[derive(Clone, Copy, Debug)]
enum Event {
    HistAdd(Val),
    Short(Val),
    Range,
    Ready(Option<f64>),
}

#[derive(Clone, Copy, Debug)]
struct Chain {
    /// Next ring slot the chain consumes; complete at `audio_data_frames`.
    next: usize,
    frames_per_block: usize,
    /// `(version, audio_data_index, frames_per_block)` at issue time.
    key: (u64, usize, usize),
}

/// The deferred-query state of an [`Ebur128`].
#[derive(Debug, Default)]
pub(super) struct Queue {
    on: bool,
    chains: Vec<Chain>,
    /// Accumulators, one row of `channels` entries per chain.
    acc: Vec<f64>,
    events: VecDeque<Event>,
    answers: VecDeque<Option<f64>>,
}

impl Queue {
    pub(super) fn is_on(&self) -> bool {
        self.on
    }

    pub(super) fn has_chains(&self) -> bool {
        !self.chains.is_empty()
    }
}

impl Ebur128 {
    /// Switches deferred queries on or off (off completes everything pending).
    pub fn set_deferred(&mut self, on: bool) {
        if !on {
            self.flush_deferred();
        }
        self.dq.on = on;
    }

    /// Queues `ff_ebur128_loudness_shortterm`; its answer (`None`: error,
    /// output untouched) comes from [`Ebur128::pop_answer`] in issue order.
    pub fn queue_shortterm(&mut self) {
        assert!(self.dq.on, "deferred queries are off");
        let interval = self.samples_in_100ms * 30;
        let ev = if interval > self.audio_data_frames {
            Event::Ready(None) // AVERROR(EINVAL), output untouched
        } else {
            Event::Short(self.window_val(interval))
        };
        self.push_event(ev);
    }

    /// Queues `ff_ebur128_loudness_range`, answered like [`Ebur128::queue_shortterm`].
    pub fn queue_range(&mut self) {
        assert!(self.dq.on, "deferred queries are off");
        self.push_event(Event::Range);
    }

    /// The oldest answer that is complete, if any.
    pub fn pop_answer(&mut self) -> Option<Option<f64>> {
        self.dq.answers.pop_front()
    }

    /// Completes every pending chain from the current ring contents and
    /// evaluates the queue.
    pub fn flush_deferred(&mut self) {
        let n = self.audio_data_frames;
        if let Some(lo) = self
            .dq
            .chains
            .iter()
            .map(|c| c.next)
            .min()
            .filter(|&lo| lo < n)
        {
            self.advance_chains(lo, n);
        }
        self.try_resolve();
    }

    /// `add_frames`: the short-term histogram update after a full 3 s window.
    pub(super) fn defer_hist_add(&mut self) {
        let interval = self.samples_in_100ms * 30;
        // the C code skips the update when the interval does not fit
        if interval <= self.audio_data_frames {
            let v = self.window_val(interval);
            self.push_event(Event::HistAdd(v));
        }
    }

    /// `filter` is about to overwrite the ring slots `[lo, hi)`: every pending
    /// chain consumes the old values first.
    pub(super) fn advance_chains(&mut self, lo: usize, hi: usize) {
        let ch = self.channels as usize;
        let mut k = 0;
        while k < self.dq.chains.len() {
            let next = self.dq.chains[k].next;
            if next >= hi {
                k += 1;
                continue;
            }
            // chains never lag behind the write position
            assert!(next >= lo, "pending chain fell behind the ring writes");
            let mut e = k + 1;
            while e < self.dq.chains.len() && self.dq.chains[e].next == next {
                e += 1;
            }
            kernels::accumulate_squares_multi(
                self.simd,
                &self.audio_data,
                ch,
                &self.sum_plan,
                next,
                hi,
                &mut self.dq.acc[k * ch..e * ch],
            );
            for c in &mut self.dq.chains[k..e] {
                c.next = hi;
            }
            k = e;
        }
        self.try_resolve();
    }

    /// The energy of `calc_gating_block(fpb, &out)` at the current position:
    /// at once where that is cheap (cache or memo hit, chronological window),
    /// otherwise as a pending chain.
    fn window_val(&mut self, fpb: usize) -> Val {
        let ch = self.channels as usize;
        let idx = self.audio_data_index;
        let n = self.audio_data_frames;
        let p = idx / ch;
        let memo_hit =
            matches!(self.memo, Some((v, i, f, _)) if v == self.version && i == idx && f == fpb);
        let full_prefix = p == 0 && fpb == n && self.pfx_q == n;
        if memo_hit || full_prefix || idx >= fpb * ch {
            let mut s = 0.0;
            self.calc_gating_block(fpb, Some(&mut s));
            return Val::Now(s);
        }
        let key = (self.version, idx, fpb);
        if let Some(k) = self.dq.chains.iter().position(|c| c.key == key) {
            return Val::Chain(k);
        }
        self.extend_prefix(p);
        let k = self.dq.chains.len();
        self.dq.chains.push(Chain {
            next: n - (fpb - p),
            frames_per_block: fpb,
            key,
        });
        self.dq.acc.extend_from_slice(&self.pfx_acc);
        Val::Chain(k)
    }

    fn push_event(&mut self, ev: Event) {
        self.dq.events.push_back(ev);
        self.try_resolve();
    }

    /// Evaluates the queue once no chain is pending any more.
    fn try_resolve(&mut self) {
        let n = self.audio_data_frames;
        if self.dq.chains.iter().any(|c| c.next < n) {
            return;
        }
        let ch = self.channels as usize;
        let energies: Vec<f64> = (0..self.dq.chains.len())
            .map(|k| {
                let fpb = self.dq.chains[k].frames_per_block;
                self.weighted_sum(&self.dq.acc[k * ch..(k + 1) * ch], fpb)
            })
            .collect();
        let energy = |v: Val| match v {
            Val::Now(e) => e,
            Val::Chain(k) => energies[k],
        };
        while let Some(ev) = self.dq.events.pop_front() {
            match ev {
                Event::HistAdd(v) => {
                    let e = energy(v);
                    if e >= self.tables.boundaries[0] {
                        let idx = find_histogram_index(self.tables, e);
                        self.short_term_block_energy_histogram[idx] =
                            self.short_term_block_energy_histogram[idx].wrapping_add(1);
                    }
                }
                Event::Short(v) => {
                    // ff_ebur128_loudness_shortterm (ebur128.c:594-606)
                    let e = energy(v);
                    let out = if e <= 0.0 {
                        f64::NEG_INFINITY
                    } else {
                        energy_to_loudness(e)
                    };
                    self.dq.answers.push_back(Some(out));
                }
                Event::Range => {
                    // ff_ebur128_loudness_range (ebur128.c:708-711)
                    let mut out = 0.0;
                    let r = super::loudness_range_multiple(&[Some(&*self)], &mut out);
                    self.dq.answers.push_back((r == 0).then_some(out));
                }
                Event::Ready(a) => self.dq.answers.push_back(a),
            }
        }
        self.dq.chains.clear();
        self.dq.acc.clear();
    }
}

#[cfg(test)]
mod tests {
    //! Deferred against eager queries of the same port: every answer, in
    //! issue order, and the final state must be bit-identical.

    use super::Ebur128;
    use crate::native::{channel, mode};

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            // splitmix64
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn unit(&mut self) -> f64 {
            (self.next() >> 11) as f64 / (1u64 << 52) as f64 - 1.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Program-like signal: segments of 0.2-2.5 s at -80..-3 dBFS or silence.
    struct Gen {
        rng: Rng,
        rate: f64,
        level: f64,
        left: u64,
    }
    impl Gen {
        fn fill(&mut self, out: &mut Vec<f64>, frames: usize, ch: usize) {
            out.clear();
            for _ in 0..frames {
                if self.left == 0 {
                    self.left =
                        (self.rate * (0.2 + 2.3 * (self.rng.unit() * 0.5 + 0.5))) as u64 + 1;
                    self.level = if self.rng.below(6) == 0 {
                        0.0
                    } else {
                        10f64.powf((-80.0 + 77.0 * (self.rng.unit() * 0.5 + 0.5)) / 20.0)
                    };
                }
                self.left -= 1;
                for c in 0..ch {
                    out.push(self.level * (1.0 - 0.1 * c as f64) * self.rng.unit());
                }
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Chunks {
        /// loudnorm: 3 s, then 100 ms
        Loudnorm,
        /// random sizes in [0, max] frames
        Random(usize),
    }

    #[derive(Clone, Debug)]
    struct Case {
        ch: u32,
        rate: u64,
        window: u64,
        mode: i32,
        secs: f64,
        chunks: Chunks,
        sets: Vec<(u32, i32)>,
        /// `set_channel` before chunk number `k`
        mid: Vec<(usize, u32, i32)>,
        seed: u64,
    }

    const LN_MODE: i32 = mode::I | mode::S | mode::LRA | mode::SAMPLE_PEAK;
    const SENTINEL: u64 = 0x7FF8_DEAD_BEEF_0001;

    fn eager(f: impl FnOnce(&mut f64) -> i32) -> Option<u64> {
        let mut o = f64::from_bits(SENTINEL);
        if f(&mut o) == 0 {
            Some(o.to_bits())
        } else {
            assert_eq!(o.to_bits(), SENTINEL, "error path wrote the output");
            None
        }
    }

    /// Runs the case on an eager and a deferred instance; returns the most
    /// answers that were outstanding at once.
    fn run(case: &Case, simd: bool) -> usize {
        let ctx = format!("{case:?} simd={simd}");
        let ch = case.ch as usize;
        let mut e = Ebur128::new(case.ch, case.rate, case.window, case.mode).unwrap();
        let mut d = Ebur128::new(case.ch, case.rate, case.window, case.mode).unwrap();
        e.simd = simd;
        d.simd = simd;
        for &(c, v) in &case.sets {
            assert_eq!(e.set_channel(c, v), d.set_channel(c, v));
        }
        d.set_deferred(true);

        let total = (case.secs * case.rate as f64) as usize;
        let mut rng = Rng(case.seed ^ 0xA5A5);
        let mut sizes = Vec::new();
        let mut left = total;
        let mut first = true;
        while left > 0 {
            let n = match case.chunks {
                Chunks::Loudnorm if first => 3 * case.rate as usize,
                Chunks::Loudnorm => ((case.rate + 5) / 10) as usize,
                Chunks::Random(max) => rng.below(max as u64 + 1) as usize,
            }
            .min(left);
            first = false;
            sizes.push(n);
            left -= n;
        }

        let mut gen_ = Gen {
            rng: Rng(case.seed),
            rate: case.rate as f64,
            level: 0.0,
            left: 0,
        };
        let mut buf = Vec::new();
        let mut want: Vec<(&str, Option<u64>)> = Vec::new();
        let mut got: Vec<(&str, Option<Option<u64>>)> = Vec::new();
        let mut waiting: std::collections::VecDeque<usize> = Default::default();
        let mut max_waiting = 0;
        let drain = |d: &mut Ebur128,
                     got: &mut Vec<(&str, Option<Option<u64>>)>,
                     waiting: &mut std::collections::VecDeque<usize>| {
            while let Some(a) = d.pop_answer() {
                let i = waiting.pop_front().expect("answer without a query");
                got[i].1 = Some(a.map(f64::to_bits));
            }
        };
        for (k, &n) in sizes.iter().enumerate() {
            for &(at, c, v) in &case.mid {
                if at == k {
                    assert_eq!(e.set_channel(c, v), d.set_channel(c, v), "{ctx}");
                }
            }
            gen_.fill(&mut buf, n, ch);
            e.add_frames(&buf, n);
            d.add_frames(&buf, n);
            // loudnorm's order: range, global, short-term, threshold
            let all = matches!(case.chunks, Chunks::Loudnorm);
            let pick = |rng: &mut Rng| all || rng.below(2) == 0;
            if pick(&mut rng) {
                want.push(("range", eager(|o| e.loudness_range(o))));
                d.queue_range();
                got.push(("range", None));
                waiting.push_back(got.len() - 1);
            }
            if pick(&mut rng) {
                want.push(("global", eager(|o| e.loudness_global(o))));
                got.push(("global", Some(eager(|o| d.loudness_global(o)))));
            }
            if pick(&mut rng) {
                want.push(("short", eager(|o| e.loudness_shortterm(o))));
                d.queue_shortterm();
                got.push(("short", None));
                waiting.push_back(got.len() - 1);
            }
            if pick(&mut rng) {
                want.push(("rel", eager(|o| e.relative_threshold(o))));
                got.push(("rel", Some(eager(|o| d.relative_threshold(o)))));
            }
            // eager calls on the deferred instance in between
            if rng.below(16) == 0 {
                want.push(("eager range", eager(|o| e.loudness_range(o))));
                got.push(("eager range", Some(eager(|o| d.loudness_range(o)))));
            }
            if rng.below(16) == 0 {
                want.push(("eager short", eager(|o| e.loudness_shortterm(o))));
                got.push(("eager short", Some(eager(|o| d.loudness_shortterm(o)))));
            }
            max_waiting = max_waiting.max(waiting.len());
            drain(&mut d, &mut got, &mut waiting);
        }
        d.flush_deferred();
        drain(&mut d, &mut got, &mut waiting);
        assert!(waiting.is_empty(), "{ctx}: unanswered queries");
        assert!(!d.dq.has_chains(), "{ctx}: chains left");
        assert_eq!(want.len(), got.len());
        for (i, (w, g)) in want.iter().zip(&got).enumerate() {
            assert_eq!(w.0, g.0);
            assert_eq!(Some(w.1), g.1, "{ctx}: answer {i} ({}) differs", w.0);
        }

        // final state
        assert_eq!(
            e.short_term_block_energy_histogram[..],
            d.short_term_block_energy_histogram[..],
            "{ctx}"
        );
        assert_eq!(
            e.block_energy_histogram[..],
            d.block_energy_histogram[..],
            "{ctx}"
        );
        d.set_deferred(false);
        assert_eq!(
            eager(|o| e.loudness_range(o)),
            eager(|o| d.loudness_range(o)),
            "{ctx}"
        );
        assert_eq!(
            eager(|o| e.loudness_global(o)),
            eager(|o| d.loudness_global(o)),
            "{ctx}"
        );
        assert_eq!(
            eager(|o| e.relative_threshold(o)),
            eager(|o| d.relative_threshold(o)),
            "{ctx}"
        );
        assert_eq!(
            eager(|o| e.loudness_shortterm(o)),
            eager(|o| d.loudness_shortterm(o)),
            "{ctx}"
        );
        for c in 0..case.ch {
            assert_eq!(
                eager(|o| e.sample_peak(c, o)),
                eager(|o| d.sample_peak(c, o)),
                "{ctx}"
            );
        }
        max_waiting
    }

    fn case(ch: u32, rate: u64, secs: f64, chunks: Chunks, seed: u64) -> Case {
        Case {
            ch,
            rate,
            window: 0,
            mode: LN_MODE,
            secs,
            chunks,
            sets: vec![],
            mid: vec![],
            seed,
        }
    }

    #[test]
    fn deferred_queries_equal_eager_queries() {
        let mut cases = Vec::new();
        for (i, &ch) in [1u32, 2, 3, 5, 6, 8].iter().enumerate() {
            let s = 100 + i as u64;
            cases.push(case(ch, 48000, 11.0, Chunks::Loudnorm, s));
            cases.push(case(ch, 44100, 9.5, Chunks::Random(17_000), s + 10));
            cases.push(case(ch, 48000, 13.0, Chunks::Random(300_000), s + 20));
        }
        // loudnorm's own rate, mono with dual mono, 5.1 with the LFE unused
        cases.push(case(2, 192_000, 8.0, Chunks::Loudnorm, 7));
        cases.push(case(6, 192_000, 7.0, Chunks::Loudnorm, 8));
        let mut c = case(1, 48000, 10.0, Chunks::Loudnorm, 9);
        c.sets = vec![(0, channel::DUAL_MONO)];
        cases.push(c);
        let mut c = case(6, 48000, 10.0, Chunks::Random(9000), 10);
        c.sets = vec![(3, channel::UNUSED)];
        cases.push(c);
        // channel map changes while windows are pending
        let mut c = case(3, 48000, 10.0, Chunks::Loudnorm, 11);
        c.mid = vec![
            (35, 1, channel::UNUSED),
            (52, 1, channel::RIGHT),
            (60, 2, channel::LEFT_SURROUND),
        ];
        cases.push(c);
        // windows shorter than the ring (window 4 s, 3.05 s rounded up),
        // tiny chunks at a low rate, modes without LRA / short-term window
        let mut c = case(2, 48000, 12.0, Chunks::Random(30_000), 12);
        c.window = 4000;
        cases.push(c);
        let mut c = case(4, 44100, 10.0, Chunks::Loudnorm, 13);
        c.window = 3050;
        cases.push(c);
        cases.push(case(2, 8000, 6.0, Chunks::Random(97), 14));
        let mut c = case(2, 48000, 8.0, Chunks::Loudnorm, 15);
        c.mode = mode::I | mode::S | mode::SAMPLE_PEAK;
        cases.push(c);
        let mut c = case(2, 48000, 5.0, Chunks::Random(6000), 16);
        c.mode = mode::I | mode::SAMPLE_PEAK;
        cases.push(c);

        for c in &cases {
            let simd_max = run(c, true);
            let scalar_max = run(c, false);
            assert_eq!(simd_max, scalar_max);
            if matches!(c.chunks, Chunks::Loudnorm) && c.mode == LN_MODE && c.window == 0 {
                // the loudnorm pattern really defers: answers wait for up
                // to a ring cycle
                assert!(simd_max >= 20, "{c:?}: only {simd_max} answers outstanding");
            }
        }
    }
}
