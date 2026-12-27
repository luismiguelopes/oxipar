//! `oxipar`: command-line PAR2 tool.

#![forbid(unsafe_code)]

#[cfg(any(target_os = "macos", windows))]
mod actions;
#[cfg(windows)]
mod explorer;
#[cfg(target_os = "macos")]
mod finder;
mod progress;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::{ArgAction, Args, Parser, Subcommand};
use oxipar_core::{
    CreateError, CreateOptions, Error, FileStatus, IssueKind, Job, LoadResult, Outcome,
    PacketDefect, RecoverySet, Redundancy, RepairAction, RepairError, RepairOptions, Slicing,
    VerifyError, VerifyOptions, VerifyReport, VolumeScheme, collect_inputs, create_set,
    discover_volumes, load_files, repair_set, verify_set,
};
use progress::Watcher;

/// Exit codes, the same as par2cmdline's.
mod exit {
    /// Success; for `verify`, every file is correct.
    pub const SUCCESS: u8 = 0;
    /// `verify`: damage found, and repair is possible.
    pub const REPAIR_POSSIBLE: u8 = 1;
    /// `verify`: damage found, and repair is not possible.
    pub const REPAIR_NOT_POSSIBLE: u8 = 2;
    /// Invalid command line or options, or an input that cannot be used.
    pub const INVALID_ARGUMENTS: u8 = 3;
    /// Critical packets (Main, file descriptions) are missing.
    pub const INSUFFICIENT_CRITICAL_DATA: u8 = 4;
    /// `repair`: the repair was attempted and failed.
    pub const REPAIR_FAILED: u8 = 5;
    /// Reading or writing failed.
    pub const IO_ERROR: u8 = 6;
}

#[derive(Debug, Parser)]
#[command(
    name = "oxipar",
    version,
    about = "Create, verify and repair PAR2 files",
    after_help = "File arguments may be given as @FILE, a text file with one path per line, \
                  or a bare @ to read the list from standard input."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Options shared by every command that reads or writes a set.
#[derive(Debug, Args)]
struct Common {
    /// Directory the stored file names are relative to (default: the directory of
    /// the .par2 file).
    #[arg(short = 'B', long = "basepath", visible_alias = "base-path")]
    base_path: Option<PathBuf>,
    /// Threads (default: one per physical core to compute, one per logical CPU to
    /// verify).
    #[arg(short = 't', long)]
    threads: Option<usize>,
    /// Memory for recovery data and input buffers, in MiB (default: 1024, less when
    /// the machine is short of memory). When the recovery data does not fit, the
    /// work is done in several passes, which costs little; swapping costs far more.
    #[arg(short = 'm', long)]
    memory: Option<u64>,
    /// Less output: no progress bar; -q prints only the conclusion, -q -q nothing.
    #[arg(short = 'q', long, action = ArgAction::Count)]
    quiet: u8,
    /// More output: timings and details.
    #[arg(short = 'v', long, action = ArgAction::Count)]
    verbose: u8,
}

impl Common {
    /// Starts the progress bar and the handling of Ctrl-C and similar signals.
    fn watch(&self) -> Watcher {
        Watcher::start(self.quiet == 0)
    }

    /// Says what a cancelled command left behind.
    fn print_interrupted(&self, state: &str) {
        if self.quiet < 2 {
            // The terminal may be gone, and `eprintln!` would panic.
            let _ = writeln!(std::io::stderr(), "interrupted: {state}");
        }
    }

    fn memory_limit(&self) -> Option<u64> {
        self.memory.map(|mib| mib.saturating_mul(1 << 20))
    }
}

/// Options shared by `verify` and `repair`.
#[derive(Debug, Args)]
struct CheckArgs {
    #[command(flatten)]
    common: Common,
    /// The .par2 file; all the arguments are then extra files.
    #[arg(short = 'a', long)]
    archive: Option<PathBuf>,
    /// When no damage remains, delete the PAR2 files (and, for repair, the backups
    /// it made).
    #[arg(short = 'p', long)]
    purge: bool,
    /// Use extra files only when they are a whole copy of a file of the set (to
    /// fix renamed files quickly).
    #[arg(short = 'O', long = "rename-only")]
    rename_only: bool,
    /// Also check the MD5 of every whole file.
    #[arg(long = "full-hash")]
    full_hash: bool,
    /// The .par2 file (its recovery volumes `.volXX+YY.par2` are loaded too), then
    /// other files to search for data, such as renamed copies.
    #[arg(required_unless_present = "archive")]
    args: Vec<PathBuf>,
}

impl CheckArgs {
    /// The .par2 file and the extra files.
    fn files(&self) -> Result<(PathBuf, Vec<PathBuf>), String> {
        let mut args = self.args.clone();
        let par2 = match &self.archive {
            Some(a) => a.clone(),
            None if args.is_empty() => return Err("no .par2 file given".into()),
            None => args.remove(0),
        };
        Ok((par2, expand_lists(args)?))
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a PAR2 set: the index .par2 file and its recovery volumes.
    ///
    /// Stored names are relative to the base path, which defaults to the output
    /// file's directory. Empty files are skipped, as par2cmdline does.
    Create {
        #[command(flatten)]
        common: Common,
        /// Slice size in bytes (a multiple of 4).
        #[arg(
            short = 's',
            long = "slice-size",
            visible_alias = "block-size",
            conflicts_with = "slice_count"
        )]
        slice_size: Option<u64>,
        /// Target number of input slices; the slice size is chosen to fit. Without
        /// -s or -b, the size is total/2000 rounded up to a multiple of 4.
        #[arg(short = 'b', long = "slice-count", visible_alias = "block-count")]
        slice_count: Option<u64>,
        /// Redundancy, as a percentage of the input slices.
        #[arg(
            short = 'r',
            long,
            default_value_t = 5,
            conflicts_with = "recovery_count"
        )]
        redundancy: u32,
        /// Exact number of recovery slices (0 writes only the index file).
        #[arg(
            short = 'c',
            long = "recovery-count",
            visible_alias = "recovery-blocks"
        )]
        recovery_count: Option<u32>,
        /// Exponent of the first recovery slice, to add volumes to an existing set.
        #[arg(
            short = 'f',
            long = "first-recovery-slice",
            visible_alias = "first-recovery-block",
            default_value_t = 0
        )]
        first: u32,
        /// Number of recovery files; implies equal-sized files.
        #[arg(short = 'n', long = "recovery-files", conflicts_with = "limit")]
        recovery_files: Option<u32>,
        /// Make the recovery files (nearly) equal in size instead of doubling.
        #[arg(short = 'u', long, conflicts_with = "limit")]
        uniform: bool,
        /// Let recovery files double in size, but none hold more slices than the
        /// largest input file.
        #[arg(short = 'l', long)]
        limit: bool,
        /// Include the files in directories given, recursively.
        #[arg(short = 'R', long = "recurse")]
        recurse: bool,
        /// Follow symbolic links to files (links to directories are never followed).
        #[arg(short = 'L', long = "follow-symlinks")]
        follow_symlinks: bool,
        /// The .par2 file to create; all the arguments are then files to protect.
        #[arg(short = 'a', long)]
        archive: Option<PathBuf>,
        /// The .par2 file to create (".par2" is appended if missing), then the files
        /// to protect.
        #[arg(required = true)]
        args: Vec<PathBuf>,
    },
    /// Verify the files protected by a PAR2 set.
    ///
    /// Exit code: 0 all files correct, 1 repair possible, 2 repair not possible,
    /// 3 invalid arguments, 4 critical packets missing.
    Verify {
        #[command(flatten)]
        check: CheckArgs,
    },
    /// Repair the files protected by a PAR2 set.
    ///
    /// Damaged files are kept as `name.1` (or the next free number). Renamed or
    /// swapped files are moved back into place. Exit code: 0 repaired or nothing to
    /// repair, 2 repair not possible, 3 invalid arguments, 4 critical packets
    /// missing, 5 repair failed, 6 I/O error.
    Repair {
        #[command(flatten)]
        check: CheckArgs,
        /// Replace damaged files without keeping a backup.
        #[arg(short = 'i', long = "in-place")]
        in_place: bool,
    },
    /// Show the contents of a PAR2 set.
    Inspect {
        /// A .par2 file. Its recovery volumes (`.volXX+YY.par2`) are loaded too.
        file: PathBuf,
        /// Additional PAR2 files to load.
        extra: Vec<PathBuf>,
        /// Load only the files given, without looking for recovery volumes.
        #[arg(long)]
        no_volumes: bool,
    },
    /// Create, verify and repair from Windows Explorer, with a right click.
    #[cfg(windows)]
    Explorer {
        #[command(subcommand)]
        command: explorer::ExplorerCommand,
    },
    /// Create, verify and repair from Finder, with a right click.
    #[cfg(target_os = "macos")]
    Finder {
        #[command(subcommand)]
        command: finder::FinderCommand,
    },
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() {
                ExitCode::from(exit::INVALID_ARGUMENTS)
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    match cli.command {
        Command::Create {
            common,
            slice_size,
            slice_count,
            redundancy,
            recovery_count,
            first,
            recovery_files,
            uniform,
            limit,
            recurse,
            follow_symlinks,
            archive,
            args,
        } => {
            let options = CreateOptions {
                slicing: match slice_size {
                    Some(size) => Slicing::Size(size),
                    None => slice_count.map_or(Slicing::Auto, Slicing::Count),
                },
                redundancy: match recovery_count {
                    Some(count) => Redundancy::Count(count),
                    None => Redundancy::Percent(redundancy),
                },
                scheme: if limit {
                    VolumeScheme::Limited
                } else if uniform || recovery_files.is_some() {
                    VolumeScheme::Uniform(recovery_files)
                } else {
                    VolumeScheme::Variable
                },
                base_path: common.base_path.clone(),
                creator: None,
                threads: common.threads,
                first_exponent: first,
                memory_limit: common.memory_limit(),
            };
            let mut args = args;
            let output = match archive {
                Some(a) => a,
                None => args.remove(0),
            };
            let files = match expand_lists(args) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(exit::INVALID_ARGUMENTS);
                }
            };
            let watcher = common.watch();
            let code = create(
                output,
                &files,
                recurse,
                follow_symlinks,
                &options,
                &common,
                &watcher,
            );
            watcher.finish();
            code
        }
        Command::Verify { check } => with_files(&check, |par2, extra, watcher| {
            verify(&check, par2, extra, watcher)
        }),
        Command::Repair { check, in_place } => with_files(&check, |par2, extra, watcher| {
            repair(&check, in_place, par2, extra, watcher)
        }),
        Command::Inspect {
            file,
            extra,
            no_volumes,
        } => inspect(file, extra, no_volumes),
        #[cfg(windows)]
        Command::Explorer { command } => explorer::main(command),
        #[cfg(target_os = "macos")]
        Command::Finder { command } => finder::main(command),
    }
}

/// Runs `verify` or `repair` on the .par2 file and the extra files of the command line.
/// Ctrl-C is only handled once they are known, not while a list is typed in.
fn with_files(
    check: &CheckArgs,
    command: impl FnOnce(PathBuf, Vec<PathBuf>, &Watcher) -> ExitCode,
) -> ExitCode {
    match check.files() {
        Ok((par2, extra)) => {
            let watcher = check.common.watch();
            let code = command(par2, extra, &watcher);
            watcher.finish();
            code
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(exit::INVALID_ARGUMENTS)
        }
    }
}

/// Replaces every `@FILE` argument by the paths listed in FILE, one per line, and
/// a bare `@` by the paths read from standard input.
fn expand_lists(args: Vec<PathBuf>) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for arg in args {
        let Some(list) = arg.to_str().and_then(|a| a.strip_prefix('@')) else {
            out.push(arg);
            continue;
        };
        let lines: Vec<String> = if list.is_empty() {
            std::io::stdin()
                .lock()
                .lines()
                .collect::<Result<_, _>>()
                .map_err(|e| format!("standard input: {e}"))?
        } else {
            std::fs::read_to_string(list)
                .map_err(|e| format!("{list}: {e}"))?
                .lines()
                .map(str::to_owned)
                .collect()
        };
        out.extend(
            lines
                .iter()
                .map(|l| l.trim_end_matches('\r'))
                .filter(|l| !l.trim().is_empty())
                .map(PathBuf::from),
        );
    }
    Ok(out)
}

fn create(
    mut output: PathBuf,
    args: &[PathBuf],
    recurse: bool,
    follow_symlinks: bool,
    options: &CreateOptions,
    common: &Common,
    watcher: &Watcher,
) -> ExitCode {
    let has_ext = output
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("par2"));
    if !has_ext {
        let mut name = output.into_os_string();
        name.push(".par2");
        output = PathBuf::from(name);
    }
    let inputs = match collect_inputs(args, recurse, follow_symlinks) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(exit::IO_ERROR);
        }
    };
    if common.quiet < 2 {
        for (path, reason) in &inputs.skipped {
            eprintln!("warning: skipping {}: {reason}", path.display());
        }
    }
    let started = Instant::now();
    match watcher.run(|job| create_set(&output, &inputs.files, options, job)) {
        Ok(report) => {
            if common.quiet < 2 {
                for path in &report.skipped_empty {
                    eprintln!("warning: skipping empty file {}", path.display());
                }
            }
            if common.quiet > 0 {
                return ExitCode::SUCCESS;
            }
            let set = &report.set;
            println!("Recovery set ID: {}", set.set_id);
            println!("Slice size:      {} bytes", set.main.slice_size);
            println!(
                "Files:           {} ({} input slices)",
                set.files.len(),
                set.slice_count()
            );
            println!("Recovery slices: {}", report.recovery_slices());
            println!("Created:");
            println!("  {}", report.index_path.display());
            for (path, _) in &report.volumes {
                println!("  {}", path.display());
            }
            if common.verbose > 0 {
                println!("Time:            {:.2} s", started.elapsed().as_secs_f64());
            }
            ExitCode::SUCCESS
        }
        Err(CreateError::Cancelled) => {
            common.print_interrupted("nothing was created");
            ExitCode::FAILURE // not used: the process ends as interrupted
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(match e {
                CreateError::Io(_) => exit::IO_ERROR,
                _ => exit::INVALID_ARGUMENTS,
            })
        }
    }
}

/// Loads the set and verifies its files, printing the verification at the normal
/// output level. Returns the exit code to stop with when there is nothing more to do.
fn load_and_verify(
    check: &CheckArgs,
    file: PathBuf,
    extra: Vec<PathBuf>,
    watcher: &Watcher,
) -> Result<(LoadResult, VerifyReport), ExitCode> {
    let common = &check.common;
    let started = Instant::now();
    let loaded = collect_paths(file.clone(), Vec::new(), false)
        .and_then(|paths| watcher.run(|job| load_files(&paths, job)));
    let result = match loaded {
        Ok(r) => r,
        Err(Error::Cancelled) => {
            common.print_interrupted("no file was changed");
            return Err(ExitCode::FAILURE);
        }
        Err(e) => {
            eprintln!("error: {e}");
            return Err(ExitCode::from(exit::INVALID_ARGUMENTS));
        }
    };
    let Some(set) = result.primary_set() else {
        eprintln!("error: no PAR2 packets found");
        return Err(ExitCode::from(exit::INSUFFICIENT_CRITICAL_DATA));
    };
    let base_dir = common.base_path.clone().unwrap_or_else(|| {
        file.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), PathBuf::from)
    });
    let options = VerifyOptions {
        base_dir,
        extra_files: extra,
        threads: common.threads,
        full_hash: check.full_hash,
        whole_extras_only: check.rename_only,
    };
    let report = match watcher.run(|job| verify_set(set, &options, job)) {
        Ok(r) => r,
        Err(VerifyError::Cancelled) => {
            common.print_interrupted("no file was changed");
            return Err(ExitCode::FAILURE);
        }
        Err(e) => {
            eprintln!("error: {e}");
            return Err(ExitCode::from(exit::INSUFFICIENT_CRITICAL_DATA));
        }
    };
    if common.quiet == 0 {
        println!(
            "Loaded {} file(s), {} damaged packet(s) skipped.",
            result.sources.len(),
            result.issues.len()
        );
        if common.verbose > 0 {
            for issue in &result.issues {
                println!(
                    "  {} @ {:#x}: {}",
                    result.source_name(issue.source),
                    issue.offset,
                    issue.kind
                );
            }
        }
        print_verify(&report);
        if common.verbose > 0 {
            println!("Verified in {:.2} s.", started.elapsed().as_secs_f64());
        }
    }
    Ok((result, report))
}

fn outcome_code(outcome: Outcome) -> u8 {
    match outcome {
        Outcome::AllCorrect => exit::SUCCESS,
        Outcome::RepairPossible => exit::REPAIR_POSSIBLE,
        Outcome::RepairNotPossible => exit::REPAIR_NOT_POSSIBLE,
        Outcome::InsufficientCriticalData => exit::INSUFFICIENT_CRITICAL_DATA,
    }
}

fn verify(check: &CheckArgs, par2: PathBuf, extra: Vec<PathBuf>, watcher: &Watcher) -> ExitCode {
    let (result, report) = match load_and_verify(check, par2, extra, watcher) {
        Ok(r) => r,
        Err(code) => return code,
    };
    let outcome = report.outcome();
    if check.common.quiet < 2 {
        print_conclusion(&report, outcome);
    }
    if check.purge && outcome == Outcome::AllCorrect {
        if let Err(code) = purge(&result, &[], &check.common, watcher) {
            return code;
        }
    }
    ExitCode::from(outcome_code(outcome))
}

fn repair(
    check: &CheckArgs,
    in_place: bool,
    par2: PathBuf,
    extra: Vec<PathBuf>,
    watcher: &Watcher,
) -> ExitCode {
    let common = &check.common;
    let (result, report) = match load_and_verify(check, par2, extra, watcher) {
        Ok(r) => r,
        Err(code) => return code,
    };
    let outcome = report.outcome();
    if common.quiet < 2 {
        print_conclusion(&report, outcome);
    }
    if outcome == Outcome::AllCorrect {
        if check.purge {
            if let Err(code) = purge(&result, &[], common, watcher) {
                return code;
            }
        }
        return ExitCode::SUCCESS;
    }
    if outcome != Outcome::RepairPossible {
        return ExitCode::from(outcome_code(outcome));
    }
    let Some(set) = result.primary_set() else {
        return ExitCode::from(exit::INSUFFICIENT_CRITICAL_DATA);
    };
    let started = Instant::now();
    let options = RepairOptions {
        threads: common.threads,
        memory_limit: common.memory_limit(),
        in_place,
    };
    match watcher.run(|job| repair_set(&result, set, &report, &options, job)) {
        Ok(done) => {
            if common.quiet == 0 {
                if done.slices_recomputed > 0 {
                    println!(
                        "Recomputed {} slice(s) from {} recovery slice(s) in {:.2} s.",
                        done.slices_recomputed,
                        done.recovery_slices_used.len(),
                        started.elapsed().as_secs_f64()
                    );
                }
                if common.verbose > 0 && !done.recovery_slices_used.is_empty() {
                    println!("Recovery exponents used: {:?}", done.recovery_slices_used);
                }
                for f in &done.files {
                    let action = match &f.action {
                        RepairAction::Rebuilt => "rebuilt".to_owned(),
                        RepairAction::Renamed { from } => {
                            format!("renamed from \"{}\"", from.display())
                        }
                        other => format!("{other:?}"),
                    };
                    let backup = f.backup.as_ref().map_or_else(String::new, |b| {
                        format!(", damaged file kept as \"{}\"", b.display())
                    });
                    println!("  {:<40} {action}{backup}", format!("\"{}\"", f.name));
                }
            }
            if common.quiet < 2 {
                println!("Repair complete.");
            }
            if check.purge {
                let backups: Vec<PathBuf> =
                    done.files.iter().filter_map(|f| f.backup.clone()).collect();
                if let Err(code) = purge(&result, &backups, common, watcher) {
                    return code;
                }
            }
            ExitCode::SUCCESS
        }
        Err(RepairError::Cancelled) => {
            common.print_interrupted("no file was changed");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(match e {
                RepairError::InsufficientCriticalData => exit::INSUFFICIENT_CRITICAL_DATA,
                RepairError::NotPossible { .. } => exit::REPAIR_NOT_POSSIBLE,
                RepairError::Io { .. } | RepairError::Commit { .. } => exit::IO_ERROR,
                _ => exit::REPAIR_FAILED,
            })
        }
    }
}

/// Deletes the PAR2 files that were loaded and the given backups (`-p`), unless
/// the command was interrupted before this point.
fn purge(
    result: &LoadResult,
    backups: &[PathBuf],
    common: &Common,
    watcher: &Watcher,
) -> Result<(), ExitCode> {
    if watcher.interrupted() {
        common.print_interrupted("the PAR2 files were not deleted");
        return Ok(());
    }
    let par2 = result.sources.iter().filter_map(|s| s.path.clone());
    for path in par2.chain(backups.iter().cloned()) {
        match std::fs::remove_file(&path) {
            Ok(()) => {
                if common.quiet == 0 {
                    println!("Deleted \"{}\".", path.display());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!("error: {}: {e}", path.display());
                return Err(ExitCode::from(exit::IO_ERROR));
            }
        }
    }
    Ok(())
}

fn print_verify(report: &VerifyReport) {
    let in_set = report.files.iter().filter(|f| f.in_recovery_set).count();
    println!(
        "Recovery set: {in_set} file(s), {} data slice(s) of {} bytes.",
        report.total_slices(),
        report.slice_size
    );
    let name_of = |id| {
        report
            .files
            .iter()
            .find(|f| f.file_id == id)
            .map_or_else(|| id.to_string(), |f| f.name.clone())
    };
    for f in &report.files {
        let state = match &f.status {
            FileStatus::Complete => "ok".to_owned(),
            FileStatus::Missing => "missing".to_owned(),
            FileStatus::Damaged => match f.matches {
                Some(id) => format!("damaged (it is a copy of \"{}\")", name_of(id)),
                None if f.has_slice_checksums => format!(
                    "damaged ({} of {} slices found)",
                    f.slices_found_here, f.slice_count
                ),
                None => "damaged (no slice checksums)".to_owned(),
            },
            FileStatus::Unreadable(e) => format!("unreadable: {e}"),
            FileStatus::UnsafeName(reason) => format!("not checked: unsafe name ({reason})"),
            other => format!("{other:?}"),
        };
        let note = if f.in_recovery_set {
            ""
        } else {
            " [not in recovery set]"
        };
        println!("  {:<40} {state}{note}", format!("\"{}\"", f.name));
    }
    for e in &report.extras {
        let state = match (&e.error, e.matches) {
            (Some(err), _) => format!("unreadable: {err}"),
            (None, Some(id)) => format!("is a copy of \"{}\"", name_of(id)),
            (None, None) => format!("{} slice(s) found", e.slices_found),
        };
        println!(
            "  {:<40} {state} [extra]",
            format!("\"{}\"", e.path.display())
        );
    }
    for id in &report.missing_descriptions {
        println!("  file {id}: no description packet found");
    }
}

fn print_conclusion(report: &VerifyReport, outcome: Outcome) {
    if outcome == Outcome::InsufficientCriticalData {
        println!(
            "Critical packets are missing for {} file(s): repair is not possible.",
            report.missing_descriptions.len()
        );
        return;
    }
    if outcome == Outcome::AllCorrect {
        println!("All files are correct, repair is not required.");
        return;
    }
    let (available, total) = (report.available_slices(), report.total_slices());
    let (missing, recovery) = (report.missing_slices(), report.recovery_slices);
    println!("Data slices available: {available} of {total}.");
    println!("Recovery slices available: {recovery}.");
    if outcome == Outcome::RepairPossible {
        println!(
            "Repair is possible: {missing} recovery slice(s) needed, {} to spare.",
            recovery - missing
        );
    } else {
        println!(
            "Repair is not possible: {} more recovery slice(s) needed.",
            missing - recovery
        );
    }
}

fn inspect(file: PathBuf, extra: Vec<PathBuf>, no_volumes: bool) -> ExitCode {
    let loaded =
        collect_paths(file, extra, no_volumes).and_then(|paths| load_files(&paths, &Job::new()));
    let result = match loaded {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(exit::INVALID_ARGUMENTS);
        }
    };
    print_report(&result);
    if result.primary_set().is_some_and(|s| s.main.is_some()) {
        ExitCode::SUCCESS
    } else {
        eprintln!("error: no usable recovery set found (no valid Main packet)");
        ExitCode::from(exit::INSUFFICIENT_CRITICAL_DATA)
    }
}

/// The files to load: `file`, then its recovery volumes (unless disabled), then
/// `extra`, without duplicates.
fn collect_paths(
    file: PathBuf,
    extra: Vec<PathBuf>,
    no_volumes: bool,
) -> Result<Vec<PathBuf>, oxipar_core::Error> {
    let mut paths = if no_volumes {
        vec![file]
    } else {
        discover_volumes(&file)?
    };
    for path in extra {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn print_report(result: &LoadResult) {
    println!("Sources:");
    for s in &result.sources {
        println!(
            "  {}  ({} bytes, {} packets, {} rejected, {} bytes skipped)",
            s.name, s.len, s.valid_packets, s.rejected_packets, s.skipped_bytes
        );
    }

    let primary = result.primary_set();
    if let Some(set) = primary {
        println!();
        print_set(set, result);
    }
    for set in result.sets.values() {
        if primary.is_some_and(|p| p.id == set.id) {
            continue;
        }
        println!();
        println!("Other recovery set found: {}", set.id);
        print_set(set, result);
    }

    println!();
    if result.issues.is_empty() {
        println!("Invalid packets: none");
    } else {
        println!("Invalid packets: {}", result.issues.len());
        for issue in &result.issues {
            let kind = issue
                .packet_type
                .map_or_else(|| "?".to_owned(), |t| t.to_string());
            // Without a valid hash, the type field itself may be damaged.
            let note = match issue.kind {
                IssueKind::Defect(PacketDefect::HashMismatch | PacketDefect::Truncated { .. }) => {
                    " (type unverified)"
                }
                _ => "",
            };
            println!(
                "  {} @ {:#x}: {} packet{}: {}",
                result.source_name(issue.source),
                issue.offset,
                kind,
                note,
                issue.kind
            );
        }
    }
}

fn print_set(set: &RecoverySet, result: &LoadResult) {
    println!("Recovery set ID: {}", set.id);
    match &set.main {
        Some(main) => {
            println!("Slice size:      {} bytes", main.slice_size);
            if set.id_matches_main() == Some(false) {
                println!("Warning:         set ID is not the MD5 of the Main packet body");
            }
            println!(
                "Files:           {} recoverable, {} non-recoverable",
                main.recovery_file_ids.len(),
                main.non_recovery_file_ids.len()
            );
            for (label, ids) in [
                ("recoverable", &main.recovery_file_ids),
                ("non-recoverable", &main.non_recovery_file_ids),
            ] {
                for id in ids {
                    print_file(set, id, label, main.slice_size);
                }
            }
        }
        None => println!("Main packet:     MISSING"),
    }
    // Files described but not listed in Main.
    if let Some(main) = &set.main {
        for id in set.files.keys() {
            if !main.all_file_ids().any(|m| m == id) {
                print_file(set, id, "not in Main", main.slice_size);
            }
        }
    }

    let count = set.recovery_slices.len();
    match (
        set.recovery_slices.keys().next(),
        set.recovery_slices.keys().next_back(),
    ) {
        (Some(first), Some(last)) => {
            println!("Recovery slices: {count} (exponents {first}..={last})")
        }
        _ => println!("Recovery slices: 0"),
    }
    for loc in set.mis_sized_recovery_slices() {
        println!(
            "Warning:         recovery slice {} in {} has {} data bytes, expected the slice size",
            loc.slice.exponent,
            result.source_name(loc.source),
            loc.slice.data_len
        );
    }
    if set.creators.is_empty() {
        println!("Creator:         (none)");
    }
    for c in &set.creators {
        println!("Creator:         {}", c.text_lossy());
    }
    if !set.unknown_packets.is_empty() {
        println!("Unknown packets: {} (ignored)", set.unknown_packets.len());
    }
    if set.duplicate_packets > 0 {
        println!("Duplicates:      {} packets", set.duplicate_packets);
    }
}

fn print_file(set: &RecoverySet, id: &oxipar_core::FileId, label: &str, slice_size: u64) {
    let entry = set.files.get(id);
    let desc = entry.and_then(|e| e.description.as_ref());
    let checksums = entry.and_then(|e| e.checksums.as_ref());
    match desc {
        Some(d) => {
            let expected_slices = d.length.div_ceil(slice_size);
            let slices = match checksums {
                Some(c) if c.checksums.len() as u64 == expected_slices => {
                    format!(
                        "{expected_slices} slice{}",
                        if expected_slices == 1 { "" } else { "s" }
                    )
                }
                Some(c) => format!(
                    "{} checksums, expected {expected_slices}",
                    c.checksums.len()
                ),
                None => "slice checksums MISSING".to_owned(),
            };
            println!(
                "  {}  {} bytes  md5 {}  [{label}, {slices}]",
                entry
                    .and_then(|e| e.display_name())
                    .unwrap_or_else(|| d.name_lossy().into_owned()),
                d.length,
                d.md5
            );
        }
        None => println!("  <no description>  file ID {id}  [{label}]"),
    }
}
