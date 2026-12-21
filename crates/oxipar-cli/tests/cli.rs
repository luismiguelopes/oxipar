//! End-to-end tests of the `oxipar` binary. The par2cmdline checks run only when
//! `par2` is on the PATH.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_oxipar");

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

struct TempDir(PathBuf);

impl TempDir {
    /// A temp dir holding a copy of the `basic` fixture's input files.
    fn with_basic_inputs(tag: &str) -> Self {
        // Unique per process and per call: tests run in parallel, and the clock
        // alone is too coarse to tell them apart.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("oxipar-cli-{tag}-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for f in ["random.bin", "small.txt", "sub/notes.txt"] {
            std::fs::copy(fixtures().join("basic").join(f), dir.join(f)).unwrap();
        }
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

fn oxipar(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn par2_available() -> bool {
    Command::new("par2").arg("--version").output().is_ok()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn create_then_inspect() {
    let tmp = TempDir::with_basic_inputs("inspect");
    let out = oxipar(
        tmp.path(),
        &[
            "create",
            "-s",
            "4096",
            "set",
            "random.bin",
            "sub/notes.txt",
            "small.txt",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("70e44379c2ee13116b168c856fade107"));
    assert!(tmp.path().join("set.par2").exists(), "extension appended");

    let out = oxipar(tmp.path(), &["inspect", "set.par2"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("Slice size:      4096 bytes"));
    assert!(text.contains("sub/notes.txt"));
    assert!(text.contains("Created by oxipar version"));
    assert!(text.contains("Invalid packets: none"));
}

#[test]
fn create_refuses_to_overwrite() {
    let tmp = TempDir::with_basic_inputs("overwrite");
    assert!(
        oxipar(tmp.path(), &["create", "a.par2", "small.txt"])
            .status
            .success()
    );
    let out = oxipar(tmp.path(), &["create", "a.par2", "small.txt"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"));
}

#[test]
fn create_rejects_both_slice_options() {
    let tmp = TempDir::with_basic_inputs("conflict");
    let out = oxipar(
        tmp.path(),
        &["create", "-s", "4", "-b", "9", "a", "small.txt"],
    );
    assert!(!out.status.success());
}

#[test]
fn par2cmdline_verifies_our_index_and_detects_damage() {
    if !par2_available() {
        eprintln!("skipped: par2cmdline not installed");
        return;
    }
    let tmp = TempDir::with_basic_inputs("par2verify");
    let out = oxipar(
        tmp.path(),
        &[
            "create",
            "-b",
            "100",
            "set.par2",
            "random.bin",
            "sub/notes.txt",
            "small.txt",
        ],
    );
    assert!(out.status.success(), "{out:?}");

    let verify = |dir: &Path| {
        Command::new("par2")
            .current_dir(dir)
            .args(["verify", "-q", "set.par2"])
            .output()
            .unwrap()
    };
    let ok = verify(tmp.path());
    assert!(ok.status.success(), "{}", stdout(&ok));
    assert!(stdout(&ok).contains("All files are correct"));

    // Corrupt one byte of a protected file: par2cmdline must notice.
    let target = tmp.path().join("random.bin");
    let mut data = std::fs::read(&target).unwrap();
    data[30_000] ^= 0xFF;
    std::fs::write(&target, data).unwrap();
    let bad = verify(tmp.path());
    assert!(!bad.status.success(), "{}", stdout(&bad));
}

#[test]
fn par2cmdline_repairs_damage_using_our_recovery_files() {
    if !par2_available() {
        eprintln!("skipped: par2cmdline not installed");
        return;
    }
    let tmp = TempDir::with_basic_inputs("par2repair");
    let originals: Vec<(String, Vec<u8>)> = ["random.bin", "sub/notes.txt", "small.txt"]
        .iter()
        .map(|f| (f.to_string(), std::fs::read(tmp.path().join(f)).unwrap()))
        .collect();
    let out = oxipar(
        tmp.path(),
        &[
            "create",
            "-s",
            "1024",
            "-r",
            "30",
            "set.par2",
            "random.bin",
            "sub/notes.txt",
            "small.txt",
        ],
    );
    assert!(out.status.success(), "{out:?}");

    // Delete one file and corrupt two slices of another.
    std::fs::remove_file(tmp.path().join("small.txt")).unwrap();
    let target = tmp.path().join("random.bin");
    let mut data = std::fs::read(&target).unwrap();
    data[100] ^= 0xFF;
    data[20_000] ^= 0x01;
    std::fs::write(&target, data).unwrap();

    let repair = Command::new("par2")
        .current_dir(tmp.path())
        .args(["repair", "-q", "set.par2"])
        .output()
        .unwrap();
    assert!(repair.status.success(), "{}", stdout(&repair));
    for (name, original) in originals {
        assert_eq!(
            std::fs::read(tmp.path().join(&name)).unwrap(),
            original,
            "{name}"
        );
    }
}

#[test]
fn verify_exit_codes_follow_par2cmdline() {
    let tmp = TempDir::with_basic_inputs("verify");
    let dir = tmp.path();
    let create = oxipar(
        dir,
        &[
            "create",
            "-s",
            "1024",
            "-c",
            "2",
            "set.par2",
            "random.bin",
            "small.txt",
            "sub/notes.txt",
        ],
    );
    assert!(create.status.success(), "{create:?}");

    let ok = oxipar(dir, &["verify", "set.par2"]);
    assert_eq!(ok.status.code(), Some(0), "{}", stdout(&ok));
    assert!(stdout(&ok).contains("All files are correct"));

    // One damaged slice: repairable.
    let path = dir.join("random.bin");
    let mut data = std::fs::read(&path).unwrap();
    data[100] ^= 0xFF;
    std::fs::write(&path, &data).unwrap();
    let one = oxipar(dir, &["verify", "set.par2"]);
    assert_eq!(one.status.code(), Some(1), "{}", stdout(&one));
    assert!(stdout(&one).contains("Repair is possible"));

    // The whole file renamed and given as an extra file: still repairable.
    std::fs::remove_file(&path).unwrap();
    std::fs::write(dir.join("copy.bin"), {
        data[100] ^= 0xFF;
        &data
    })
    .unwrap();
    let renamed = oxipar(dir, &["verify", "set.par2", "copy.bin"]);
    assert_eq!(renamed.status.code(), Some(1), "{}", stdout(&renamed));
    assert!(stdout(&renamed).contains("is a copy of \"random.bin\""));

    // Missing and not given: more slices lost than recovery slices.
    let lost = oxipar(dir, &["verify", "-q", "set.par2"]);
    assert_eq!(lost.status.code(), Some(2), "{}", stdout(&lost));
    assert!(stdout(&lost).contains("Repair is not possible"));

    // No such file, and no PAR2 data at all.
    let none = oxipar(dir, &["verify", "nothere.par2"]);
    assert_eq!(none.status.code(), Some(3));
    let not_par2 = oxipar(dir, &["verify", "small.txt"]);
    assert_eq!(not_par2.status.code(), Some(4));

    // Bad arguments.
    let bad = oxipar(dir, &["verify"]);
    assert_eq!(bad.status.code(), Some(3));
}
