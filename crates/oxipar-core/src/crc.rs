//! CRC32 helpers for searching slices at any byte offset.
//!
//! PAR2 uses the common CRC-32 (IEEE 802.3, reflected, initial value and final XOR
//! `0xFFFFFFFF`), the one `crc32fast` computes. Two extra operations are needed:
//!
//! - **Rolling** the CRC of a fixed-size window forward by one byte, in O(1), to find
//!   slices that are no longer where they should be.
//! - **Zero extension**: the CRC of `data` followed by `n` zero bytes, without
//!   feeding the zeros, for the zero-padded last slice of a file.
//!
//! Both rest on the CRC being affine over GF(2). Appending a zero byte to the
//! register is a linear map, so appending `n` zeros is that map's `n`-th power,
//! computed by repeated squaring of a 32x32 bit matrix (as zlib's `crc32_combine`
//! does).

/// The reflected CRC-32 polynomial.
const POLY: u32 = 0xEDB8_8320;

/// Byte-at-a-time lookup table.
static TABLE: [u32; 256] = make_table();

const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// Feeds one byte into a raw CRC register (no initial value, no final XOR).
#[inline]
fn step(register: u32, byte: u8) -> u32 {
    (register >> 8) ^ TABLE[((register ^ u32::from(byte)) & 0xFF) as usize]
}

/// A linear map on 32-bit registers, stored as the images of the 32 unit vectors.
#[derive(Clone, Copy)]
struct Matrix([u32; 32]);

impl Matrix {
    fn identity() -> Self {
        let mut m = [0u32; 32];
        for (i, column) in m.iter_mut().enumerate() {
            *column = 1 << i;
        }
        Matrix(m)
    }

    /// The map "append one zero byte".
    fn zero_byte() -> Self {
        let mut m = [0u32; 32];
        for (i, column) in m.iter_mut().enumerate() {
            *column = step(1 << i, 0);
        }
        Matrix(m)
    }

    fn apply(&self, mut v: u32) -> u32 {
        let mut out = 0;
        let mut i = 0;
        while v != 0 {
            if v & 1 == 1 {
                out ^= self.0[i];
            }
            v >>= 1;
            i += 1;
        }
        out
    }

    /// `self` followed by `other`.
    fn then(&self, other: &Matrix) -> Matrix {
        let mut m = [0u32; 32];
        for (column, &v) in m.iter_mut().zip(&self.0) {
            *column = other.apply(v);
        }
        Matrix(m)
    }

    /// The map "append `n` zero bytes".
    fn zeros(mut n: u64) -> Matrix {
        let mut result = Matrix::identity();
        let mut power = Matrix::zero_byte();
        while n != 0 {
            if n & 1 == 1 {
                result = result.then(&power);
            }
            power = power.then(&power);
            n >>= 1;
        }
        result
    }
}

/// CRC-32 of `crc_of_data`'s data followed by `zeros` zero bytes.
pub(crate) fn extend_with_zeros(crc_of_data: u32, zeros: u64) -> u32 {
    Matrix::zeros(zeros).apply(crc_of_data ^ 0xFFFF_FFFF) ^ 0xFFFF_FFFF
}

/// Rolls the CRC-32 of a window of fixed length along a byte stream.
#[derive(Debug, Clone)]
pub(crate) struct RollingCrc {
    /// Contribution of the byte leaving the window: `raw(b ++ zeros(len))`.
    outgoing: Box<[u32; 256]>,
    /// `crc(window) = raw(window) ^ offset` for every window of this length.
    offset: u32,
}

impl RollingCrc {
    /// Prepares rolling for windows of `len` bytes.
    pub(crate) fn new(len: u64) -> Self {
        let zeros = Matrix::zeros(len);
        let mut outgoing = Box::new([0u32; 256]);
        for (b, entry) in outgoing.iter_mut().enumerate() {
            *entry = zeros.apply(TABLE[b]);
        }
        Self {
            outgoing,
            offset: zeros.apply(0xFFFF_FFFF) ^ 0xFFFF_FFFF,
        }
    }

    /// Converts the CRC-32 of a window into the register used for rolling.
    pub(crate) fn register(&self, crc: u32) -> u32 {
        crc ^ self.offset
    }

    /// Converts a rolling register back into the window's CRC-32.
    pub(crate) fn crc(&self, register: u32) -> u32 {
        register ^ self.offset
    }

    /// Moves the window one byte forward: `out` leaves it, `incoming` enters it.
    #[inline]
    pub(crate) fn roll(&self, register: u32, out: u8, incoming: u8) -> u32 {
        step(register, incoming) ^ self.outgoing[usize::from(out)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(n: usize) -> Vec<u8> {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as u8
            })
            .collect()
    }

    #[test]
    fn table_matches_crc32fast() {
        let d = data(1000);
        let mut register = 0xFFFF_FFFF;
        for &b in &d {
            register = step(register, b);
        }
        assert_eq!(register ^ 0xFFFF_FFFF, crc32fast::hash(&d));
    }

    #[test]
    fn rolling_matches_direct_crc() {
        let d = data(5000);
        for len in [1usize, 2, 4, 7, 64, 1000, 4096] {
            let roller = RollingCrc::new(len as u64);
            let mut register = roller.register(crc32fast::hash(&d[..len]));
            for start in 1..=(d.len() - len) {
                register = roller.roll(register, d[start - 1], d[start + len - 1]);
                assert_eq!(
                    roller.crc(register),
                    crc32fast::hash(&d[start..start + len]),
                    "len {len}, start {start}"
                );
            }
        }
    }

    #[test]
    fn zero_extension_matches_padding() {
        let d = data(300);
        for zeros in [0usize, 1, 3, 100, 4093, 70_000] {
            let mut padded = d.clone();
            padded.resize(d.len() + zeros, 0);
            assert_eq!(
                extend_with_zeros(crc32fast::hash(&d), zeros as u64),
                crc32fast::hash(&padded),
                "zeros {zeros}"
            );
        }
        // Empty data padded with zeros.
        assert_eq!(
            extend_with_zeros(crc32fast::hash(&[]), 4096),
            crc32fast::hash(&[0u8; 4096])
        );
    }
}
