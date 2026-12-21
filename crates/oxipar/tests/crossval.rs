//! Cross-validation against par2cmdline. Every test is skipped when `par2` is not
//! on the PATH.
//!
//! - Damage scenarios: par2cmdline must verify and repair sets created by oxipar.
//! - Verification: `oxipar verify` must reach the same verdict (exit code) and count
//!   the same available data slices as `par2 verify`.
//! - Repair: the damage scenarios are repaired by `oxipar repair` too, on a copy, and
//!   oxipar repairs sets created by par2cmdline.
//! - Differential tests (ignored by default, they are slow): random files and
//!   options (including `-l`, `-f`, and a low memory limit for oxipar), where
//!   oxipar's output must be byte-identical to par2cmdline's except for the Creator
//!   packet; and random damage, where both must verify alike and,
//!   when par2cmdline repairs, oxipar must restore every file too. The damage
//!   tests run on random data and on structured data (zeros, periods, repeated
//!   blocks, text, near-copies), where oxipar may find more slices. Run them with:
//!
//!   ```sh
//!   OXIPAR_CROSSVAL_CASES=500 cargo test -p oxipar --test crossval -- --ignored
//!   ```

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_oxipar");

/// Small deterministic PRNG (xorshift64*), so the tests need no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }

    /// `n` bytes with the patterns real files have and random data lacks: zeros,
    /// a constant byte, short periods, blocks repeated every slice (whole slices
    /// that are equal), text, sparse data, and near-copies of one block. These
    /// make the slice search meet many equal or wrongly-placed matches.
    fn structured(&mut self, n: usize, slice: usize) -> Vec<u8> {
        let period = |rng: &mut Rng, p: usize| -> Vec<u8> {
            let pattern = rng.bytes(p.max(1));
            pattern.iter().copied().cycle().take(n).collect()
        };
        match self.below(9) {
            0 => vec![0; n],
            1 => vec![self.next() as u8; n],
            2 => {
                let p = 1 + self.below(700) as usize;
                period(self, p)
            }
            3 => {
                // Periods tied to the slice size: whole slices repeat, or slices
                // repeat with a shift.
                let p = match self.below(4) {
                    0 => slice,
                    1 => 2 * slice,
                    2 => slice / 2,
                    _ => slice + 1 + self.below(8) as usize,
                };
                period(self, p)
            }
            4 => {
                let words: [&[u8]; 8] = [
                    b"the ",
                    b"data ",
                    b"archive ",
                    b"of ",
                    b"parity ",
                    b"\n",
                    b"slice ",
                    b"0000 ",
                ];
                let mut out = Vec::with_capacity(n + 16);
                while out.len() < n {
                    let word = *self.pick::<&[u8]>(&words);
                    out.extend_from_slice(word);
                }
                out.truncate(n);
                out
            }
            5 => {
                // Sparse: zeros with a few random runs.
                let mut out = vec![0; n];
                for _ in 0..=self.below(6) {
                    if n == 0 {
                        break;
                    }
                    let at = self.below(n as u64) as usize;
                    let len = (1 + self.below(3 * slice as u64) as usize).min(n - at);
                    let run = self.bytes(len);
                    out[at..at + len].copy_from_slice(&run);
                }
                out
            }
            6 => {
                // Random with long runs of zeros.
                let mut out = self.bytes(n);
                for _ in 0..=self.below(4) {
                    if n == 0 {
                        break;
                    }
                    let at = self.below(n as u64) as usize;
                    let len = (self.below(4 * slice as u64) as usize).min(n - at);
                    out[at..at + len].fill(0);
                }
                out
            }
            7 => {
                // One random block repeated, each copy with a few bytes changed.
                let block = 1 + self.below(3 * slice as u64) as usize;
                let base = self.bytes(block);
                let mut out = Vec::with_capacity(n + block);
                while out.len() < n {
                    let mut copy = base.clone();
                    if self.below(2) == 0 {
                        let i = self.below(block as u64) as usize;
                        copy[i] ^= 1 + self.below(255) as u8;
                    }
                    out.extend(copy);
                }
                out.truncate(n);
                out
            }
            _ => self.bytes(n),
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("oxipar-xval-{tag}-{}-{seq}", std::process::id()));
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

fn par2_available() -> bool {
    Command::new("par2").arg("--version").output().is_ok()
}

fn run(program: &str, dir: &Path, args: &[&str]) -> Output {
    Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Writes `files` (name, contents) under `dir`, creating subdirectories.
fn write_files(dir: &Path, files: &[(String, Vec<u8>)]) {
    for (name, data) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
}

/// Splits a PAR2 file into its packets.
fn packets(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(i) = data[pos..].windows(8).position(|w| w == b"PAR2\0PKT") {
        let start = pos + i;
        let len = u64::from_le_bytes(data[start + 8..start + 16].try_into().unwrap()) as usize;
        out.push(&data[start..start + len]);
        pos = start + len;
    }
    out
}

/// The `.par2` files in `dir`, sorted.
fn par2_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".par2"))
        .collect();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// Damage scenarios
// ---------------------------------------------------------------------------

/// The input files used by the damage scenarios: 6 files, ~330 KiB, a subdirectory
/// and a non-ASCII name.
fn scenario_files() -> Vec<(String, Vec<u8>)> {
    let mut rng = Rng(0xDA_4A6E);
    vec![
        ("big.bin".into(), rng.bytes(150_000)),
        ("medium.dat".into(), rng.bytes(65_536)),
        ("docs/readme.txt".into(), b"hello\n".repeat(5_000)),
        ("docs/notas-ação.txt".into(), rng.bytes(40_001)),
        ("tiny".into(), vec![42]),
        ("exact".into(), rng.bytes(4096 * 10)),
    ]
}

/// Creates a set with oxipar (4 KiB slices, 20% redundancy in 4 volumes), applies
/// `damage`, then checks that par2cmdline repairs everything (or, when
/// `repairable` is false, that it refuses).
fn scenario(tag: &str, repairable: bool, damage: impl FnOnce(&Path)) {
    if !par2_available() {
        eprintln!("skipped: par2cmdline not installed");
        return;
    }
    let tmp = TempDir::new(tag);
    let files = scenario_files();
    write_files(tmp.path(), &files);
    let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    let mut args = vec![
        "create", "-s", "4096", "-r", "20", "-n", "4", "set.par2", "--",
    ];
    args.extend(&names);
    let out = run(BIN, tmp.path(), &args);
    assert!(out.status.success(), "{}", text(&out));

    let verify = run("par2", tmp.path(), &["verify", "-q", "set.par2"]);
    assert!(verify.status.success(), "clean set: {}", text(&verify));

    damage(tmp.path());
    let copy = TempDir::new(&format!("{tag}-oxipar"));
    copy_dir(tmp.path(), copy.path());

    for (program, dir) in [("par2", tmp.path()), (BIN, copy.path())] {
        let repair = run(program, dir, &["repair", "-q", "set.par2"]);
        if repairable {
            assert!(
                repair.status.success(),
                "{tag} {program}: {}",
                text(&repair)
            );
            assert_restored(dir, &files).unwrap_or_else(|e| panic!("{tag} {program}: {e}"));
        } else {
            assert!(
                !repair.status.success(),
                "{tag} {program}: repair should fail"
            );
        }
    }
    // oxipar refuses with par2cmdline's exit code.
    if !repairable {
        let ours = run(BIN, copy.path(), &["repair", "-q", "set.par2"]);
        assert_eq!(ours.status.code(), Some(2), "{tag}: {}", text(&ours));
    }
}

/// Copies the contents of `from` into the existing directory `to`.
fn copy_dir(from: &Path, to: &Path) {
    let status = Command::new("cp")
        .arg("-R")
        .arg(format!("{}/.", from.display()))
        .arg(to)
        .status()
        .unwrap();
    assert!(status.success());
}

/// Checks that every file has its original content.
fn assert_restored(dir: &Path, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    for (name, data) in files {
        let now = std::fs::read(dir.join(name)).unwrap_or_default();
        if now != *data {
            return Err(format!("{name} not restored"));
        }
    }
    Ok(())
}

fn corrupt(path: &Path, offsets: &[usize]) {
    let mut data = std::fs::read(path).unwrap();
    for &o in offsets {
        data[o] ^= 0xA5;
    }
    std::fs::write(path, data).unwrap();
}

#[test]
fn repair_deleted_files() {
    scenario("deleted", true, |d| {
        // 11 of the 16 recovery slices are needed.
        std::fs::remove_file(d.join("tiny")).unwrap(); // 1 slice
        std::fs::remove_file(d.join("docs/notas-ação.txt")).unwrap(); // 10 slices
    });
}

#[test]
fn repair_truncated_and_extended_files() {
    scenario("truncated", true, |d| {
        let big = d.join("big.bin");
        let data = std::fs::read(&big).unwrap();
        std::fs::write(&big, &data[..100_000]).unwrap(); // last 13 slices lost
        let mut exact = std::fs::read(d.join("exact")).unwrap();
        exact.extend_from_slice(b"trailing garbage");
        std::fs::write(d.join("exact"), exact).unwrap();
    });
}

#[test]
fn repair_scattered_corruption() {
    scenario("scattered", true, |d| {
        corrupt(&d.join("big.bin"), &[0, 5000, 70_000, 149_999]);
        corrupt(&d.join("docs/readme.txt"), &[12_345]);
        corrupt(&d.join("tiny"), &[0]);
        corrupt(&d.join("exact"), &[4095, 4096]);
    });
}

#[test]
fn repair_with_missing_volumes_and_index() {
    scenario("novolumes", true, |d| {
        // Lose the index and one volume; the remaining volumes carry all the
        // critical packets and enough recovery slices.
        std::fs::remove_file(d.join("set.par2")).unwrap();
        let vols: Vec<String> = par2_files(d);
        std::fs::remove_file(d.join(&vols[0])).unwrap();
        std::fs::remove_file(d.join("tiny")).unwrap();
        corrupt(&d.join("big.bin"), &[1, 40_000]);
        // par2cmdline needs a file to start from: point it at a surviving volume.
        std::fs::copy(d.join(&vols[1]), d.join("set.par2")).unwrap();
    });
}

#[test]
fn repair_with_damaged_volume() {
    scenario("badvolume", true, |d| {
        let vols = par2_files(d);
        let last = vols.last().unwrap();
        let len = std::fs::metadata(d.join(last)).unwrap().len() as usize;
        corrupt(&d.join(last), &[100, len / 2, len - 200]);
        corrupt(&d.join("medium.dat"), &[10, 30_000]);
    });
}

#[test]
fn damage_beyond_capacity_is_refused() {
    scenario("toomuch", false, |d| {
        // 20% of 82 slices = 16 recovery slices; destroy 37 input slices.
        std::fs::remove_file(d.join("big.bin")).unwrap();
    });
}

#[test]
fn oxipar_repairs_par2cmdline_sets() {
    if !par2_available() {
        eprintln!("skipped: par2cmdline not installed");
        return;
    }
    let tmp = TempDir::new("par2-made");
    let files = scenario_files();
    write_files(tmp.path(), &files);
    let mut args = vec!["create", "-q", "-s4096", "-r60", "set.par2", "--"];
    args.extend(files.iter().map(|(n, _)| n.as_str()));
    let out = run("par2", tmp.path(), &args);
    assert!(out.status.success(), "{}", text(&out));
    std::fs::remove_file(tmp.path().join("big.bin")).unwrap();
    corrupt(
        &tmp.path().join("docs/notas-ação.txt"),
        &[0, 20_000, 40_000],
    );
    std::fs::rename(tmp.path().join("medium.dat"), tmp.path().join("moved")).unwrap();
    let out = run(BIN, tmp.path(), &["repair", "set.par2", "moved"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_restored(tmp.path(), &files).unwrap();
    assert!(tmp.path().join("docs/notas-ação.txt.1").exists());
    let verify = run("par2", tmp.path(), &["verify", "-q", "set.par2"]);
    assert!(verify.status.success(), "{}", text(&verify));
}

// ---------------------------------------------------------------------------
// Differential test
// ---------------------------------------------------------------------------

#[test]
#[ignore = "slow: runs par2cmdline many times; use --ignored"]
fn differential_random_sets() {
    if !par2_available() {
        eprintln!("skipped: par2cmdline not installed");
        return;
    }
    let cases: u64 = std::env::var("OXIPAR_CROSSVAL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let seed: u64 = std::env::var("OXIPAR_CROSSVAL_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x5EED);
    let names = [
        "a.bin",
        "b c.txt",
        "dir/x.dat",
        "dir/sub/y",
        "ünï.txt",
        "z",
        "-dash",
        ".hidden",
    ];
    let mut rng = Rng(seed | 1);
    let mut failures = Vec::new();
    for case in 0..cases {
        let mut chosen: Vec<&str> = Vec::new();
        for _ in 0..=rng.below(4) {
            let n = *rng.pick(&names);
            if !chosen.contains(&n) {
                chosen.push(n);
            }
        }
        let files: Vec<(String, Vec<u8>)> = chosen
            .iter()
            .map(|n| {
                let size = match rng.below(10) {
                    0 => 1 + rng.below(3) as usize,
                    1 | 2 => 4096 * (1 + rng.below(3) as usize),
                    _ => 1 + rng.below(300_000) as usize,
                };
                (n.to_string(), rng.bytes(size))
            })
            .collect();
        let mut opts: Vec<String> = Vec::new();
        match rng.below(3) {
            0 => opts.extend(["-s".into(), (4 * (1 + rng.below(5000))).to_string()]),
            1 => opts.extend([
                "-b".into(),
                rng.pick(&[1, 3, 10, 100, 777, 2000, 5000]).to_string(),
            ]),
            _ => {}
        }
        match rng.below(3) {
            0 => opts.extend(["-r".into(), rng.pick(&[1, 5, 10, 33, 100]).to_string()]),
            1 => opts.extend(["-c".into(), rng.pick(&[0, 1, 2, 7, 31, 100]).to_string()]),
            _ => {}
        }
        match rng.below(5) {
            0 => opts.push("-u".into()),
            1 => opts.extend(["-n".into(), rng.pick(&[1, 2, 3, 8]).to_string()]),
            2 => opts.push("-l".into()),
            _ => {}
        }
        if rng.below(4) == 0 {
            opts.extend(["-f".into(), rng.pick(&[1, 5, 100, 1000]).to_string()]);
        }
        // oxipar only: a 1 MiB memory limit, which splits larger sets into passes.
        let low_memory = rng.below(3) == 0;

        let ox = TempDir::new("diff-ox");
        let pc = TempDir::new("diff-pc");
        write_files(ox.path(), &files);
        write_files(pc.path(), &files);
        let mut args: Vec<&str> = opts.iter().map(String::as_str).collect();
        args.extend(["s.par2", "--"]);
        args.extend(chosen.iter().copied());

        let mut pc_args = vec!["create", "-q", "-q", "-T1"];
        pc_args.extend(&args);
        let mut ox_args = vec!["create"];
        if low_memory {
            ox_args.extend(["-m", "1"]);
        }
        ox_args.extend(&args);
        let theirs = run("par2", pc.path(), &pc_args);
        let ours = run(BIN, ox.path(), &ox_args);
        let label = format!(
            "case {case}: {:?} {}{}",
            files.iter().map(|(n, d)| (n, d.len())).collect::<Vec<_>>(),
            opts.join(" "),
            if low_memory { " (oxipar -m 1)" } else { "" }
        );
        if theirs.status.success() != ours.status.success() {
            failures.push(format!("{label}: exit status differs\n{}", text(&ours)));
            continue;
        }
        if !theirs.status.success() {
            continue;
        }
        let (a, b) = (par2_files(ox.path()), par2_files(pc.path()));
        if a != b {
            failures.push(format!("{label}: file names {a:?} vs {b:?}"));
            continue;
        }
        for name in &a {
            let x = std::fs::read(ox.path().join(name)).unwrap();
            let y = std::fs::read(pc.path().join(name)).unwrap();
            let (px, py) = (packets(&x), packets(&y));
            let same = px.len() == py.len()
                && px[..px.len() - 1]
                    .iter()
                    .zip(&py[..py.len() - 1])
                    .all(|(p, q)| p == q);
            if !same {
                failures.push(format!("{label}: {name} differs"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {cases} cases failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

/// Exit code and number of available data slices reported by a verification.
/// The count is `None` when every file is correct (neither tool prints it then).
fn verdict(program: &str, dir: &Path, extra: &[String]) -> (Option<i32>, Option<u64>) {
    let mut args = vec!["verify", "set.par2"];
    args.extend(extra.iter().map(String::as_str));
    let out = run(program, dir, &args);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let count = stdout.lines().find_map(|line| {
        let rest = line
            .trim()
            .strip_prefix("You have ")
            .or_else(|| line.trim().strip_prefix("Data slices available: "))?;
        rest.split(' ').next()?.parse().ok()
    });
    (out.status.code(), count)
}

/// Whether two verdicts agree. oxipar may find *more* slices than par2cmdline: it
/// also looks for a file's short last slice at its original offset, which
/// par2cmdline misses when, for example, a file smaller than one slice has grown.
/// Every slice found is confirmed by MD5, so more is never wrong; it can only turn
/// "repair not possible" (2) into "repair possible" (1).
fn agree(theirs: (Option<i32>, Option<u64>), ours: (Option<i32>, Option<u64>)) -> bool {
    match (theirs, ours) {
        (t, o) if t == o => true,
        ((Some(tc), Some(tn)), (Some(oc), Some(on))) => {
            on > tn && (oc == tc || (tc == 2 && oc == 1))
        }
        _ => false,
    }
}

/// Creates a set of `files` with oxipar, applies `damage` (which returns the extra
/// files to pass), and checks that oxipar and par2cmdline verify alike.
fn compare_verify(
    tag: &str,
    files: &[(String, Vec<u8>)],
    create_opts: &[&str],
    damage: impl FnOnce(&Path) -> Vec<String>,
) -> Result<(), String> {
    let tmp = TempDir::new(tag);
    write_files(tmp.path(), files);
    let mut args = vec!["create"];
    args.extend(create_opts);
    args.extend(["set.par2", "--"]);
    args.extend(files.iter().map(|(n, _)| n.as_str()));
    let out = run(BIN, tmp.path(), &args);
    if !out.status.success() {
        return Err(format!("{tag}: create failed: {}", text(&out)));
    }
    let extra = damage(tmp.path());
    let theirs = verdict("par2", tmp.path(), &extra);
    let ours = verdict(BIN, tmp.path(), &extra);
    if agree(theirs, ours) {
        return Ok(());
    }
    // Keep the failing case for inspection when asked to.
    if let Ok(keep) = std::env::var("OXIPAR_CROSSVAL_KEEP") {
        let dest = Path::new(&keep).join(tmp.path().file_name().unwrap_or_default());
        let _ = Command::new("cp")
            .arg("-R")
            .arg(tmp.path())
            .arg(&dest)
            .status();
    }
    Err(format!(
        "{tag}: par2 {theirs:?}, oxipar {ours:?} (extra {extra:?})"
    ))
}

fn check_verify(tag: &str, damage: impl FnOnce(&Path) -> Vec<String>) {
    if !par2_available() {
        eprintln!("skipped: par2cmdline not installed");
        return;
    }
    let opts = ["-s", "4096", "-r", "10", "-n", "3"];
    if let Err(e) = compare_verify(tag, &scenario_files(), &opts, damage) {
        panic!("{e}");
    }
}

#[test]
fn verify_intact_set() {
    check_verify("v-intact", |_| Vec::new());
}

#[test]
fn verify_deleted_and_truncated_files() {
    check_verify("v-deleted", |d| {
        std::fs::remove_file(d.join("tiny")).unwrap();
        Vec::new()
    });
    check_verify("v-truncated", |d| {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(d.join("big.bin"))
            .unwrap();
        f.set_len(100_001).unwrap();
        Vec::new()
    });
    check_verify("v-beyond", |d| {
        std::fs::remove_file(d.join("big.bin")).unwrap();
        Vec::new()
    });
}

#[test]
fn verify_shifted_and_extended_files() {
    check_verify("v-inserted", |d| {
        let path = d.join("big.bin");
        let mut data = std::fs::read(&path).unwrap();
        data.splice(10_000..10_000, *b"inserted");
        std::fs::write(path, data).unwrap();
        Vec::new()
    });
    check_verify("v-removed", |d| {
        let path = d.join("docs/notas-ação.txt");
        let mut data = std::fs::read(&path).unwrap();
        data.drain(5..17);
        std::fs::write(path, data).unwrap();
        Vec::new()
    });
    check_verify("v-appended", |d| {
        let path = d.join("medium.dat");
        let mut data = std::fs::read(&path).unwrap();
        data.extend_from_slice(b"tail");
        std::fs::write(path, data).unwrap();
        Vec::new()
    });
}

#[test]
fn verify_corruption_renames_and_damaged_volumes() {
    check_verify("v-corrupt", |d| {
        corrupt(&d.join("big.bin"), &[0, 77_777, 149_999]);
        corrupt(&d.join("exact"), &[4096]);
        Vec::new()
    });
    check_verify("v-renamed", |d| {
        std::fs::rename(d.join("medium.dat"), d.join("other.dat")).unwrap();
        vec!["other.dat".into()]
    });
    check_verify("v-swapped", |d| {
        std::fs::copy(d.join("tiny"), d.join("exact")).unwrap();
        Vec::new()
    });
    check_verify("v-volume", |d| {
        let vol = par2_files(d)
            .into_iter()
            .find(|n| n.contains(".vol"))
            .unwrap();
        let len = std::fs::metadata(d.join(&vol)).unwrap().len() as usize;
        corrupt(&d.join(vol), &[len / 2]);
        corrupt(&d.join("big.bin"), &[1]);
        Vec::new()
    });
}

/// Applies one random kind of damage to the set in `dir`, returning the extra files
/// to pass to the verifier.
/// Files and creation options for one random damage case. With `structured`, the
/// contents come from [`Rng::structured`], and a file may be a near-copy of another.
fn damage_case(rng: &mut Rng, structured: bool) -> (Vec<(String, Vec<u8>)>, String, String) {
    let count = 1 + rng.below(4) as usize;
    let size = |rng: &mut Rng| match rng.below(8) {
        0 => 1 + rng.below(10) as usize,
        1 => 1024 * (1 + rng.below(40) as usize),
        _ => 1 + rng.below(120_000) as usize,
    };
    if !structured {
        // The original random cases: keep the order of draws, so that seeds keep
        // naming the same cases.
        let files = (0..count)
            .map(|i| {
                let n = size(rng);
                (format!("f{i}.bin"), rng.bytes(n))
            })
            .collect();
        let slice = (4 * (16 + rng.below(1500))).to_string();
        let redundancy = rng.pick(&["5", "10", "30", "60"]).to_string();
        return (files, slice, redundancy);
    }
    let slice = 4 * (16 + rng.below(1500)) as usize;
    let mut files: Vec<(String, Vec<u8>)> = (0..count)
        .map(|i| {
            let n = size(rng);
            (format!("f{i}.bin"), rng.structured(n, slice))
        })
        .collect();
    if count > 1 && rng.below(3) == 0 {
        let mut copy = files[0].1.clone();
        for _ in 0..rng.below(3) {
            if !copy.is_empty() {
                let i = rng.below(copy.len() as u64) as usize;
                copy[i] ^= 1 + rng.below(255) as u8;
            }
        }
        files[count - 1].1 = copy;
    }
    let redundancy = rng.pick(&["5", "10", "30", "60"]).to_string();
    (files, slice.to_string(), redundancy)
}

fn random_damage(rng: &mut Rng, dir: &Path, names: &[String]) -> Vec<String> {
    let mut extra = Vec::new();
    for _ in 0..=rng.below(2) {
        let name = rng.pick(names).clone();
        let path = dir.join(&name);
        let Ok(mut data) = std::fs::read(&path) else {
            continue;
        };
        let at = |rng: &mut Rng, len: usize| rng.below(len as u64 + 1) as usize;
        match rng.below(9) {
            0 => {
                std::fs::remove_file(&path).unwrap();
                continue;
            }
            1 => data.truncate(at(rng, data.len())),
            2 => {
                let n = 1 + rng.below(5000) as usize;
                let more = rng.bytes(n);
                data.extend(more);
            }
            3 => {
                for _ in 0..=rng.below(4) {
                    if !data.is_empty() {
                        let i = rng.below(data.len() as u64) as usize;
                        data[i] ^= 1 + rng.below(255) as u8;
                    }
                }
            }
            4 => {
                let i = at(rng, data.len());
                let n = 1 + rng.below(100) as usize;
                let more = rng.bytes(n);
                data.splice(i..i, more);
            }
            5 => {
                let i = at(rng, data.len());
                let j = (i + 1 + rng.below(100) as usize).min(data.len());
                data.drain(i..j);
            }
            6 => {
                let renamed = format!("renamed-{}", extra.len());
                std::fs::rename(&path, dir.join(&renamed)).unwrap();
                extra.push(renamed);
                continue;
            }
            7 => {
                let vols: Vec<String> = par2_files(dir)
                    .into_iter()
                    .filter(|n| n.contains(".vol"))
                    .collect();
                if !vols.is_empty() {
                    let _ = std::fs::remove_file(dir.join(rng.pick(&vols)));
                }
                continue;
            }
            _ => {
                let other = rng.pick(names).clone();
                if let Ok(content) = std::fs::read(dir.join(&other)) {
                    data = content;
                }
            }
        }
        std::fs::write(&path, data).unwrap();
    }
    extra
}

#[test]
#[ignore = "slow: runs par2cmdline many times; use --ignored"]
fn differential_verify_random_damage() {
    verify_cases(0xDA_3A6E, false);
}

#[test]
#[ignore = "slow: runs par2cmdline many times; use --ignored"]
fn differential_verify_structured_data() {
    verify_cases(0x57_2C7D, true);
}

fn verify_cases(default_seed: u64, structured: bool) {
    if !par2_available() {
        eprintln!("skipped: par2cmdline not installed");
        return;
    }
    let cases = env_number("OXIPAR_CROSSVAL_CASES").unwrap_or(100);
    let seed = env_number("OXIPAR_CROSSVAL_SEED").unwrap_or(default_seed);
    let mut rng = Rng(seed | 1);
    let mut failures = Vec::new();
    for case in 0..cases {
        let (files, slice, redundancy) = damage_case(&mut rng, structured);
        let opts = ["-s", slice.as_str(), "-r", redundancy.as_str()];
        let names: Vec<String> = files.iter().map(|(n, _)| n.clone()).collect();
        let mut damage_rng = Rng(rng.next() | 1);
        let tag = format!(
            "case {case}: {:?} -s{slice} -r{redundancy}",
            files.iter().map(|(n, d)| (n, d.len())).collect::<Vec<_>>()
        );
        if let Err(e) = compare_verify("diff-verify", &files, &opts, |d| {
            random_damage(&mut damage_rng, d, &names)
        }) {
            failures.push(format!("{tag}: {e}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {cases} cases failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

/// Creates a set of `files` with oxipar, applies `damage`, then repairs a copy with
/// each tool. When par2cmdline repairs, oxipar must restore every file; when it
/// refuses, oxipar must refuse too, unless it found more slices (see [`agree`]).
fn compare_repair(
    tag: &str,
    files: &[(String, Vec<u8>)],
    create_opts: &[&str],
    damage: impl FnOnce(&Path) -> Vec<String>,
) -> Result<Option<i32>, String> {
    let tmp = TempDir::new(tag);
    write_files(tmp.path(), files);
    let mut args = vec!["create"];
    args.extend(create_opts);
    args.extend(["set.par2", "--"]);
    args.extend(files.iter().map(|(n, _)| n.as_str()));
    let out = run(BIN, tmp.path(), &args);
    if !out.status.success() {
        return Err(format!("{tag}: create failed: {}", text(&out)));
    }
    let extra = damage(tmp.path());
    let copy = TempDir::new(&format!("{tag}-oxipar"));
    copy_dir(tmp.path(), copy.path());
    let mut args = vec!["repair", "set.par2"];
    args.extend(extra.iter().map(String::as_str));
    let theirs = run("par2", tmp.path(), &args);
    let ours = run(BIN, copy.path(), &args);
    let (tc, oc) = (theirs.status.code(), ours.status.code());
    let result = match (tc, oc) {
        (Some(0), Some(0)) | (Some(2), Some(0)) => assert_restored(copy.path(), files),
        (Some(2), Some(2)) => Ok(()),
        _ => Err(format!(
            "par2 exit {tc:?}, oxipar exit {oc:?}:\n{}",
            text(&ours)
        )),
    };
    if result.is_err() {
        if let Ok(keep) = std::env::var("OXIPAR_CROSSVAL_KEEP") {
            let dest = Path::new(&keep).join(tmp.path().file_name().unwrap_or_default());
            let _ = Command::new("cp")
                .arg("-R")
                .arg(tmp.path())
                .arg(&dest)
                .status();
        }
    }
    result
        .map(|()| tc)
        .map_err(|e| format!("{tag} (extra {extra:?}): {e}"))
}

#[test]
#[ignore = "slow: runs par2cmdline many times; use --ignored"]
fn differential_repair_random_damage() {
    repair_cases(0x5E_9A1D, false);
}

#[test]
#[ignore = "slow: runs par2cmdline many times; use --ignored"]
fn differential_repair_structured_data() {
    repair_cases(0x57_8E9A, true);
}

fn repair_cases(default_seed: u64, structured: bool) {
    if !par2_available() {
        eprintln!("skipped: par2cmdline not installed");
        return;
    }
    let cases = env_number("OXIPAR_CROSSVAL_CASES").unwrap_or(100);
    let seed = env_number("OXIPAR_CROSSVAL_SEED").unwrap_or(default_seed);
    let mut rng = Rng(seed | 1);
    let mut failures = Vec::new();
    let mut tally = std::collections::BTreeMap::new();
    for case in 0..cases {
        let (files, slice, redundancy) = damage_case(&mut rng, structured);
        let opts = ["-s", slice.as_str(), "-r", redundancy.as_str()];
        let names: Vec<String> = files.iter().map(|(n, _)| n.clone()).collect();
        let mut damage_rng = Rng(rng.next() | 1);
        let tag = format!(
            "case {case}: {:?} -s{slice} -r{redundancy}",
            files.iter().map(|(n, d)| (n, d.len())).collect::<Vec<_>>()
        );
        match compare_repair("diff-repair", &files, &opts, |d| {
            random_damage(&mut damage_rng, d, &names)
        }) {
            Ok(code) => *tally.entry(code).or_insert(0) += 1,
            Err(e) => failures.push(format!("{tag}: {e}")),
        }
    }
    eprintln!("par2cmdline repair exit codes: {tally:?}");
    assert!(
        failures.is_empty(),
        "{} of {cases} cases failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
