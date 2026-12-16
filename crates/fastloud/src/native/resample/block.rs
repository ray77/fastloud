// SPDX-License-Identifier: LGPL-2.1-or-later
//! Loop skeleton shared by the SIMD `resample_common` kernels (`neon`, `x86`):
//! several output samples and channels form one block of independent
//! accumulator chains, which hides the latency of the multiply-adds. Every
//! output sample still executes exactly the operations of its scalar model.

use super::filter::{ResampleContext, Sample, walk};

/// Output samples per block (independent accumulator chains per channel).
pub(super) const K: usize = 4;
/// Channels per block: the filter vectors of a row are loaded once and
/// reused for `G` channels (all channels share the `index`/`frac` sequence).
pub(super) const G: usize = 3;

/// Walks the `index`/`frac` sequence once; every `K` outputs (and the tail)
/// are handed to `run(bank, pending, first_output, src_chunk, dst_chunk)`
/// for each chunk of up to `G` channels. `pending` holds `(sample_index,
/// filter_offset)` per output.
///
/// `read_len` is how many source samples and filter taps the kernel loads per
/// output (`filter_length`, or more if it only loads whole vectors). `drive`
/// asserts that this range lies within the source and the filter bank, and
/// that the outputs lie within `dsts`.
#[inline(always)]
pub(super) fn drive<T: Sample>(
    c: &mut ResampleContext<T>,
    dsts: &mut [&mut [T]],
    srcs: &[&[T]],
    n: usize,
    update_ctx: bool,
    read_len: usize,
    run: impl Fn(&[T], &[(usize, usize)], usize, &[&[T]], &mut [&mut [T]]),
) -> usize {
    assert_eq!(dsts.len(), srcs.len());
    for d in dsts.iter() {
        assert!(d.len() >= n);
    }
    let mut pend = [(0usize, 0usize); K];
    let mut np = 0usize;
    let mut next = 0usize;
    let mut flush = |c: &ResampleContext<T>, pend: &[(usize, usize)], next: usize| {
        for p in pend {
            for s in srcs {
                assert!(p.0 + read_len <= s.len());
            }
            assert!(p.1 + read_len <= c.filter_bank.len());
        }
        for (dc, sc) in dsts.chunks_mut(G).zip(srcs.chunks(G)) {
            run(&c.filter_bank, pend, next, sc, dc);
        }
    };
    let ret = walk(c, n, update_ctx, |c, filter_off, si, _di, _frac| {
        pend[np] = (si, filter_off);
        np += 1;
        if np == K {
            flush(c, &pend, next);
            next += K;
            np = 0;
        }
    });
    if np > 0 {
        // the walk borrowed `c` mutably; only the filter bank is needed here
        let pe = pend;
        for (j, p) in pe[..np].iter().enumerate() {
            flush(c, std::slice::from_ref(p), next + j);
        }
    }
    ret
}

/// Dispatch on (outputs in block, channels in chunk) to a monomorphised block
/// `blk::<KK, GG>(sb, so, fb, fo, fl, ob, d0)`: source `sb[g] + so[k]`, filter
/// row `fb + fo[k]`, `fl` taps, output `ob[g][d0 + k]`.
macro_rules! dispatch {
    ($blk:ident, $bank:expr, $pend:expr, $d0:expr, $sc:expr, $dc:expr, $fl:expr, $T:ty) => {{
        let fb = $bank.as_ptr();
        macro_rules! go {
            ($kk:literal, $gg:literal) => {{
                let sb: [*const $T; $gg] = std::array::from_fn(|g| $sc[g].as_ptr());
                let ob: [*mut $T; $gg] = std::array::from_fn(|g| $dc[g].as_mut_ptr());
                let so: [usize; $kk] = std::array::from_fn(|k| $pend[k].0);
                let fo: [usize; $kk] = std::array::from_fn(|k| $pend[k].1);
                // SAFETY: bounds asserted in `drive` for every (output, channel).
                unsafe { $blk::<$kk, $gg>(sb, so, fb, fo, $fl, ob, $d0) }
            }};
        }
        match ($pend.len(), $sc.len()) {
            (1, 1) => go!(1, 1),
            (1, 2) => go!(1, 2),
            (1, 3) => go!(1, 3),
            (4, 1) => go!(4, 1),
            (4, 2) => go!(4, 2),
            (4, 3) => go!(4, 3),
            _ => unreachable!(),
        }
    }};
}
pub(super) use dispatch;
