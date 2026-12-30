//! `oxipar explorer`: the work behind the actions, and their installation. What Explorer
//! shows is tested by hand.
#![cfg(windows)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_oxipar");

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("oxipar explorer é-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, len: usize) -> PathBuf {
        let path = self.0.join(name);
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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn explorer(args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("explorer")
        .args(args)
        .output()
        .unwrap()
}

/// Runs an action with `answers` typed in its window. Returns the exit code and the text.
fn run(mode: &str, items: &[&Path], answers: &str) -> (i32, String) {
    let mut child = Command::new(BIN)
        .args(["explorer", "run", mode])
        .args(items)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // It may end without reading everything.
    let _ = child.stdin.take().unwrap().write_all(answers.as_bytes());
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap(),
    )
}

fn damage(path: &Path) -> Vec<u8> {
    let mut data = fs::read(path).unwrap();
    data[5000..8000].iter_mut().for_each(|b| *b ^= 0x55);
    fs::write(path, &data).unwrap();
    data
}

#[test]
fn repairs_only_when_told_to() {
    for name in ["with spaces.bin", "ação & ü 😀 100% ^.bin", "-rf", "@list"] {
        let tmp = TempDir::new();
        let file = tmp.write(name, 200_000);
        let original = fs::read(&file).unwrap();
        let (code, text) = run("create", &[&file], "\n");
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("PAR2 files created"), "{text}");
        let index = tmp.0.join(format!("{name}.par2"));
        assert_eq!(run("check", &[&index], "\n").0, 0);

        let damaged = damage(&file);
        for answer in ["", "\n", "n\n"] {
            let (code, text) = run("check", &[&index], answer);
            assert_eq!(code, 1, "{text}");
            assert!(text.contains("Repair now?"), "{text}");
            assert_eq!(fs::read(&file).unwrap(), damaged);
        }
        let (code, text) = run("check", &[&index], "y\n\n");
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Repair complete"), "{text}");
        assert_eq!(fs::read(&file).unwrap(), original);
        assert_eq!(fs::read(tmp.0.join(format!("{name}.1"))).unwrap(), damaged);
    }
}

#[test]
fn several_items_without_the_files_explorer_rewrites() {
    let tmp = TempDir::new();
    let a = tmp.write("photos/a", 40_000);
    tmp.write("photos/sub/b", 40_000);
    tmp.write("photos/sub/Thumbs.db", 4000);
    let settings = tmp.write("photos/sub/desktop.ini", 4000);
    let sub = tmp.0.join("photos").join("sub");
    let (code, text) = run("create", &[&a, &sub], "\n");
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("2 files protected"), "{text}");
    fs::write(settings, "changed").unwrap();
    let index = tmp.0.join("photos").join("photos.par2");
    assert_eq!(run("check", &[&index], "\n").0, 0);
}

#[test]
fn problems_are_explained() {
    let tmp = TempDir::new();
    let file = tmp.write("a", 9000);
    let (code, text) = run("check", &[&file], "\n");
    assert_eq!(code, 6);
    assert!(text.contains("Select a .par2 file"), "{text}");
    let (code, text) = run("create", &[], "\n");
    assert_eq!(code, 6);
    assert!(text.contains("Nothing is selected"), "{text}");
}

fn powershell(script: &str, env: &[(&str, &Path)]) -> Output {
    Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

/// Starts an action through the Windows shell, waits for `expected`, and closes its window.
fn start(script: &str, env: &[(&str, &Path)], expected: &Path) {
    let out = powershell(
        &format!("$ErrorActionPreference = 'Stop'; $p = {script} -PassThru; $p.Id"),
        env,
    );
    assert!(out.status.success(), "{out:?}");
    let start = Instant::now();
    while !expected.exists() && start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(500));
    let id = String::from_utf8(out.stdout).unwrap();
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", id.trim()])
        .output();
    assert!(expected.exists(), "{script}");
}

/// Changes the registry and the Send to menu of the user who runs it, so only on CI.
#[test]
fn installed_actions_work_and_are_removed() {
    if std::env::var_os("CI").is_none() {
        eprintln!("skipped: it would change the actions installed for this user");
        return;
    }
    let link = PathBuf::from(std::env::var_os("APPDATA").unwrap())
        .join(r"Microsoft\Windows\SendTo\Create PAR2.lnk");
    let status = || String::from_utf8(explorer(&["status"]).stdout).unwrap();
    assert!(status().starts_with("Not installed."), "{}", status());

    // A shortcut of someone else is kept.
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    fs::write(&link, "mine").unwrap();
    assert!(!explorer(&["install"]).status.success());
    assert!(explorer(&["remove"]).status.success());
    assert_eq!(fs::read(&link).unwrap(), b"mine");
    fs::remove_file(&link).unwrap();
    assert!(status().starts_with("Not installed."), "{}", status());

    for _ in 0..2 {
        let out = explorer(&["install"]);
        assert!(out.status.success(), "{out:?}");
    }
    assert!(status().starts_with("Installed."), "{}", status());

    // The menu entries, as Explorer starts them.
    let tmp = TempDir::new();
    let file = tmp.write("ação & 100%.bin", 50_000);
    let verb = "Start-Process -FilePath $env:ITEM -Verb $env:VERB";
    let par2 = tmp.0.join("ação & 100%.bin.par2");
    let create = ("VERB", Path::new("oxipar.create"));
    start(verb, &[("ITEM", &file), create], &par2);
    let folder = tmp.write("folder/c", 50_000);
    let folder = folder.parent().unwrap();
    let par2 = tmp.0.join("folder.par2");
    start(verb, &[("ITEM", folder), create], &par2);
    let verbs = "(New-Object System.Diagnostics.ProcessStartInfo $env:ITEM).Verbs";
    let out = powershell(verbs, &[("ITEM", &par2)]);
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    eprintln!("verbs of a .par2 file: {out}");

    // The shortcut, with two files at once.
    let (a, b) = (tmp.write("two/a 1", 50_000), tmp.write("two/b 2", 50_000));
    let send = "Start-Process -FilePath $env:LINK -ArgumentList \
                ('\"' + $env:A + '\" \"' + $env:B + '\"')";
    let par2 = tmp.0.join("two").join("two.par2");
    start(send, &[("LINK", &link), ("A", &a), ("B", &b)], &par2);

    assert!(explorer(&["remove"]).status.success());
    assert!(status().starts_with("Not installed."), "{}", status());
    assert!(!link.exists());
    // Again, with nothing to remove.
    assert!(explorer(&["remove"]).status.success());
}
