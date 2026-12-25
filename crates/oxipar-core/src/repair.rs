//! Repair of the files of a recovery set, from a [`VerifyReport`].
//!
//! 1. **Renames.** A file of the set that is damaged or missing, but whose whole
//!    content was found in another file (a renamed copy given as an extra file, or two
//!    files of the set swapped), is moved into place. No computation is needed.
//! 2. **Solving.** Every other file is rebuilt slice by slice. Slices with an intact
//!    copy somewhere are copied. The `m` missing slices `D_j` are computed from `m`
//!    recovery slices: `R_e = sum_i c_i^e * D_i`, so
//!    `S_e = R_e + sum_{i available} c_i^e * D_i = sum_{j missing} c_j^e * D_j`.
//!    The `m x m` matrix `A[e][j] = c_j^e` is inverted by Gauss-Jordan elimination.
//!    Recovery exponents are taken in ascending order, and one whose row depends on
//!    the rows already taken is skipped, so a singular choice of exponents is never a
//!    dead end while other recovery slices remain.
//! 3. **Applying.** The `S_e` are computed with the fast encoder (all available
//!    slices as inputs, the chosen exponents as outputs), and the missing slices with
//!    the same engine applying the inverse matrix.
//! 4. **Writing.** Every rebuilt file is first written to a temporary file next to it
//!    and checked slice by slice (see `check`), while it is flushed to disk (see `flush`).
//!    Only when all of them are correct and on the disk are the damaged
//!    originals renamed to `name.1` (or the next free number, as par2cmdline does)
//!    and the new files moved into place. A failure before that point leaves every
//!    file of the set untouched. If one of the renames fails, the files already in
//!    place stay, and the others go back to where they were.
//!
//! Memory use is about `2 * m * slice_size` bytes, plus input buffers. With a lower memory limit, the
//! slices are processed in several passes over byte ranges, as par2cmdline does.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;

use crate::encoder::{MemoryPlan, RecoveryEncoder, SliceCombiner, WORDS, kernel};
use crate::gf16::{input_constant_logs, inv, mul_add_words, recovery_factor, scale_words};
use crate::hash::{FileId, Md5Hash};
use crate::job::{Cancelled, Job, Meter, Stage, is_cancellation, read_full};
use crate::set::{LoadResult, RecoverySet};
use crate::verify::{FileStatus, Outcome, VerifyReport};

mod check;
mod flush;

use flush::Flusher;

/// How to repair a set.
#[derive(Debug, Clone, Default)]
pub struct RepairOptions {
    /// Threads for the computation, and for checking the rebuilt files. Defaults to one
    /// per physical core to compute, and one per logical CPU to check.
    pub threads: Option<usize>,
    /// Bytes of memory for the recomputed slices and the input buffers. When the
    /// slices do not fit, they are computed in several passes, each for a part of every
    /// slice. Defaults to [`crate::cpus::default_memory_limit`].
    pub memory_limit: Option<u64>,
    /// Replace damaged files without keeping a backup (par2cmdline's `-i`). The
    /// repaired file is still written to a temporary file first.
    pub in_place: bool,
}

/// Why a set could not be repaired. Unless the error is [`RepairError::Commit`],
/// no file of the set was changed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RepairError {
    /// Critical packets (Main, File Descriptions) are missing.
    #[error("critical packets are missing: repair is not possible")]
    InsufficientCriticalData,
    /// More slices are missing than there are recovery slices.
    #[error(
        "repair is not possible: {missing} slice(s) missing, {available} recovery slice(s) available"
    )]
    NotPossible {
        /// Input slices to recompute.
        missing: u64,
        /// Usable recovery slices.
        available: u64,
    },
    /// The verification report does not describe this set.
    #[error("the verification report does not match the recovery set")]
    ReportMismatch,
    /// The recovery slices are too dependent to solve for the missing slices.
    #[error(
        "only {usable} of the recovery slices are independent, {missing} are needed: repair failed"
    )]
    Singular {
        /// Input slices to recompute.
        missing: u64,
        /// Independent recovery slices found.
        usable: u64,
    },
    /// A file to repair has a stored name that is not a safe relative path.
    #[error("cannot repair \"{name}\": unsafe name ({reason})")]
    UnsafeName {
        /// The stored name.
        name: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// Something other than a regular file is in the way of a file to repair.
    #[error("cannot repair \"{}\": it exists and is not a regular file", .0.display())]
    NotAFile(PathBuf),
    /// A rebuilt file does not match its checksums. The recovery data is inconsistent with
    /// the set.
    #[error("rebuilt \"{name}\" does not match its checksums: repair failed")]
    Mismatch {
        /// The stored name.
        name: String,
    },
    /// Reading or writing failed before any file of the set was changed.
    #[error("{}: {error}", path.display())]
    Io {
        /// The file being accessed.
        path: PathBuf,
        /// The underlying error.
        #[source]
        error: io::Error,
    },
    /// Moving files into place failed part way: some files may already be repaired.
    #[error("{}: {error} (some files may already have been replaced)", path.display())]
    Commit {
        /// The file being moved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        error: io::Error,
    },
    /// The [`Job`] was cancelled before any file of the set was changed.
    #[error("cancelled")]
    Cancelled,
}

impl From<Cancelled> for RepairError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl RepairError {
    fn io(path: &Path, error: io::Error) -> Self {
        if is_cancellation(&error) {
            return Self::Cancelled;
        }
        Self::Io {
            path: path.to_path_buf(),
            error,
        }
    }
}

/// How a file was repaired.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RepairAction {
    /// Rebuilt from slices and recovery data.
    Rebuilt,
    /// Another file with the whole content was moved into place.
    Renamed {
        /// Where the content was.
        from: PathBuf,
    },
}

/// One repaired file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RepairedFile {
    /// The file's ID.
    pub file_id: FileId,
    /// The stored name.
    pub name: String,
    /// Where the repaired file is.
    pub path: PathBuf,
    /// What was done.
    pub action: RepairAction,
    /// Where the damaged file was moved to, if there was one.
    pub backup: Option<PathBuf>,
}

/// The result of [`repair_set`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RepairReport {
    /// Exponents of the recovery slices used, ascending.
    pub recovery_slices_used: Vec<u32>,
    /// Number of input slices that were recomputed.
    pub slices_recomputed: u64,
    /// The repaired files, in the order of the report.
    pub files: Vec<RepairedFile>,
}

/// Repairs the files of `set`, using a `report` from [`crate::verify_set`] made with
/// the current state of the files. `loaded` gives the paths of the PAR2 files that
/// hold the recovery slices.
///
/// When every file is complete, nothing is done and an empty report is returned.
///
/// Cancelling `job` leaves every file as it was. Once files are being moved into place
/// ([`Stage::Committing`]) it has no effect, and the repair is finished.
pub fn repair_set(
    loaded: &LoadResult,
    set: &RecoverySet,
    report: &VerifyReport,
    options: &RepairOptions,
    job: &Job,
) -> Result<RepairReport, RepairError> {
    job.check()?;
    match report.outcome() {
        Outcome::AllCorrect => return Ok(RepairReport::default()),
        Outcome::InsufficientCriticalData => return Err(RepairError::InsufficientCriticalData),
        Outcome::RepairNotPossible => {
            return Err(RepairError::NotPossible {
                missing: report.missing_slices(),
                available: report.recovery_slices,
            });
        }
        Outcome::RepairPossible => {}
    }
    let main = set
        .main
        .as_ref()
        .ok_or(RepairError::InsufficientCriticalData)?;
    let slice_size = main.slice_size;
    usize::try_from(slice_size).map_err(|_| RepairError::ReportMismatch)?;
    if slice_size != report.slice_size {
        return Err(RepairError::ReportMismatch);
    }

    // The layout: first global slice and MD5 of every file of the recovery set.
    let mut first_slice: Vec<Option<usize>> = vec![None; report.files.len()];
    let mut slice_data_len: Vec<usize> = Vec::new();
    let mut md5_of: Vec<Option<Md5Hash>> = vec![None; report.files.len()];
    for (t, file) in report.files.iter().enumerate() {
        if !file.in_recovery_set {
            continue;
        }
        md5_of[t] = set
            .files
            .get(&file.file_id)
            .and_then(|e| e.description.as_ref())
            .map(|d| d.md5);
        first_slice[t] = Some(slice_data_len.len());
        for k in 0..file.slice_count {
            slice_data_len.push((file.length - k * slice_size).min(slice_size) as usize);
        }
    }
    if slice_data_len.len() != report.slices.len()
        || md5_of
            .iter()
            .zip(&report.files)
            .any(|(m, f)| f.in_recovery_set && m.is_none())
    {
        return Err(RepairError::ReportMismatch);
    }

    // The files to repair, and what is in their way.
    let todo: Vec<usize> = (0..report.files.len())
        .filter(|&t| {
            report.files[t].in_recovery_set && report.files[t].status != FileStatus::Complete
        })
        .collect();
    let mut paths: HashMap<usize, PathBuf> = HashMap::new();
    for &t in &todo {
        let file = &report.files[t];
        let path = match (&file.path, &file.status) {
            (Some(p), _) => p.clone(),
            (None, FileStatus::UnsafeName(reason)) => {
                return Err(RepairError::UnsafeName {
                    name: file.name.clone(),
                    reason,
                });
            }
            (None, _) => return Err(RepairError::ReportMismatch),
        };
        if let Ok(m) = fs::symlink_metadata(&path) {
            if !m.is_file() && !m.file_type().is_symlink() {
                return Err(RepairError::NotAFile(path));
            }
        }
        paths.insert(t, path);
    }

    // Whole copies found elsewhere: extra files, or damaged files of the set that
    // are a copy of another (swapped files). Each source is used once.
    let index_of: HashMap<FileId, usize> =
        todo.iter().map(|&t| (report.files[t].file_id, t)).collect();
    let mut renames: HashMap<usize, PathBuf> = HashMap::new();
    let mut used: HashSet<PathBuf> = HashSet::new();
    let candidates = report
        .files
        .iter()
        .filter(|f| f.in_recovery_set && f.status == FileStatus::Damaged)
        .filter_map(|f| Some((f.matches?, f.path.clone()?)))
        .chain(
            report
                .extras
                .iter()
                .filter(|e| e.error.is_none())
                .filter_map(|e| Some((e.matches?, e.path.clone()))),
        );
    for (id, from) in candidates {
        if let Some(&t) = index_of.get(&id) {
            if !renames.contains_key(&t) && !used.contains(&from) && from != paths[&t] {
                used.insert(from.clone());
                renames.insert(t, from);
            }
        }
    }

    // The missing slices, and the recovery slices that will replace them.
    let missing: Vec<usize> = (0..report.slices.len())
        .filter(|&g| report.slices[g].is_none())
        .collect();
    let rebuild: Vec<usize> = todo
        .iter()
        .copied()
        .filter(|t| !renames.contains_key(t))
        .collect();
    let exponents: Vec<u32> = set
        .recovery_slices
        .iter()
        .filter(|(_, loc)| loc.slice.data_len == slice_size)
        .map(|(&e, _)| e)
        .collect();
    if missing.len() > exponents.len() {
        return Err(RepairError::NotPossible {
            missing: missing.len() as u64,
            available: exponents.len() as u64,
        });
    }
    let threads = options
        .threads
        .unwrap_or_else(crate::cpus::default_threads)
        .max(1);
    let mut solution = None;
    if !missing.is_empty() {
        let logs = input_constant_logs(report.slices.len());
        let missing_logs: Vec<u16> = missing.iter().map(|&g| logs[g]).collect();
        let meter = job.begin(Stage::Solving, solve_steps(missing.len()))?;
        let mut solved = solve_fast(&missing_logs, &exponents, threads, &meter).ok_or(0);
        meter.check()?;
        if solved.is_err() {
            solved = solve(&missing_logs, &exponents, &meter);
            meter.check()?;
        }
        solution = Some(solved.map_err(|usable| RepairError::Singular {
            missing: missing.len() as u64,
            usable: usable as u64,
        })?);
        meter.finish()?;
    }
    let used_exponents = solution
        .as_ref()
        .map(|s| s.exponents.clone())
        .unwrap_or_default();

    // Write every rebuilt file to a temporary file and check it.
    let mut owner: Vec<Option<usize>> = vec![None; report.slices.len()];
    for (r, &t) in rebuild.iter().enumerate() {
        let first = first_slice[t].unwrap_or_default();
        let count = report.files[t].slice_count as usize;
        for slot in owner.iter_mut().skip(first).take(count) {
            *slot = Some(r);
        }
    }
    // Temporary names must not be the name of a file that is about to be moved in.
    let taken: HashSet<&Path> = paths.values().map(PathBuf::as_path).collect();
    let mut temps: Vec<PathBuf> = Vec::with_capacity(rebuild.len());
    let result = (|| {
        for &t in &rebuild {
            let (temp, file) = create_temp(&paths[&t], &taken)?;
            temps.push(temp.clone());
            file.set_len(report.files[t].length)
                .map_err(|error| RepairError::Io { path: temp, error })?;
        }
        let rebuilding = Rebuild {
            loaded,
            set,
            report,
            slice_size,
            slice_data_len: &slice_data_len,
            first_slice: &first_slice,
            rebuild: &rebuild,
            temps: &temps,
            owner: &owner,
            missing: &missing,
            threads,
            memory_limit: options
                .memory_limit
                .unwrap_or_else(crate::cpus::default_memory_limit),
        };
        thread::scope(|scope| {
            let flusher = Flusher::start(scope, job);
            rebuilding.run(solution.as_ref(), &flusher, job)?;
            let size = rebuild.iter().map(|&t| report.files[t].length).sum();
            let meter = job.begin(Stage::Checking, size)?;
            let rebuilt = rebuild
                .iter()
                .zip(&temps)
                .map(|(&t, temp)| {
                    let file = &report.files[t];
                    let checksums = set
                        .files
                        .get(&file.file_id)
                        .and_then(|e| e.checksums.as_ref())
                        .filter(|_| file.has_slice_checksums);
                    Ok(check::Rebuilt {
                        name: &file.name,
                        path: temp,
                        length: file.length,
                        md5: md5_of[t].ok_or(RepairError::ReportMismatch)?,
                        slices: checksums.map(|c| c.checksums.as_slice()),
                    })
                })
                .collect::<Result<Vec<_>, RepairError>>()?;
            // Hashing keeps every logical CPU busy, as in verification.
            let threads = options
                .threads
                .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from));
            check::check(&rebuilt, slice_size, threads, &meter)?;
            meter.finish()?;
            flusher.finish(temps.len() as u64, job)
        })?;
        // From here on the job cannot be cancelled.
        Ok(job.begin(Stage::Committing, todo.len() as u64)?)
    })();
    let meter = match result {
        Ok(meter) => meter,
        Err(e) => {
            for temp in &temps {
                let _ = fs::remove_file(temp);
            }
            return Err(e);
        }
    };

    let mut built: HashMap<usize, PathBuf> = rebuild.iter().copied().zip(temps).collect();
    let mut moves: Vec<Move> = todo
        .iter()
        .map(|t| Move {
            path: paths[t].clone(),
            from: renames.get(t).cloned(),
            temp: built.remove(t),
            backup: None,
            placed: false,
        })
        .collect();
    commit(
        &mut moves,
        &taken,
        options.in_place,
        &mut |from, to| fs::rename(from, to),
        &meter,
    )?;
    meter.complete();
    let files = todo
        .iter()
        .zip(moves)
        .map(|(&t, done)| RepairedFile {
            file_id: report.files[t].file_id,
            name: report.files[t].name.clone(),
            path: done.path,
            action: match done.from {
                Some(from) => RepairAction::Renamed { from },
                None => RepairAction::Rebuilt,
            },
            backup: done.backup,
        })
        .collect();
    Ok(RepairReport {
        recovery_slices_used: used_exponents,
        slices_recomputed: missing.len() as u64,
        files,
    })
}

/// One file to move into place.
#[derive(Debug)]
struct Move {
    /// Where the file belongs.
    path: PathBuf,
    /// Where its content is now, for a renamed file. `None` for a rebuilt one.
    from: Option<PathBuf>,
    /// The temporary file holding the content, once it is there.
    temp: Option<PathBuf>,
    /// Where the damaged file was moved to.
    backup: Option<PathBuf>,
    /// Whether the content is at `path`.
    placed: bool,
}

/// Renames a file. A parameter of [`commit`], so tests can make any rename fail.
type Rename<'a> = &'a mut dyn FnMut(&Path, &Path) -> io::Result<()>;

/// Moves every file into place. If a rename fails, the files already in place stay,
/// and the others go back to where they were.
fn commit(
    moves: &mut [Move],
    taken: &HashSet<&Path>,
    in_place: bool,
    rename: Rename<'_>,
    meter: &Meter<'_>,
) -> Result<(), RepairError> {
    let Err((path, error)) = try_commit(moves, taken, in_place, rename, meter) else {
        return Ok(());
    };
    let stranded = roll_back(moves, rename);
    let error = if stranded.is_empty() {
        error
    } else {
        let list: Vec<String> = stranded.iter().map(|p| p.display().to_string()).collect();
        let note = format!("{error}; intact data was left in {}", list.join(", "));
        io::Error::new(error.kind(), note)
    };
    Err(RepairError::Commit { path, error })
}

/// The renames of [`commit`]. On failure, returns the path that could not be moved.
fn try_commit(
    moves: &mut [Move],
    taken: &HashSet<&Path>,
    in_place: bool,
    rename: Rename<'_>,
    meter: &Meter<'_>,
) -> Result<(), (PathBuf, io::Error)> {
    // Renamed files first leave their old places, which other files may need.
    for m in moves.iter_mut() {
        let Some(from) = &m.from else { continue };
        let (temp, _) = create_temp(&m.path, taken).map_err(|e| match e {
            RepairError::Io { path, error } => (path, error),
            other => (m.path.clone(), io::Error::other(other)),
        })?;
        // The rename replaces the empty file that reserved the name.
        if let Err(e) = rename(from, &temp) {
            let _ = fs::remove_file(&temp);
            return Err((from.clone(), e));
        }
        m.temp = Some(temp);
    }
    for m in moves.iter_mut() {
        let Some(temp) = &m.temp else { continue };
        if !in_place && exists(&m.path) {
            let backup = backup_path(&m.path);
            rename(&m.path, &backup).map_err(|e| (m.path.clone(), e))?;
            m.backup = Some(backup);
        }
        rename(temp, &m.path).map_err(|e| (m.path.clone(), e))?;
        m.placed = true;
        meter.add(1);
    }
    Ok(())
}

/// Undoes the moves that were not completed. Returns the temporary files that hold
/// the content of a renamed file and could not be moved back.
fn roll_back(moves: &mut [Move], rename: Rename<'_>) -> Vec<PathBuf> {
    let mut stranded = Vec::new();
    for m in moves.iter_mut().filter(|m| !m.placed) {
        if let Some(backup) = m.backup.take() {
            if exists(&m.path) || rename(&backup, &m.path).is_err() {
                stranded.push(backup);
            }
        }
    }
    let mut queue: Vec<usize> = (0..moves.len()).filter(|&i| !moves[i].placed).collect();
    while let Some(i) = queue.pop() {
        let Some(temp) = moves[i].temp.clone() else {
            continue;
        };
        let Some(from) = moves[i].from.clone() else {
            let _ = fs::remove_file(&temp); // rebuilt: can be computed again
            continue;
        };
        // A file already in place may be where this one came from (swapped files):
        // it has to go back too.
        if let Some(p) = moves.iter().position(|m| m.placed && m.path == from) {
            if let Some(aside) = moves[p].temp.clone() {
                if !exists(&aside) && rename(&from, &aside).is_ok() {
                    moves[p].placed = false;
                    queue.push(p);
                }
            }
        }
        if exists(&from) || rename(&temp, &from).is_err() {
            stranded.push(temp);
        }
    }
    stranded
}

/// Whether anything is at `path`, even a broken symbolic link.
fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Everything needed to write the rebuilt files.
struct Rebuild<'a> {
    loaded: &'a LoadResult,
    set: &'a RecoverySet,
    report: &'a VerifyReport,
    slice_size: u64,
    /// Data bytes of every input slice.
    slice_data_len: &'a [usize],
    first_slice: &'a [Option<usize>],
    /// The files to rebuild (indices into the report), and their temporary files.
    rebuild: &'a [usize],
    temps: &'a [PathBuf],
    /// For every input slice of a file to rebuild, its index in `rebuild`.
    owner: &'a [Option<usize>],
    /// The input slices to recompute.
    missing: &'a [usize],
    threads: usize,
    memory_limit: u64,
}

impl Rebuild<'_> {
    /// Writes the temporary files: available slices are copied, missing ones are
    /// computed. The computation runs over byte ranges of the slices, as many as
    /// the memory limit requires: range `[a, b)` of every missing slice depends only
    /// on range `[a, b)` of the available and recovery slices. The first pass also
    /// copies the available slices.
    fn run(
        &self,
        solution: Option<&Solution>,
        flusher: &Flusher,
        job: &Job,
    ) -> Result<(), RepairError> {
        let slice_len = self.slice_size as usize;
        let mut writer = Files::new(Some(flusher));
        let mut reader = Files::new(None);
        let m = self.missing.len();
        // S and the rebuilt slices are in memory at the same time.
        let memory = MemoryPlan::new(
            slice_len,
            self.report.slices.len(),
            2 * m,
            self.memory_limit,
        );
        let range = memory.range;
        let meter = job.begin(Stage::Rebuilding, self.work(solution.is_some(), range))?;
        let mut start = 0;
        loop {
            let end = (start + range).min(slice_len);
            let mut encoder = solution.map(|s| {
                RecoveryEncoder::planned(
                    memory,
                    end - start,
                    self.report.slices.len(),
                    s.exponents.clone(),
                    self.threads,
                )
            });
            for (g, loc) in self.report.slices.iter().enumerate() {
                let Some(loc) = loc else { continue };
                let len = self.slice_data_len[g];
                let source = &self.report.sources[loc.source];
                let copy = start == 0 && self.owner[g].is_some();
                // The whole slice when it is copied, else the range of this pass.
                let (from, to) = if copy {
                    (0, len)
                } else {
                    (start.min(len), end.min(len))
                };
                if from == to || (!copy && encoder.is_none()) {
                    continue;
                }
                let data = reader.read(source, loc.offset + from as u64, to - from, &meter)?;
                if let Some(r) = self.owner[g].filter(|_| copy) {
                    let offset = self.slice_offset(g, r);
                    writer.write(&self.temps[r], offset, &data, &meter)?;
                }
                if let Some(enc) = encoder.as_mut() {
                    let lo = start - from;
                    let hi = (end.min(len)).saturating_sub(from).max(lo);
                    if lo < data.len() {
                        enc.add_input_slice(g, &data[lo..hi.min(data.len())]);
                    }
                }
            }
            if let (Some(encoder), Some(solution)) = (encoder, solution) {
                self.solve_range(
                    encoder,
                    solution,
                    memory,
                    start..end,
                    (&mut reader, &mut writer),
                    &meter,
                )?;
            }
            start = end;
            if start >= slice_len || solution.is_none() {
                break;
            }
        }
        writer.close()?;
        Ok(meter.finish()?)
    }

    /// Bytes that [`Rebuild::run`] reads and writes.
    fn work(&self, solving: bool, range: usize) -> u64 {
        let mut bytes = 0;
        for (g, loc) in self.report.slices.iter().enumerate() {
            let len = self.slice_data_len[g];
            bytes += match (loc, self.owner[g]) {
                (None, _) => len, // written
                // Copied in the first pass, and read again in the others.
                (Some(_), Some(_)) if solving => 2 * len + len.saturating_sub(range),
                (Some(_), Some(_)) => 2 * len,
                (Some(_), None) if solving => len,
                (Some(_), None) => 0,
            } as u64;
        }
        // The recovery slices are read too.
        bytes + self.missing.len() as u64 * self.slice_size
    }

    /// Offset of input slice `g` in the file `rebuild[r]`.
    fn slice_offset(&self, g: usize, r: usize) -> u64 {
        let first = self.first_slice[self.rebuild[r]].unwrap_or_default();
        (g - first) as u64 * self.slice_size
    }

    /// Finishes `S` for the bytes `range`, applies the inverse matrix and writes those
    /// bytes of every missing slice.
    fn solve_range(
        &self,
        encoder: RecoveryEncoder,
        solution: &Solution,
        memory: MemoryPlan,
        range: std::ops::Range<usize>,
        (reader, writer): (&mut Files<'_>, &mut Files<'_>),
        meter: &Meter<'_>,
    ) -> Result<(), RepairError> {
        let m = self.missing.len();
        let std::ops::Range { start, end } = range;
        let len = end - start;
        let mut combiner = SliceCombiner::new(
            memory,
            len,
            transpose(&solution.inverse, m),
            m,
            self.threads,
        );
        let mut sums = encoder.into_outputs();
        for (k, e) in solution.exponents.iter().enumerate() {
            let loc = self.set.recovery_slices[e];
            let path = self.loaded.source_path(loc.source);
            let mut data = reader.read(&path, loc.slice.data_offset + start as u64, len, meter)?;
            for (d, s) in data.iter_mut().zip(sums.get(k)) {
                *d ^= s;
            }
            combiner.add_input_slice(k, &data);
        }
        drop(sums);
        let mut rebuilt = combiner.finish();
        for (row, &column) in solution.columns.iter().enumerate() {
            let g = self.missing[column];
            let Some(r) = self.owner[g] else {
                return Err(RepairError::ReportMismatch);
            };
            let n = self.slice_data_len[g].min(end).saturating_sub(start);
            if n > 0 {
                let offset = self.slice_offset(g, r) + start as u64;
                writer.write(&self.temps[r], offset, &rebuilt.get(row)[..n], meter)?;
            }
        }
        Ok(())
    }
}

/// A few open files, for reading or writing at given offsets. Files are reopened
/// as needed, so sets with thousands of files stay under the open-file limit.
#[derive(Debug)]
struct Files<'a> {
    /// Where files opened for writing go when they are closed. `None` when reading.
    flusher: Option<&'a Flusher>,
    /// Bytes written since the last head start.
    unflushed: usize,
    open: Vec<(PathBuf, File)>,
}

impl<'a> Files<'a> {
    const KEEP: usize = 16;
    /// Bytes written between two head starts.
    const FLUSH_EVERY: usize = 64 << 20;

    fn new(flusher: Option<&'a Flusher>) -> Self {
        Self {
            flusher,
            unflushed: 0,
            open: Vec::new(),
        }
    }

    fn get(&mut self, path: &Path) -> io::Result<&mut File> {
        let i = match self.open.iter().position(|(p, _)| p == path) {
            Some(i) => i,
            None => {
                let file = if self.flusher.is_some() {
                    OpenOptions::new().write(true).open(path)?
                } else {
                    File::open(path)?
                };
                if self.open.len() >= Self::KEEP {
                    let (path, old) = self.open.remove(0);
                    if let Some(flusher) = self.flusher {
                        flusher.written(path, old)?;
                    }
                }
                self.open.push((path.to_path_buf(), file));
                self.open.len() - 1
            }
        };
        Ok(&mut self.open[i].1)
    }

    /// Reads exactly `len` bytes at `offset`.
    fn read(
        &mut self,
        path: &Path,
        offset: u64,
        len: usize,
        meter: &Meter<'_>,
    ) -> Result<Vec<u8>, RepairError> {
        let io_error = |error| RepairError::io(path, error);
        let file = self.get(path).map_err(io_error)?;
        file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
        let mut buf = vec![0u8; len];
        let n = read_full(file, &mut buf, &mut meter.share(len as u64)).map_err(io_error)?;
        if n != len {
            return Err(io_error(io::ErrorKind::UnexpectedEof.into()));
        }
        Ok(buf)
    }

    /// Writes `data` at `offset`.
    fn write(
        &mut self,
        path: &Path,
        offset: u64,
        data: &[u8],
        meter: &Meter<'_>,
    ) -> Result<(), RepairError> {
        meter.check()?;
        let io_error = |error| RepairError::io(path, error);
        let file = self.get(path).map_err(io_error)?;
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.write_all(data))
            .map_err(io_error)?;
        self.unflushed += data.len();
        if self.unflushed >= Self::FLUSH_EVERY {
            self.unflushed = 0;
            if let Some(flusher) = self.flusher {
                flusher
                    .head_start(path, self.get(path).map_err(io_error)?)
                    .map_err(io_error)?;
            }
        }
        meter.add(data.len() as u64);
        Ok(())
    }

    /// Closes the files, which are then flushed.
    fn close(&mut self) -> Result<(), RepairError> {
        for (path, file) in self.open.drain(..) {
            if let Some(flusher) = self.flusher {
                flusher
                    .written(path.clone(), file)
                    .map_err(|e| RepairError::io(&path, e))?;
            }
        }
        Ok(())
    }
}

fn make_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => fs::create_dir_all(dir),
        _ => Ok(()),
    }
}

/// `path` with `suffix` appended to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Creates an empty temporary file next to `path`, and its directory if needed. An
/// existing file is never touched: the first free name of `path.oxipar-tmp`,
/// `path.oxipar-tmp.1`, ... that is not in `taken` is used.
fn create_temp(path: &Path, taken: &HashSet<&Path>) -> Result<(PathBuf, File), RepairError> {
    let mut temp = with_suffix(path, ".oxipar-tmp");
    let mut n = 0u64;
    let error = loop {
        if !taken.contains(temp.as_path()) && !exists(&temp) {
            match make_parent(&temp).and_then(|()| File::create_new(&temp)) {
                Ok(file) => return Ok((temp, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && exists(&temp) => {}
                Err(e) => break e,
            }
        }
        n += 1;
        temp = with_suffix(path, &format!(".oxipar-tmp.{n}"));
    };
    Err(RepairError::Io { path: temp, error })
}

/// The first free `path.N`, N >= 1, as par2cmdline names its backups.
fn backup_path(path: &Path) -> PathBuf {
    (1u64..)
        .map(|n| with_suffix(path, &format!(".{n}")))
        .find(|p| !exists(p))
        .unwrap_or_else(|| with_suffix(path, ".bak"))
}

/// `rows[r][c]` -> `out[c][r]` for an `n`-column matrix.
fn transpose(rows: &[Vec<u16>], n: usize) -> Vec<Vec<u16>> {
    (0..n)
        .map(|c| rows.iter().map(|row| row[c]).collect())
        .collect()
}

/// The solved system.
#[derive(Debug)]
struct Solution {
    /// The exponents used, ascending; `exponents[k]` gives the `k`-th `S` vector.
    exponents: Vec<u32>,
    /// `inverse[row][k]`: factor of `S_k` in the missing slice of `columns[row]`.
    inverse: Vec<Vec<u16>>,
    /// The missing slice (index into the missing list) each row solves for.
    columns: Vec<usize>,
}

/// Work of [`solve_fast`] for `m` missing slices: runs of columns to eliminate.
fn solve_steps(m: usize) -> u64 {
    let chunks = (2 * m).div_ceil(WORDS);
    (0..m).map(|col| (chunks - col / WORDS) as u64).sum()
}

/// Inverts the matrix `A[k][j] = c_j^e_k` for the first `m` exponents by
/// Gauss-Jordan elimination on `[A | I]`. `None` if that matrix is singular, or if the
/// job is cancelled.
///
/// The augmented matrix is stored chunk-major, like the encoder's data: for each
/// run of [`WORDS`] columns, that run of every row. Eliminating a column then adds
/// multiples of one row (the pivot) to all the others, which is exactly what the
/// encoder kernel computes, with its SIMD and its threads.
fn solve_fast(
    missing_logs: &[u16],
    exponents: &[u32],
    threads: usize,
    meter: &Meter<'_>,
) -> Option<Solution> {
    let m = missing_logs.len();
    if exponents.len() < m {
        return None;
    }
    let chunks = (2 * m).div_ceil(WORDS);
    let group = m * WORDS; // words per chunk position
    let at = |row: usize, col: usize| (col / WORDS) * group + row * WORDS + col % WORDS;
    let mut data = vec![0u16; chunks * group];
    for (row, &e) in exponents[..m].iter().enumerate() {
        for (col, &log) in missing_logs.iter().enumerate() {
            data[at(row, col)] = recovery_factor(log, e);
        }
        data[at(row, m + row)] = 1;
    }
    let mut used = vec![false; m];
    let mut pivot_of = vec![0usize; m];
    let mut pivot_row = vec![0u16; chunks * WORDS];
    for col in 0..m {
        meter.check().ok()?;
        let p = (0..m).find(|&r| !used[r] && data[at(r, col)] != 0)?;
        used[p] = true;
        pivot_of[col] = p;
        // Columns before `col` are zero in every row that is not yet a pivot, so the
        // chunks before this column's are left alone.
        let first = col / WORDS;
        let scale = inv(data[at(p, col)])?;
        for chunk in first..chunks {
            let start = chunk * group + p * WORDS;
            let words = &mut data[start..start + WORDS];
            scale_words(words, scale);
            pivot_row[chunk * WORDS..(chunk + 1) * WORDS].copy_from_slice(words);
        }
        let mut factors: Vec<u16> = (0..m).map(|r| data[at(r, col)]).collect();
        factors[p] = 0;
        let factors = [factors];
        let outputs = &mut data[first * group..];
        let inputs = &pivot_row[first * WORDS..];
        let active = chunks - first;
        let per_thread = active.div_ceil(threads.clamp(1, active));
        if per_thread == active || active * group < 1 << 16 {
            kernel(outputs, inputs, 1, &factors);
        } else {
            std::thread::scope(|scope| {
                for (outs, ins) in outputs
                    .chunks_mut(per_thread * group)
                    .zip(inputs.chunks(per_thread * WORDS))
                {
                    let factors = &factors;
                    scope.spawn(move || kernel(outs, ins, 1, factors));
                }
            });
        }
        meter.add(active as u64);
    }
    let inverse = pivot_of
        .iter()
        .map(|&r| (0..m).map(|k| data[at(r, m + k)]).collect())
        .collect();
    Some(Solution {
        exponents: exponents[..m].to_vec(),
        inverse,
        columns: (0..m).collect(),
    })
}

/// Picks independent recovery exponents in ascending order and inverts the matrix
/// `A[e][j] = c_j^e` by Gauss-Jordan elimination. When fewer than
/// `missing_logs.len()` of the exponents are independent, or the job is cancelled,
/// returns how many were found.
///
/// The progress stays where [`solve_fast`] left it until this gets further.
fn solve(missing_logs: &[u16], exponents: &[u32], meter: &Meter<'_>) -> Result<Solution, usize> {
    let m = missing_logs.len();
    // Each accepted row: coefficients over the missing slices, and the combination
    // of the accepted exponents it stands for.
    let mut coef: Vec<Vec<u16>> = Vec::with_capacity(m);
    let mut comb: Vec<Vec<u16>> = Vec::with_capacity(m);
    let mut pivots: Vec<usize> = Vec::with_capacity(m);
    let mut taken: Vec<u32> = Vec::with_capacity(m);
    for &e in exponents {
        if taken.len() == m || meter.check().is_err() {
            break;
        }
        meter.raise_to(meter.total() * taken.len() as u64 / m as u64);
        let mut row: Vec<u16> = missing_logs
            .iter()
            .map(|&log| recovery_factor(log, e))
            .collect();
        let mut combo = vec![0u16; m];
        combo[taken.len()] = 1;
        for ((r, c), &p) in coef.iter().zip(&comb).zip(&pivots) {
            let f = row[p];
            if f != 0 {
                mul_add_words(&mut row, r, f);
                mul_add_words(&mut combo, c, f);
            }
        }
        let Some(p) = row.iter().position(|&x| x != 0) else {
            continue; // depends on the rows already taken
        };
        let Some(scale) = inv(row[p]) else {
            continue;
        };
        scale_words(&mut row, scale);
        scale_words(&mut combo, scale);
        for (r, c) in coef.iter_mut().zip(comb.iter_mut()) {
            let f = r[p];
            if f != 0 {
                mul_add_words(r, &row, f);
                mul_add_words(c, &combo, f);
            }
        }
        coef.push(row);
        comb.push(combo);
        pivots.push(p);
        taken.push(e);
    }
    if taken.len() < m {
        return Err(taken.len());
    }
    Ok(Solution {
        exponents: taken,
        inverse: comb,
        columns: pivots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gf16::mul;

    /// A meter nobody looks at.
    fn meter() -> Meter<'static> {
        static JOB: std::sync::LazyLock<Job> = std::sync::LazyLock::new(Job::new);
        JOB.begin(Stage::Solving, 100).unwrap()
    }

    /// The progress does not go back when the second solver starts over, nor pass the
    /// end of the stage.
    #[test]
    fn solving_never_goes_back() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![0]));
        let log = std::sync::Arc::clone(&seen);
        let job = Job::with_hook(move |job| {
            let p = job.progress().unwrap();
            assert!(p.done <= p.total);
            log.lock().unwrap().push(p.done);
        });
        let logs = input_constant_logs(400);
        let missing = &logs[..200];
        // The row of exponent 65535 is that of exponent 0: singular at the end.
        let mut exponents: Vec<u32> = (0..199).collect();
        exponents.extend([65535, 300]);
        let meter = job.begin(Stage::Solving, solve_steps(200)).unwrap();
        assert!(solve_fast(missing, &exponents, 2, &meter).is_none());
        let solution = solve(missing, &exponents, &meter).unwrap();
        assert_eq!(solution.exponents.last(), Some(&300));
        meter.finish().unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen.is_sorted(), "{seen:?}");
        assert_eq!(*seen.last().unwrap(), solve_steps(200));

        // Without a singular matrix, the steps add up to the total.
        let job = Job::new();
        let meter = job.begin(Stage::Solving, solve_steps(200)).unwrap();
        assert!(solve_fast(missing, &exponents[..199], 2, &meter).is_none());
        solve_fast(&logs[..199], &exponents, 2, &meter).unwrap();
        assert_eq!(job.progress().unwrap().done, solve_steps(199));
    }

    #[test]
    fn solution_inverts_the_matrix() {
        let logs = input_constant_logs(40);
        let missing: Vec<u16> = [3usize, 7, 8, 20, 39].iter().map(|&i| logs[i]).collect();
        let exponents: Vec<u32> = (0..10).collect();
        let s = solve(&missing, &exponents, &meter()).unwrap();
        assert_eq!(s.exponents, [0, 1, 2, 3, 4]);
        // inverse * A = identity, with rows permuted by `columns`.
        for (row, &col) in s.columns.iter().enumerate() {
            for (j, &log) in missing.iter().enumerate() {
                let mut x = 0u16;
                for (k, &e) in s.exponents.iter().enumerate() {
                    x ^= mul(s.inverse[row][k], recovery_factor(log, e));
                }
                assert_eq!(x, u16::from(j == col), "row {row}, column {j}");
            }
        }
    }

    #[test]
    fn fast_solver_matches_the_incremental_one() {
        let logs = input_constant_logs(3000);
        let mut seed = 0x1234_5678u64;
        for (m, threads) in [(1, 1), (5, 2), (12, 1), (130, 3), (300, 4)] {
            let missing: Vec<u16> = (0..m)
                .map(|_| {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    logs[(seed >> 33) as usize % logs.len()]
                })
                .collect::<std::collections::BTreeSet<u16>>()
                .into_iter()
                .collect();
            let exponents: Vec<u32> = (0..missing.len() as u32 + 3).map(|e| e * 7).collect();
            let fast = solve_fast(&missing, &exponents, threads, &meter()).unwrap();
            let slow = solve(&missing, &exponents, &meter()).unwrap();
            assert_eq!(fast.exponents, slow.exponents, "m {m}");
            // Same inverse, up to the order of the rows.
            for (row, &col) in slow.columns.iter().enumerate() {
                assert_eq!(fast.inverse[col], slow.inverse[row], "m {m}, column {col}");
            }
        }
    }

    #[test]
    fn fast_solver_reports_singular_matrices() {
        let logs = input_constant_logs(10);
        assert!(solve_fast(&[logs[1], logs[4]], &[0, 65535, 9], 1, &meter()).is_none());
        assert!(solve_fast(&[logs[1], logs[4]], &[0], 1, &meter()).is_none());
    }

    #[test]
    fn dependent_exponents_are_skipped() {
        let logs = input_constant_logs(10);
        let missing = [logs[1], logs[4]];
        // Exponent 65535 gives the same row as exponent 0.
        let s = solve(&missing, &[0, 65535, 9], &meter()).unwrap();
        assert_eq!(s.exponents, [0, 9]);
        assert_eq!(solve(&missing, &[0, 65535], &meter()).unwrap_err(), 1);
    }

    /// Makes every rename of a commit fail in turn. Whatever fails, no content is lost,
    /// every file is either in place or where it was, and nothing else is left over.
    #[test]
    fn failed_renames_lose_nothing() {
        let dir = std::env::temp_dir().join(format!("oxipar-commit-{}", std::process::id()));
        // a and b are swapped, c is rebuilt, d comes from an extra file, and e is
        // rebuilt while its old content is that of f, which is missing.
        let before = [
            ("a", "B"),
            ("b", "A"),
            ("c", "bad c"),
            ("extra", "D"),
            ("e", "F"),
            // Not ours, with the first name a temporary file would get.
            ("a.oxipar-tmp", "user data"),
        ];
        let names = ["a", "b", "c", "d", "e", "f"];
        for in_place in [false, true] {
            let mut failures = 0;
            for fail_at in 0.. {
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(&dir).unwrap();
                for (name, content) in before {
                    fs::write(dir.join(name), content).unwrap();
                }
                let paths: Vec<PathBuf> = names.iter().map(|n| dir.join(n)).collect();
                let taken: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
                let from = [Some("b"), Some("a"), None, Some("extra"), None, Some("e")];
                let mut moves: Vec<Move> = paths
                    .iter()
                    .zip(names)
                    .zip(from)
                    .map(|((path, name), from)| Move {
                        path: path.clone(),
                        from: from.map(|f| dir.join(f)),
                        temp: from.is_none().then(|| {
                            let (temp, _) = create_temp(path, &taken).unwrap();
                            fs::write(&temp, name.to_uppercase()).unwrap();
                            temp
                        }),
                        backup: None,
                        placed: false,
                    })
                    .collect();
                let mut count = 0;
                let result = commit(
                    &mut moves,
                    &taken,
                    in_place,
                    &mut |a, b| {
                        count += 1;
                        if count == fail_at + 1 {
                            return Err(io::Error::other("injected"));
                        }
                        fs::rename(a, b)
                    },
                    &meter(),
                );
                let mut after = HashMap::new();
                for entry in fs::read_dir(&dir).unwrap() {
                    let entry = entry.unwrap();
                    let name = entry.file_name().into_string().unwrap();
                    after.insert(name, fs::read_to_string(entry.path()).unwrap());
                }
                let context = format!("in_place {in_place}, rename {fail_at}: {after:?}");
                assert_eq!(after["a.oxipar-tmp"], "user data", "{context}");
                if result.is_ok() {
                    for name in names {
                        assert_eq!(after[name], name.to_uppercase(), "{context}");
                    }
                    assert_eq!(after.contains_key("c.1"), !in_place, "{context}");
                    assert_eq!(after.len(), 7 + usize::from(!in_place), "{context}");
                    break;
                }
                failures += 1;
                for content in ["A", "B", "D", "F"] {
                    assert!(after.values().any(|c| c == content), "{context}");
                }
                for (name, content) in &after {
                    let original = before.contains(&(name.as_str(), content.as_str()));
                    let placed = names.contains(&name.as_str()) && *content == name.to_uppercase();
                    let backup = name == "c.1" && content == "bad c" && after["c"] == "C";
                    assert!(original || placed || backup, "{name}: {context}");
                }
            }
            // Four staged, six placed, and one backup.
            assert_eq!(failures, 10 + usize::from(!in_place));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn temporary_names_avoid_files_of_the_set() {
        let dir = std::env::temp_dir().join(format!("oxipar-temp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let missing = dir.join("f.oxipar-tmp");
        let taken = HashSet::from([missing.as_path()]);
        let (temp, _) = create_temp(&dir.join("f"), &taken).unwrap();
        assert_eq!(temp, dir.join("f.oxipar-tmp.1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_names_count_up() {
        let dir = std::env::temp_dir().join(format!("oxipar-backup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.bin");
        assert_eq!(backup_path(&path), dir.join("f.bin.1"));
        fs::write(dir.join("f.bin.1"), b"").unwrap();
        assert_eq!(backup_path(&path), dir.join("f.bin.2"));
        let _ = fs::remove_dir_all(&dir);
    }
}
