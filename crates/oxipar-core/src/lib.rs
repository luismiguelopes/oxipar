//! # oxipar-core
//!
//! A pure-Rust implementation of the PAR2 (Parity Volume Set 2.0) format.
//!
//! It parses packets, aggregates them into recovery sets, creates new sets (the index
//! file and the recovery volumes), verifies the protected files and repairs them.
//!
//! ```no_run
//! # fn main() -> Result<(), oxipar_core::Error> {
//! let result = oxipar_core::load_with_volumes("archive.par2")?;
//! if let Some(set) = result.primary_set() {
//!     println!("set {} has {} recovery slices", set.id, set.recovery_slices.len());
//! }
//! for issue in &result.issues {
//!     eprintln!("{} @ {}: {}", result.source_name(issue.source), issue.offset, issue.kind);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! The parser is designed for damaged input. Packets are located by their magic
//! wherever they are, every packet's MD5 is checked, and damaged packets are
//! reported and skipped without stopping the scan. Recovery slice data is never
//! loaded into memory: only its location is recorded.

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
pub mod encoder;
mod error;
pub mod gf16;
pub mod hash;
pub mod hashing;
pub mod packet;
pub mod recovery;
pub mod repair;
pub mod scanner;
mod set;
#[cfg(feature = "simd")]
pub mod simd;
pub mod verify;
mod volume;

pub use body::{
    CreatorPacket, FileDescPacket, IfscPacket, MainPacket, MalformedPacket, SliceChecksum,
    UnicodeNamePacket,
};
pub use create::{
    CreateError, CreateOptions, CreateReport, IndexSet, InputFiles, NewFile, Redundancy, Slicing,
    collect_inputs, create_set,
};
pub use encoder::RecoveryEncoder;
pub use error::Error;
pub use hash::{FileId, Md5Hash, RecoverySetId};
pub use hashing::{FileHasher, FileHashes, hash_reader};
pub use packet::{PacketHeader, PacketType};
pub use recovery::{VolumePlan, VolumeScheme};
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
pub use volume::{discover_volumes, split_par2_name};
