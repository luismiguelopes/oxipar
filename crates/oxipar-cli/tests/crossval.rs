//! Cross-validation against par2cmdline. Every test is skipped when `par2` is not
//! on the PATH.
//!
//! - Damage scenarios: par2cmdline must verify and repair sets created by oxipar.
//! - Differential test (ignored by default, it is slow): random files and options;
//!   oxipar's output must be byte-identical to par2cmdline's, except for the
//!   Creator packet. Run it with:
//!
//!   ```sh
//!   OXIPAR_CROSSVAL_CASES=500 cargo test -p oxipar-cli --test crossval -- --ignored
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

    let repair = run("par2", tmp.path(), &["repair", "-q", "set.par2"]);
    if repairable {
        assert!(repair.status.success(), "{tag}: {}", text(&repair));
        for (name, data) in &files {
            let now = std::fs::read(tmp.path().join(name)).unwrap_or_default();
            assert!(now == *data, "{tag}: {name} not restored");
        }
    } else {
        assert!(!repair.status.success(), "{tag}: repair should fail");
    }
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
        match rng.below(4) {
            0 => opts.push("-u".into()),
            1 => opts.extend(["-n".into(), rng.pick(&[1, 2, 3, 8]).to_string()]),
            _ => {}
        }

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
        ox_args.extend(&args);
        let theirs = run("par2", pc.path(), &pc_args);
        let ours = run(BIN, ox.path(), &ox_args);
        let label = format!(
            "case {case}: {:?} {}",
            files.iter().map(|(n, d)| (n, d.len())).collect::<Vec<_>>(),
            opts.join(" ")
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
