//! `oxipar`: command-line PAR2 tool.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use oxipar_core::{
    CreateError, CreateOptions, FileStatus, IssueKind, LoadResult, Outcome, PacketDefect,
    RecoverySet, Redundancy, RepairAction, RepairError, RepairOptions, Slicing, VerifyOptions,
    VerifyReport, VolumeScheme, create_set, discover_volumes, load_files, repair_set, verify_set,
};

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
    about = "Create, verify and repair PAR2 files"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a PAR2 set: the index .par2 file and its recovery volumes.
    ///
    /// Stored names are relative to the base path, which defaults to the output
    /// file's directory. Empty files are skipped, as par2cmdline does.
    Create {
        /// Slice size in bytes (a multiple of 4).
        #[arg(short = 's', long = "slice-size", conflicts_with = "slice_count")]
        slice_size: Option<u64>,
        /// Target number of input slices; the slice size is chosen to fit. Without
        /// -s or -b, the size is total/2000 rounded up to a multiple of 4.
        #[arg(short = 'b', long = "slice-count")]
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
        #[arg(short = 'c', long = "recovery-count")]
        recovery_count: Option<u32>,
        /// Number of recovery files; implies equal-sized files.
        #[arg(short = 'n', long = "recovery-files")]
        recovery_files: Option<u32>,
        /// Make the recovery files (nearly) equal in size instead of doubling.
        #[arg(short = 'u', long)]
        uniform: bool,
        /// Threads for the recovery computation (default: one per physical core).
        #[arg(short = 't', long)]
        threads: Option<usize>,
        /// Directory the stored file names are relative to.
        #[arg(short = 'B', long = "base-path")]
        base_path: Option<PathBuf>,
        /// The .par2 file to create (".par2" is appended if missing).
        output: PathBuf,
        /// The files to protect.
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Verify the files protected by a PAR2 set.
    ///
    /// Exit code: 0 all files correct, 1 repair possible, 2 repair not possible,
    /// 3 invalid arguments, 4 critical packets missing.
    Verify {
        /// Directory the stored file names are relative to (default: the directory of
        /// the .par2 file).
        #[arg(short = 'B', long = "base-path")]
        base_path: Option<PathBuf>,
        /// Threads used to read and check files (default: one per logical CPU).
        #[arg(short = 't', long)]
        threads: Option<usize>,
        /// Print only the conclusion.
        #[arg(short = 'q', long)]
        quiet: bool,
        /// The .par2 file. Its recovery volumes (`.volXX+YY.par2`) are loaded too.
        file: PathBuf,
        /// Other files to search for data, such as renamed copies.
        extra: Vec<PathBuf>,
    },
    /// Repair the files protected by a PAR2 set.
    ///
    /// Damaged files are kept as `name.1` (or the next free number). Renamed or
    /// swapped files are moved back into place. Exit code: 0 repaired or nothing to
    /// repair, 2 repair not possible, 3 invalid arguments, 4 critical packets
    /// missing, 5 repair failed, 6 I/O error.
    Repair {
        /// Directory the stored file names are relative to (default: the directory of
        /// the .par2 file).
        #[arg(short = 'B', long = "base-path")]
        base_path: Option<PathBuf>,
        /// Threads (default: one per logical CPU to verify, one per physical core
        /// to compute).
        #[arg(short = 't', long)]
        threads: Option<usize>,
        /// Print only the conclusion.
        #[arg(short = 'q', long)]
        quiet: bool,
        /// The .par2 file. Its recovery volumes (`.volXX+YY.par2`) are loaded too.
        file: PathBuf,
        /// Other files to search for data, such as renamed copies. A whole copy of
        /// a file of the set is moved into place.
        extra: Vec<PathBuf>,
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
            slice_size,
            slice_count,
            redundancy,
            recovery_count,
            recovery_files,
            uniform,
            threads,
            base_path,
            output,
            files,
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
                scheme: if uniform || recovery_files.is_some() {
                    VolumeScheme::Uniform(recovery_files)
                } else {
                    VolumeScheme::Variable
                },
                base_path,
                creator: None,
                threads,
            };
            create(output, &files, &options)
        }
        Command::Verify {
            base_path,
            threads,
            quiet,
            file,
            extra,
        } => verify(file, extra, base_path, threads, quiet),
        Command::Repair {
            base_path,
            threads,
            quiet,
            file,
            extra,
        } => repair(file, extra, base_path, threads, quiet),
        Command::Inspect {
            file,
            extra,
            no_volumes,
        } => inspect(file, extra, no_volumes),
    }
}

fn create(mut output: PathBuf, files: &[PathBuf], options: &CreateOptions) -> ExitCode {
    let has_ext = output
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("par2"));
    if !has_ext {
        let mut name = output.into_os_string();
        name.push(".par2");
        output = PathBuf::from(name);
    }
    match create_set(&output, files, options) {
        Ok(report) => {
            for path in &report.skipped_empty {
                eprintln!("warning: skipping empty file {}", path.display());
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
            ExitCode::SUCCESS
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

/// Loads the set and verifies its files, printing the verification unless `quiet`.
/// Returns the exit code to stop with when there is nothing more to do.
fn load_and_verify(
    file: &Path,
    extra: Vec<PathBuf>,
    base_path: Option<PathBuf>,
    threads: Option<usize>,
    quiet: bool,
) -> Result<(LoadResult, VerifyReport), ExitCode> {
    let loaded = collect_paths(file.to_path_buf(), Vec::new(), false).and_then(|p| load_files(&p));
    let result = match loaded {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return Err(ExitCode::from(exit::INVALID_ARGUMENTS));
        }
    };
    let Some(set) = result.primary_set() else {
        eprintln!("error: no PAR2 packets found");
        return Err(ExitCode::from(exit::INSUFFICIENT_CRITICAL_DATA));
    };
    let base_dir = base_path.unwrap_or_else(|| {
        file.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), PathBuf::from)
    });
    let options = VerifyOptions {
        base_dir,
        extra_files: extra,
        threads,
    };
    let report = match verify_set(set, &options) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return Err(ExitCode::from(exit::INSUFFICIENT_CRITICAL_DATA));
        }
    };
    if !quiet {
        println!(
            "Loaded {} file(s), {} damaged packet(s) skipped.",
            result.sources.len(),
            result.issues.len()
        );
        print_verify(&report);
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

fn verify(
    file: PathBuf,
    extra: Vec<PathBuf>,
    base_path: Option<PathBuf>,
    threads: Option<usize>,
    quiet: bool,
) -> ExitCode {
    let (_, report) = match load_and_verify(&file, extra, base_path, threads, quiet) {
        Ok(r) => r,
        Err(code) => return code,
    };
    let outcome = report.outcome();
    print_conclusion(&report, outcome);
    ExitCode::from(outcome_code(outcome))
}

fn repair(
    file: PathBuf,
    extra: Vec<PathBuf>,
    base_path: Option<PathBuf>,
    threads: Option<usize>,
    quiet: bool,
) -> ExitCode {
    let (result, report) = match load_and_verify(&file, extra, base_path, threads, quiet) {
        Ok(r) => r,
        Err(code) => return code,
    };
    let outcome = report.outcome();
    print_conclusion(&report, outcome);
    if outcome != Outcome::RepairPossible {
        return ExitCode::from(outcome_code(outcome));
    }
    let Some(set) = result.primary_set() else {
        return ExitCode::from(exit::INSUFFICIENT_CRITICAL_DATA);
    };
    let started = std::time::Instant::now();
    match repair_set(&result, set, &report, &RepairOptions { threads }) {
        Ok(done) => {
            if !quiet {
                if done.slices_recomputed > 0 {
                    println!(
                        "Recomputed {} slice(s) from {} recovery slice(s) in {:.2} s.",
                        done.slices_recomputed,
                        done.recovery_slices_used.len(),
                        started.elapsed().as_secs_f64()
                    );
                }
                for f in &done.files {
                    let action = match &f.action {
                        RepairAction::Rebuilt => "rebuilt".to_owned(),
                        RepairAction::Renamed { from } => {
                            format!("renamed from \"{}\"", from.display())
                        }
                    };
                    let backup = f.backup.as_ref().map_or_else(String::new, |b| {
                        format!(", damaged file kept as \"{}\"", b.display())
                    });
                    println!("  {:<40} {action}{backup}", format!("\"{}\"", f.name));
                }
            }
            println!("Repair complete.");
            ExitCode::SUCCESS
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
    let loaded = collect_paths(file, extra, no_volumes).and_then(|paths| load_files(&paths));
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
