//! Parsing of real files produced by par2cmdline 2.0.0 (see `tests/fixtures/README.md`).

mod common;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

use common::{BASIC_FILES, fixture, fixture_bytes};
use oxipar_core::hash::md5;
use oxipar_core::{
    FileId, Job, RecoverySet, discover_volumes, load_files, load_with_volumes, split_par2_name,
};

const CREATOR: &str = "Created by par2cmdline version 2.0.0.";

fn basic_set() -> (oxipar_core::LoadResult, RecoverySet) {
    let result = load_with_volumes(fixture("basic/basic.par2"), &Job::new()).unwrap();
    let set = result.primary_set().unwrap().clone();
    (result, set)
}

#[test]
fn discovers_all_basic_volumes() {
    let found = discover_volumes(&fixture("basic/basic.par2")).unwrap();
    let names: Vec<String> = found
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        ["basic.par2", "basic.vol0+1.par2", "basic.vol1+1.par2"]
    );

    // Starting from a volume finds the index file and the other volume.
    let found = discover_volumes(&fixture("basic/basic.vol1+1.par2")).unwrap();
    assert_eq!(found.len(), 3);
    assert!(found[0].ends_with("basic.vol1+1.par2"));
    assert!(found[1].ends_with("basic.par2"));
    assert_eq!(
        split_par2_name("basic.vol1+1.par2"),
        Some(("basic", Some(1)))
    );
}

#[test]
fn basic_set_metadata() {
    let (result, set) = basic_set();
    assert!(result.issues.is_empty(), "{:?}", result.issues);
    assert_eq!(result.sets.len(), 1);
    assert_eq!(result.sources.len(), 3);
    for source in &result.sources {
        assert_eq!(source.skipped_bytes, 0);
        assert_eq!(source.rejected_packets, 0);
    }

    let main = set.main.as_ref().unwrap();
    assert_eq!(main.slice_size, 4096);
    assert_eq!(main.recovery_file_ids.len(), 3);
    assert!(main.non_recovery_file_ids.is_empty());
    assert_eq!(set.id_matches_main(), Some(true));

    // par2cmdline sorts file IDs as little-endian 128-bit integers.
    let ids = &main.recovery_file_ids;
    assert!(ids.windows(2).all(|w| w[0].cmp_numeric(&w[1]).is_lt()));

    assert_eq!(set.creators.len(), 1);
    assert_eq!(set.creators[0].text_lossy(), CREATOR);
    assert!(set.unknown_packets.is_empty());
    // Main, 3 FileDesc, 3 IFSC and Creator are repeated in both volumes.
    assert_eq!(set.duplicate_packets, 2 * 8);
}

#[test]
fn basic_files_match_their_descriptions() {
    let (_, set) = basic_set();
    let main = set.main.as_ref().unwrap();
    let mut names = Vec::new();
    for id in &main.recovery_file_ids {
        let entry = &set.files[id];
        let desc = entry.description.as_ref().unwrap();
        let ifsc = entry.checksums.as_ref().unwrap();
        let name = desc.name_lossy().into_owned();
        let data = fixture_bytes(&format!("basic/{name}"));

        assert_eq!(desc.length, data.len() as u64, "{name}");
        assert_eq!(desc.md5, md5(&data), "{name}");
        assert_eq!(desc.md5_16k, md5(&data[..data.len().min(16384)]), "{name}");
        assert_eq!(desc.compute_file_id(), *id, "{name}");

        let slices = data.chunks(4096).count();
        assert_eq!(ifsc.checksums.len(), slices, "{name}");
        // Every slice MD5 is over the zero-padded slice.
        for (chunk, sum) in data.chunks(4096).zip(&ifsc.checksums) {
            let mut padded = chunk.to_vec();
            padded.resize(4096, 0);
            assert_eq!(sum.md5, md5(&padded), "{name}");
        }
        names.push(name);
    }
    names.sort();
    assert_eq!(names, ["random.bin", "small.txt", "sub/notes.txt"]);
}

#[test]
fn recovery_slices_point_at_their_data() {
    let (result, set) = basic_set();
    assert_eq!(set.recovery_slices.len(), 2);
    assert_eq!(
        set.recovery_slices.keys().copied().collect::<Vec<_>>(),
        [0, 1]
    );
    assert_eq!(set.mis_sized_recovery_slices().count(), 0);

    for (exponent, loc) in &set.recovery_slices {
        assert_eq!(loc.slice.data_len, 4096);
        let path = result.source_name(loc.source);
        assert!(path.ends_with(&format!("basic.vol{exponent}+1.par2")));

        // The 68 bytes before the data are the header and the exponent.
        let mut file = File::open(path).unwrap();
        file.seek(SeekFrom::Start(loc.slice.data_offset - 68))
            .unwrap();
        let mut prefix = [0u8; 68];
        file.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix[..8], b"PAR2\0PKT");
        assert_eq!(&prefix[48..64], b"PAR 2.0\0RecvSlic");
        assert_eq!(
            u32::from_le_bytes(prefix[64..68].try_into().unwrap()),
            *exponent
        );
    }
}

#[test]
fn index_file_alone_has_no_recovery_slices() {
    let result = load_files(&[fixture(BASIC_FILES[0])], &Job::new()).unwrap();
    let set = result.primary_set().unwrap();
    assert!(set.recovery_slices.is_empty());
    assert_eq!(set.files.len(), 3);
    assert_eq!(set.duplicate_packets, 0);
}

#[test]
fn each_volume_alone_is_self_describing() {
    for rel in &BASIC_FILES[1..] {
        let result = load_files(&[fixture(rel)], &Job::new()).unwrap();
        let set = result.primary_set().unwrap();
        assert!(set.main.is_some(), "{rel}");
        assert_eq!(set.files.len(), 3, "{rel}");
        assert_eq!(set.recovery_slices.len(), 1, "{rel}");
    }
}

#[test]
fn par2cmdline_drops_empty_files() {
    let result = load_with_volumes(fixture("withempty/withempty.par2"), &Job::new()).unwrap();
    assert!(result.issues.is_empty());
    let set = result.primary_set().unwrap();
    let main = set.main.as_ref().unwrap();
    assert_eq!(main.slice_size, 1024);
    // part.bin and small.txt; empty.dat is not part of the set at all.
    assert_eq!(main.recovery_file_ids.len(), 2);
    assert!(main.non_recovery_file_ids.is_empty());
    let names: Vec<String> = set
        .files
        .values()
        .map(|f| f.description.as_ref().unwrap().name_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n == "empty.dat"));
    // `part.bin` has an 8-byte name: no padding at all.
    assert!(names.iter().any(|n| n == "part.bin"));
    assert_eq!(set.recovery_slices.len(), 2);
}

#[test]
fn file_ids_in_main_have_descriptions() {
    let (_, set) = basic_set();
    let main = set.main.as_ref().unwrap();
    let described: Vec<&FileId> = set.files.keys().collect();
    for id in main.all_file_ids() {
        assert!(described.contains(&id));
    }
}

#[test]
fn unicode_names_from_par2cmdline() {
    let result = load_with_volumes(fixture("unicode/unicode.par2"), &Job::new()).unwrap();
    assert!(result.issues.is_empty(), "{:?}", result.issues);
    let set = result.primary_set().unwrap();
    let mut names: Vec<String> = set
        .files
        .values()
        .map(|f| f.display_name().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["pasta/ação.txt", "plain.txt", "ünï 😀.bin"]);
    // A Unicode Filename packet exists only for the non-ASCII names, and it agrees
    // with the UTF-8 bytes stored in the File Description.
    for entry in set.files.values() {
        let desc = entry.description.as_ref().unwrap();
        match &entry.unicode_name {
            Some(u) => assert_eq!(u.name_lossy(), desc.name_lossy()),
            None => assert!(desc.name.is_ascii()),
        }
    }
    assert_eq!(
        set.files
            .values()
            .filter(|f| f.unicode_name.is_some())
            .count(),
        2
    );
}
