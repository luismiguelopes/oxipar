//! The work of one action, for the app that shows it.
//!
//! The job is a directory. `mode` and `items` say what to do. `progress` is kept up to
//! date, and `result` is written at the end: its kind, a heading, then the details.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use oxipar_core::{
    CreateError, CreateOptions, Error, FileStatus, LoadResult, Outcome, Redundancy, RepairAction,
    RepairError, RepairOptions, Slicing, VerifyError, VerifyOptions, VerifyReport, VolumeScheme,
    collect_inputs, create_set, discover_volumes, load_files, on_disk_path, repair_set,
    split_par2_name, verify_set,
};

use crate::progress::Watcher;

/// Redundancy of the sets created, as a percentage.
const REDUNDANCY: u32 = 10;
/// Files named in a message, at most.
const NAMES_SHOWN: usize = 8;

/// What the app shows at the end.
#[derive(Debug, PartialEq, Eq)]
struct Message {
    kind: Kind,
    heading: String,
    details: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ok,
    /// Damaged, and the app offers to repair.
    Repairable,
    Error,
}

impl Message {
    fn new(kind: Kind, heading: &str, details: impl Into<String>) -> Self {
        Self {
            kind,
            heading: heading.to_owned(),
            details: details.into(),
        }
    }

    fn error(heading: &str, details: impl ToString) -> Self {
        Self::new(Kind::Error, heading, details.to_string())
    }

    fn stopped(details: &str) -> Self {
        Self::new(Kind::Ok, "Stopped", details)
    }
}

pub fn run(job: &Path) -> io::Result<()> {
    let mode = fs::read_to_string(job.join("mode"))?;
    let items: Vec<PathBuf> = fs::read(job.join("items"))?
        .split(|b| *b == 0)
        .filter(|i| !i.is_empty())
        // Finder does not write accents as the disk does.
        .map(|i| on_disk_path(Path::new(OsStr::from_bytes(i))))
        .collect();
    let watcher = Watcher::to_file(job.join("progress"));
    let message = match mode.trim() {
        "create" => create(&items, &watcher),
        "check" => check(&items, false, &watcher),
        "repair" => check(&items, true, &watcher),
        _ => return Err(io::Error::other("unknown action")),
    }
    .unwrap_or_else(|problem| problem);
    let kind = match message.kind {
        Kind::Ok => "ok",
        Kind::Repairable => "repairable",
        Kind::Error => "error",
    };
    fs::write(
        job.join("result"),
        format!("{kind}\n{}\n{}\n", message.heading, message.details),
    )?;
    watcher.finish();
    Ok(())
}

/// The file name of `path` on one line, for a message.
fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .replace(char::is_control, " ")
}

fn is_par2(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("par2"))
}

/// Creates one set for `items`, next to them.
fn create(items: &[PathBuf], watcher: &Watcher) -> Result<Message, Message> {
    const FAILED: &str = "The PAR2 files were not created";
    let failed = |details: &str| Message::error(FAILED, details);
    let first = items
        .first()
        .ok_or_else(|| failed("Nothing is selected."))?;
    let folder = first
        .parent()
        .ok_or_else(|| failed("A whole disk cannot be protected: select what is in it."))?;
    if items.iter().any(|i| i.parent() != Some(folder)) {
        return Err(failed(
            "The items selected are in different folders. Select items of one folder.",
        ));
    }
    if items.iter().all(|i| is_par2(i)) {
        return Err(failed(
            "These are PAR2 files already. To check files with them, use Verify or Repair PAR2.",
        ));
    }
    let base = match items {
        [only] => name_of(only),
        _ => name_of(folder),
    }
    .ok_or_else(|| failed("The name is not valid Unicode."))?;
    let output = free_output(folder, &base).map_err(|e| Message::error(FAILED, e))?;

    let mut inputs = collect_inputs(items, true, false).map_err(|e| Message::error(FAILED, e))?;
    inputs.files.retain(|f| !is_finder_file(f));
    if inputs.files.is_empty() {
        return Err(failed("There are no files to protect."));
    }
    let options = CreateOptions {
        slicing: Slicing::Auto,
        redundancy: Redundancy::Percent(REDUNDANCY),
        scheme: VolumeScheme::Uniform(Some(1)),
        base_path: None,
        creator: None,
        threads: None,
        first_exponent: 0,
        memory_limit: None,
    };
    let report = match watcher.run(|job| create_set(&output, &inputs.files, &options, job)) {
        Ok(report) => report,
        Err(CreateError::Cancelled) => return Ok(Message::stopped("Nothing was created.")),
        Err(e) => return Err(Message::error(FAILED, e)),
    };
    let mut details = format!(
        "{} protected with {REDUNDANCY}% redundancy, in:\n{}",
        files(report.set.files.len()),
        name(&report.index_path)
    );
    for (path, _) in &report.volumes {
        let _ = write!(details, "\n{}", name(path));
    }
    let empty = report.skipped_empty.len();
    if empty > 0 {
        let _ = write!(details, "\n\nLeft out, because empty: {}", files(empty));
    }
    let links = inputs.skipped.len();
    if links > 0 {
        let _ = write!(details, "\n\nLeft out, not regular files: {links}");
    }
    Ok(Message::new(Kind::Ok, "PAR2 files created", details))
}

fn name_of(path: &Path) -> Option<String> {
    Some(path.file_name()?.to_str()?.to_owned())
}

/// Files that Finder and macOS rewrite on their own, which would make a set look damaged:
/// `.DS_Store`, and the `._NAME` that goes with NAME on disks that are not Apple's.
fn is_finder_file(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    name == ".DS_Store"
        || name
            .as_bytes()
            .strip_prefix(b"._")
            .is_some_and(|of| !of.is_empty() && path.with_file_name(OsStr::from_bytes(of)).exists())
}

/// `BASE.par2` in `folder`, or `BASE 2.par2` and so on when a set has that name.
fn free_output(folder: &Path, base: &str) -> io::Result<PathBuf> {
    let mut taken = Vec::new();
    for entry in fs::read_dir(folder)? {
        if let Some((base, _)) = entry?.file_name().to_str().and_then(split_par2_name) {
            taken.push(base.to_lowercase());
        }
    }
    let mut candidate = base.to_owned();
    let mut number = 1;
    while taken.contains(&candidate.to_lowercase()) {
        number += 1;
        candidate = format!("{base} {number}");
    }
    Ok(folder.join(candidate + ".par2"))
}

/// Verifies the set that the `.par2` files selected belong to and, with `repair`, repairs it.
fn check(items: &[PathBuf], repair: bool, watcher: &Watcher) -> Result<Message, Message> {
    let failed = |details: &str| Message::error("Nothing was checked", details);
    let first = items
        .first()
        .ok_or_else(|| failed("Nothing is selected."))?;
    if !items.iter().all(|i| is_par2(i)) {
        return Err(failed(
            "Select a .par2 file: any one of the set, next to the files it protects.",
        ));
    }
    let paths = discover_volumes(first).map_err(|e| failed(&e.to_string()))?;
    if items.iter().any(|i| !paths.contains(i)) {
        return Err(failed(
            "The PAR2 files selected belong to different sets. Select one set at a time.",
        ));
    }
    let loaded = match watcher.run(|job| load_files(&paths, job)) {
        Ok(loaded) => loaded,
        Err(Error::Cancelled) => return Ok(unchanged()),
        Err(e) => return Err(failed(&e.to_string())),
    };
    let set = loaded
        .primary_set()
        .ok_or_else(|| failed("There is no usable PAR2 data in this file."))?;
    let options = VerifyOptions {
        base_dir: first.parent().unwrap_or(Path::new("/")).to_path_buf(),
        extra_files: Vec::new(),
        threads: None,
        full_hash: false,
        whole_extras_only: false,
    };
    let report = match watcher.run(|job| verify_set(set, &options, job)) {
        Ok(report) => report,
        Err(VerifyError::Cancelled) => return Ok(unchanged()),
        Err(e) => return Err(failed(&e.to_string())),
    };
    match report.outcome() {
        Outcome::AllCorrect => Ok(Message::new(
            Kind::Ok,
            "All files are correct",
            format!("{} checked.", files(report.files.len())),
        )),
        Outcome::RepairPossible if repair => repair_files(&loaded, &report, watcher),
        Outcome::RepairPossible => Ok(Message::new(
            Kind::Repairable,
            "Damage found: it can be repaired",
            format!(
                "{}\n\nDamaged files are kept under another name.",
                problems(&report)
            ),
        )),
        Outcome::RepairNotPossible => Err(Message::error(
            "Damage found: it cannot be repaired",
            format!(
                "{}\n\n{} more recovery slices are needed. If there are other .par2 files of \
                 this set, put them in the same folder and try again.",
                problems(&report),
                report
                    .missing_slices()
                    .saturating_sub(report.recovery_slices)
            ),
        )),
        _ => Err(Message::error(
            "These files cannot be checked",
            "Essential parts of the PAR2 files are missing. If there are other .par2 files of \
             this set, put them in the same folder and try again.",
        )),
    }
}

fn unchanged() -> Message {
    Message::stopped("No file was changed.")
}

fn repair_files(
    loaded: &LoadResult,
    report: &VerifyReport,
    watcher: &Watcher,
) -> Result<Message, Message> {
    let failed = |details: String| Message::error("The repair failed", details);
    let set = loaded
        .primary_set()
        .ok_or_else(|| failed("There is no usable PAR2 data.".to_owned()))?;
    let options = RepairOptions {
        threads: None,
        memory_limit: None,
        in_place: false,
    };
    let done = match watcher.run(|job| repair_set(loaded, set, report, &options, job)) {
        Ok(done) => done,
        Err(RepairError::Cancelled) => return Ok(unchanged()),
        Err(e) => return Err(failed(e.to_string())),
    };
    let lines = done.files.iter().map(|f| {
        let mut line = one_line(&f.name);
        if let RepairAction::Renamed { from } = &f.action {
            let _ = write!(line, " (was {})", name(from));
        }
        if let Some(backup) = &f.backup {
            let _ = write!(line, " (damaged file kept as {})", name(backup));
        }
        line
    });
    Ok(Message::new(Kind::Ok, "Repair complete", list(lines)))
}

fn problems(report: &VerifyReport) -> String {
    list(report.files.iter().filter_map(|f| {
        let state = match &f.status {
            FileStatus::Complete => return None,
            FileStatus::Missing => "missing".to_owned(),
            FileStatus::Damaged => "damaged".to_owned(),
            FileStatus::Unreadable(e) => format!("unreadable: {e}"),
            FileStatus::UnsafeName(_) => "not checked: unsafe name".to_owned(),
            _ => "not correct".to_owned(),
        };
        Some(format!("{}: {state}", one_line(&f.name)))
    }))
}

fn one_line(name: &str) -> String {
    name.replace(char::is_control, " ")
}

/// The first lines, and how many there are besides them.
fn list(lines: impl Iterator<Item = String>) -> String {
    let lines: Vec<String> = lines.collect();
    let mut out = lines[..lines.len().min(NAMES_SHOWN)].join("\n");
    if lines.len() > NAMES_SHOWN {
        let _ = write!(out, "\nand {} more", lines.len() - NAMES_SHOWN);
    }
    out
}

fn files(count: usize) -> String {
    if count == 1 {
        "1 file".to_owned()
    } else {
        format!("{count} files")
    }
}
