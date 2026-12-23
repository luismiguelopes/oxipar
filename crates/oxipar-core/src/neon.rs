//! Encoder kernel for Apple silicon, with NEON polynomial multiplication (`PMULL`).
//!
//! Words are split into low and high bytes, and `x * f` is computed with three products
//! of 8-bit polynomials (Karatsuba). The products of many inputs are XORed together
//! before a single reduction modulo 0x1100B, so each output is read and written once per
//! group of inputs, instead of once per input as in the generic kernel.
//!
//! There is no `unsafe` here: inside a function with the `neon` target feature, these
//! intrinsics are safe to call. Entering such a function is what needs `unsafe`, and that
//! is done in `crate::simd`, which also decides when this kernel is used.

use std::arch::aarch64::*;

use crate::encoder::WORDS;

/// Inputs summed before a reduction. Their split chunks (384 bytes each) take 24 KiB, which
/// leaves room for the rest in the L1 cache.
const GROUP: usize = 64;
/// Blocks of 16 words in a chunk.
const BLOCKS: usize = WORDS / 16;

/// Low bytes, high bytes, and their XOR, of 16 words.
type Split = [uint8x16_t; 3];
/// Sums of the low, high and middle products, for the words 0..8 and 8..16.
type Sums = [uint16x8_t; 6];

#[inline]
#[target_feature(enable = "neon")]
fn load(w: &[u16]) -> uint16x8_t {
    let w = &w[..8];
    let half = |w: &[u16]| {
        u64::from(w[0]) | u64::from(w[1]) << 16 | u64::from(w[2]) << 32 | u64::from(w[3]) << 48
    };
    vcombine_u16(vcreate_u16(half(&w[..4])), vcreate_u16(half(&w[4..])))
}

#[inline]
#[target_feature(enable = "neon")]
fn xor_store(w: &mut [u16], v: uint16x8_t) {
    let w = &mut w[..8];
    let v = vreinterpretq_u64_u16(veorq_u16(load(w), v));
    let (a, b) = (vgetq_lane_u64::<0>(v), vgetq_lane_u64::<1>(v));
    for i in 0..4 {
        w[i] = (a >> (16 * i)) as u16;
        w[4 + i] = (b >> (16 * i)) as u16;
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn split(w: &[u16]) -> Split {
    let a = vreinterpretq_u8_u16(load(&w[..8]));
    let b = vreinterpretq_u8_u16(load(&w[8..16]));
    let (lo, hi) = (vuzp1q_u8(a, b), vuzp2q_u8(a, b));
    [lo, hi, veorq_u8(lo, hi)]
}

#[inline]
#[target_feature(enable = "neon")]
fn accumulate(sums: &mut Sums, x: &Split, f: &[poly8x16_t; 3]) {
    for k in 0..3 {
        let x = vreinterpretq_p8_u8(x[k]);
        let low = vmull_p8(vget_low_p8(x), vget_low_p8(f[k]));
        let high = vmull_high_p8(x, f[k]);
        sums[2 * k] = veorq_u16(sums[2 * k], vreinterpretq_u16_p16(low));
        sums[2 * k + 1] = veorq_u16(sums[2 * k + 1], vreinterpretq_u16_p16(high));
    }
}

/// `low + high * 2^16 + (mid + low + high) * 2^8`, reduced modulo 0x1100B.
#[inline]
#[target_feature(enable = "neon")]
fn reduce(low: uint16x8_t, high: uint16x8_t, mid: uint16x8_t) -> uint16x8_t {
    let mid = veorq_u16(mid, veorq_u16(low, high));
    let low = veorq_u16(low, vshlq_n_u16::<8>(mid));
    let high = veorq_u16(high, vshrq_n_u16::<8>(mid));
    // 2^16 = 2^12 + 2^3 + 2 + 1. `t` is `high` plus what those shifts carry out.
    let c = veorq_u16(vshrq_n_u16::<13>(high), vshrq_n_u16::<4>(high));
    let c = veorq_u16(c, veorq_u16(vshrq_n_u16::<4>(c), vshrq_n_u16::<8>(c)));
    let t = veorq_u16(high, c);
    let a = veorq_u16(t, vshlq_n_u16::<1>(t));
    let b = veorq_u16(vshlq_n_u16::<3>(t), vshlq_n_u16::<12>(t));
    veorq_u16(low, veorq_u16(a, b))
}

/// Same contract and result as `encoder::encode_chunks_generic`.
#[target_feature(enable = "neon")]
pub(crate) fn encode_chunks_pmull(
    outputs: &mut [u16],
    inputs: &[u16],
    stride: usize,
    factors: &[Vec<u16>],
) {
    let count = factors.first().map_or(0, Vec::len);
    if count == 0 {
        return;
    }
    // Per group: for each output, the factor bytes of every input.
    let split_factors: Vec<Vec<[u8; 3]>> = factors
        .chunks(GROUP)
        .map(|group| {
            let mut v = Vec::with_capacity(count * group.len());
            for o in 0..count {
                v.extend(group.iter().map(|row| {
                    let [lo, hi] = row[o].to_le_bytes();
                    [lo, hi, lo ^ hi]
                }));
            }
            v
        })
        .collect();
    let zero = vdupq_n_u16(0);
    let mut prepared = vec![[vdupq_n_u8(0); 3]; GROUP * BLOCKS];
    for (out_group, in_group) in outputs
        .chunks_exact_mut(count * WORDS)
        .zip(inputs.chunks_exact(stride * WORDS))
    {
        let in_group = &in_group[..factors.len() * WORDS];
        for (data, fs) in in_group.chunks(GROUP * WORDS).zip(&split_factors) {
            let n = data.len() / WORDS;
            for (i, x) in data.chunks_exact(WORDS).enumerate() {
                for (b, w) in x.chunks_exact(16).enumerate() {
                    prepared[b * n + i] = split(w);
                }
            }
            for (out, fs) in out_group.chunks_exact_mut(WORDS).zip(fs.chunks_exact(n)) {
                // Two blocks at a time share the loading of the factors.
                for (w, xs) in out
                    .chunks_exact_mut(32)
                    .zip(prepared[..n * BLOCKS].chunks_exact(2 * n))
                {
                    let (x0, x1) = xs.split_at(n);
                    let (mut s0, mut s1) = ([zero; 6], [zero; 6]);
                    for ((x0, x1), f) in x0.iter().zip(x1).zip(fs) {
                        let f = [vdupq_n_p8(f[0]), vdupq_n_p8(f[1]), vdupq_n_p8(f[2])];
                        accumulate(&mut s0, x0, &f);
                        accumulate(&mut s1, x1, &f);
                    }
                    let (w0, w1) = w.split_at_mut(16);
                    for (w, s) in [(w0, s0), (w1, s1)] {
                        let (a, b) = w.split_at_mut(8);
                        xor_store(a, reduce(s[0], s[2], s[4]));
                        xor_store(b, reduce(s[1], s[3], s[5]));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::encode_chunks_generic;
    use crate::simd::encode_chunks_neon;

    fn words(n: usize, seed: u64) -> Vec<u16> {
        let mut s = 2 * seed + 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as u16
            })
            .collect()
    }

    /// Every word times every single-bit factor, a few awkward ones and random ones,
    /// against the reference tables.
    #[test]
    fn every_word_matches_the_tables() {
        let all: Vec<u16> = (0..=u16::MAX).collect();
        let mut factors: Vec<u16> = (0..16).map(|b| 1 << b).collect();
        factors.extend([0, 0xFFFF, 0x100B, 0x8001, 0x00FF, 0xFF00]);
        factors.extend(words(50, 3));
        let mut out = vec![0u16; all.len() * factors.len()];
        encode_chunks_neon(&mut out, &all, 1, std::slice::from_ref(&factors));
        for (c, group) in out.chunks_exact(factors.len() * WORDS).enumerate() {
            for (chunk, &f) in group.chunks_exact(WORDS).zip(&factors) {
                for (w, &got) in chunk.iter().enumerate() {
                    let x = (c * WORDS + w) as u16;
                    assert_eq!(got, crate::gf16::mul(x, f), "{x} * {f}");
                }
            }
        }
    }

    /// Input counts around the group size, unused input slots, few and many outputs.
    #[test]
    fn matches_the_generic_kernel() {
        for (used, stride, count) in [
            (1, 1, 1),
            (3, 5, 2),
            (16, 16, 40),
            (GROUP - 1, GROUP, 13),
            (GROUP, GROUP, 3),
            (GROUP + 1, 70, 12),
            (3 * GROUP + 8, 200, 7),
        ] {
            let inputs = words(3 * stride * WORDS, 9);
            let factors: Vec<Vec<u16>> = (0..used).map(|i| words(count, i as u64)).collect();
            let start = words(3 * count * WORDS, 5);
            let (mut expected, mut got) = (start.clone(), start);
            encode_chunks_generic(&mut expected, &inputs, stride, &factors);
            encode_chunks_neon(&mut got, &inputs, stride, &factors);
            assert!(
                got == expected,
                "{used} inputs of {stride}, {count} outputs"
            );
        }
    }
}
