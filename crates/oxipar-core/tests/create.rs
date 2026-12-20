//! Index files created by oxipar must match the ones par2cmdline wrote for the
//! same input and slice size, byte for byte, except for the Creator packet.

mod common;

use std::path::{Path, PathBuf};

use common::{fixture, fixture_bytes, magic_offsets};
use oxipar_core::{CreateError, CreateOptions, Slicing, create_index_file};

/// A fresh, empty directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("oxipar-test-{tag}-{}-{nanos}", std::process::id()));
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
        base_path: Some(fixture(dir)),
        creator: None,
    };
    let inputs: Vec<PathBuf> = inputs
        .iter()
        .map(|f| fixture(&format!("{dir}/{f}")))
        .collect();
    let report = create_index_file(&output, &inputs, &options).unwrap();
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
    assert!(ours[cut..].ends_with(b"Created by oxipar version 0.1.0."));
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
        base_path: Some(fixture("basic")),
        creator: None,
    };
    let inputs = [fixture("basic/random.bin"), fixture("basic/small.txt")];
    let report = create_index_file(&output, &inputs, &options).unwrap();
    // 50 000 + 14 bytes in at most 10 slices: 9 + 1 with 5 560-byte slices.
    assert!(report.set.slice_count() <= 10);

    let loaded = oxipar_core::load_files(&[&output]).unwrap();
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
        creator: None,
    };
    let err = create_index_file(&output, &[fixture("basic/small.txt")], &options).unwrap_err();
    assert!(matches!(err, CreateError::OutputExists(_)));
    assert_eq!(std::fs::read(&output).unwrap(), b"keep me");

    let other = tmp.path().join("new.par2");
    let err = create_index_file(&other, &[fixture("withempty/part.bin")], &options).unwrap_err();
    assert!(matches!(err, CreateError::InvalidName { .. }));
    assert!(!other.exists());

    let options = CreateOptions {
        base_path: Some(fixture("withempty")),
        ..options
    };
    let err = create_index_file(&other, &[fixture("withempty/empty.dat")], &options).unwrap_err();
    assert!(matches!(err, CreateError::NoFiles));
}
