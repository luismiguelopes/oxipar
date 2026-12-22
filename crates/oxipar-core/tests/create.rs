//! Files created by oxipar must match the ones par2cmdline wrote for the same input
//! and options, byte for byte, except for the Creator packet.

mod common;

use std::path::{Path, PathBuf};

use common::{fixture, fixture_bytes, magic_offsets};
use oxipar_core::{CreateError, CreateOptions, Job, Redundancy, Slicing, VolumeScheme, create_set};

/// The text of the creator packet.
const CREATOR: &str = concat!("Created by oxipar version ", env!("CARGO_PKG_VERSION"), ".");

/// A fresh, empty directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        // Unique per process and per call: tests run in parallel, and the clock
        // alone is too coarse to tell them apart.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("oxipar-test-{tag}-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Offset of the last packet (par2cmdline writes the Creator packet last).
fn creator_offset(index: &[u8]) -> usize {
    *magic_offsets(index).last().unwrap()
}

fn create_like_fixture(dir: &str, slice: u64, inputs: &[&str]) -> (Vec<u8>, Vec<u8>, usize) {
    let tmp = TempDir::new(dir);
    let output = tmp.path().join("ours.par2");
    let options = CreateOptions {
        slicing: Slicing::Size(slice),
        redundancy: Redundancy::Count(0),
        base_path: Some(fixture(dir)),
        ..CreateOptions::default()
    };
    let inputs: Vec<PathBuf> = inputs
        .iter()
        .map(|f| fixture(&format!("{dir}/{f}")))
        .collect();
    let report = create_set(&output, &inputs, &options, &Job::new()).unwrap();
    let ours = std::fs::read(&output).unwrap();
    let theirs = fixture_bytes(&format!("{dir}/{dir}.par2"));
    (ours, theirs, report.skipped_empty.len())
}

#[test]
fn basic_index_matches_par2cmdline() {
    // The order of the inputs must not matter.
    let (ours, theirs, skipped) =
        create_like_fixture("basic", 4096, &["small.txt", "random.bin", "sub/notes.txt"]);
    assert_eq!(skipped, 0);
    let cut = creator_offset(&theirs);
    assert_eq!(creator_offset(&ours), cut);
    assert_eq!(ours[..cut], theirs[..cut]);
    assert!(ours[cut..].ends_with(CREATOR.as_bytes()));
}

#[test]
fn empty_files_are_skipped_like_par2cmdline() {
    let (ours, theirs, skipped) =
        create_like_fixture("withempty", 1024, &["small.txt", "empty.dat", "part.bin"]);
    assert_eq!(skipped, 1);
    let cut = creator_offset(&theirs);
    assert_eq!(ours[..cut], theirs[..cut]);
}

#[test]
fn created_index_round_trips_through_the_parser() {
    let tmp = TempDir::new("roundtrip");
    let output = tmp.path().join("set.par2");
    let options = CreateOptions {
        slicing: Slicing::Count(10),
        redundancy: Redundancy::Count(0),
        base_path: Some(fixture("basic")),
        ..CreateOptions::default()
    };
    let inputs = [fixture("basic/random.bin"), fixture("basic/small.txt")];
    let report = create_set(&output, &inputs, &options, &Job::new()).unwrap();
    assert!(report.volumes.is_empty());
    // 50 000 + 14 bytes in at most 10 slices: 9 + 1 with 5 560-byte slices.
    assert!(report.set.slice_count() <= 10);

    let loaded = oxipar_core::load_files(&[&output], &Job::new()).unwrap();
    assert!(loaded.issues.is_empty());
    let set = loaded.primary_set().unwrap();
    assert_eq!(set.id, report.set.set_id);
    assert_eq!(set.id_matches_main(), Some(true));
    assert_eq!(set.files.len(), 2);
}

#[test]
fn refuses_to_overwrite_and_rejects_outside_files() {
    let tmp = TempDir::new("errors");
    let output = tmp.path().join("set.par2");
    std::fs::write(&output, b"keep me").unwrap();
    let options = CreateOptions {
        slicing: Slicing::Size(4096),
        base_path: Some(fixture("basic")),
        ..CreateOptions::default()
    };
    let err = create_set(
        &output,
        &[fixture("basic/small.txt")],
        &options,
        &Job::new(),
    )
    .unwrap_err();
    assert!(matches!(err, CreateError::OutputExists(_)));
    assert_eq!(std::fs::read(&output).unwrap(), b"keep me");

    let other = tmp.path().join("new.par2");
    let err = create_set(
        &other,
        &[fixture("withempty/part.bin")],
        &options,
        &Job::new(),
    )
    .unwrap_err();
    assert!(matches!(err, CreateError::InvalidName { .. }));
    assert!(!other.exists());
    let err = create_set(&other, &[fixture("basic/sub")], &options, &Job::new()).unwrap_err();
    assert!(matches!(err, CreateError::NotAFile(_)), "{err}");
    let wrong = tmp.path().join("set.txt");
    let err = create_set(&wrong, &[fixture("basic/small.txt")], &options, &Job::new()).unwrap_err();
    assert!(matches!(err, CreateError::InvalidOutputName(_)), "{err}");

    let options = CreateOptions {
        base_path: Some(fixture("withempty")),
        ..options
    };
    let err = create_set(
        &other,
        &[fixture("withempty/empty.dat")],
        &options,
        &Job::new(),
    )
    .unwrap_err();
    assert!(matches!(err, CreateError::NoFiles));
}

/// Splits a PAR2 file into its packets.
fn packets(data: &[u8]) -> Vec<&[u8]> {
    let starts = magic_offsets(data);
    starts
        .iter()
        .zip(starts.iter().skip(1).chain([&data.len()]))
        .map(|(&a, &b)| &data[a..b])
        .collect()
}

/// Creates a full set with oxipar and compares every file with the par2cmdline
/// fixture `{dir}/{name}*.par2`, ignoring only the final Creator packet.
fn assert_set_matches(dir: &str, name: &str, inputs: &[&str], options: CreateOptions) {
    let tmp = TempDir::new(name);
    let output = tmp.path().join(format!("{name}.par2"));
    let options = CreateOptions {
        base_path: Some(fixture(dir)),
        ..options
    };
    let inputs: Vec<PathBuf> = inputs
        .iter()
        .map(|f| fixture(&format!("{dir}/{f}")))
        .collect();
    let report = create_set(&output, &inputs, &options, &Job::new()).unwrap();

    let ours: Vec<&PathBuf> = std::iter::once(&report.index_path)
        .chain(report.volumes.iter().map(|(p, _)| p))
        .collect();
    let mut expected: Vec<String> = std::fs::read_dir(fixture(dir))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&format!("{name}.")) && n.ends_with(".par2"))
        .collect();
    expected.sort();
    let mut our_names: Vec<String> = ours
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    our_names.sort();
    assert_eq!(our_names, expected);

    for path in ours {
        let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
        let our_bytes = std::fs::read(path).unwrap();
        let their_bytes = fixture_bytes(&format!("{dir}/{file_name}"));
        let (a, b) = (packets(&our_bytes), packets(&their_bytes));
        assert_eq!(a.len(), b.len(), "{file_name}");
        let last = a.len() - 1;
        for (i, (x, y)) in a.iter().zip(&b).enumerate().take(last) {
            assert!(x == y, "{file_name}: packet {i} differs");
        }
        assert!(a[last].ends_with(CREATOR.as_bytes()));
    }
}

#[test]
fn basic_volumes_match_par2cmdline() {
    // par2 create -r10 -s4096 -n2
    assert_set_matches(
        "basic",
        "basic",
        &["random.bin", "sub/notes.txt", "small.txt"],
        CreateOptions {
            slicing: Slicing::Size(4096),
            redundancy: Redundancy::Percent(10),
            scheme: VolumeScheme::Uniform(Some(2)),
            ..CreateOptions::default()
        },
    );
}

#[test]
fn variable_layout_matches_par2cmdline() {
    // par2 create -s4096 -c12: 1+2+4+5 slices, critical packets interleaved.
    assert_set_matches(
        "basic",
        "c12",
        &["small.txt", "sub/notes.txt", "random.bin"],
        CreateOptions {
            slicing: Slicing::Size(4096),
            redundancy: Redundancy::Count(12),
            ..CreateOptions::default()
        },
    );
}

#[test]
fn withempty_volumes_match_par2cmdline() {
    // par2 create -r50 -s1024 -n2, with an empty file that must be skipped.
    assert_set_matches(
        "withempty",
        "withempty",
        &["small.txt", "empty.dat", "part.bin"],
        CreateOptions {
            slicing: Slicing::Size(1024),
            redundancy: Redundancy::Percent(50),
            scheme: VolumeScheme::Uniform(Some(2)),
            ..CreateOptions::default()
        },
    );
}

#[test]
fn existing_volume_blocks_creation_and_nothing_is_written() {
    let tmp = TempDir::new("volexists");
    std::fs::write(tmp.path().join("s.vol1+1.par2"), b"x").unwrap();
    let options = CreateOptions {
        slicing: Slicing::Size(4096),
        redundancy: Redundancy::Count(2),
        scheme: VolumeScheme::Variable,
        base_path: Some(fixture("basic")),
        creator: None,
        threads: None,
        first_exponent: 0,
        memory_limit: None,
    };
    let err = create_set(
        &tmp.path().join("s.par2"),
        &[fixture("basic/small.txt")],
        &options,
        &Job::new(),
    )
    .unwrap_err();
    assert!(matches!(err, CreateError::OutputExists(_)));
    assert!(!tmp.path().join("s.par2").exists());
    assert!(!tmp.path().join("s.vol0+1.par2").exists());
}

#[test]
fn unicode_names_match_par2cmdline() {
    // par2 create -T1 -s1024 -c3, non-ASCII names in a subdirectory and an emoji.
    // With -T1 par2cmdline writes the Unicode Filename packets in command-line order.
    assert_set_matches(
        "unicode",
        "unicode",
        &["ünï 😀.bin", "plain.txt", "pasta/ação.txt"],
        CreateOptions {
            slicing: Slicing::Size(1024),
            redundancy: Redundancy::Count(3),
            ..CreateOptions::default()
        },
    );
}

/// With a memory limit too small for the recovery data, it is computed in several
/// passes; every file written must be identical to the single-pass result.
#[test]
fn memory_limited_passes_give_identical_files() {
    let tmp = TempDir::new("passes");
    let dir = tmp.path();
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut bytes = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect()
    };
    let inputs: Vec<PathBuf> = [5000usize, 1, 2048, 777, 10_240]
        .iter()
        .enumerate()
        .map(|(i, &n)| {
            let path = dir.join(format!("in{i}.bin"));
            std::fs::write(&path, bytes(n)).unwrap();
            path
        })
        .collect();
    let make = |name: &str, limit: Option<u64>| {
        let options = CreateOptions {
            slicing: Slicing::Size(1028),
            redundancy: Redundancy::Count(7),
            creator: Some("test".into()),
            memory_limit: limit,
            ..CreateOptions::default()
        };
        create_set(
            &dir.join(format!("{name}.par2")),
            &inputs,
            &options,
            &Job::new(),
        )
        .unwrap()
    };
    let reference = make("one", None);
    // 1 byte: one chunk (256 bytes) per pass, 5 passes with a short last one.
    for (name, limit) in [("tiny", 1u64), ("mid", 7 * 600), ("almost", 7 * 1027)] {
        let report = make(name, Some(limit));
        assert_eq!(report.volumes.len(), reference.volumes.len());
        let pairs = std::iter::once((&reference.index_path, &report.index_path)).chain(
            reference
                .volumes
                .iter()
                .zip(&report.volumes)
                .map(|((a, _), (b, _))| (a, b)),
        );
        for (a, b) in pairs {
            assert!(
                std::fs::read(a).unwrap() == std::fs::read(b).unwrap(),
                "{name}: {} differs",
                b.display()
            );
        }
    }
}
