//! Typed bodies of the core packet types.
//!
//! Each `parse` function takes the packet body (everything after the 64-byte header)
//! whose packet hash has already been verified. A body can still be structurally
//! invalid, for example a buggy writer could produce one, and then the function
//! returns a [`MalformedPacket`].

use std::borrow::Cow;

use md5::{Digest, Md5};

use crate::hash::{FileId, Md5Hash};
use crate::packet::{PacketType, array_at};

/// A packet whose hash is valid but whose body does not follow the spec.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("malformed {packet_type} packet: {reason}")]
pub struct MalformedPacket {
    /// The type of the offending packet.
    pub packet_type: PacketType,
    /// Human-readable description of the problem.
    pub reason: String,
}

impl MalformedPacket {
    fn new(packet_type: PacketType, reason: impl Into<String>) -> Self {
        Self {
            packet_type,
            reason: reason.into(),
        }
    }
}

/// Removes the trailing NUL padding from a string field.
fn strip_nul_padding(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    &bytes[..end]
}

/// The Main packet: slice size and the file IDs of the set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainPacket {
    /// Size of every slice in bytes (a multiple of 4).
    pub slice_size: u64,
    /// File IDs of the files protected by recovery data, in Main order.
    pub recovery_file_ids: Vec<FileId>,
    /// File IDs of the files that are only described and checksummed (no recovery).
    pub non_recovery_file_ids: Vec<FileId>,
}

impl MainPacket {
    /// Parses a Main packet body.
    pub fn parse(body: &[u8]) -> Result<Self, MalformedPacket> {
        let err = |reason: String| MalformedPacket::new(PacketType::Main, reason);
        if body.len() < 12 {
            return Err(err(format!(
                "body is {} bytes, need at least 12",
                body.len()
            )));
        }
        let slice_size = u64::from_le_bytes(array_at(body, 0));
        if slice_size == 0 || !slice_size.is_multiple_of(4) {
            return Err(err(format!(
                "slice size {slice_size} is not a positive multiple of 4"
            )));
        }
        let recovery_count = u32::from_le_bytes(array_at(body, 8)) as usize;
        let ids = &body[12..];
        if !ids.len().is_multiple_of(16) {
            return Err(err(format!(
                "file ID area is {} bytes, not a multiple of 16",
                ids.len()
            )));
        }
        let total = ids.len() / 16;
        if recovery_count > total {
            return Err(err(format!(
                "declares {recovery_count} recovery files but holds only {total} file IDs"
            )));
        }
        let mut all: Vec<FileId> = ids
            .chunks_exact(16)
            .map(|c| FileId(array_at(c, 0)))
            .collect();
        let non_recovery_file_ids = all.split_off(recovery_count);
        Ok(Self {
            slice_size,
            recovery_file_ids: all,
            non_recovery_file_ids,
        })
    }

    /// Serialises the body (used for tests now, and for creation later).
    pub fn to_body(&self) -> Vec<u8> {
        let ids = self.recovery_file_ids.len() + self.non_recovery_file_ids.len();
        let mut out = Vec::with_capacity(12 + 16 * ids);
        out.extend_from_slice(&self.slice_size.to_le_bytes());
        out.extend_from_slice(&(self.recovery_file_ids.len() as u32).to_le_bytes());
        for id in self
            .recovery_file_ids
            .iter()
            .chain(&self.non_recovery_file_ids)
        {
            out.extend_from_slice(id.as_bytes());
        }
        out
    }

    /// All file IDs, recovery set first.
    pub fn all_file_ids(&self) -> impl Iterator<Item = &FileId> {
        self.recovery_file_ids
            .iter()
            .chain(&self.non_recovery_file_ids)
    }
}

/// The File Description packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDescPacket {
    /// The file ID, as stored in the packet.
    pub file_id: FileId,
    /// MD5 of the whole file.
    pub md5: Md5Hash,
    /// MD5 of the first 16 KiB of the file (the whole file if it is shorter).
    pub md5_16k: Md5Hash,
    /// File length in bytes.
    pub length: u64,
    /// File name as stored, without NUL padding. Uses `/` as the directory separator.
    pub name: Vec<u8>,
}

impl FileDescPacket {
    /// Parses a File Description packet body.
    pub fn parse(body: &[u8]) -> Result<Self, MalformedPacket> {
        if body.len() < 56 {
            return Err(MalformedPacket::new(
                PacketType::FileDesc,
                format!("body is {} bytes, need at least 56", body.len()),
            ));
        }
        Ok(Self {
            file_id: FileId(array_at(body, 0)),
            md5: Md5Hash(array_at(body, 16)),
            md5_16k: Md5Hash(array_at(body, 32)),
            length: u64::from_le_bytes(array_at(body, 48)),
            name: strip_nul_padding(&body[56..]).to_vec(),
        })
    }

    /// Serialises the body, NUL-padding the name to a multiple of 4.
    pub fn to_body(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(56 + self.name.len() + 3);
        out.extend_from_slice(self.file_id.as_bytes());
        out.extend_from_slice(self.md5.as_bytes());
        out.extend_from_slice(self.md5_16k.as_bytes());
        out.extend_from_slice(&self.length.to_le_bytes());
        out.extend_from_slice(&self.name);
        out.resize(out.len().next_multiple_of(4), 0);
        out
    }

    /// The file name, with invalid UTF-8 replaced. The spec says ASCII, but in
    /// practice clients write UTF-8.
    pub fn name_lossy(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.name)
    }

    /// Recomputes the file ID from the other fields: `MD5(md5_16k || length || name)`,
    /// with the name taken without its NUL padding.
    pub fn compute_file_id(&self) -> FileId {
        let mut ctx = Md5::new();
        ctx.update(self.md5_16k.as_bytes());
        ctx.update(self.length.to_le_bytes());
        ctx.update(&self.name);
        FileId(ctx.finalize().into())
    }
}

/// One entry of an IFSC packet: the checksums of one input slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceChecksum {
    /// MD5 of the slice, zero-padded to the slice size.
    pub md5: Md5Hash,
    /// CRC32 (PKZIP variant) of the slice, zero-padded to the slice size.
    pub crc32: u32,
}

/// The Input File Slice Checksum packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfscPacket {
    /// The file these checksums belong to.
    pub file_id: FileId,
    /// One entry per slice of the file, in order.
    pub checksums: Vec<SliceChecksum>,
}

impl IfscPacket {
    /// Parses an IFSC packet body.
    pub fn parse(body: &[u8]) -> Result<Self, MalformedPacket> {
        let err = |reason: String| MalformedPacket::new(PacketType::Ifsc, reason);
        if body.len() < 16 {
            return Err(err(format!(
                "body is {} bytes, need at least 16",
                body.len()
            )));
        }
        let entries = &body[16..];
        if !entries.len().is_multiple_of(20) {
            return Err(err(format!(
                "checksum area is {} bytes, not a multiple of 20",
                entries.len()
            )));
        }
        Ok(Self {
            file_id: FileId(array_at(body, 0)),
            checksums: entries
                .chunks_exact(20)
                .map(|c| SliceChecksum {
                    md5: Md5Hash(array_at(c, 0)),
                    crc32: u32::from_le_bytes(array_at(c, 16)),
                })
                .collect(),
        })
    }

    /// Serialises the body.
    pub fn to_body(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + 20 * self.checksums.len());
        out.extend_from_slice(self.file_id.as_bytes());
        for c in &self.checksums {
            out.extend_from_slice(c.md5.as_bytes());
            out.extend_from_slice(&c.crc32.to_le_bytes());
        }
        out
    }
}

/// The Creator packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatorPacket {
    /// Client identification, without NUL padding.
    pub text: Vec<u8>,
}

impl CreatorPacket {
    /// Parses a Creator packet body. Every body is valid.
    pub fn parse(body: &[u8]) -> Self {
        Self {
            text: strip_nul_padding(body).to_vec(),
        }
    }

    /// Serialises the body, NUL-padded to a multiple of 4.
    pub fn to_body(&self) -> Vec<u8> {
        let mut out = self.text.clone();
        out.resize(out.len().next_multiple_of(4), 0);
        out
    }

    /// The text, with invalid UTF-8 replaced.
    pub fn text_lossy(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.text)
    }
}

/// The Unicode Filename packet: the name of a file as UTF-16LE.
///
/// It is optional in the spec. par2cmdline writes one for every file whose name is
/// not pure ASCII, and readers should prefer it over the File Description name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnicodeNamePacket {
    /// The file this name belongs to.
    pub file_id: FileId,
    /// The name as UTF-16 code units, without NUL padding.
    pub name: Vec<u16>,
}

impl UnicodeNamePacket {
    /// Builds the packet for `name`.
    pub fn new(file_id: FileId, name: &str) -> Self {
        Self {
            file_id,
            name: name.encode_utf16().collect(),
        }
    }

    /// Parses a Unicode Filename packet body.
    pub fn parse(body: &[u8]) -> Result<Self, MalformedPacket> {
        let err = |reason: String| MalformedPacket::new(PacketType::UniFileN, reason);
        if body.len() < 16 {
            return Err(err(format!(
                "body is {} bytes, need at least 16",
                body.len()
            )));
        }
        let text = &body[16..];
        if !text.len().is_multiple_of(2) {
            return Err(err("name has an odd number of bytes".to_owned()));
        }
        let mut name: Vec<u16> = text
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        while name.last() == Some(&0) {
            name.pop();
        }
        Ok(Self {
            file_id: FileId(array_at(body, 0)),
            name,
        })
    }

    /// Serialises the body: UTF-16LE, NUL-padded to a multiple of 4 bytes.
    pub fn to_body(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + 2 * self.name.len() + 2);
        out.extend_from_slice(self.file_id.as_bytes());
        for unit in &self.name {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.resize(out.len().next_multiple_of(4), 0);
        out
    }

    /// The name, with unpaired surrogates replaced.
    pub fn name_lossy(&self) -> String {
        String::from_utf16_lossy(&self.name)
    }
}

/// Size of the fixed part of a Recovery Slice body (the exponent).
pub const RECV_SLIC_PREFIX_LEN: u64 = 4;

/// Parses the exponent at the start of a Recovery Slice body.
///
/// Only the first 4 bytes of the body are needed. The slice data that follows is
/// never loaded by the parser.
pub fn parse_recv_slic_exponent(prefix: &[u8]) -> Result<u32, MalformedPacket> {
    if prefix.len() < RECV_SLIC_PREFIX_LEN as usize {
        return Err(MalformedPacket::new(
            PacketType::RecvSlic,
            "body is too short for the exponent",
        ));
    }
    Ok(u32::from_le_bytes(array_at(prefix, 0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> FileId {
        FileId([n; 16])
    }

    #[test]
    fn main_round_trip() {
        let main = MainPacket {
            slice_size: 4096,
            recovery_file_ids: vec![id(1), id(2)],
            non_recovery_file_ids: vec![id(3)],
        };
        let body = main.to_body();
        assert_eq!(body.len(), 12 + 48);
        assert_eq!(MainPacket::parse(&body).unwrap(), main);
        assert_eq!(main.all_file_ids().count(), 3);
    }

    #[test]
    fn main_rejects_bad_bodies() {
        assert!(MainPacket::parse(&[0; 8]).is_err());
        let mut body = MainPacket {
            slice_size: 4096,
            recovery_file_ids: vec![id(1)],
            non_recovery_file_ids: vec![],
        }
        .to_body();
        // Slice size not a multiple of 4.
        let mut bad = body.clone();
        bad[0..8].copy_from_slice(&4097u64.to_le_bytes());
        assert!(MainPacket::parse(&bad).is_err());
        // Zero slice size.
        bad[0..8].copy_from_slice(&0u64.to_le_bytes());
        assert!(MainPacket::parse(&bad).is_err());
        // Recovery count larger than the number of IDs.
        let mut bad = body.clone();
        bad[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(MainPacket::parse(&bad).is_err());
        // Truncated ID.
        body.truncate(body.len() - 4);
        assert!(MainPacket::parse(&body).is_err());
    }

    #[test]
    fn file_desc_round_trip_and_padding() {
        let desc = FileDescPacket {
            file_id: id(9),
            md5: Md5Hash([1; 16]),
            md5_16k: Md5Hash([2; 16]),
            length: 12345,
            name: b"dir/a.txt".to_vec(),
        };
        let body = desc.to_body();
        assert_eq!(body.len(), 56 + 12);
        assert_eq!(&body[56 + 9..], &[0, 0, 0]);
        assert_eq!(FileDescPacket::parse(&body).unwrap(), desc);
        assert_eq!(desc.name_lossy(), "dir/a.txt");
        assert!(FileDescPacket::parse(&body[..55]).is_err());
    }

    #[test]
    fn file_desc_file_id_excludes_padding() {
        let mut desc = FileDescPacket {
            file_id: FileId::default(),
            md5: Md5Hash::default(),
            md5_16k: Md5Hash([3; 16]),
            length: 14,
            name: b"small.txt".to_vec(),
        };
        let mut expected_input = Vec::new();
        expected_input.extend_from_slice(&[3; 16]);
        expected_input.extend_from_slice(&14u64.to_le_bytes());
        expected_input.extend_from_slice(b"small.txt");
        let expected = FileId(crate::hash::md5(&expected_input).0);
        assert_eq!(desc.compute_file_id(), expected);
        desc.file_id = expected;
        let reparsed = FileDescPacket::parse(&desc.to_body()).unwrap();
        assert_eq!(reparsed.compute_file_id(), reparsed.file_id);
    }

    #[test]
    fn ifsc_round_trip() {
        let ifsc = IfscPacket {
            file_id: id(4),
            checksums: vec![
                SliceChecksum {
                    md5: Md5Hash([5; 16]),
                    crc32: 0xDEAD_BEEF,
                },
                SliceChecksum {
                    md5: Md5Hash([6; 16]),
                    crc32: 1,
                },
            ],
        };
        let body = ifsc.to_body();
        assert_eq!(body.len(), 16 + 40);
        assert_eq!(IfscPacket::parse(&body).unwrap(), ifsc);
        assert!(IfscPacket::parse(&body[..30]).is_err());
        assert!(IfscPacket::parse(&body[..8]).is_err());
    }

    #[test]
    fn creator_strips_padding() {
        let c = CreatorPacket::parse(b"oxipar 0.1\0\0");
        assert_eq!(c.text_lossy(), "oxipar 0.1");
        assert_eq!(c.to_body(), b"oxipar 0.1\0\0");
        assert_eq!(CreatorPacket::parse(&[0, 0, 0, 0]).text, b"");
    }

    #[test]
    fn unicode_name_round_trip() {
        // Same bytes as par2cmdline writes for "ünï.txt": 14 bytes + 2 of padding.
        let p = UnicodeNamePacket::new(id(1), "ünï.txt");
        let body = p.to_body();
        assert_eq!(&body[16..18], &[0xFC, 0x00]);
        assert_eq!(body.len(), 16 + 16);
        let parsed = UnicodeNamePacket::parse(&body).unwrap();
        assert_eq!(parsed, p);
        assert_eq!(parsed.name_lossy(), "ünï.txt");
        // Characters outside the BMP become surrogate pairs.
        let emoji = UnicodeNamePacket::new(id(2), "a😀");
        assert_eq!(emoji.name.len(), 3);
        assert_eq!(UnicodeNamePacket::parse(&emoji.to_body()).unwrap(), emoji);
        assert!(UnicodeNamePacket::parse(&body[..17]).is_err());
        assert!(UnicodeNamePacket::parse(&body[..10]).is_err());
    }

    #[test]
    fn recv_slic_exponent() {
        assert_eq!(parse_recv_slic_exponent(&7u32.to_le_bytes()).unwrap(), 7);
        assert!(parse_recv_slic_exponent(&[1, 2]).is_err());
    }

    #[test]
    fn strip_padding_keeps_inner_nuls() {
        assert_eq!(strip_nul_padding(b"a\0b\0\0"), b"a\0b");
        assert_eq!(strip_nul_padding(b"\0\0"), b"");
        assert_eq!(strip_nul_padding(b""), b"");
    }
}
