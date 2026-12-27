//! `oxipar finder`: the work behind the Finder actions, and their installation in a home
//! directory made for the test. The window itself is tested by hand.
#![cfg(target_os = "macos")]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_oxipar");

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("oxipar-finder-{}-{seq}", std::process::id()));
        fs::create_dir_all(dir.join("job")).unwrap();
        fs::create_dir_all(dir.join("files")).unwrap();
        Self(dir)
    }

    fn files(&self) -> PathBuf {
        self.0.join("files")
    }

    /// Writes data that does not repeat, different for every name.
    fn write(&self, name: &str, len: usize) -> PathBuf {
        let path = self.files().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut x = name.bytes().fold(88172645463325252u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        });
        let data: Vec<u8> = std::iter::repeat_with(|| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()
        })
        .flatten()
        .take(len)
        .collect();
        fs::write(&path, data).unwrap();
        path
    }

    /// Runs one action as the app does. Returns the kind, the heading and the details.
    fn run(&self, mode: &str, items: &[&Path]) -> (String, String, String) {
        self.prepare(mode, items);
        let out = Command::new(BIN)
            .args(["finder", "run"])
            .arg(self.0.join("job"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        self.result()
    }

    fn prepare(&self, mode: &str, items: &[&Path]) {
        use std::os::unix::ffi::OsStrExt;
        let mut list = Vec::new();
        for item in items {
            list.extend_from_slice(item.as_os_str().as_bytes());
            list.push(0);
        }
        fs::write(self.0.join("job/items"), list).unwrap();
        fs::write(self.0.join("job/mode"), format!("{mode}\n")).unwrap();
        let _ = fs::remove_file(self.0.join("job/result"));
    }

    fn result(&self) -> (String, String, String) {
        let text = fs::read_to_string(self.0.join("job/result")).unwrap();
        let mut parts = text.splitn(3, '\n').map(|p| p.trim_end().to_owned());
        let mut next = || parts.next().unwrap();
        (next(), next(), next())
    }

    /// The PAR2 files next to the test files.
    fn par2(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.files())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".par2"))
            .collect();
        names.sort();
        names
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Everything under `dir`, with its contents.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path.clone());
                out.insert(path, None);
            } else {
                let data = fs::read(&path).unwrap();
                out.insert(path, Some(data));
            }
        }
    }
    out
}

fn damage(path: &Path, at: usize, len: usize) {
    let mut data = fs::read(path).unwrap();
    data[at..at + len].iter_mut().for_each(|b| *b ^= 0x55);
    fs::write(path, data).unwrap();
}

#[test]
fn awkward_names_are_created_verified_and_repaired() {
    for name in [
        "with spaces.bin",
        "ação é ü 😀.bin",
        "it's \"quoted\" $HOME `id`.bin",
        "-rf",
        "@list",
        "new\nline",
        "100%",
    ] {
        let tmp = TempDir::new();
        let file = tmp.write(name, 200_000);
        let original = fs::read(&file).unwrap();
        let (kind, heading, details) = tmp.run("create", &[&file]);
        assert_eq!(
            (kind.as_str(), heading.as_str()),
            ("ok", "PAR2 files created"),
            "{details}"
        );
        let par2 = tmp.par2();
        assert_eq!(par2.len(), 2, "{par2:?}");
        assert!(par2.contains(&format!("{name}.par2")), "{par2:?}");

        // From any file of the set.
        for p in &par2 {
            let (kind, ..) = tmp.run("check", &[&tmp.files().join(p)]);
            assert_eq!(kind, "ok", "{p}");
        }
        damage(&file, 5000, 3000);
        let damaged = fs::read(&file).unwrap();
        let index = tmp.files().join(format!("{name}.par2"));
        assert_eq!(tmp.run("check", &[&index]).0, "repairable");
        assert_eq!(
            fs::read(&file).unwrap(),
            damaged,
            "checking must not repair"
        );
        let (kind, heading, _) = tmp.run("repair", &[&index]);
        assert_eq!((kind.as_str(), heading.as_str()), ("ok", "Repair complete"));
        assert_eq!(fs::read(&file).unwrap(), original);
        assert_eq!(
            fs::read(tmp.files().join(format!("{name}.1"))).unwrap(),
            damaged
        );
    }
}

/// Finder hands over `é` as `e` and an accent, even if the disk has one character.
#[test]
fn accents_as_finder_writes_them() {
    let tmp = TempDir::new();
    let file = tmp.write("foto \u{e9}.dat", 200_000);
    let original = fs::read(&file).unwrap();
    let from_finder = tmp.files().join("foto e\u{301}.dat");
    assert_eq!(tmp.run("create", &[&from_finder]).0, "ok");
    // Named, and stored in the set, as on the disk.
    let par2 = tmp.par2();
    assert!(
        par2.contains(&"foto \u{e9}.dat.par2".to_owned()),
        "{par2:?}"
    );
    let index = fs::read(tmp.files().join("foto \u{e9}.dat.par2")).unwrap();
    let stored = "foto \u{e9}.dat".as_bytes();
    assert!(index.windows(stored.len()).any(|w| w == stored));

    damage(&file, 5000, 3000);
    let selected: Vec<PathBuf> = par2
        .iter()
        .map(|n| tmp.files().join(n.replace('\u{e9}', "e\u{301}")))
        .collect();
    let all: Vec<&Path> = selected.iter().map(PathBuf::as_path).collect();
    for items in [&all[..1], &all[1..], &all[..]] {
        let (kind, _, details) = tmp.run("check", items);
        assert_eq!(kind, "repairable", "{details}");
    }
    assert_eq!(tmp.run("repair", &all).1, "Repair complete");
    assert_eq!(fs::read(&file).unwrap(), original);
}

#[test]
fn several_items_make_one_set_named_after_their_folder() {
    let tmp = TempDir::new();
    let (a, b) = (tmp.write("a", 50_000), tmp.write("b c", 60_000));
    tmp.write("sub/deep/d", 70_000);
    let sub = tmp.files().join("sub");
    let (kind, _, details) = tmp.run("create", &[&a, &b, &sub]);
    assert_eq!(kind, "ok");
    assert!(details.starts_with("3 files protected"), "{details}");
    assert_eq!(tmp.par2()[0], "files.par2");
}

#[test]
fn a_folder_without_the_files_finder_rewrites() {
    let tmp = TempDir::new();
    for name in ["photos/a", "photos/sub/b", "photos/._alone"] {
        tmp.write(name, 40_000);
    }
    let store = tmp.write("photos/.DS_Store", 6000);
    tmp.write("photos/._a", 4000);
    let folder = tmp.files().join("photos");
    let (kind, _, details) = tmp.run("create", &[&folder]);
    assert_eq!(kind, "ok", "{details}");
    assert!(details.starts_with("3 files protected"), "{details}");
    fs::write(&store, "changed").unwrap();
    let index = tmp.files().join("photos.par2");
    assert_eq!(tmp.run("check", &[&index]).0, "ok");
}

#[test]
fn an_existing_set_is_never_replaced() {
    let tmp = TempDir::new();
    let file = tmp.write("a", 50_000);
    tmp.run("create", &[&file]);
    let before = tree(&tmp.files());
    tmp.run("create", &[&file]);
    // A volume without its index takes the name too.
    fs::remove_file(tmp.files().join("a 2.par2")).unwrap();
    tmp.run("create", &[&file]);
    let after = tree(&tmp.files());
    assert!(before.iter().all(|(p, data)| after.get(p) == Some(data)));
    assert!(
        tmp.par2().contains(&"a 3.par2".to_owned()),
        "{:?}",
        tmp.par2()
    );
}

#[test]
fn damage_beyond_repair_changes_nothing() {
    let tmp = TempDir::new();
    let file = tmp.write("a", 200_000);
    tmp.run("create", &[&file]);
    damage(&file, 0, 100_000);
    let before = tree(&tmp.files());
    let index = tmp.files().join("a.par2");
    for mode in ["check", "repair"] {
        let (kind, heading, _) = tmp.run(mode, &[&index]);
        assert_eq!(kind, "error");
        assert_eq!(heading, "Damage found: it cannot be repaired");
    }
    assert!(tree(&tmp.files()) == before);
}

#[test]
fn selections_that_make_no_sense_are_explained() {
    let tmp = TempDir::new();
    let (a, b) = (tmp.write("a", 9000), tmp.write("sub/b", 9000));
    let not_par2 = tmp.write("fake.par2", 9000);
    let empty = tmp.write("empty", 0);
    let before = tree(&tmp.files());
    let cases: [(&str, &[&Path], &str); 6] = [
        ("create", &[&a, &b], "different folders"),
        ("create", &[&not_par2], "PAR2 files already"),
        ("create", &[&empty], ""),
        ("check", &[&a], "Select a .par2 file"),
        ("check", &[&not_par2], "no usable PAR2 data"),
        ("create", &[&tmp.files().join("gone")], ""),
    ];
    for (mode, items, expected) in cases {
        let (kind, _, details) = tmp.run(mode, items);
        assert_eq!(kind, "error", "{items:?}");
        assert!(
            details.contains(expected) && !details.is_empty(),
            "{details}"
        );
    }
    assert!(tree(&tmp.files()) == before);
}

#[test]
fn stopping_leaves_only_the_inputs_and_says_so() {
    let tmp = TempDir::new();
    let file = tmp.write("big", 60_000_000);
    let before = tree(&tmp.files());
    tmp.prepare("create", &[&file]);
    let mut child = Command::new(BIN)
        .args(["finder", "run"])
        .arg(tmp.0.join("job"))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(60));
    Command::new("kill")
        .arg(child.id().to_string())
        .status()
        .unwrap();
    let status = child.wait().unwrap();
    if !status.success() && tmp.0.join("job/result").exists() {
        assert_eq!(tmp.result().1, "Stopped");
        assert!(tree(&tmp.files()) == before);
    }
}

fn finder(home: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("finder")
        .args(args)
        .env("HOME", home)
        .output()
        .unwrap()
}

fn helper(home: &Path, args: &[&OsStr]) -> String {
    let script = home.join("Library/Application Support/oxipar/helper.sh");
    let out = Command::new("/bin/sh")
        .arg(script)
        .args(args)
        .env("HOME", home)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn install_and_remove_leave_everything_else_alone() {
    let home = TempDir::new();
    let home = home.0.as_path();
    let services = home.join("Library/Services");
    let other = services.join("Mine.workflow/Contents");
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(home.join("Library/Application Support")).unwrap();
    fs::write(other.join("Info.plist"), "<string>mine</string>").unwrap();
    let before = tree(home);

    for _ in 0..2 {
        let out = finder(home, &["install"]);
        assert!(out.status.success(), "{out:?}");
    }
    let status = finder(home, &["status"]);
    assert!(status.stdout.starts_with(b"Installed."), "{status:?}");
    for name in ["Create PAR2", "Verify or Repair PAR2"] {
        for file in ["Info.plist", "document.wflow"] {
            let path = services.join(format!("{name}.workflow/Contents/{file}"));
            let out = Command::new("plutil")
                .arg("-lint")
                .arg(&path)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }
    let app = home.join("Library/Application Support/oxipar/PAR2.app");
    let out = Command::new("codesign")
        .arg("--verify")
        .arg(&app)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");

    assert!(finder(home, &["remove"]).status.success());
    assert!(tree(home) == before);
    // Again, with nothing to remove.
    assert!(finder(home, &["remove"]).status.success());
}

#[test]
fn a_workflow_of_someone_else_with_the_same_name_is_kept() {
    let home = TempDir::new();
    let home = home.0.as_path();
    let theirs = home.join("Library/Services/Create PAR2.workflow/Contents");
    fs::create_dir_all(&theirs).unwrap();
    fs::write(theirs.join("Info.plist"), "<string>mine</string>").unwrap();
    let before = tree(home);
    assert!(!finder(home, &["install"]).status.success());
    assert!(finder(home, &["remove"]).status.success());
    assert!(tree(home) == before);
}

#[test]
fn the_helper_runs_a_job_from_start_to_end() {
    let home = TempDir::new();
    assert!(finder(&home.0, &["install"]).status.success());
    let file = home.write("it's é", 100_000);
    home.prepare("create", &[&file]);
    let job = home.0.join("job");
    let job = job.as_os_str();
    assert_eq!(helper(&home.0, &["start".as_ref(), job]), "started\n");
    while helper(&home.0, &["progress".as_ref(), job]).starts_with("running") {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(helper(&home.0, &["kind".as_ref(), job]), "ok\n");
    assert_eq!(
        helper(&home.0, &["heading".as_ref(), job]),
        "PAR2 files created\n"
    );
    assert!(helper(&home.0, &["details".as_ref(), job]).contains("it's é.par2"));
}
