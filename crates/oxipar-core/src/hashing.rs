//! Hashing of input files: everything the File Description and IFSC packets need,
//! computed in a single pass over the data.

use std::io::{self, Read};

use md5::{Digest, Md5};

use crate::body::SliceChecksum;
use crate::hash::Md5Hash;

/// Number of leading bytes covered by the "MD5-16k" hash of a file.
pub const MD5_16K_LEN: u64 = 16 * 1024;

/// Read buffer size used by [`hash_reader`].
const READ_CHUNK: usize = 1024 * 1024;

/// Zero bytes used to pad the last slice of a file.
const ZEROS: [u8; 4096] = [0; 4096];

/// The hashes of one input file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHashes {
    /// File length in bytes.
    pub length: u64,
    /// MD5 of the whole file.
    pub md5: Md5Hash,
    /// MD5 of the first 16 KiB (the whole file if it is shorter).
    pub md5_16k: Md5Hash,
    /// MD5 and CRC32 of each slice. The last slice is zero-padded to the slice size.
    pub slices: Vec<SliceChecksum>,
}

/// Incremental hasher: feed the file contents in any number of pieces.
#[derive(Debug, Clone)]
pub struct FileHasher {
    slice_size: u64,
    length: u64,
    full: Md5,
    head: Md5,
    slice_md5: Md5,
    slice_crc: crc32fast::Hasher,
    /// Bytes already fed into the current slice.
    in_slice: u64,
    slices: Vec<SliceChecksum>,
}

impl FileHasher {
    /// Creates a hasher for the given slice size, which must be non-zero.
    pub fn new(slice_size: u64) -> Self {
        Self {
            slice_size: slice_size.max(1),
            length: 0,
            full: Md5::new(),
            head: Md5::new(),
            slice_md5: Md5::new(),
            slice_crc: crc32fast::Hasher::new(),
            in_slice: 0,
            slices: Vec::new(),
        }
    }

    /// Feeds the next bytes of the file.
    pub fn update(&mut self, mut data: &[u8]) {
        self.full.update(data);
        if self.length < MD5_16K_LEN {
            let take = (MD5_16K_LEN - self.length).min(data.len() as u64) as usize;
            self.head.update(&data[..take]);
        }
        self.length += data.len() as u64;

        while !data.is_empty() {
            let room = self.slice_size - self.in_slice;
            let take = room.min(data.len() as u64) as usize;
            let (piece, rest) = data.split_at(take);
            self.slice_md5.update(piece);
            self.slice_crc.update(piece);
            self.in_slice += take as u64;
            data = rest;
            if self.in_slice == self.slice_size {
                self.finish_slice();
            }
        }
    }

    fn finish_slice(&mut self) {
        let md5 = std::mem::take(&mut self.slice_md5);
        let crc = std::mem::take(&mut self.slice_crc);
        self.slices.push(SliceChecksum {
            md5: Md5Hash(md5.finalize().into()),
            crc32: crc.finalize(),
        });
        self.in_slice = 0;
    }

    /// Finishes hashing, zero-padding the last partial slice.
    pub fn finish(mut self) -> FileHashes {
        if self.in_slice > 0 {
            let mut missing = self.slice_size - self.in_slice;
            while missing > 0 {
                let n = missing.min(ZEROS.len() as u64) as usize;
                self.slice_md5.update(&ZEROS[..n]);
                self.slice_crc.update(&ZEROS[..n]);
                missing -= n as u64;
            }
            self.finish_slice();
        }
        FileHashes {
            length: self.length,
            md5: Md5Hash(self.full.finalize().into()),
            md5_16k: Md5Hash(self.head.finalize().into()),
            slices: self.slices,
        }
    }
}

/// Hashes everything `reader` yields.
pub fn hash_reader<R: Read>(mut reader: R, slice_size: u64) -> io::Result<FileHashes> {
    let mut hasher = FileHasher::new(slice_size);
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finish())
}

/// Checksums of one slice of data, zero-padded to `slice_size`.
pub fn slice_checksum(data: &[u8], slice_size: u64) -> SliceChecksum {
    let mut hasher = FileHasher::new(slice_size);
    hasher.update(&data[..data.len().min(slice_size as usize)]);
    hasher
        .finish()
        .slices
        .first()
        .copied()
        .unwrap_or(SliceChecksum {
            md5: Md5Hash::default(),
            crc32: 0,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::md5;

    fn padded(data: &[u8], size: usize) -> Vec<u8> {
        let mut v = data.to_vec();
        v.resize(size, 0);
        v
    }

    #[test]
    fn crc32_is_the_pkzip_variant() {
        // Standard check value of CRC-32/ISO-HDLC.
        let mut h = crc32fast::Hasher::new();
        h.update(b"123456789");
        assert_eq!(h.finalize(), 0xCBF4_3926);
    }

    #[test]
    fn empty_input() {
        let h = hash_reader(&b""[..], 8).unwrap();
        assert_eq!(h.length, 0);
        assert_eq!(h.md5, md5(b""));
        assert_eq!(h.md5_16k, md5(b""));
        assert!(h.slices.is_empty());
    }

    #[test]
    fn slices_and_padding() {
        let data: Vec<u8> = (0..21u8).collect();
        let h = hash_reader(&data[..], 8).unwrap();
        assert_eq!(h.length, 21);
        assert_eq!(h.md5, md5(&data));
        assert_eq!(h.slices.len(), 3);
        assert_eq!(h.slices[0].md5, md5(&data[0..8]));
        assert_eq!(h.slices[1].md5, md5(&data[8..16]));
        assert_eq!(h.slices[2].md5, md5(&padded(&data[16..], 8)));
        assert_eq!(h.slices[2].crc32, crc32fast::hash(&padded(&data[16..], 8)));
    }

    #[test]
    fn exact_multiple_has_no_padding_slice() {
        let data = [7u8; 16];
        let h = hash_reader(&data[..], 8).unwrap();
        assert_eq!(h.slices.len(), 2);
    }

    #[test]
    fn md5_16k_covers_only_the_head() {
        let data: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let h = hash_reader(&data[..], 4096).unwrap();
        assert_eq!(h.md5_16k, md5(&data[..16384]));
        assert_eq!(h.md5, md5(&data));
    }

    #[test]
    fn piecewise_updates_match_one_shot() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i * 7 % 256) as u8).collect();
        let one = hash_reader(&data[..], 1000).unwrap();
        let mut hasher = FileHasher::new(1000);
        for piece in data.chunks(333) {
            hasher.update(piece);
        }
        assert_eq!(hasher.finish(), one);
    }

    #[test]
    fn single_slice_checksum() {
        let c = slice_checksum(b"abc", 8);
        assert_eq!(c.md5, md5(b"abc\0\0\0\0\0"));
        assert_eq!(c.crc32, crc32fast::hash(b"abc\0\0\0\0\0"));
    }
}
