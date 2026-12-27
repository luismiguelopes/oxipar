//! # oxipar-core
//!
//! A pure-Rust implementation of the PAR2 (Parity Volume Set 2.0) format: it parses
//! recovery sets, creates them (the index file and the recovery volumes), verifies
//! the protected files and repairs them. For the same files and options, the sets
//! it writes are byte-identical to par2cmdline's, except for the Creator packet.
//!
//! ```no_run
//! use std::path::{Path, PathBuf};
//! use oxipar_core::{
//!     CreateOptions, Job, Outcome, Redundancy, RepairOptions, VerifyOptions, create_set,
//!     load_with_volumes, repair_set, verify_set,
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // Create archive.par2 and its recovery volumes, with 10% redundancy.
//! let options = CreateOptions {
//!     redundancy: Redundancy::Percent(10),
//!     ..CreateOptions::default()
//! };
//! let job = Job::new(); // to follow or cancel the work from another thread
//! create_set(Path::new("archive.par2"), &[PathBuf::from("data.bin")], &options, &job)?;
//!
//! // Later: load the set, verify the files, and repair them if needed.
//! let loaded = load_with_volumes("archive.par2", &job)?;
//! for issue in &loaded.issues {
//!     eprintln!("{} @ {}: {}", loaded.source_name(issue.source), issue.offset, issue.kind);
//! }
//! let set = loaded.primary_set().ok_or("no recovery set found")?;
//! let options = VerifyOptions { base_dir: ".".into(), ..VerifyOptions::default() };
//! let report = verify_set(set, &options, &job)?;
//! if report.outcome() == Outcome::RepairPossible {
//!     repair_set(&loaded, set, &report, &RepairOptions::default(), &job)?;
//! }
//! # Ok(())
//! # }
//! ```
//!
//! ## Overview
//!
//! - Loading: [`load_with_volumes`] reads a `.par2` file and its recovery volumes
//!   into a [`LoadResult`] of [`RecoverySet`]s. The parser is designed for damaged
//!   input: packets are located by their magic wherever they are, every packet's
//!   MD5 is checked, and damaged packets are reported and skipped without stopping
//!   the scan. Recovery slice data is never loaded into memory, only its location.
//! - Creation: [`create_set`], with [`CreateOptions`].
//! - Verification: [`verify_set`] searches the files, and any extra files, for
//!   slices at any offset and returns a [`VerifyReport`].
//! - Repair: [`repair_set`] rebuilds damaged and missing files from that report.
//! - Progress and cancellation: every operation takes a [`Job`], which another thread
//!   can use to follow it or stop it. Use `&Job::new()` when neither is needed.
//! - Building blocks: the packet format ([`packet`], [`body`], [`scanner`]). The
//!   Reed-Solomon encoder and the hashing are internal.
//!
//! ## Features
//!
//! - `simd` (default): on x86-64, an AVX2 build of the encoder kernel is chosen at
//!   run time; on Apple silicon, a NEON kernel is used. This is the only `unsafe` code of the crate. Without the feature,
//!   the crate is built with `forbid(unsafe_code)`.

// `unsafe` is forbidden, except in the `simd` module when the `simd` feature is on.
#![cfg_attr(not(feature = "simd"), forbid(unsafe_code))]
#![cfg_attr(feature = "simd", deny(unsafe_code))]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![warn(missing_docs)]

pub mod body;
pub mod cpus;
mod crc;
pub mod create;
mod encoder;
mod error;
mod gf16;
pub mod hash;
mod hashing;
pub mod job;
// Built on other aarch64 systems only to test it there.
#[cfg(all(
    feature = "simd",
    target_arch = "aarch64",
    any(test, target_os = "macos")
))]
mod neon;
pub mod packet;
mod recovery;
pub mod repair;
pub mod scanner;
mod set;
#[cfg(feature = "simd")]
mod simd;
pub mod verify;
mod volume;

pub use body::{
    CreatorPacket, FileDescPacket, IfscPacket, MainPacket, MalformedPacket, SliceChecksum,
    UnicodeNamePacket,
};
pub use create::{
    CreateError, CreateOptions, CreateReport, IndexSet, InputFiles, Redundancy, Slicing,
    collect_inputs, create_set,
};
pub use error::Error;
pub use hash::{FileId, Md5Hash, RecoverySetId};
pub use job::{Job, Progress, Stage, Unit};
pub use packet::{PacketHeader, PacketType};
pub use recovery::{PlanError, VolumePlan, VolumeScheme};
pub use repair::{
    RepairAction, RepairError, RepairOptions, RepairReport, RepairedFile, repair_set,
};
pub use scanner::{PacketDefect, PacketScanner, RecoverySliceRef, ScanEvent};
pub use set::{
    FileEntry, IssueKind, LoadResult, PacketIssue, RecoverySet, RecoverySliceLocation, SetLoader,
    SourceId, SourceInfo, UnknownPacket, load_files, load_with_volumes,
};
pub use verify::{
    ExtraReport, FileReport, FileStatus, Outcome, SliceLocation, VerifyError, VerifyOptions,
    VerifyReport, verify_set,
};
pub use volume::{discover_volumes, on_disk_path, split_par2_name};
