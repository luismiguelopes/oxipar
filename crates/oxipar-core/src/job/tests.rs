//! Every operation, watched from the inside: the hook of a [`Job`] runs after every
//! change of the progress, so stages can be checked, and cancelled, at exact points.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::{
    CreateError, CreateOptions, Error, Outcome, Redundancy, RepairError, RepairOptions, Slicing,
    VerifyError, VerifyOptions, create_set, load_with_volumes, repair_set, verify_set,
};

const SLICE: u64 = 1024;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("oxipar-job-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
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

type Files = BTreeMap<String, Vec<u8>>;

fn inputs() -> Files {
    [
        ("a.bin", bytes(1, 20 * 1024 + 300)),
        ("b.bin", bytes(2, 4 * 1024)),
        ("c.bin", bytes(3, 4 * 1024)),
        ("d.txt", bytes(4, 17)),
        ("e.bin", bytes(5, 3 * 1024 + 1)),
    ]
    .map(|(name, data)| (name.to_owned(), data))
    .into()
}

fn write(dir: &Path, files: &Files) {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).unwrap();
    for (name, data) in files {
        fs::write(dir.join(name), data).unwrap();
    }
}

fn read(dir: &Path) -> Files {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            (name, fs::read(e.path()).unwrap())
        })
        .collect()
}

/// Memory for the whole slices, and for only a part of them.
const MEMORY: [(Option<u64>, bool); 2] = [(None, false), (Some(1), true)];

fn create(dir: &Path, memory_limit: Option<u64>, job: &Job) -> Result<(), CreateError> {
    let paths: Vec<PathBuf> = inputs().keys().map(|n| dir.join(n)).collect();
    let options = CreateOptions {
        slicing: Slicing::Size(SLICE),
        redundancy: Redundancy::Count(12),
        threads: Some(3),
        memory_limit,
        ..CreateOptions::default()
    };
    create_set(&dir.join("set.par2"), &paths, &options, job).map(|_| ())
}

/// A set with something for every stage: a.bin is damaged, b.bin and c.bin are swapped,
/// d.txt is missing, and e.bin was renamed.
fn damaged() -> Files {
    let tmp = TempDir::new("damaged");
    write(&tmp.0, &inputs());
    create(&tmp.0, None, &Job::new()).unwrap();
    let mut files = read(&tmp.0);
    let a = files.get_mut("a.bin").unwrap();
    a[3000] ^= 1;
    // Its short last slice is lost too.
    a.truncate(20 * 1024);
    let (b, c) = (files["b.bin"].clone(), files["c.bin"].clone());
    files.insert("b.bin".into(), c);
    files.insert("c.bin".into(), b);
    files.remove("d.txt");
    let e = files.remove("e.bin").unwrap();
    files.insert("extra".into(), e);
    files.insert("a.bin.oxipar-tmp".into(), b"not ours".to_vec());
    files
}

#[derive(Debug)]
enum Failure {
    Load(Error),
    Verify(VerifyError),
    Repair(RepairError),
}

fn repair(
    dir: &Path,
    memory_limit: Option<u64>,
    in_place: bool,
    job: &Job,
) -> Result<Outcome, Failure> {
    let loaded = load_with_volumes(dir.join("set.par2"), job).map_err(Failure::Load)?;
    let set = loaded.primary_set().unwrap();
    let options = VerifyOptions {
        base_dir: dir.to_path_buf(),
        extra_files: vec![dir.join("extra")],
        threads: Some(3),
        ..VerifyOptions::default()
    };
    let report = verify_set(set, &options, job).map_err(Failure::Verify)?;
    let options = RepairOptions {
        threads: Some(3),
        memory_limit,
        in_place,
    };
    repair_set(&loaded, set, &report, &options, job).map_err(Failure::Repair)?;
    Ok(report.outcome())
}

/// Runs `operation` and returns every progress it went through, in order, after
/// checking that it never goes back and that every stage reaches its end.
fn watch(operation: impl FnOnce(&Job)) -> Vec<Progress> {
    let log = Arc::new(Mutex::new(Vec::<Progress>::new()));
    let job = Job::with_hook({
        let log = Arc::clone(&log);
        move |job| {
            // Read under the lock, so the log is in order whatever thread this is.
            let mut log = log.lock().unwrap();
            log.push(job.progress().unwrap());
        }
    });
    operation(&job);
    let log = log.lock().unwrap().clone();
    for p in &log {
        assert!(p.done <= p.total, "{p:?}");
    }
    for (a, b) in log.iter().zip(&log[1..]) {
        if a.step == b.step {
            assert!(
                a.stage == b.stage && a.total == b.total && a.done <= b.done,
                "{a:?} {b:?}"
            );
        } else {
            assert_eq!(b.step, a.step + 1);
            assert_eq!(a.done, a.total, "the stage did not end: {a:?}");
        }
    }
    let last = log.last().unwrap();
    assert_eq!(last.done, last.total, "{last:?}");
    log
}

/// The stages in `log`, and for each its total and how much was counted before the
/// final jump to the total.
fn stages(log: &[Progress]) -> Vec<(Stage, u64, u64)> {
    let mut out: Vec<(Stage, u64, u64)> = Vec::new();
    let mut step = 0;
    for (i, p) in log.iter().enumerate() {
        if p.step != step {
            step = p.step;
            out.push((p.stage, p.total, 0));
        }
        // The last entry of a stage is that of `Meter::complete`.
        if log.get(i + 1).is_some_and(|next| next.step == step) {
            out.last_mut().unwrap().2 = p.done;
        }
    }
    out
}

/// A job that cancels itself once `stage` has done at least `done`.
fn cancel_at(stage: Stage, done: u64) -> Job {
    Job::with_hook(move |job| {
        if job
            .progress()
            .is_some_and(|p| p.stage == stage && p.done >= done)
        {
            job.cancel();
        }
    })
}

/// The points at which every stage is cancelled: its start, the middle and the end.
fn points(log: &[Progress]) -> Vec<(Stage, u64)> {
    stages(log)
        .into_iter()
        .flat_map(|(stage, total, _)| [(stage, 0), (stage, total.div_ceil(2)), (stage, total)])
        .collect()
}

#[test]
fn create_counts_exactly_and_never_goes_back() {
    let tmp = TempDir::new("create");
    let input: u64 = inputs().values().map(|d| d.len() as u64).sum();
    let mut sets = Vec::new();
    for (memory, passes) in MEMORY {
        write(&tmp.0, &inputs());
        let log = watch(|job| create(&tmp.0, memory, job).unwrap());
        let mut expected = vec![
            (Stage::Preparing, 5),
            (Stage::Hashing, input),
            (Stage::Writing, 12 * SLICE),
        ];
        if passes {
            // Slices are computed 256 bytes at a time. The part left after the first
            // pass: 20 + 4 + 4 + 3 whole slices, and 44 bytes of the last one of a.bin.
            let rest = 768;
            expected.push((Stage::Computing, 31 * rest + 44 + 12 * rest));
            expected.push((Stage::Flushing, 4));
        }
        let got = stages(&log);
        assert_eq!(got.len(), expected.len(), "{got:?}");
        for ((stage, total, counted), expected) in got.into_iter().zip(expected) {
            assert_eq!((stage, total), expected);
            assert_eq!(counted, total, "{stage}: the work does not add up");
        }
        sets.push(read(&tmp.0));
    }
    assert!(sets[0] == sets[1]);
}

#[test]
fn repair_counts_exactly_and_never_goes_back() {
    let tmp = TempDir::new("repair");
    let before = damaged();
    for (memory, _) in MEMORY {
        write(&tmp.0, &before);
        let log = watch(|job| {
            repair(&tmp.0, memory, false, job).unwrap();
        });
        let got = stages(&log);
        let names: Vec<Stage> = got.iter().map(|s| s.0).collect();
        assert_eq!(
            names,
            [
                Stage::Loading,
                Stage::Scanning,
                Stage::Rechecking,
                Stage::Rescanning,
                Stage::Solving,
                Stage::Rebuilding,
                Stage::Checking,
                Stage::Flushing,
                Stage::Committing,
            ]
        );
        for (stage, total, counted) in got {
            assert_eq!(counted, total, "{stage}: the work does not add up");
        }
        let after = read(&tmp.0);
        for (name, data) in inputs() {
            assert!(after[&name] == data, "{name}");
        }
        assert_eq!(after["a.bin.oxipar-tmp"], b"not ours");
    }
}

#[test]
fn cancelled_create_leaves_only_the_inputs() {
    let tmp = TempDir::new("cancel-create");
    for (memory, _) in MEMORY {
        write(&tmp.0, &inputs());
        let log = watch(|job| create(&tmp.0, memory, job).unwrap());
        let complete = read(&tmp.0);
        for (stage, done) in points(&log) {
            write(&tmp.0, &inputs());
            let last = log
                .last()
                .is_some_and(|l| (l.stage, l.total) == (stage, done));
            match create(&tmp.0, memory, &cancel_at(stage, done)) {
                Err(CreateError::Cancelled) => {
                    assert!(read(&tmp.0) == inputs(), "{stage} {done}: files left over");
                }
                // The very end: too late.
                Ok(()) if last => assert!(read(&tmp.0) == complete),
                other => panic!("{stage} {done}: {other:?}"),
            }
        }
    }
}

#[test]
fn cancelled_verify_or_repair_changes_nothing() {
    let tmp = TempDir::new("cancel-repair");
    let before = damaged();
    for ((memory, _), in_place) in MEMORY.into_iter().zip([false, true]) {
        write(&tmp.0, &before);
        let log = watch(|job| {
            repair(&tmp.0, memory, in_place, job).unwrap();
        });
        let complete = read(&tmp.0);
        assert_eq!(complete.contains_key("a.bin.1"), !in_place);
        for (stage, done) in points(&log) {
            write(&tmp.0, &before);
            let result = repair(&tmp.0, memory, in_place, &cancel_at(stage, done));
            if stage == Stage::Committing {
                assert!(result.is_ok(), "{done}: {result:?}");
                assert!(read(&tmp.0) == complete, "{done}");
                continue;
            }
            assert!(
                matches!(
                    result,
                    Err(Failure::Load(Error::Cancelled)
                        | Failure::Verify(VerifyError::Cancelled)
                        | Failure::Repair(RepairError::Cancelled))
                ),
                "{stage} {done}: {result:?}"
            );
            assert!(read(&tmp.0) == before, "{stage} {done}: files changed");
        }
    }
}

#[test]
fn a_cancelled_job_starts_nothing() {
    let tmp = TempDir::new("cancelled");
    write(&tmp.0, &inputs());
    let job = Job::new();
    assert_eq!(job.progress(), None);
    job.clone().cancel();
    assert!(job.is_cancelled());
    assert!(matches!(
        create(&tmp.0, None, &job),
        Err(CreateError::Cancelled)
    ));
    assert!(matches!(
        repair(&tmp.0, None, false, &job),
        Err(Failure::Load(Error::Cancelled))
    ));
    assert_eq!(job.progress(), None);
    assert!(read(&tmp.0) == inputs());
}

#[test]
fn errors_are_still_errors() {
    let tmp = TempDir::new("errors");
    let job = Job::new();
    let missing = load_with_volumes(tmp.0.join("none.par2"), &job).unwrap_err();
    assert!(matches!(missing, Error::Io { .. }), "{missing}");
    let missing = create(&tmp.0, None, &job).unwrap_err();
    assert!(
        matches!(missing, CreateError::Io(Error::Io { .. })),
        "{missing}"
    );
}
