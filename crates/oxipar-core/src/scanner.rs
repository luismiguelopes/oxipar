//! Low-level packet scanner over any `Read + Seek` source.
//!
//! The scanner finds packets anywhere in a stream, including after garbage or
//! damaged data, by searching for the packet magic. It verifies each packet's MD5.
//! A damaged packet is reported, and the search resumes one byte after its start,
//! so a corrupted length field cannot hide the packets that follow it.

use std::io::{self, Read, Seek, SeekFrom};

use md5::{Digest, Md5};

use crate::body::{
    CreatorPacket, FileDescPacket, IfscPacket, MainPacket, MalformedPacket, RECV_SLIC_PREFIX_LEN,
    UnicodeNamePacket, parse_recv_slic_exponent,
};
use crate::hash::RecoverySetId;
use crate::packet::{HASHED_FROM, HEADER_LEN, HeaderError, MAGIC, PacketHeader, PacketType};

/// Largest body that is loaded into memory for the core non-recovery packets.
///
/// A Main packet for 32768 files is 512 KiB, and an IFSC packet for 32768 slices is
/// 640 KiB. 64 MiB leaves generous headroom while bounding memory use when a damaged
/// length field claims a huge packet.
pub const MAX_IN_MEMORY_BODY: u64 = 64 * 1024 * 1024;

/// Buffer size used when hashing and searching.
const CHUNK: usize = 1024 * 1024;

/// Where a Recovery Slice's data lives in its source. The data is never loaded by
/// the scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoverySliceRef {
    /// The recovery exponent.
    pub exponent: u32,
    /// Absolute offset of the first data byte in the source.
    pub data_offset: u64,
    /// Number of data bytes (should equal the slice size).
    pub data_len: u64,
}

/// The decoded contents of a valid packet.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PacketBody {
    /// A Main packet.
    Main(MainPacket),
    /// A File Description packet.
    FileDesc(FileDescPacket),
    /// An Input File Slice Checksum packet.
    Ifsc(IfscPacket),
    /// A Recovery Slice packet (data left in the source).
    RecvSlic(RecoverySliceRef),
    /// A Creator packet.
    Creator(CreatorPacket),
    /// A Unicode Filename packet.
    UniFileN(UnicodeNamePacket),
    /// A packet of a type this crate does not interpret. It was skipped.
    Unknown([u8; 16]),
}

/// A valid packet found in the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScannedPacket {
    /// Absolute offset of the packet's first byte (its magic).
    pub offset: u64,
    /// The decoded header.
    pub header: PacketHeader,
    /// The decoded body.
    pub body: PacketBody,
}

/// Why a packet candidate (a position where the magic was found) was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PacketDefect {
    /// The header's length field is impossible.
    #[error("invalid header: {0}")]
    BadHeader(HeaderError),
    /// The packet extends past the end of the stream.
    #[error("truncated: packet claims {claimed} bytes, only {available} remain")]
    Truncated {
        /// The length the header claims.
        claimed: u64,
        /// Bytes available from the packet start to the end of the stream.
        available: u64,
    },
    /// The packet hash does not match its contents.
    #[error("MD5 mismatch")]
    HashMismatch,
    /// The body is larger than [`MAX_IN_MEMORY_BODY`].
    #[error("body of {0} bytes exceeds the in-memory limit")]
    TooLarge(u64),
    /// The hash is valid but the body breaks the spec.
    #[error(transparent)]
    Malformed(MalformedPacket),
}

/// A rejected packet candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RejectedPacket {
    /// Absolute offset of the magic.
    pub offset: u64,
    /// The packet type from the header, when the header could be read. It cannot be
    /// trusted when the hash failed.
    pub claimed_type: Option<PacketType>,
    /// What went wrong.
    pub defect: PacketDefect,
}

/// One item produced by [`PacketScanner`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScanEvent {
    /// A valid packet.
    Packet(ScannedPacket),
    /// A damaged packet. Scanning continues after it.
    Rejected(RejectedPacket),
    /// A run of bytes that held no packet (garbage, padding, or damaged data).
    Skipped {
        /// Absolute offset of the first skipped byte.
        offset: u64,
        /// Number of bytes skipped.
        len: u64,
    },
}

/// Iterates over the packets of one source.
///
/// It yields `io::Result<ScanEvent>`. An I/O error ends the scan, since the stream
/// position is no longer reliable. Damaged data never produces an error.
#[derive(Debug)]
pub struct PacketScanner<R> {
    reader: R,
    stream_len: u64,
    /// Next position to examine.
    pos: u64,
    /// Start of the current run of unaccounted bytes, if any.
    skipped_from: Option<u64>,
    /// A rejected candidate found while searching, to report after the skip run.
    pending: Option<ScanEvent>,
    done: bool,
    /// Bytes of the stream held in memory, starting at offset `window_start`. Reads
    /// go through it, so a stream of many small packets is read once, in large
    /// sequential chunks.
    window: Vec<u8>,
    window_start: u64,
}

impl<R: Read + Seek> PacketScanner<R> {
    /// Creates a scanner that reads the whole stream, from offset 0 to its end.
    pub fn new(mut reader: R) -> io::Result<Self> {
        let stream_len = reader.seek(SeekFrom::End(0))?;
        Ok(Self {
            reader,
            stream_len,
            pos: 0,
            skipped_from: None,
            pending: None,
            done: false,
            window: Vec::new(),
            window_start: 0,
        })
    }

    /// Total length of the stream in bytes.
    pub fn stream_len(&self) -> u64 {
        self.stream_len
    }

    /// Returns the underlying reader.
    pub fn into_inner(self) -> R {
        self.reader
    }

    /// The stream bytes `offset..offset + len`, cut short at the end of the stream.
    /// Reads at least [`CHUNK`] bytes when the window does not already hold them.
    fn view(&mut self, offset: u64, len: usize) -> io::Result<&[u8]> {
        let end = offset.saturating_add(len as u64).min(self.stream_len);
        let offset = offset.min(end);
        let held_end = self.window_start + self.window.len() as u64;
        if offset < self.window_start || end > held_end {
            let want = (self.stream_len - offset).min(len.max(CHUNK) as u64) as usize;
            self.window.resize(want, 0);
            self.reader.seek(SeekFrom::Start(offset))?;
            self.reader.read_exact(&mut self.window)?;
            self.window_start = offset;
        }
        let from = (offset - self.window_start) as usize;
        let to = (end - self.window_start) as usize;
        Ok(&self.window[from..to])
    }

    /// Finds the next magic at or after `self.pos`. Returns its offset, or `None` if
    /// the rest of the stream holds no magic.
    fn find_magic(&mut self) -> io::Result<Option<u64>> {
        let magic_len = MAGIC.len() as u64;
        let mut start = self.pos;
        while start + magic_len <= self.stream_len {
            // Search what the window already holds; read more only past its end.
            let held_end = self.window_start + self.window.len() as u64;
            let len = if start >= self.window_start && start + magic_len <= held_end {
                (held_end - start) as usize
            } else {
                CHUNK
            };
            let chunk = self.view(start, len)?;
            if let Some(i) = chunk.windows(MAGIC.len()).position(|w| w == MAGIC) {
                return Ok(Some(start + i as u64));
            }
            let got = chunk.len() as u64;
            if start + got >= self.stream_len {
                break; // reached the end of the stream
            }
            // Overlap by len-1 bytes so a magic that spans two reads is found.
            start += got - (magic_len - 1);
        }
        Ok(None)
    }

    /// Hashes the `len` bytes at `offset` into `ctx`.
    fn hash_stream(&mut self, ctx: &mut Md5, mut offset: u64, mut len: u64) -> io::Result<()> {
        while len > 0 {
            let n = len.min(CHUNK as u64) as usize;
            let data = self.view(offset, n)?;
            if data.len() < n {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            ctx.update(data);
            offset += n as u64;
            len -= n as u64;
        }
        Ok(())
    }

    /// Copies the `len` bytes at `offset`; fails if the stream ends first.
    fn read_at(&mut self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let data = self.view(offset, len)?;
        if data.len() < len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(data.to_vec())
    }

    /// Examines the packet candidate at `offset`, where the magic was found.
    fn examine(&mut self, offset: u64) -> io::Result<Result<ScannedPacket, RejectedPacket>> {
        let reject = |claimed_type, defect| {
            Err(RejectedPacket {
                offset,
                claimed_type,
                defect,
            })
        };
        let available = self.stream_len - offset;
        if available < HEADER_LEN as u64 {
            return Ok(reject(
                None,
                PacketDefect::Truncated {
                    claimed: HEADER_LEN as u64,
                    available,
                },
            ));
        }
        let mut raw = [0u8; HEADER_LEN];
        raw.copy_from_slice(&self.read_at(offset, HEADER_LEN)?);
        let header = match PacketHeader::parse(&raw) {
            Ok(h) => h,
            Err(e) => return Ok(reject(None, PacketDefect::BadHeader(e))),
        };
        let claimed_type = Some(header.packet_type);
        if header.length > available {
            return Ok(reject(
                claimed_type,
                PacketDefect::Truncated {
                    claimed: header.length,
                    available,
                },
            ));
        }

        let body_len = header.body_len();
        let body_start = offset + HEADER_LEN as u64;
        let mut ctx = Md5::new();
        ctx.update(&raw[HASHED_FROM..]);

        // Decide whether the body is loaded or only streamed through the hash.
        let loads_body = matches!(
            header.packet_type,
            PacketType::Main
                | PacketType::FileDesc
                | PacketType::Ifsc
                | PacketType::Creator
                | PacketType::UniFileN
        );
        let body = if loads_body {
            if body_len > MAX_IN_MEMORY_BODY {
                return Ok(reject(claimed_type, PacketDefect::TooLarge(body_len)));
            }
            let body = self.read_at(body_start, body_len as usize)?;
            ctx.update(&body);
            body
        } else if header.packet_type == PacketType::RecvSlic {
            // Keep only the exponent prefix, stream the slice data through the hash.
            let prefix_len = body_len.min(RECV_SLIC_PREFIX_LEN);
            let prefix = self.read_at(body_start, prefix_len as usize)?;
            ctx.update(&prefix);
            self.hash_stream(&mut ctx, body_start + prefix_len, body_len - prefix_len)?;
            prefix
        } else {
            self.hash_stream(&mut ctx, body_start, body_len)?;
            Vec::new()
        };

        let digest: [u8; 16] = ctx.finalize().into();
        if digest != header.hash.0 {
            return Ok(reject(claimed_type, PacketDefect::HashMismatch));
        }

        let decoded = match header.packet_type {
            PacketType::Main => MainPacket::parse(&body).map(PacketBody::Main),
            PacketType::FileDesc => FileDescPacket::parse(&body).map(PacketBody::FileDesc),
            PacketType::Ifsc => IfscPacket::parse(&body).map(PacketBody::Ifsc),
            PacketType::Creator => Ok(PacketBody::Creator(CreatorPacket::parse(&body))),
            PacketType::UniFileN => UnicodeNamePacket::parse(&body).map(PacketBody::UniFileN),
            PacketType::RecvSlic => parse_recv_slic_exponent(&body).map(|exponent| {
                PacketBody::RecvSlic(RecoverySliceRef {
                    exponent,
                    data_offset: offset + HEADER_LEN as u64 + RECV_SLIC_PREFIX_LEN,
                    data_len: body_len - RECV_SLIC_PREFIX_LEN,
                })
            }),
            PacketType::Unknown(t) => Ok(PacketBody::Unknown(t)),
        };
        Ok(match decoded {
            Ok(body) => Ok(ScannedPacket {
                offset,
                header,
                body,
            }),
            Err(e) => Err(RejectedPacket {
                offset,
                claimed_type,
                defect: PacketDefect::Malformed(e),
            }),
        })
    }

    /// Ends the current skip run at `end`, returning the event if the run is non-empty.
    fn flush_skip(&mut self, end: u64) -> Option<ScanEvent> {
        let from = self.skipped_from.take()?;
        (end > from).then_some(ScanEvent::Skipped {
            offset: from,
            len: end - from,
        })
    }

    fn step(&mut self) -> io::Result<Option<ScanEvent>> {
        if let Some(event) = self.pending.take() {
            return Ok(Some(event));
        }
        if self.done {
            return Ok(None);
        }
        let Some(offset) = self.find_magic()? else {
            self.done = true;
            if self.pos < self.stream_len && self.skipped_from.is_none() {
                self.skipped_from = Some(self.pos);
            }
            let end = self.stream_len;
            self.pos = end;
            return Ok(self.flush_skip(end));
        };
        if offset > self.pos && self.skipped_from.is_none() {
            self.skipped_from = Some(self.pos);
        }
        let (skip, event) = match self.examine(offset)? {
            Ok(packet) => {
                self.pos = offset + packet.header.length;
                (self.flush_skip(offset), ScanEvent::Packet(packet))
            }
            Err(rejected) => {
                // The bytes of a rejected packet count as skipped. Resume the search
                // right after the start of its magic.
                let skip = self.flush_skip(offset);
                self.skipped_from = Some(offset);
                self.pos = offset + 1;
                (skip, ScanEvent::Rejected(rejected))
            }
        };
        // Report the skipped run first, in stream order, and hold the event back.
        Ok(Some(match skip {
            Some(skip) => {
                self.pending = Some(event);
                skip
            }
            None => event,
        }))
    }
}

impl<R: Read + Seek> Iterator for PacketScanner<R> {
    type Item = io::Result<ScanEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.step() {
            Ok(Some(event)) => Some(Ok(event)),
            Ok(None) => None,
            Err(e) => {
                self.done = true;
                self.pending = None;
                Some(Err(e))
            }
        }
    }
}

/// Convenience: the Recovery Set ID of a packet event, if it is a valid packet.
pub fn event_set_id(event: &ScanEvent) -> Option<RecoverySetId> {
    match event {
        ScanEvent::Packet(p) => Some(p.header.set_id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::packet::encode_packet;

    const SET: RecoverySetId = RecoverySetId([0x11; 16]);

    fn creator(text: &[u8]) -> Vec<u8> {
        encode_packet(SET, PacketType::Creator, text)
    }

    fn scan(data: Vec<u8>) -> Vec<ScanEvent> {
        PacketScanner::new(Cursor::new(data))
            .unwrap()
            .collect::<io::Result<Vec<_>>>()
            .unwrap()
    }

    fn packets(events: &[ScanEvent]) -> Vec<&ScannedPacket> {
        events
            .iter()
            .filter_map(|e| match e {
                ScanEvent::Packet(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn empty_stream_yields_nothing() {
        assert!(scan(Vec::new()).is_empty());
    }

    #[test]
    fn pure_garbage_is_one_skip() {
        let events = scan(vec![0xAA; 1000]);
        assert_eq!(
            events,
            vec![ScanEvent::Skipped {
                offset: 0,
                len: 1000
            }]
        );
    }

    #[test]
    fn finds_packets_between_garbage() {
        let mut data = b"junk".to_vec();
        data.extend(creator(b"one"));
        data.extend_from_slice(b"\x01\x02\x03"); // breaks 4-byte alignment
        let second_at = data.len() as u64;
        data.extend(creator(b"two"));
        data.extend_from_slice(b"tail");
        let events = scan(data);
        let found = packets(&events);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].offset, 4);
        assert_eq!(found[1].offset, second_at);
        let skipped: u64 = events
            .iter()
            .map(|e| match e {
                ScanEvent::Skipped { len, .. } => *len,
                _ => 0,
            })
            .sum();
        assert_eq!(skipped, 4 + 3 + 4);
    }

    #[test]
    fn corrupt_packet_is_rejected_and_scan_continues() {
        let mut first = creator(b"first");
        let last = first.len() - 1;
        first[last] ^= 0xFF;
        let mut data = first;
        data.extend(creator(b"second"));
        let events = scan(data);
        assert!(events.iter().any(|e| matches!(
            e,
            ScanEvent::Rejected(RejectedPacket {
                offset: 0,
                defect: PacketDefect::HashMismatch,
                ..
            })
        )));
        let found = packets(&events);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].body,
            PacketBody::Creator(CreatorPacket::parse(b"second"))
        );
    }

    #[test]
    fn huge_length_field_does_not_hide_later_packets() {
        let mut first = creator(b"first");
        first[8..16].copy_from_slice(&(1u64 << 40).to_le_bytes());
        let mut data = first;
        data.extend(creator(b"second"));
        let events = scan(data);
        assert!(events.iter().any(|e| matches!(
            e,
            ScanEvent::Rejected(RejectedPacket {
                defect: PacketDefect::Truncated { .. },
                ..
            })
        )));
        assert_eq!(packets(&events).len(), 1);
    }

    #[test]
    fn truncated_tail_is_reported() {
        let mut data = creator(b"whole");
        let cut = creator(b"cut off here");
        data.extend_from_slice(&cut[..cut.len() - 10]);
        let events = scan(data);
        assert_eq!(packets(&events).len(), 1);
        assert!(events.iter().any(|e| matches!(
            e,
            ScanEvent::Rejected(RejectedPacket {
                defect: PacketDefect::Truncated { .. },
                ..
            })
        )));
    }

    #[test]
    fn recovery_slice_data_is_referenced_not_loaded() {
        let mut body = 5u32.to_le_bytes().to_vec();
        body.extend(vec![0x5A; 4096]);
        let mut data = vec![0u8; 8];
        data.extend(encode_packet(SET, PacketType::RecvSlic, &body));
        let events = scan(data);
        let found = packets(&events);
        assert_eq!(
            found[0].body,
            PacketBody::RecvSlic(RecoverySliceRef {
                exponent: 5,
                data_offset: 8 + 64 + 4,
                data_len: 4096
            })
        );
    }

    #[test]
    fn unknown_packets_are_skipped_without_error() {
        let mut data = encode_packet(
            SET,
            PacketType::Unknown(*b"PAR 2.0\0CommASCI"),
            b"a comment",
        );
        data.extend(creator(b"after"));
        let events = scan(data);
        let found = packets(&events);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].body, PacketBody::Unknown(*b"PAR 2.0\0CommASCI"));
        assert!(!events.iter().any(|e| matches!(e, ScanEvent::Rejected(_))));
    }

    #[test]
    fn malformed_body_with_valid_hash_is_rejected() {
        let data = encode_packet(SET, PacketType::Main, &[0u8; 8]);
        let events = scan(data);
        assert!(matches!(
            events.as_slice(),
            [
                ScanEvent::Rejected(RejectedPacket {
                    defect: PacketDefect::Malformed(_),
                    ..
                }),
                ..
            ]
        ));
    }

    #[test]
    fn magic_spanning_chunk_boundary_is_found() {
        let mut data = vec![0u8; CHUNK - 3];
        data.extend(creator(b"edge"));
        let events = scan(data);
        assert_eq!(packets(&events)[0].offset, (CHUNK - 3) as u64);
    }

    #[test]
    fn event_set_id_reports_packet_sets() {
        let events = scan(creator(b"x"));
        assert_eq!(event_set_id(&events[0]), Some(SET));
    }
}
