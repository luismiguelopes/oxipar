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
            std::env::temp_dir().join(format!("oxipar-test-{tag}-{}-{seq}", std::process::id()));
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

// ---------------------------------------------------------------------------
// Phase 8 options
// ---------------------------------------------------------------------------

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn recursion_archive_and_list_files() {
    let tmp = TempDir::with_basic_inputs("recurse");
    let dir = tmp.path();
    // Without -R the directory is skipped (with a warning) and nothing is left.
    let out = oxipar(dir, &["create", "s0.par2", "sub"]);
    assert_eq!(out.status.code(), Some(3), "{}", stdout(&out));
    // -R with -a: every argument is an input.
    let out = oxipar(dir, &["create", "-R", "-q", "-a", "s1", "sub", "small.txt"]);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).is_empty());
    let out = oxipar(dir, &["verify", "s1.par2"]);
    assert!(stdout(&out).contains("sub/notes.txt"), "{}", stdout(&out));
    // A list file, and a list on standard input.
    std::fs::write(dir.join("list.txt"), "random.bin\r\n\nsub/notes.txt\n").unwrap();
    let out = oxipar(dir, &["create", "s2.par2", "@list.txt"]);
    assert!(out.status.success(), "{out:?}");
    let listed = stdout(&oxipar(dir, &["verify", "s2.par2"]));
    assert!(listed.contains("random.bin") && listed.contains("sub/notes.txt"));
    let mut child = Command::new(BIN)
        .current_dir(dir)
        .args(["create", "-q", "-q", "s3.par2", "@"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"small.txt\n")
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert!(stdout(&oxipar(dir, &["verify", "s3.par2"])).contains("small.txt"));
}

#[cfg(unix)]
#[test]
fn symlinks_need_follow() {
    let tmp = TempDir::with_basic_inputs("symlink");
    let dir = tmp.path();
    std::os::unix::fs::symlink(dir.join("small.txt"), dir.join("sub/link.txt")).unwrap();
    let out = oxipar(dir, &["create", "-R", "a.par2", "sub"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("link.txt"));
    assert!(!stdout(&oxipar(dir, &["verify", "a.par2"])).contains("link.txt"));
    let out = oxipar(dir, &["create", "-R", "-L", "b.par2", "sub"]);
    assert!(out.status.success());
    assert!(stdout(&oxipar(dir, &["verify", "b.par2"])).contains("link.txt"));
}

#[test]
fn quiet_levels() {
    let tmp = TempDir::with_basic_inputs("quiet");
    let dir = tmp.path();
    assert!(
        oxipar(dir, &["create", "s.par2", "random.bin"])
            .status
            .success()
    );
    let one = stdout(&oxipar(dir, &["verify", "-q", "s.par2"]));
    assert_eq!(one.lines().count(), 1, "{one}");
    assert!(stdout(&oxipar(dir, &["verify", "-q", "-q", "s.par2"])).is_empty());
    let verbose = stdout(&oxipar(dir, &["verify", "-v", "s.par2"]));
    assert!(verbose.contains("Verified in"), "{verbose}");
}

#[test]
fn purge_after_repair_and_verify() {
    let tmp = TempDir::with_basic_inputs("purge");
    let dir = tmp.path();
    assert!(
        oxipar(dir, &["create", "-r", "50", "s.par2", "random.bin"])
            .status
            .success()
    );
    std::fs::write(dir.join("random.bin.1"), b"an older backup").unwrap();
    let mut data = std::fs::read(dir.join("random.bin")).unwrap();
    data[100] ^= 1;
    std::fs::write(dir.join("random.bin"), data).unwrap();
    let out = oxipar(dir, &["repair", "-p", "s.par2"]);
    assert!(out.status.success(), "{}", stdout(&out));
    // The PAR2 files and the backup made by this repair are gone; the older one stays.
    assert_eq!(
        names_in(dir),
        ["random.bin", "random.bin.1", "small.txt", "sub"]
    );
    assert_eq!(
        std::fs::read(dir.join("random.bin.1")).unwrap(),
        b"an older backup"
    );

    assert!(
        oxipar(dir, &["create", "t.par2", "small.txt"])
            .status
            .success()
    );
    assert!(oxipar(dir, &["verify", "-p", "t.par2"]).status.success());
    assert!(!names_in(dir).iter().any(|n| n.ends_with(".par2")));
}

/// macOS and Windows do not allow such names.
#[cfg(target_os = "linux")]
#[test]
fn repair_and_purge_in_a_directory_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = TempDir::with_basic_inputs("not-utf8");
    let dir = tmp.path().join(std::ffi::OsStr::from_bytes(b"d\xff"));
    std::fs::create_dir(&dir).unwrap();
    std::fs::rename(tmp.path().join("random.bin"), dir.join("random.bin")).unwrap();
    let run = |args: &[&std::ffi::OsStr]| Command::new(BIN).args(args).output().unwrap();
    let (set, file) = (dir.join("set.par2"), dir.join("random.bin"));
    let out = run(&["create".as_ref(), set.as_ref(), file.as_ref()]);
    assert!(out.status.success(), "{out:?}");
    let original = std::fs::read(&file).unwrap();
    let mut damaged = original.clone();
    damaged[1000] ^= 1;
    std::fs::write(&file, damaged).unwrap();
    let out = run(&["repair".as_ref(), "-p".as_ref(), set.as_ref()]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(std::fs::read(&file).unwrap(), original);
    assert_eq!(names_in(&dir), ["random.bin"]);
}

#[test]
fn purge_keeps_everything_when_repair_is_impossible() {
    let tmp = TempDir::with_basic_inputs("nopurge");
    let dir = tmp.path();
    assert!(
        oxipar(dir, &["create", "-c", "1", "s.par2", "random.bin"])
            .status
            .success()
    );
    std::fs::remove_file(dir.join("random.bin")).unwrap();
    let before = names_in(dir);
    let out = oxipar(dir, &["repair", "-p", "s.par2"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(names_in(dir), before);
}

#[test]
fn in_place_rename_only_and_full_hash() {
    let tmp = TempDir::with_basic_inputs("inplace");
    let dir = tmp.path();
    assert!(
        oxipar(
            dir,
            &["create", "-r", "50", "s.par2", "random.bin", "small.txt"]
        )
        .status
        .success()
    );
    assert!(
        oxipar(dir, &["verify", "--full-hash", "s.par2"])
            .status
            .success()
    );
    let mut data = std::fs::read(dir.join("random.bin")).unwrap();
    data[7] ^= 1;
    std::fs::write(dir.join("random.bin"), data).unwrap();
    let out = oxipar(dir, &["repair", "-i", "s.par2"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(!dir.join("random.bin.1").exists());
    assert!(oxipar(dir, &["verify", "s.par2"]).status.success());

    // Rename-only: a whole copy is used, a partial one is not searched.
    std::fs::rename(dir.join("small.txt"), dir.join("moved.txt")).unwrap();
    let out = oxipar(dir, &["repair", "-O", "s.par2", "moved.txt"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(dir.join("small.txt").exists() && !dir.join("moved.txt").exists());
}

#[test]
fn memory_limit_gives_the_same_files() {
    let tmp = TempDir::with_basic_inputs("memory");
    let dir = tmp.path();
    // About 1.5 MiB of recovery data: two passes with -m 1.
    let big: Vec<u8> = (0..3_000_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    std::fs::write(dir.join("big.bin"), &big).unwrap();
    for (name, extra) in [("a", None), ("b", Some("1"))] {
        let par2 = format!("{name}.par2");
        let mut args = vec!["create", "-q", "-s", "65536", "-r", "50"];
        if let Some(m) = extra {
            args.extend(["-m", m]);
        }
        args.extend([par2.as_str(), "big.bin"]);
        assert!(oxipar(dir, &args).status.success());
    }
    for (a, b) in names_in(dir)
        .iter()
        .filter(|n| n.starts_with("a.") && n.ends_with(".par2"))
        .map(|n| (n.clone(), format!("b{}", &n[1..])))
    {
        assert!(
            std::fs::read(dir.join(&a)).unwrap() == std::fs::read(dir.join(&b)).unwrap(),
            "{a} and {b} differ"
        );
    }
    // 20 of the 23 recovery slices are needed: more than fits in 1 MiB at once.
    let mut damaged = big.clone();
    for slice in 0..20 {
        damaged[slice * 65536 + 9] ^= 0xFF;
    }
    std::fs::write(dir.join("big.bin"), &damaged).unwrap();
    let out = oxipar(dir, &["repair", "-m", "1", "b.par2"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(std::fs::read(dir.join("big.bin")).unwrap() == big);
}

/// Data that does not repeat, enough to keep the program busy for a while: 24 MB, or
/// 1 MB for the much slower debug build.
fn write_big_file(path: &Path) {
    let words = if cfg!(debug_assertions) {
        125_000
    } else {
        3_000_000
    };
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let data: Vec<u8> = (0..words)
        .flat_map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s.to_le_bytes()
        })
        .collect();
    std::fs::write(path, data).unwrap();
}

#[test]
fn no_progress_when_stderr_is_not_a_terminal() {
    let tmp = TempDir::with_basic_inputs("no-bar");
    write_big_file(&tmp.path().join("big"));
    let args = ["create", "-t", "1", "-r", "20", "set", "big"];
    let out = oxipar(tmp.path(), &args);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
}

/// Every file under `dir`.
#[cfg(unix)]
fn contents(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    names_in(dir)
        .into_iter()
        .filter(|n| dir.join(n).is_file())
        .map(|n| (n.clone(), std::fs::read(dir.join(&n)).unwrap()))
        .collect()
}

/// Runs oxipar and sends it a signal after `ms` milliseconds. Returns whether it was
/// interrupted; if not, it had already succeeded.
#[cfg(unix)]
fn interrupt_after(dir: &Path, args: &[&str], (name, number): (&str, i32), ms: u64) -> bool {
    use std::os::unix::process::ExitStatusExt;
    let mut child = Command::new(BIN)
        .current_dir(dir)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(ms));
    let _ = Command::new("kill")
        .args([&format!("-{name}"), &child.id().to_string()])
        .output();
    let status = child.wait().unwrap();
    if status.success() {
        return false;
    }
    assert_eq!(status.signal(), Some(number), "{status:?} after {ms} ms");
    true
}

/// Delays that go from the very start to past the end of the command, whatever the
/// speed of the machine: they stop growing once the command is no longer interrupted.
#[cfg(unix)]
fn interrupt_at_many_points(mut run: impl FnMut(u64) -> bool) {
    let mut interrupted = 0;
    let mut ms = 5;
    while run(ms) {
        interrupted += 1;
        ms += 5 + ms / 3;
    }
    assert!(interrupted > 2, "only {interrupted} interrupted");
}

#[cfg(unix)]
#[test]
fn ctrl_c_while_creating_leaves_only_the_inputs() {
    stopped_while_creating(("INT", 2));
}

#[cfg(unix)]
#[test]
fn sigterm_while_creating_leaves_only_the_inputs() {
    stopped_while_creating(("TERM", 15));
}

#[cfg(unix)]
fn stopped_while_creating(signal: (&str, i32)) {
    let tmp = TempDir::with_basic_inputs(&format!("stop-create-{}", signal.0));
    let dir = tmp.path();
    write_big_file(&dir.join("big"));
    let before = contents(dir);
    let args = [
        "create",
        "-q",
        "-t",
        "1",
        "-r",
        if cfg!(debug_assertions) { "5" } else { "50" },
        "-m",
        "4",
        "set",
        "big",
    ];
    interrupt_at_many_points(|ms| {
        let interrupted = interrupt_after(dir, &args, signal, ms);
        if interrupted {
            // Interrupted after the last stage, the set is complete.
            let verified = oxipar(dir, &["verify", "-q", "set.par2"]).status.success();
            assert!(contents(dir) == before || verified, "after {ms} ms");
            for name in names_in(dir).iter().filter(|n| n.contains(".par2")) {
                std::fs::remove_file(dir.join(name)).unwrap();
            }
        }
        interrupted
    });
}

#[cfg(unix)]
#[test]
fn ctrl_c_while_repairing_in_place_never_loses_data() {
    stopped_while_repairing(("INT", 2));
}

#[cfg(unix)]
#[test]
fn sigterm_while_repairing_in_place_never_loses_data() {
    stopped_while_repairing(("TERM", 15));
}

#[cfg(unix)]
fn stopped_while_repairing(signal: (&str, i32)) {
    let tmp = TempDir::with_basic_inputs(&format!("stop-repair-{}", signal.0));
    let dir = tmp.path();
    write_big_file(&dir.join("big"));
    let out = oxipar(
        dir,
        &["create", "-q", "-r", "20", "set", "big", "small.txt"],
    );
    assert!(out.status.success(), "{out:?}");
    let original = std::fs::read(dir.join("big")).unwrap();
    let mut damaged = original.clone();
    for i in 0..300 {
        damaged[i * 3000] ^= 1;
    }
    std::fs::write(dir.join("big"), &damaged).unwrap();
    std::fs::rename(dir.join("small.txt"), dir.join("renamed")).unwrap();
    let before = contents(dir);
    let small = &before["renamed"];
    let args = [
        "repair", "-i", "-p", "-t", "1", "-m", "4", "set.par2", "renamed",
    ];
    interrupt_at_many_points(|ms| {
        let interrupted = interrupt_after(dir, &args, signal, ms);
        let after = contents(dir);
        if after != before {
            // Too late to stop: everything is repaired, and nothing else is left.
            assert!(after["big"] == original, "after {ms} ms");
            assert!(after["small.txt"] == *small, "after {ms} ms");
            assert!(
                !after.keys().any(|n| n.contains("oxipar-tmp")),
                "after {ms} ms"
            );
        }
        if interrupted {
            for name in after.keys() {
                std::fs::remove_file(dir.join(name)).unwrap();
            }
            for (name, data) in &before {
                std::fs::write(dir.join(name), data).unwrap();
            }
        }
        interrupted
    });
}
