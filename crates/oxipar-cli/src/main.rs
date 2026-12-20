//! `oxipar`: command-line PAR2 tool.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use oxipar_core::{IssueKind, LoadResult, PacketDefect, RecoverySet, discover_volumes, load_files};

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
        Command::Inspect {
            file,
            extra,
            no_volumes,
        } => inspect(file, extra, no_volumes),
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
                d.name_lossy(),
                d.length,
                d.md5
            );
        }
        None => println!("  <no description>  file ID {id}  [{label}]"),
    }
}
