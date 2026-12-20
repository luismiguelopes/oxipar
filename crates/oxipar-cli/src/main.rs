//! `oxipar`: command-line PAR2 tool.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use oxipar_core::{
    CreateOptions, IssueKind, LoadResult, PacketDefect, RecoverySet, Redundancy, Slicing,
    VolumeScheme, create_set, discover_volumes, load_files,
};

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
    let cli = Cli::parse();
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
            ExitCode::from(2)
        }
    }
}

fn inspect(file: PathBuf, extra: Vec<PathBuf>, no_volumes: bool) -> ExitCode {
    let loaded = collect_paths(file, extra, no_volumes).and_then(|paths| load_files(&paths));
    let result = match loaded {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    print_report(&result);
    if result.primary_set().is_some_and(|s| s.main.is_some()) {
        ExitCode::SUCCESS
    } else {
        eprintln!("error: no usable recovery set found (no valid Main packet)");
        ExitCode::from(1)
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
