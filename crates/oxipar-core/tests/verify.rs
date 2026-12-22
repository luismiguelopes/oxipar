//! Verification: statuses, slice counts, and that every slice location reported
//! really holds that slice (repair depends on it).

use std::path::{Path, PathBuf};

use oxipar_core::{
    CreateOptions, FileStatus, Job, Outcome, Redundancy, Slicing, VerifyOptions, VerifyReport,
    create_set, load_with_volumes, verify_set,
};

const SLICE: u64 = 1024;

/// A fresh, empty directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("oxipar-verify-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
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

fn bytes(seed: u64, n: usize) -> Vec<u8> {
    let mut s = seed | 1;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        })
        .collect()
}

/// The protected files: several slices with a short last one, exact multiples, a
/// file smaller than a slice, and a subdirectory.
fn inputs() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("a.bin", bytes(1, 10 * 1024 + 300)),
        ("b.bin", bytes(2, 4 * 1024)),
        ("dir/c.txt", bytes(3, 17)),
        ("d.bin", bytes(4, 2 * 1024 + 1)),
    ]
}

/// Writes the inputs and creates `set.par2` with 4 recovery slices.
fn make_set(tag: &str) -> TempDir {
    let tmp = TempDir::new(tag);
    let mut paths = Vec::new();
    for (name, data) in inputs() {
        let path = tmp.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
        paths.push(path);
    }
    let options = CreateOptions {
        slicing: Slicing::Size(SLICE),
        redundancy: Redundancy::Count(4),
        ..CreateOptions::default()
    };
    create_set(&tmp.path().join("set.par2"), &paths, &options, &Job::new()).unwrap();
    tmp
}

fn verify(dir: &Path, extra: &[&str]) -> VerifyReport {
    let loaded = load_with_volumes(dir.join("set.par2"), &Job::new()).unwrap();
    let set = loaded.primary_set().unwrap();
    let options = VerifyOptions {
        base_dir: dir.to_path_buf(),
        extra_files: extra.iter().map(|e| dir.join(e)).collect(),
        threads: Some(2),
        ..VerifyOptions::default()
    };
    let report = verify_set(set, &options, &Job::new()).unwrap();
    check_locations(&report);
    report
}

/// Every reported location must hold the slice's original bytes.
fn check_locations(report: &VerifyReport) {
    // The original slices, in set order (recovery files in Main order).
    let originals: Vec<Vec<u8>> = report
        .files
        .iter()
        .filter(|f| f.in_recovery_set)
        .flat_map(|f| {
            let data = inputs()
                .into_iter()
                .find(|(n, _)| *n == f.name)
                .map(|(_, d)| d)
                .unwrap();
            data.chunks(SLICE as usize)
                .map(<[u8]>::to_vec)
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(originals.len(), report.slices.len());
    for (g, loc) in report.slices.iter().enumerate() {
        let Some(loc) = loc else { continue };
        let data = std::fs::read(&report.sources[loc.source]).unwrap();
        let start = loc.offset as usize;
        let found = &data[start..start + originals[g].len()];
        assert!(
            found == originals[g].as_slice(),
            "slice {g} at {loc:?} is wrong"
        );
    }
}

fn status<'a>(report: &'a VerifyReport, name: &str) -> &'a FileStatus {
    &report.files.iter().find(|f| f.name == name).unwrap().status
}

fn edit(dir: &Path, name: &str, f: impl FnOnce(&mut Vec<u8>)) {
    let path = dir.join(name);
    let mut data = std::fs::read(&path).unwrap();
    f(&mut data);
    std::fs::write(path, data).unwrap();
}

#[test]
fn intact_set_is_all_correct() {
    let tmp = make_set("intact");
    let report = verify(tmp.path(), &[]);
    assert_eq!(report.outcome(), Outcome::AllCorrect);
    assert!(
        report
            .files
            .iter()
            .all(|f| f.status == FileStatus::Complete)
    );
    assert_eq!(report.total_slices(), 11 + 4 + 1 + 3);
    assert_eq!(report.available_slices(), report.total_slices());
    assert_eq!(report.recovery_slices, 4);
}

#[test]
fn missing_and_corrupted_files() {
    let tmp = make_set("missing");
    std::fs::remove_file(tmp.path().join("dir/c.txt")).unwrap();
    edit(tmp.path(), "a.bin", |d| d[5000] ^= 1);
    let report = verify(tmp.path(), &[]);
    assert_eq!(*status(&report, "dir/c.txt"), FileStatus::Missing);
    assert_eq!(*status(&report, "a.bin"), FileStatus::Damaged);
    assert_eq!(report.missing_slices(), 2);
    assert_eq!(report.outcome(), Outcome::RepairPossible);

    std::fs::remove_file(tmp.path().join("b.bin")).unwrap();
    let report = verify(tmp.path(), &[]);
    assert_eq!(report.missing_slices(), 6);
    assert_eq!(report.outcome(), Outcome::RepairNotPossible);
}

#[test]
fn shifted_slices_are_found_at_their_new_offsets() {
    let tmp = make_set("shifted");
    edit(tmp.path(), "a.bin", |d| {
        d.splice(0..0, *b"prefix");
        d.drain(3000..3010);
    });
    let report = verify(tmp.path(), &[]);
    let a = report.files.iter().find(|f| f.name == "a.bin").unwrap();
    assert_eq!(a.status, FileStatus::Damaged);
    // Slice 2 (bytes 2048..3072) lost ten bytes; the others moved.
    assert_eq!(a.slices_found_here, 10);
    assert_eq!(report.missing_slices(), 1);
}

#[test]
fn short_last_slice_after_truncation_and_growth() {
    let tmp = make_set("short");
    // The short last slice of a.bin stays after its predecessor when the file grows.
    edit(tmp.path(), "a.bin", |d| d.extend_from_slice(b"more"));
    // A file smaller than one slice that grew keeps its slice at offset 0.
    edit(tmp.path(), "dir/c.txt", |d| d.extend_from_slice(b"tail"));
    // d.bin loses its first slice: its 1-byte last slice now ends the file.
    edit(tmp.path(), "d.bin", |d| {
        d.drain(0..1);
    });
    let report = verify(tmp.path(), &[]);
    assert_eq!(
        report
            .files
            .iter()
            .find(|f| f.name == "a.bin")
            .unwrap()
            .slices_found_here,
        11
    );
    assert_eq!(
        report
            .files
            .iter()
            .find(|f| f.name == "dir/c.txt")
            .unwrap()
            .slices_found_here,
        1
    );
    assert_eq!(
        report
            .files
            .iter()
            .find(|f| f.name == "d.bin")
            .unwrap()
            .slices_found_here,
        2
    );
    assert_eq!(report.missing_slices(), 1);
}

#[test]
fn renamed_and_swapped_files() {
    let tmp = make_set("renamed");
    std::fs::rename(tmp.path().join("a.bin"), tmp.path().join("moved")).unwrap();
    std::fs::copy(tmp.path().join("b.bin"), tmp.path().join("d.bin")).unwrap();
    let report = verify(tmp.path(), &["moved"]);
    assert_eq!(*status(&report, "a.bin"), FileStatus::Missing);
    let a_id = report
        .files
        .iter()
        .find(|f| f.name == "a.bin")
        .unwrap()
        .file_id;
    let b_id = report
        .files
        .iter()
        .find(|f| f.name == "b.bin")
        .unwrap()
        .file_id;
    assert_eq!(report.extras[0].matches, Some(a_id));
    assert_eq!(report.extras[0].slices_found, 11);
    let d = report.files.iter().find(|f| f.name == "d.bin").unwrap();
    assert_eq!(d.matches, Some(b_id));
    assert_eq!(report.missing_slices(), 3);
    assert_eq!(report.outcome(), Outcome::RepairPossible);
}

#[test]
fn slices_of_one_file_found_in_another() {
    let tmp = make_set("cross");
    std::fs::remove_file(tmp.path().join("b.bin")).unwrap();
    let b = inputs()[1].1.clone();
    edit(tmp.path(), "d.bin", |d| d.extend_from_slice(&b));
    let report = verify(tmp.path(), &[]);
    assert_eq!(*status(&report, "b.bin"), FileStatus::Missing);
    assert_eq!(report.missing_slices(), 0);
    assert_eq!(report.outcome(), Outcome::RepairPossible);
}

#[test]
fn full_hash_and_rename_only() {
    let tmp = make_set("fullhash");
    let dir = tmp.path();
    let loaded = load_with_volumes(dir.join("set.par2"), &Job::new()).unwrap();
    let set = loaded.primary_set().unwrap();
    let run = |extra: &[&str], full_hash: bool, whole_extras_only: bool| {
        let options = VerifyOptions {
            base_dir: dir.to_path_buf(),
            extra_files: extra.iter().map(|e| dir.join(e)).collect(),
            threads: Some(2),
            full_hash,
            whole_extras_only,
        };
        verify_set(set, &options, &Job::new()).unwrap()
    };
    assert_eq!(run(&[], true, false).outcome(), Outcome::AllCorrect);

    // A renamed copy is used either way; a partial copy only without rename-only.
    std::fs::rename(dir.join("a.bin"), dir.join("moved")).unwrap();
    let b = std::fs::read(dir.join("b.bin")).unwrap();
    std::fs::write(dir.join("partial"), &b[..2048]).unwrap();
    std::fs::remove_file(dir.join("b.bin")).unwrap();
    let all = run(&["moved", "partial"], false, false);
    let whole = run(&["moved", "partial"], false, true);
    assert_eq!(all.extras[1].slices_found, 2);
    assert_eq!(whole.extras[1].slices_found, 0);
    assert!(whole.extras[0].matches.is_some());
    assert_eq!(all.available_slices(), whole.available_slices() + 2);
}

/// Repeating data: after a damaged region, a window can match some slice at the
/// wrong offset, and the search then jumps from match to match past the real
/// slices. Every slice untouched by the damage must still be found, in place.
#[test]
fn periodic_data_after_damage() {
    let tmp = TempDir::new("periodic");
    let original: Vec<u8> = (0..60 * 1024u32).map(|i| (i % 251) as u8).collect();
    let path = tmp.path().join("p.bin");
    std::fs::write(&path, &original).unwrap();
    let options = CreateOptions {
        slicing: Slicing::Size(SLICE),
        redundancy: Redundancy::Count(4),
        ..CreateOptions::default()
    };
    create_set(&tmp.path().join("set.par2"), &[path], &options, &Job::new()).unwrap();
    let damage = 12_500..15_000;
    edit(tmp.path(), "p.bin", |d| d[damage.clone()].fill(0xAA));

    let loaded = load_with_volumes(tmp.path().join("set.par2"), &Job::new()).unwrap();
    let set = loaded.primary_set().unwrap();
    let options = VerifyOptions {
        base_dir: tmp.path().to_path_buf(),
        threads: Some(2),
        ..VerifyOptions::default()
    };
    let report = verify_set(set, &options, &Job::new()).unwrap();
    let data = std::fs::read(tmp.path().join("p.bin")).unwrap();
    for (g, loc) in report.slices.iter().enumerate() {
        let start = g * SLICE as usize;
        let expected = &original[start..start + SLICE as usize];
        match loc {
            Some(loc) => {
                let at = loc.offset as usize;
                assert_eq!(&data[at..at + SLICE as usize], expected, "slice {g}");
            }
            None => assert!(
                start < damage.end && damage.start < start + SLICE as usize,
                "intact slice {g} not found"
            ),
        }
    }
    assert_eq!(report.outcome(), Outcome::RepairPossible);
}

/// A short block repeated through the file, with a few bytes deleted: every slice
/// is still somewhere in the file, at many offsets, but the jumps of the first
/// pass can step over all of them. The second pass must find every one.
#[test]
fn repeated_block_with_deletion() {
    let tmp = TempDir::new("repeated");
    let block = bytes(7, 195);
    let original: Vec<u8> = block.iter().copied().cycle().take(30_588).collect();
    let path = tmp.path().join("r.bin");
    std::fs::write(&path, &original).unwrap();
    let slice = 5732;
    let options = CreateOptions {
        slicing: Slicing::Size(slice),
        redundancy: Redundancy::Count(1),
        ..CreateOptions::default()
    };
    create_set(&tmp.path().join("set.par2"), &[path], &options, &Job::new()).unwrap();
    edit(tmp.path(), "r.bin", |d| {
        d.drain(15_000..15_012);
    });

    let loaded = load_with_volumes(tmp.path().join("set.par2"), &Job::new()).unwrap();
    let set = loaded.primary_set().unwrap();
    let options = VerifyOptions {
        base_dir: tmp.path().to_path_buf(),
        threads: Some(2),
        ..VerifyOptions::default()
    };
    let report = verify_set(set, &options, &Job::new()).unwrap();
    let data = std::fs::read(tmp.path().join("r.bin")).unwrap();
    for (g, loc) in report.slices.iter().enumerate() {
        let start = g * slice as usize;
        let expected = &original[start..(start + slice as usize).min(original.len())];
        let loc = loc
            .as_ref()
            .unwrap_or_else(|| panic!("slice {g} not found"));
        let at = loc.offset as usize;
        assert_eq!(&data[at..at + expected.len()], expected, "slice {g}");
    }
    assert_eq!(report.missing_slices(), 0);
}
