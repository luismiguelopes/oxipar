//! Repair: damaged, missing, moved, renamed and swapped files are restored
//! byte for byte, backups are kept, and failures leave the files untouched.

use std::fs;
use std::path::{Path, PathBuf};

use oxipar_core::{
    CreateOptions, Job, Outcome, Redundancy, RepairAction, RepairError, RepairOptions,
    RepairReport, Slicing, VerifyOptions, VerifyReport, create_set, load_with_volumes, repair_set,
    verify_set,
};

const SLICE: u64 = 1024;

/// A fresh, empty directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("oxipar-repair-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

/// Several slices with a short last one, exact multiples, a file smaller than a
/// slice, and a subdirectory: 11 + 4 + 1 + 3 = 19 input slices.
fn inputs() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("a.bin", bytes(1, 10 * 1024 + 300)),
        ("b.bin", bytes(2, 4 * 1024)),
        ("dir/c.txt", bytes(3, 17)),
        ("d.bin", bytes(4, 2 * 1024 + 1)),
    ]
}

/// Writes the inputs and creates `set.par2` with `recovery` recovery slices.
fn make_set(tag: &str, recovery: u32) -> TempDir {
    let tmp = TempDir::new(tag);
    let mut paths = Vec::new();
    for (name, data) in inputs() {
        let path = tmp.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        paths.push(path);
    }
    let options = CreateOptions {
        slicing: Slicing::Size(SLICE),
        redundancy: Redundancy::Count(recovery),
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
    verify_set(set, &options, &Job::new()).unwrap()
}

fn repair(dir: &Path, extra: &[&str]) -> Result<RepairReport, RepairError> {
    let loaded = load_with_volumes(dir.join("set.par2"), &Job::new()).unwrap();
    let set = loaded.primary_set().unwrap();
    let report = verify(dir, extra);
    repair_set(
        &loaded,
        set,
        &report,
        &RepairOptions {
            threads: Some(3),
            ..RepairOptions::default()
        },
        &Job::new(),
    )
}

/// Every protected file has its original content.
fn assert_intact(dir: &Path) {
    for (name, data) in inputs() {
        let got = fs::read(dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(got == data, "{name} differs after repair");
    }
    assert_eq!(verify(dir, &[]).outcome(), Outcome::AllCorrect);
    // No temporary files are left behind.
    for entry in walk(dir) {
        assert!(
            !entry.to_string_lossy().ends_with(".oxipar-tmp"),
            "left over: {}",
            entry.display()
        );
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

fn corrupt(path: &Path, offset: usize, len: usize) {
    let mut data = fs::read(path).unwrap();
    for b in &mut data[offset..offset + len] {
        *b ^= 0x5A;
    }
    fs::write(path, data).unwrap();
}

#[test]
fn nothing_to_do_when_all_correct() {
    let tmp = make_set("intact", 4);
    let report = repair(tmp.path(), &[]).unwrap();
    assert_eq!(report, RepairReport::default());
    assert_intact(tmp.path());
}

#[test]
fn corrupted_slices_are_rebuilt_and_the_original_kept() {
    let tmp = make_set("corrupt", 4);
    let dir = tmp.path();
    let damaged_a = {
        corrupt(&dir.join("a.bin"), 100, 10); // slice 0
        corrupt(&dir.join("a.bin"), 10 * 1024 + 5, 1); // short last slice
        fs::read(dir.join("a.bin")).unwrap()
    };
    corrupt(&dir.join("d.bin"), 2048, 1); // one-byte last slice
    let report = repair(dir, &[]).unwrap();
    assert_eq!(report.slices_recomputed, 3);
    assert_eq!(report.recovery_slices_used, [0, 1, 2]);
    assert_eq!(report.files.len(), 2);
    assert!(
        report
            .files
            .iter()
            .all(|f| f.action == RepairAction::Rebuilt)
    );
    assert_eq!(report.files[0].backup, Some(dir.join("a.bin.1")));
    assert_eq!(fs::read(dir.join("a.bin.1")).unwrap(), damaged_a);
    assert_intact(dir);
}

#[test]
fn missing_files_and_directories_are_recreated() {
    let tmp = make_set("missing", 6);
    let dir = tmp.path();
    fs::remove_file(dir.join("b.bin")).unwrap();
    fs::remove_dir_all(dir.join("dir")).unwrap();
    let report = repair(dir, &[]).unwrap();
    assert_eq!(report.slices_recomputed, 5);
    assert!(report.files.iter().all(|f| f.backup.is_none()));
    assert_intact(dir);
}

#[test]
fn exactly_as_many_recovery_slices_as_missing() {
    let tmp = make_set("exact", 4);
    let dir = tmp.path();
    fs::remove_file(dir.join("b.bin")).unwrap(); // 4 slices
    let report = repair(dir, &[]).unwrap();
    assert_eq!(report.recovery_slices_used.len(), 4);
    assert_intact(dir);
}

#[test]
fn shifted_and_truncated_files_are_rebuilt_without_recovery_data() {
    let tmp = make_set("shifted", 2);
    let dir = tmp.path();
    let mut a = fs::read(dir.join("a.bin")).unwrap();
    a.insert(0, 7);
    a.extend_from_slice(b"trailing garbage");
    fs::write(dir.join("a.bin"), a).unwrap();
    let report = repair(dir, &[]).unwrap();
    assert_eq!(report.slices_recomputed, 0);
    assert!(report.recovery_slices_used.is_empty());
    assert_intact(dir);

    let b = fs::read(dir.join("b.bin")).unwrap();
    // Slices 0 and 1 survive; 2 (cut) and 3 (gone) must be recomputed.
    fs::write(dir.join("b.bin"), &b[..3000]).unwrap();
    let report = repair(dir, &[]).unwrap();
    assert_eq!(report.slices_recomputed, 2);
    assert_intact(dir);
}

#[test]
fn renamed_copies_are_moved_into_place() {
    let tmp = make_set("renamed", 1);
    let dir = tmp.path();
    fs::rename(dir.join("a.bin"), dir.join("renamed.bin")).unwrap();
    let report = repair(dir, &["renamed.bin"]).unwrap();
    assert_eq!(report.slices_recomputed, 0);
    assert_eq!(
        report.files[0].action,
        RepairAction::Renamed {
            from: dir.join("renamed.bin")
        }
    );
    assert!(!dir.join("renamed.bin").exists());
    assert_intact(dir);
}

#[test]
fn swapped_files_are_renamed_without_backups() {
    let tmp = make_set("swapped", 1);
    let dir = tmp.path();
    // Same length is not needed: each file is a whole copy of the other's content.
    fs::rename(dir.join("a.bin"), dir.join("t")).unwrap();
    fs::rename(dir.join("d.bin"), dir.join("a.bin")).unwrap();
    fs::rename(dir.join("t"), dir.join("d.bin")).unwrap();
    let report = repair(dir, &[]).unwrap();
    assert_eq!(report.files.len(), 2);
    for f in &report.files {
        assert!(matches!(f.action, RepairAction::Renamed { .. }), "{f:?}");
        assert_eq!(f.backup, None);
    }
    assert_intact(dir);
    assert!(!dir.join("a.bin.1").exists());
}

#[test]
fn slices_found_in_extra_files_are_used() {
    let tmp = make_set("extra", 1);
    let dir = tmp.path();
    // A partial copy of a.bin elsewhere supplies most of its slices.
    let a = fs::read(dir.join("a.bin")).unwrap();
    let mut partial = b"header".to_vec();
    partial.extend_from_slice(&a[1024..]);
    fs::write(dir.join("partial"), partial).unwrap();
    fs::remove_file(dir.join("a.bin")).unwrap();
    let report = repair(dir, &["partial"]).unwrap();
    assert_eq!(report.slices_recomputed, 1);
    assert_intact(dir);
    assert!(dir.join("partial").exists());
}

#[test]
fn backups_count_up() {
    let tmp = make_set("backups", 4);
    let dir = tmp.path();
    for round in 1..=3 {
        corrupt(&dir.join("b.bin"), 10, 1);
        repair(dir, &[]).unwrap();
        assert!(dir.join(format!("b.bin.{round}")).exists());
    }
    assert_intact(dir);
}

#[test]
fn not_enough_recovery_data_changes_nothing() {
    let tmp = make_set("toomuch", 2);
    let dir = tmp.path();
    corrupt(&dir.join("a.bin"), 0, 3000); // 3 slices
    let before = fs::read(dir.join("a.bin")).unwrap();
    let err = repair(dir, &[]).unwrap_err();
    assert!(
        matches!(
            err,
            RepairError::NotPossible {
                missing: 3,
                available: 2
            }
        ),
        "{err}"
    );
    assert_eq!(fs::read(dir.join("a.bin")).unwrap(), before);
    assert!(!dir.join("a.bin.1").exists());
}

/// Recovery slices that do not belong to the data, in packets that look right: the
/// rebuilt file is wrong, which has to be noticed before anything is replaced.
#[test]
fn wrong_recovery_data_changes_nothing() {
    use md5::{Digest, Md5};

    let tmp = make_set("wrong", 4);
    let dir = tmp.path();
    corrupt(&dir.join("a.bin"), 0, 10);
    corrupt(&dir.join("d.bin"), 2048, 1); // the short last slice
    for path in walk(dir) {
        if path.extension().is_none_or(|e| e != "par2") {
            continue;
        }
        let mut data = fs::read(&path).unwrap();
        let mut at = 0;
        while at < data.len() {
            let len = u64::from_le_bytes(data[at + 8..at + 16].try_into().unwrap()) as usize;
            let packet = &mut data[at..at + len];
            if packet[48..64] == *b"PAR 2.0\0RecvSlic" {
                packet[68] ^= 1; // the first byte after the exponent
                let hash = Md5::digest(&packet[32..]);
                packet[16..32].copy_from_slice(&hash);
            }
            at += len;
        }
        fs::write(&path, data).unwrap();
    }
    let snapshot = || {
        let mut files: Vec<_> = walk(dir)
            .into_iter()
            .map(|p| (fs::read(&p).unwrap(), p))
            .collect();
        files.sort_by(|a, b| a.1.cmp(&b.1));
        files
    };
    let before = snapshot();
    let err = repair(dir, &[]).unwrap_err();
    assert!(
        matches!(&err, RepairError::Mismatch { name } if name == "a.bin"),
        "{err}"
    );
    assert!(snapshot() == before, "files changed or were left over");
}

#[test]
fn a_directory_in_the_way_is_an_error() {
    let tmp = make_set("dirway", 4);
    let dir = tmp.path();
    fs::remove_file(dir.join("b.bin")).unwrap();
    fs::create_dir(dir.join("b.bin")).unwrap();
    let err = repair(dir, &[]).unwrap_err();
    assert!(matches!(err, RepairError::NotAFile(_)), "{err}");
    assert!(dir.join("b.bin").is_dir());
}

#[test]
fn recovery_slices_from_any_volume_are_used() {
    // Remove the first volumes: the repair must use higher exponents.
    let tmp = make_set("highexp", 8);
    let dir = tmp.path();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        // Volumes vol0+1 and vol1+2 hold exponents 0 to 2.
        if name.starts_with("set.vol0+") || name.starts_with("set.vol1+") {
            fs::remove_file(path).unwrap();
        }
    }
    fs::remove_file(dir.join("d.bin")).unwrap(); // 3 slices
    let report = repair(dir, &[]).unwrap();
    assert!(report.recovery_slices_used.iter().all(|&e| e >= 3));
    assert_intact(dir);
}

/// Random damage over many seeds: whenever verification says repair is possible,
/// repair restores every file exactly.
#[test]
fn random_damage() {
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    for round in 0..30 {
        let tmp = make_set("random", 5);
        let dir = tmp.path();
        let names = ["a.bin", "b.bin", "dir/c.txt", "d.bin"];
        for _ in 0..1 + next(3) {
            let name = names[next(4) as usize];
            let path = dir.join(name);
            let Ok(mut data) = fs::read(&path) else {
                continue;
            };
            match next(4) {
                0 => fs::remove_file(&path).unwrap(),
                1 if !data.is_empty() => {
                    let at = next(data.len() as u64) as usize;
                    data[at] ^= 0xFF;
                    fs::write(&path, data).unwrap();
                }
                2 => {
                    let keep = next(data.len() as u64 + 1) as usize;
                    fs::write(&path, &data[..keep]).unwrap();
                }
                _ => {
                    data.insert(next(data.len() as u64 + 1) as usize, 0x42);
                    fs::write(&path, data).unwrap();
                }
            }
        }
        let outcome = verify(dir, &[]).outcome();
        let result = repair(dir, &[]);
        match outcome {
            Outcome::RepairPossible => {
                result.unwrap_or_else(|e| panic!("round {round}: {e}"));
                assert_intact(dir);
            }
            Outcome::AllCorrect => assert!(result.unwrap().files.is_empty()),
            Outcome::RepairNotPossible => {
                assert!(matches!(result, Err(RepairError::NotPossible { .. })));
            }
            Outcome::InsufficientCriticalData => unreachable!(),
        }
    }
}

/// With a memory limit too small for the recomputed slices, repair runs in several
/// passes over byte ranges and gives the same files.
#[test]
fn memory_limited_passes_repair_the_same() {
    for limit in [1u64, 3000, 7 * 1024] {
        let tmp = make_set("passes", 8);
        let dir = tmp.path();
        fs::remove_file(dir.join("d.bin")).unwrap(); // 3 slices, the last 1 byte long
        corrupt(&dir.join("a.bin"), 0, 1); // slice 0
        corrupt(&dir.join("a.bin"), 10 * 1024 + 299, 1); // the short last slice
        corrupt(&dir.join("dir/c.txt"), 3, 1);
        let loaded = load_with_volumes(dir.join("set.par2"), &Job::new()).unwrap();
        let set = loaded.primary_set().unwrap();
        let report = verify(dir, &[]);
        let options = RepairOptions {
            threads: Some(2),
            memory_limit: Some(limit),
            ..RepairOptions::default()
        };
        let done = repair_set(&loaded, set, &report, &options, &Job::new()).unwrap();
        assert_eq!(done.slices_recomputed, 6, "limit {limit}");
        assert_intact(dir);
    }
}

#[test]
fn in_place_repair_keeps_no_backup() {
    let tmp = make_set("inplace", 6);
    let dir = tmp.path();
    corrupt(&dir.join("a.bin"), 10, 1);
    fs::remove_file(dir.join("b.bin")).unwrap();
    let loaded = load_with_volumes(dir.join("set.par2"), &Job::new()).unwrap();
    let set = loaded.primary_set().unwrap();
    let report = verify(dir, &[]);
    let options = RepairOptions {
        in_place: true,
        ..RepairOptions::default()
    };
    let done = repair_set(&loaded, set, &report, &options, &Job::new()).unwrap();
    assert!(done.files.iter().all(|f| f.backup.is_none()));
    assert!(!dir.join("a.bin.1").exists());
    assert_intact(dir);
}

#[test]
fn existing_temporary_names_are_left_alone() {
    let tmp = make_set("temp-names", 4);
    let dir = tmp.path();
    let user = dir.join("a.bin.oxipar-tmp");
    fs::write(&user, b"not ours").unwrap();
    corrupt(&dir.join("a.bin"), 2000, 10);
    let before = walk(dir).len();

    // A repair that fails half way: b.bin changes after the verification.
    let loaded = load_with_volumes(dir.join("set.par2"), &Job::new()).unwrap();
    let report = verify(dir, &[]);
    let b = fs::read(dir.join("b.bin")).unwrap();
    fs::write(dir.join("b.bin"), b"").unwrap();
    let set = loaded.primary_set().unwrap();
    let error = repair_set(
        &loaded,
        set,
        &report,
        &RepairOptions::default(),
        &Job::new(),
    )
    .unwrap_err();
    assert!(matches!(error, RepairError::Io { .. }), "{error}");
    fs::write(dir.join("b.bin"), b).unwrap();
    assert_eq!(fs::read(&user).unwrap(), b"not ours");
    assert_eq!(walk(dir).len(), before, "temporary files left over");

    // One that works.
    repair(dir, &[]).unwrap();
    assert_eq!(fs::read(&user).unwrap(), b"not ours");
    fs::remove_file(&user).unwrap();
    assert_intact(dir);
}
