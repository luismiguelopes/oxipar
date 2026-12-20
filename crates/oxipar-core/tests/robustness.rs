//! The parser must survive damaged input: it never panics or errors on bad data,
//! it reports what it rejects, and it recovers every intact packet.

mod common;

use common::{BASIC_FILES, fixture_bytes, load_buffers, load_one, magic_offsets};
use oxipar_core::{IssueKind, PacketDefect, PacketType};

fn basic_volume() -> Vec<u8> {
    fixture_bytes(BASIC_FILES[1])
}

/// Number of valid packets the scanner finds in one buffer.
fn valid_packets(data: Vec<u8>) -> usize {
    load_one(data).sources[0].valid_packets
}

#[test]
fn empty_file() {
    let result = load_one(Vec::new());
    assert!(result.sets.is_empty());
    assert!(result.issues.is_empty());
    assert_eq!(result.sources[0].skipped_bytes, 0);
}

#[test]
fn files_without_packets() {
    for data in [vec![0u8; 10_000], vec![0xFF; 3], b"PAR2\0PK".to_vec()] {
        let len = data.len() as u64;
        let result = load_one(data);
        assert!(result.sets.is_empty());
        assert!(result.issues.is_empty());
        assert_eq!(result.sources[0].skipped_bytes, len);
    }
}

#[test]
fn bare_magic_is_a_truncated_packet() {
    let result = load_one(b"PAR2\0PKT".to_vec());
    assert!(matches!(
        result.issues[0].kind,
        IssueKind::Defect(PacketDefect::Truncated { .. })
    ));
}

#[test]
fn truncation_at_every_packet_boundary_and_inside_packets() {
    let full = basic_volume();
    let starts = magic_offsets(&full);
    let total = starts.len();
    assert_eq!(total, 9);
    // Cut at many positions, including inside the large RecvSlic packet.
    for cut in (0..full.len()).step_by(61).chain(starts.iter().copied()) {
        let complete = starts
            .iter()
            .zip(starts.iter().skip(1).chain([&full.len()]))
            .filter(|&(_, &end)| end <= cut)
            .count();
        let result = load_one(full[..cut].to_vec());
        assert_eq!(result.sources[0].valid_packets, complete, "cut at {cut}");
        let partial = starts.iter().any(|&s| s < cut) && complete < total && !starts.contains(&cut);
        if partial {
            assert!(
                result
                    .issues
                    .iter()
                    .any(|i| matches!(i.kind, IssueKind::Defect(PacketDefect::Truncated { .. })))
                    || result.sources[0].skipped_bytes > 0,
                "cut at {cut}"
            );
        }
    }
}

#[test]
fn corrupted_bytes_in_the_middle_lose_only_one_packet() {
    let mut data = basic_volume();
    let starts = magic_offsets(&data);
    // Damage the body of the 3rd packet (a FileDesc).
    let target = starts[2] + 80;
    data[target] ^= 0x55;
    data[target + 1] ^= 0xAA;
    let result = load_one(data);
    assert_eq!(result.sources[0].valid_packets, starts.len() - 1);
    assert_eq!(result.issues.len(), 1);
    assert_eq!(result.issues[0].offset, starts[2] as u64);
    assert_eq!(
        result.issues[0].kind,
        IssueKind::Defect(PacketDefect::HashMismatch)
    );
    assert_eq!(result.issues[0].packet_type, Some(PacketType::FileDesc));
}

#[test]
fn damage_in_one_file_is_healed_by_another() {
    let mut index = fixture_bytes(BASIC_FILES[0]);
    // Overwrite a stretch covering the Main packet and the first FileDesc.
    for b in &mut index[20..200] {
        *b = 0xEE;
    }
    let damaged_alone = load_one(index.clone());
    assert!(damaged_alone.primary_set().unwrap().main.is_none());

    let result = load_buffers(&[
        ("index", index),
        ("vol0", fixture_bytes(BASIC_FILES[1])),
        ("vol1", fixture_bytes(BASIC_FILES[2])),
    ]);
    assert!(!result.issues.is_empty());
    let set = result.primary_set().unwrap();
    assert!(set.main.is_some());
    assert_eq!(set.files.len(), 3);
    assert!(
        set.files
            .values()
            .all(|f| f.description.is_some() && f.checksums.is_some())
    );
    assert_eq!(set.recovery_slices.len(), 2);
}

#[test]
fn wrong_packet_md5_is_rejected() {
    let mut data = fixture_bytes(BASIC_FILES[0]);
    // The hash field of the first packet lives at bytes 16..32.
    data[16] ^= 0x01;
    let result = load_one(data);
    assert_eq!(result.issues.len(), 1);
    assert_eq!(
        result.issues[0].kind,
        IssueKind::Defect(PacketDefect::HashMismatch)
    );
    assert_eq!(result.issues[0].offset, 0);
    assert!(result.primary_set().unwrap().main.is_none());
}

#[test]
fn garbage_before_between_and_after_packets() {
    let clean = fixture_bytes(BASIC_FILES[0]);
    let starts = magic_offsets(&clean);
    let mut data = b"leading garbage!!".to_vec(); // 17 bytes: breaks alignment
    let mut last = 0;
    for &s in &starts[1..] {
        data.extend_from_slice(&clean[last..s]);
        data.extend_from_slice(&[0x13; 5]);
        last = s;
    }
    data.extend_from_slice(&clean[last..]);
    data.extend_from_slice(b"PAR2"); // partial magic at the end
    let result = load_one(data);
    assert!(result.issues.is_empty());
    assert_eq!(result.sources[0].valid_packets, starts.len());
    assert_eq!(
        result.sources[0].skipped_bytes,
        17 + 5 * (starts.len() as u64 - 1) + 4
    );
}

#[test]
fn concatenated_volumes_in_one_stream() {
    let mut data = Vec::new();
    for rel in BASIC_FILES {
        data.extend(fixture_bytes(rel));
    }
    let result = load_one(data);
    assert!(result.issues.is_empty());
    let set = result.primary_set().unwrap();
    assert_eq!(set.recovery_slices.len(), 2);
    assert_eq!(set.files.len(), 3);
}

#[test]
fn corrupted_length_fields_do_not_hide_later_packets() {
    let clean = basic_volume();
    let starts = magic_offsets(&clean);
    for (i, &s) in starts.iter().enumerate() {
        for bad_len in [0u64, 63, 65, 1 << 20, u64::MAX] {
            let mut data = clean.clone();
            data[s + 8..s + 16].copy_from_slice(&bad_len.to_le_bytes());
            assert_eq!(
                valid_packets(data),
                starts.len() - 1,
                "packet {i}, length {bad_len}"
            );
        }
    }
}

#[test]
fn bit_flips_never_panic() {
    // A simple deterministic generator, so the test needs no extra dependency.
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let clean = fixture_bytes(BASIC_FILES[0]);
    for _ in 0..300 {
        let mut data = clean.clone();
        for _ in 0..(next() % 8 + 1) {
            let pos = (next() as usize) % data.len();
            data[pos] ^= 1 << (next() % 8);
        }
        let result = load_one(data);
        let info = &result.sources[0];
        assert!(info.valid_packets <= magic_offsets(&clean).len());
    }
}
