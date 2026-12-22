//! Arithmetic in GF(2^16) with the PAR 2.0 generator polynomial
//! x^16 + x^12 + x^3 + x + 1 (0x1100B).
//!
//! This is the simple, table-driven reference implementation. Addition is XOR.
//! Multiplication uses log/antilog tables, and bulk multiply-accumulate over a slice
//! uses two 256-entry tables per factor. The fast encoder (`encoder.rs`) must match
//! it exactly: it is tested against `recovery::ReferenceEncoder`, built on these tables.

use std::sync::LazyLock;

/// The generator polynomial, including the x^16 term.
pub const POLYNOMIAL: u32 = 0x1100B;

/// Order of the multiplicative group: every non-zero element `a` has `a^ORDER == 1`.
pub const ORDER: u32 = 65535;

struct Tables {
    /// `log[a]` for a != 0. `log[0]` is unused.
    log: Vec<u16>,
    /// `exp[i] = 2^i`, for `i` in `0..2*ORDER` so sums of two logs need no reduction.
    exp: Vec<u16>,
}

static TABLES: LazyLock<Tables> = LazyLock::new(|| {
    let mut log = vec![0u16; 1 << 16];
    let mut exp = vec![0u16; 2 * ORDER as usize];
    let mut x: u32 = 1;
    for i in 0..ORDER as usize {
        exp[i] = x as u16;
        exp[i + ORDER as usize] = x as u16;
        log[x as usize] = i as u16;
        x <<= 1;
        if x & 0x10000 != 0 {
            x ^= POLYNOMIAL;
        }
    }
    Tables { log, exp }
});

/// Multiplies two field elements.
pub fn mul(a: u16, b: u16) -> u16 {
    if a == 0 || b == 0 {
        return 0;
    }
    let t = &*TABLES;
    t.exp[t.log[a as usize] as usize + t.log[b as usize] as usize]
}

/// Raises 2 (the generator) to the power `e`.
pub fn exp2(e: u64) -> u16 {
    TABLES.exp[(e % u64::from(ORDER)) as usize]
}

/// Discrete logarithm base 2 of a non-zero element. Returns `None` for 0.
pub fn log2(a: u16) -> Option<u16> {
    (a != 0).then(|| TABLES.log[a as usize])
}

/// Raises `a` to the power `e`.
#[cfg(test)]
pub fn pow(a: u16, e: u32) -> u16 {
    match log2(a) {
        None if e == 0 => 1,
        None => 0,
        Some(l) => exp2(u64::from(l) * u64::from(e)),
    }
}

/// Multiplicative inverse of a non-zero element. Returns `None` for 0.
pub fn inv(a: u16) -> Option<u16> {
    log2(a).map(|l| exp2(u64::from(ORDER) - u64::from(l)))
}

/// `dst[k] ^= f * src[k]` for vectors of field elements.
pub fn mul_add_words(dst: &mut [u16], src: &[u16], f: u16) {
    let Some(lf) = log2(f) else {
        return;
    };
    let t = &*TABLES;
    for (d, &s) in dst.iter_mut().zip(src) {
        if s != 0 {
            *d ^= t.exp[lf as usize + t.log[s as usize] as usize];
        }
    }
}

/// `v[k] = f * v[k]` for a vector of field elements.
pub fn scale_words(v: &mut [u16], f: u16) {
    for x in v.iter_mut() {
        *x = mul(*x, f);
    }
}

/// Logarithms (base 2) of the constants of the first `count` input slices.
///
/// The spec assigns input slice `i` the constant `2^n_i`, where `n_i` is the `i`-th
/// positive integer not divisible by 3, 5, 17 or 257. Those are exactly the
/// exponents for which `2^n` has the full order 65535. There are 32768 of them.
pub fn input_constant_logs(count: usize) -> Vec<u16> {
    (1..ORDER)
        .filter(|n| [3, 5, 17, 257].iter().all(|&p| !n.is_multiple_of(p)))
        .take(count)
        .map(|n| n as u16)
        .collect()
}

/// The factor by which input slice `i` is multiplied in the recovery slice with
/// exponent `e`: `c_i^e = 2^(n_i * e)`.
pub fn recovery_factor(constant_log: u16, exponent: u32) -> u16 {
    exp2(u64::from(constant_log) * u64::from(exponent))
}

/// Multiplication by a fixed factor via two 256-entry tables.
#[cfg(test)]
#[derive(Clone)]
pub struct MulTable {
    low: [u16; 256],
    high: [u16; 256],
}

#[cfg(test)]
impl std::fmt::Debug for MulTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MulTable")
            .field("factor", &self.low[1])
            .finish()
    }
}

#[cfg(test)]
impl MulTable {
    /// Builds the tables for `factor`.
    pub fn new(factor: u16) -> Self {
        let mut low = [0u16; 256];
        let mut high = [0u16; 256];
        for b in 0..256u16 {
            low[b as usize] = mul(factor, b);
            high[b as usize] = mul(factor, b << 8);
        }
        Self { low, high }
    }

    /// Multiplies one element.
    pub fn mul(&self, w: u16) -> u16 {
        self.low[(w & 0xFF) as usize] ^ self.high[(w >> 8) as usize]
    }

    /// `dst ^= factor * src`, treating both as little-endian 16-bit words.
    ///
    /// Only the overlapping whole words are processed: a shorter `src` behaves as
    /// if zero-padded, which is exactly how PAR2 pads the last slice of a file.
    pub fn mul_add(&self, dst: &mut [u8], src: &[u8]) {
        for (d, s) in dst.chunks_exact_mut(2).zip(src.chunks_exact(2)) {
            let product = self.mul(u16::from_le_bytes([s[0], s[1]]));
            let [lo, hi] = product.to_le_bytes();
            d[0] ^= lo;
            d[1] ^= hi;
        }
        // An odd trailing source byte is the low byte of a word whose high byte is 0.
        if src.len() % 2 == 1 && src.len() < dst.len() {
            let i = src.len() - 1;
            let product = self.mul(u16::from(src[i]));
            let [lo, hi] = product.to_le_bytes();
            dst[i] ^= lo;
            dst[i + 1] ^= hi;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bit-by-bit multiplication, independent of the tables.
    fn slow_mul(a: u16, b: u16) -> u16 {
        let (mut a, mut b, mut r) = (u32::from(a), u32::from(b), 0u32);
        while b != 0 {
            if b & 1 != 0 {
                r ^= a;
            }
            b >>= 1;
            a <<= 1;
            if a & 0x10000 != 0 {
                a ^= POLYNOMIAL;
            }
        }
        r as u16
    }

    #[test]
    fn two_generates_the_whole_group() {
        let mut seen = vec![false; 1 << 16];
        for e in 0..u64::from(ORDER) {
            let v = exp2(e);
            assert!(!seen[v as usize], "2^{e} repeats");
            seen[v as usize] = true;
        }
        assert!(!seen[0]);
        assert_eq!(exp2(u64::from(ORDER)), 1);
    }

    #[test]
    fn table_mul_matches_bitwise_mul() {
        let mut state = 0x1234_5678u32;
        for _ in 0..200_000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let (a, b) = ((state >> 16) as u16, state as u16);
            assert_eq!(mul(a, b), slow_mul(a, b), "{a} * {b}");
        }
        for a in [0u16, 1, 2, 0x8000, 0xFFFF] {
            for b in [0u16, 1, 2, 0x8000, 0xFFFF] {
                assert_eq!(mul(a, b), slow_mul(a, b));
            }
        }
    }

    #[test]
    fn field_laws() {
        for a in [1u16, 2, 3, 0x100B, 0xFFFF, 12345] {
            let ia = inv(a).unwrap();
            assert_eq!(mul(a, ia), 1);
            assert_eq!(pow(a, 0), 1);
            assert_eq!(pow(a, 1), a);
            assert_eq!(pow(a, 3), mul(a, mul(a, a)));
            assert_eq!(pow(a, ORDER), 1);
        }
        assert_eq!(inv(0), None);
        assert_eq!(pow(0, 0), 1);
        assert_eq!(pow(0, 5), 0);
        // 2^16 reduced by the polynomial.
        assert_eq!(exp2(16), 0x100B);
    }

    #[test]
    fn input_constants_match_the_spec() {
        let logs = input_constant_logs(11);
        let constants: Vec<u16> = logs.iter().map(|&l| exp2(u64::from(l))).collect();
        // The list printed in the PAR 2.0 specification.
        assert_eq!(
            constants,
            [2, 4, 16, 128, 256, 2048, 8192, 16384, 4107, 32856, 17132]
        );
        assert_eq!(input_constant_logs(usize::MAX).len(), 32768);
    }

    #[test]
    fn recovery_factor_is_constant_to_the_exponent() {
        for &l in &input_constant_logs(50) {
            let c = exp2(u64::from(l));
            for e in [0u32, 1, 2, 7, 1000, 65534] {
                assert_eq!(recovery_factor(l, e), pow(c, e));
            }
        }
    }

    #[test]
    fn mul_table_matches_mul() {
        for f in [0u16, 1, 2, 0x100B, 0xBEEF] {
            let t = MulTable::new(f);
            for w in [0u16, 1, 0xFF, 0x100, 0xABCD, 0xFFFF] {
                assert_eq!(t.mul(w), mul(f, w));
            }
        }
    }

    #[test]
    fn word_vector_helpers() {
        let src = [0u16, 1, 2, 0xFFFF, 0x1234];
        let mut dst = [5u16, 6, 7, 8, 9];
        mul_add_words(&mut dst, &src, 0xBEEF);
        for k in 0..5 {
            assert_eq!(dst[k], [5u16, 6, 7, 8, 9][k] ^ mul(0xBEEF, src[k]));
        }
        let before = dst;
        mul_add_words(&mut dst, &src, 0);
        assert_eq!(dst, before);
        let mut v = src;
        scale_words(&mut v, 3);
        assert_eq!(v, src.map(|x| mul(x, 3)));
    }

    #[test]
    fn mul_add_uses_little_endian_words_and_pads() {
        let t = MulTable::new(3);
        let mut dst = [0u8; 6];
        // Words: 0x0201, then a lone byte 0x05 (padded to 0x0005).
        t.mul_add(&mut dst, &[0x01, 0x02, 0x05]);
        let w0 = u16::from_le_bytes([dst[0], dst[1]]);
        let w1 = u16::from_le_bytes([dst[2], dst[3]]);
        assert_eq!(w0, mul(3, 0x0201));
        assert_eq!(w1, mul(3, 0x0005));
        assert_eq!(&dst[4..], &[0, 0]);
        // Accumulating the same thing twice cancels out (characteristic 2).
        t.mul_add(&mut dst, &[0x01, 0x02, 0x05]);
        assert_eq!(dst, [0u8; 6]);
    }
}
