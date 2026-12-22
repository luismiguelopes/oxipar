//! The generic packet envelope: 64-byte header, packet types and packet encoding.

use std::fmt;

use md5::{Digest, Md5};

use crate::hash::{Md5Hash, RecoverySetId};

/// The 8-byte magic sequence that starts every packet.
pub const MAGIC: [u8; 8] = *b"PAR2\0PKT";

/// Size of the packet header in bytes.
pub const HEADER_LEN: usize = 64;

/// Offset of the first byte covered by the packet hash (the Recovery Set ID).
pub const HASHED_FROM: usize = 32;

/// Raw 16-byte type of a Main packet.
pub const TYPE_MAIN: [u8; 16] = *b"PAR 2.0\0Main\0\0\0\0";
/// Raw 16-byte type of a File Description packet.
pub const TYPE_FILE_DESC: [u8; 16] = *b"PAR 2.0\0FileDesc";
/// Raw 16-byte type of an Input File Slice Checksum packet.
pub const TYPE_IFSC: [u8; 16] = *b"PAR 2.0\0IFSC\0\0\0\0";
/// Raw 16-byte type of a Recovery Slice packet.
pub const TYPE_RECV_SLIC: [u8; 16] = *b"PAR 2.0\0RecvSlic";
/// Raw 16-byte type of a Creator packet.
pub const TYPE_CREATOR: [u8; 16] = *b"PAR 2.0\0Creator\0";
/// Raw 16-byte type of a Unicode Filename packet (optional).
pub const TYPE_UNI_FILE_N: [u8; 16] = *b"PAR 2.0\0UniFileN";

/// The type of a packet, as stored at offset 48 of its header.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PacketType {
    /// Main packet: slice size and the list of file IDs.
    Main,
    /// File Description packet.
    FileDesc,
    /// Input File Slice Checksum packet.
    Ifsc,
    /// Recovery Slice packet.
    RecvSlic,
    /// Creator packet.
    Creator,
    /// Unicode Filename packet (optional in the spec).
    UniFileN,
    /// Any other type: an optional or application-specific packet.
    Unknown([u8; 16]),
}

impl PacketType {
    /// Decodes a raw 16-byte type field.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        match &bytes {
            b"PAR 2.0\0Main\0\0\0\0" => Self::Main,
            b"PAR 2.0\0FileDesc" => Self::FileDesc,
            b"PAR 2.0\0IFSC\0\0\0\0" => Self::Ifsc,
            b"PAR 2.0\0RecvSlic" => Self::RecvSlic,
            b"PAR 2.0\0Creator\0" => Self::Creator,
            b"PAR 2.0\0UniFileN" => Self::UniFileN,
            _ => Self::Unknown(bytes),
        }
    }

    /// Returns the raw 16-byte type field.
    pub const fn to_bytes(self) -> [u8; 16] {
        match self {
            Self::Main => TYPE_MAIN,
            Self::FileDesc => TYPE_FILE_DESC,
            Self::Ifsc => TYPE_IFSC,
            Self::RecvSlic => TYPE_RECV_SLIC,
            Self::Creator => TYPE_CREATOR,
            Self::UniFileN => TYPE_UNI_FILE_N,
            Self::Unknown(bytes) => bytes,
        }
    }
}

impl fmt::Display for PacketType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Main => f.write_str("Main"),
            Self::FileDesc => f.write_str("FileDesc"),
            Self::Ifsc => f.write_str("IFSC"),
            Self::RecvSlic => f.write_str("RecvSlic"),
            Self::Creator => f.write_str("Creator"),
            Self::UniFileN => f.write_str("UniFileN"),
            Self::Unknown(bytes) => {
                // Printable ASCII as-is, NUL as `\0`, anything else as `\xNN`.
                f.write_str("Unknown(\"")?;
                for &b in bytes {
                    match b {
                        0 => f.write_str("\\0")?,
                        b'"' | b'\\' => write!(f, "\\{}", b as char)?,
                        0x20..=0x7E => write!(f, "{}", b as char)?,
                        _ => write!(f, "\\x{b:02x}")?,
                    }
                }
                f.write_str("\")")
            }
        }
    }
}

impl fmt::Debug for PacketType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Why a 64-byte header was rejected before its hash could be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HeaderError {
    /// The first 8 bytes are not [`MAGIC`].
    #[error("bad magic")]
    BadMagic,
    /// The length field is smaller than the header itself.
    #[error("packet length {0} is smaller than the 64-byte header")]
    TooShort(u64),
    /// The length field is not a multiple of 4.
    #[error("packet length {0} is not a multiple of 4")]
    Misaligned(u64),
}

/// A decoded packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    /// Length of the whole packet, header included.
    pub length: u64,
    /// MD5 of bytes `[32, length)` of the packet.
    pub hash: Md5Hash,
    /// The recovery set this packet belongs to.
    pub set_id: RecoverySetId,
    /// The packet type.
    pub packet_type: PacketType,
}

impl PacketHeader {
    /// Parses and sanity-checks a header. The packet hash is *not* verified here,
    /// because that needs the body.
    pub fn parse(bytes: &[u8; HEADER_LEN]) -> Result<Self, HeaderError> {
        if bytes[0..8] != MAGIC {
            return Err(HeaderError::BadMagic);
        }
        let length = u64::from_le_bytes(array_at(bytes, 8));
        if length < HEADER_LEN as u64 {
            return Err(HeaderError::TooShort(length));
        }
        if !length.is_multiple_of(4) {
            return Err(HeaderError::Misaligned(length));
        }
        Ok(Self {
            length,
            hash: Md5Hash(array_at(bytes, 16)),
            set_id: RecoverySetId(array_at(bytes, 32)),
            packet_type: PacketType::from_bytes(array_at(bytes, 48)),
        })
    }

    /// Length of the body in bytes.
    pub const fn body_len(&self) -> u64 {
        self.length - HEADER_LEN as u64
    }
}

/// Builds a complete packet (header with a correct hash, plus `body`).
///
/// `body` is zero-padded to a multiple of 4 bytes, as the spec requires.
pub fn encode_packet(set_id: RecoverySetId, packet_type: PacketType, body: &[u8]) -> Vec<u8> {
    let padded_len = body.len().next_multiple_of(4);
    let total = HEADER_LEN + padded_len;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&(total as u64).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]); // hash, filled in below
    out.extend_from_slice(set_id.as_bytes());
    out.extend_from_slice(&packet_type.to_bytes());
    out.extend_from_slice(body);
    out.resize(total, 0);
    let hash: [u8; 16] = Md5::digest(&out[HASHED_FROM..]).into();
    out[16..32].copy_from_slice(&hash);
    out
}

/// Copies `N` bytes starting at `offset`. Every caller checks the bounds first. If a
/// bug ever breaks that, the function returns zeros instead of panicking.
pub(crate) fn array_at<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    let mut out = [0u8; N];
    if let Some(src) = bytes.get(offset..offset.saturating_add(N)) {
        out.copy_from_slice(src);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_bytes(packet: &[u8]) -> [u8; HEADER_LEN] {
        array_at(packet, 0)
    }

    #[test]
    fn type_round_trip() {
        for t in [
            PacketType::Main,
            PacketType::FileDesc,
            PacketType::Ifsc,
            PacketType::RecvSlic,
            PacketType::Creator,
            PacketType::UniFileN,
            PacketType::Unknown(*b"PAR 2.0\0CommASCI"),
        ] {
            assert_eq!(PacketType::from_bytes(t.to_bytes()), t);
        }
    }

    #[test]
    fn unknown_type_display() {
        let t = PacketType::from_bytes(*b"PAR 2.0\0CommASCI");
        assert_eq!(t.to_string(), "Unknown(\"PAR 2.0\\0CommASCI\")");
    }

    #[test]
    fn encode_then_parse_header() {
        let set = RecoverySetId([7; 16]);
        let packet = encode_packet(set, PacketType::Creator, b"abcde");
        assert_eq!(packet.len(), 64 + 8);
        let header = PacketHeader::parse(&header_bytes(&packet)).unwrap();
        assert_eq!(header.length, 72);
        assert_eq!(header.body_len(), 8);
        assert_eq!(header.set_id, set);
        assert_eq!(header.packet_type, PacketType::Creator);
        assert_eq!(header.hash, crate::hash::md5(&packet[32..]));
    }

    #[test]
    fn rejects_bad_magic() {
        let mut packet = encode_packet(RecoverySetId::default(), PacketType::Main, &[]);
        packet[3] = b'3';
        assert_eq!(
            PacketHeader::parse(&header_bytes(&packet)),
            Err(HeaderError::BadMagic)
        );
    }

    #[test]
    fn rejects_short_and_misaligned_lengths() {
        let mut packet = encode_packet(RecoverySetId::default(), PacketType::Main, &[]);
        packet[8..16].copy_from_slice(&60u64.to_le_bytes());
        assert_eq!(
            PacketHeader::parse(&header_bytes(&packet)),
            Err(HeaderError::TooShort(60))
        );
        packet[8..16].copy_from_slice(&66u64.to_le_bytes());
        assert_eq!(
            PacketHeader::parse(&header_bytes(&packet)),
            Err(HeaderError::Misaligned(66))
        );
    }
}
