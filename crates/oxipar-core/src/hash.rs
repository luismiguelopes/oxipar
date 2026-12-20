//! 16-byte MD5-based identifiers used throughout the PAR2 format.

use std::fmt;

use md5::{Digest, Md5};

macro_rules! md5_newtype {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
        pub struct $name(pub [u8; 16]);

        impl $name {
            /// Returns the raw 16 bytes.
            pub const fn as_bytes(&self) -> &[u8; 16] {
                &self.0
            }

            /// Formats the value as 32 lowercase hexadecimal digits.
            pub fn to_hex(&self) -> String {
                self.to_string()
            }
        }

        impl From<[u8; 16]> for $name {
            fn from(bytes: [u8; 16]) -> Self {
                Self(bytes)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for byte in &self.0 {
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({self})", stringify!($name))
            }
        }
    };
}

md5_newtype!(
    /// A plain MD5 digest.
    Md5Hash
);

md5_newtype!(
    /// Identifies one file of a recovery set.
    ///
    /// Computed as `MD5(md5_16k || length_le || name)` (see [`crate::FileDescPacket`]).
    /// Ordering follows the derived byte-wise order; use [`FileId::cmp_numeric`] for the
    /// order the Main packet uses.
    FileId
);

md5_newtype!(
    /// Identifies a recovery set: the MD5 of the Main packet body.
    RecoverySetId
);

impl FileId {
    /// Compares two file IDs as 128-bit little-endian integers, the order par2cmdline
    /// uses when it sorts the file IDs of the Main packet.
    pub fn cmp_numeric(&self, other: &Self) -> std::cmp::Ordering {
        u128::from_le_bytes(self.0).cmp(&u128::from_le_bytes(other.0))
    }
}

/// Computes the MD5 digest of `data`.
pub fn md5(data: &[u8]) -> Md5Hash {
    Md5Hash(Md5::digest(data).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_of_empty_input() {
        assert_eq!(md5(b"").to_hex(), "d41d8cd98f00b204e9800998ecf8427e");
    }

    #[test]
    fn display_is_lowercase_hex() {
        let id = FileId([0xAB; 16]);
        assert_eq!(id.to_string(), "ab".repeat(16));
        assert_eq!(format!("{id:?}"), format!("FileId({})", "ab".repeat(16)));
    }

    #[test]
    fn numeric_order_is_little_endian() {
        let mut low = [0u8; 16];
        low[0] = 0xFF; // least significant byte
        let mut high = [0u8; 16];
        high[15] = 0x01; // most significant byte
        assert_eq!(
            FileId(low).cmp_numeric(&FileId(high)),
            std::cmp::Ordering::Less
        );
    }
}
