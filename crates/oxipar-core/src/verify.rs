//! Verification of the protected files against a recovery set.
//!
//! Every file of the set that exists, and every extra file given by the user (for
//! example a renamed copy), is searched for slices of the set:
//!
//! 1. **Slice search.** A CRC-32 of a slice-sized window is rolled forward one byte
//!    at a time and looked up in a table of every slice's CRC. Hits are confirmed
//!    with MD5, and after a hit the window jumps a whole slice. An intact file is so
//!    checked slice by slice in place; slices that moved (bytes inserted or removed)
//!    or that belong to another file are found too.
//! 2. **Short last slices** (stored zero-padded) cannot be seen by the rolling
//!    window. One is looked for right after the slice before it, at its original
//!    offset, and at the end of every file.
//! 3. **Whole files.** A file is complete when it has the right size and every
//!    slice of it is in place. A file of the right size whose slices are unknown (no
//!    IFSC packet) is compared by whole-file MD5 instead.
//!
//! Files are cut into segments of about 32 MiB that threads search in
//! parallel, so one large file uses every core.
//!
//! The result tells, for every slice of the set, where an intact copy was found.
//! Repair uses that to decide which slices must be recomputed.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use md5::{Digest, Md5};

use crate::body::SliceChecksum;
use crate::crc::{RollingCrc, extend_with_zeros};
use crate::hash::{FileId, Md5Hash};
use crate::job::{self, Cancelled, Job, Meter, Share, Stage};
use crate::set::{FileEntry, RecoverySet};

/// Bytes read from a file at a time.
const READ_CHUNK: usize = 4 << 20;

/// How to verify a set.
#[derive(Debug, Clone, Default)]
pub struct VerifyOptions {
    /// Directory the stored file names are relative to (usually the directory of the
    /// `.par2` file).
    pub base_dir: PathBuf,
    /// Other files to search for slices, such as renamed or partial copies.
    pub extra_files: Vec<PathBuf>,
    /// Threads used to read and check files. Defaults to the number of logical CPUs.
    pub threads: Option<usize>,
    /// Also require the MD5 of the whole file for a file to be complete
    /// (par2cmdline's `--full-hash`). Slower: every file is hashed in full.
    pub full_hash: bool,
    /// Use extra files only when they are a whole copy of a file of the set, without
    /// searching them for slices (par2cmdline's `-O`, rename-only).
    pub whole_extras_only: bool,
}

/// Why a set cannot be verified at all.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum VerifyError {
    /// The Main packet was not found, so the set's files and slice size are unknown.
    #[error("the Main packet is missing: the set cannot be verified")]
    NoMainPacket,
    /// The Main packet gives a slice size that is zero or not a multiple of 4.
    #[error("invalid slice size {0} in the Main packet")]
    InvalidSliceSize(u64),
    /// The [`Job`] was cancelled.
    #[error("cancelled")]
    Cancelled,
}

impl From<Cancelled> for VerifyError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// The state of one file of the set.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileStatus {
    /// The file exists and its size and MD5 match.
    Complete,
    /// The file exists but differs from the original.
    Damaged,
    /// The file does not exist (or is not a regular file).
    Missing,
    /// The file could not be read.
    Unreadable(String),
    /// The stored name is not a safe relative path (for example it contains `..`),
    /// so the file was not looked for.
    UnsafeName(&'static str),
}

/// Verification result for one file of the set.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileReport {
    /// The file's ID.
    pub file_id: FileId,
    /// The stored name (the Unicode name when there is one).
    pub name: String,
    /// Where the file was looked for. `None` for unsafe names.
    pub path: Option<PathBuf>,
    /// Original length in bytes.
    pub length: u64,
    /// What was found.
    pub status: FileStatus,
    /// Whether the file belongs to the recovery set (recovery data covers it).
    pub in_recovery_set: bool,
    /// Whether slice checksums (an IFSC packet) were available for this file.
    pub has_slice_checksums: bool,
    /// Number of slices of this file.
    pub slice_count: u64,
    /// Number of this file's slices found inside this file, at any offset.
    pub slices_found_here: u64,
    /// When the whole content equals another file of the set (for example two files
    /// swapped), that file.
    pub matches: Option<FileId>,
}

/// Verification result for one extra file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExtraReport {
    /// The file.
    pub path: PathBuf,
    /// The file of the set whose whole content this file has, if any.
    pub matches: Option<FileId>,
    /// Number of slices of the set found in this file.
    pub slices_found: u64,
    /// Set when the file could not be read.
    pub error: Option<String>,
}

/// Where an intact copy of a slice was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SliceLocation {
    /// Index into [`VerifyReport::sources`].
    pub source: usize,
    /// Byte offset of the slice data in that file.
    pub offset: u64,
}

/// What verification concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Every file of the recovery set is complete.
    AllCorrect,
    /// Some files are damaged or missing, but enough data and recovery slices exist.
    RepairPossible,
    /// Too much is missing for the available recovery slices.
    RepairNotPossible,
    /// Critical packets (file descriptions) are missing, so repair is impossible.
    InsufficientCriticalData,
}

/// The result of [`verify_set`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct VerifyReport {
    /// Slice size of the set.
    pub slice_size: u64,
    /// Every file of the set: the recovery set in Main order, then the non-recovery
    /// files.
    pub files: Vec<FileReport>,
    /// The extra files, in the order given.
    pub extras: Vec<ExtraReport>,
    /// Files in which slices were found, referenced by [`SliceLocation::source`].
    pub sources: Vec<PathBuf>,
    /// For every input slice of the recovery set (global index in Main order), where
    /// an intact copy was found. Empty when file descriptions are missing.
    pub slices: Vec<Option<SliceLocation>>,
    /// Usable recovery slices (correct size) in the loaded packets.
    pub recovery_slices: u64,
    /// Files listed in the Main packet without a File Description packet.
    pub missing_descriptions: Vec<FileId>,
}

impl VerifyReport {
    /// Number of input slices of the recovery set.
    pub fn total_slices(&self) -> u64 {
        self.slices.len() as u64
    }

    /// Number of input slices for which an intact copy was found.
    pub fn available_slices(&self) -> u64 {
        self.slices.iter().filter(|s| s.is_some()).count() as u64
    }

    /// Number of input slices that have to be recomputed from recovery data.
    pub fn missing_slices(&self) -> u64 {
        self.total_slices() - self.available_slices()
    }

    /// The overall conclusion.
    pub fn outcome(&self) -> Outcome {
        if !self.missing_descriptions.is_empty() {
            return Outcome::InsufficientCriticalData;
        }
        let all_complete = self
            .files
            .iter()
            .filter(|f| f.in_recovery_set)
            .all(|f| f.status == FileStatus::Complete);
        if all_complete {
            Outcome::AllCorrect
        } else if self.missing_slices() <= self.recovery_slices {
            Outcome::RepairPossible
        } else {
            Outcome::RepairNotPossible
        }
    }
}

/// One slice of the recovery set.
#[derive(Debug, Clone)]
struct SliceInfo {
    /// Index of its file in the report's file list.
    file: usize,
    /// Bytes of real data (less than the slice size only for a last slice).
    data_len: u64,
    /// Checksums of the zero-padded slice, when the file's IFSC packet is known.
    sum: Option<SliceChecksum>,
}

/// One file of the set, as needed for scanning.
#[derive(Debug, Clone)]
struct Target {
    report: FileReport,
    md5: Md5Hash,
    /// Global index of the first slice, for recovery-set files with known layout.
    first_slice: Option<usize>,
}

/// A set of CRCs as a bitmap of 2^20 bits (128 KiB), indexed by the low bits of the
/// CRC. The rolling search checks it at every offset before the hash table: it
/// rejects almost every window with one memory read.
#[derive(Debug, Default)]
struct CrcFilter(Vec<u64>);

impl CrcFilter {
    const BITS: u32 = 20;

    fn new(crcs: impl IntoIterator<Item = u32>) -> Self {
        let mut bits = vec![0u64; (1 << Self::BITS) / 64];
        for crc in crcs {
            let i = (crc & ((1 << Self::BITS) - 1)) as usize;
            bits[i / 64] |= 1 << (i % 64);
        }
        Self(bits)
    }

    /// Whether `crc` may be in the set (false: it is not).
    fn may_contain(&self, crc: u32) -> bool {
        let i = (crc & ((1 << Self::BITS) - 1)) as usize;
        self.0.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0)
    }
}

/// Read-only tables shared by the scanning threads.
#[derive(Debug)]
struct Context {
    slice_len: usize,
    roller: RollingCrc,
    slices: Vec<SliceInfo>,
    /// CRC of full-size slices -> global slice indices.
    full: HashMap<u32, Vec<usize>>,
    /// The keys of `full`.
    full_filter: CrcFilter,
    /// (data length, CRC of the padded slice) -> global indices, for short slices.
    short: HashMap<(u64, u32), Vec<usize>>,
    /// The distinct data lengths of the short slices, ascending.
    short_lengths: Vec<u64>,
    /// `is_short_length[n]`: some short slice holds `n` bytes of data.
    is_short_length: Vec<bool>,
    /// First global slice of each file of the recovery set (None otherwise).
    first_slice: Vec<Option<usize>>,
    /// CRC -> global indices of the full-size slices still missing after the first
    /// pass, for the exhaustive second pass (empty during the first).
    wanted: HashMap<u32, Vec<usize>>,
    /// The keys of `wanted`.
    wanted_filter: CrcFilter,
}

impl Context {
    /// Whether `data` (shorter than a slice) zero-padded matches `sum`.
    fn padded_matches(&self, data: &[u8], sum: &SliceChecksum) -> bool {
        let pad = (self.slice_len - data.len()) as u64;
        if extend_with_zeros(crc32fast::hash(data), pad) != sum.crc32 {
            return false;
        }
        let mut hasher = Md5::new();
        hasher.update(data);
        let zeros = [0u8; 4096];
        let mut left = pad as usize;
        while left > 0 {
            let n = left.min(zeros.len());
            hasher.update(&zeros[..n]);
            left -= n;
        }
        Md5Hash(hasher.finalize().into()) == sum.md5
    }

    /// The short slice that follows slice `g` in its file, if there is one.
    fn short_after(&self, g: usize) -> Option<usize> {
        let next = g + 1;
        let (this, after) = (self.slices.get(g)?, self.slices.get(next)?);
        (after.file == this.file && after.data_len < self.slice_len as u64).then_some(next)
    }

    /// Short slices matching `data` exactly (data length and padded checksums).
    fn short_matches(&self, data: &[u8]) -> Vec<usize> {
        if data.is_empty() || data.len() >= self.slice_len {
            return Vec::new();
        }
        let pad = (self.slice_len - data.len()) as u64;
        let crc = extend_with_zeros(crc32fast::hash(data), pad);
        let Some(candidates) = self.short.get(&(data.len() as u64, crc)) else {
            return Vec::new();
        };
        candidates
            .iter()
            .copied()
            .filter(|&g| {
                self.slices[g]
                    .sum
                    .as_ref()
                    .is_some_and(|s| self.padded_matches(data, s))
            })
            .collect()
    }
}

/// Reads until `buf` is full or the end of the file; returns the bytes read.
pub(crate) fn read_full(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// MD5 and length of a whole file.
fn hash_file(path: &Path, share: &mut Share<'_>) -> io::Result<(u64, Md5Hash)> {
    let mut file = File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; READ_CHUNK];
    let mut length = 0u64;
    loop {
        let n = job::read_full(&mut file, &mut buf, share)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        length += n as u64;
    }
    Ok((length, Md5Hash(hasher.finalize().into())))
}

/// Reads `len` bytes at `offset`, or fewer at the end of the file.
fn read_at(file: &mut File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    let n = read_full(file, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// Searches part of a file for slices of the set at any offset: every window that
/// starts in `start..end`. Reads a little past `end` to complete the last windows.
///
/// The first pass (`exhaustive` false) looks for every slice and jumps one slice
/// ahead after a match, so an intact file is read slice by slice. In data that
/// repeats, those jumps can step over every place where some slice is. The second
/// pass (`exhaustive` true) looks only for the slices still missing
/// ([`Context::wanted`]), at every offset, without jumping.
fn scan_range(
    path: &Path,
    ctx: &Context,
    start: u64,
    end: u64,
    exhaustive: bool,
    share: &mut Share<'_>,
) -> io::Result<Vec<(usize, u64)>> {
    let (table, filter) = if exhaustive {
        (&ctx.wanted, &ctx.wanted_filter)
    } else {
        (&ctx.full, &ctx.full_filter)
    };
    // Exhaustive pass: slices found in this range are not checked again.
    let mut got: HashSet<usize> = HashSet::new();
    let l = ctx.slice_len;
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    // Enough bytes for a window, the short slice after it, and one byte to roll in.
    let wanted = 2 * l + 1;
    let stop = end.saturating_add(wanted as u64);
    let mut found = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut buf_start = start; // file offset of buf[0]
    let mut pos = 0usize; // window start in buf
    let mut eof = false;
    let mut register: Option<u32> = None;
    while buf_start + (pos as u64) < end {
        if !eof && buf.len() - pos < wanted {
            share.check()?;
            share.advance_to(buf_start + pos as u64 - start);
            if pos >= READ_CHUNK {
                buf.drain(..pos);
                buf_start += pos as u64;
                pos = 0;
            }
            let file_pos = buf_start + buf.len() as u64;
            let more = (READ_CHUNK.max(wanted) as u64).min(stop.saturating_sub(file_pos)) as usize;
            let old = buf.len();
            buf.resize(old + more, 0);
            let n = read_full(&mut file, &mut buf[old..])?;
            buf.truncate(old + n);
            eof = n < more || more == 0;
            continue;
        }
        if buf.len() - pos < l {
            break;
        }
        let window = &buf[pos..pos + l];
        let reg = register.unwrap_or_else(|| ctx.roller.register(crc32fast::hash(window)));
        let mut matched = Vec::new();
        let crc = ctx.roller.crc(reg);
        if let Some(candidates) = filter.may_contain(crc).then(|| table.get(&crc)).flatten() {
            if candidates.iter().any(|g| !got.contains(g)) {
                let digest = crate::hash::md5(window);
                matched.extend(candidates.iter().copied().filter(|&g| {
                    !got.contains(&g) && ctx.slices[g].sum.is_some_and(|s| s.md5 == digest)
                }));
            }
        }
        if exhaustive {
            let offset = buf_start + pos as u64;
            for &g in &matched {
                got.insert(g);
                found.push((g, offset));
            }
        } else if !matched.is_empty() {
            let offset = buf_start + pos as u64;
            for &g in &matched {
                found.push((g, offset));
                // The short last slice usually follows its predecessor.
                if let Some(short) = ctx.short_after(g) {
                    let len = ctx.slices[short].data_len as usize;
                    if let (Some(data), Some(sum)) =
                        (buf.get(pos + l..pos + l + len), &ctx.slices[short].sum)
                    {
                        if ctx.padded_matches(data, sum) {
                            found.push((short, offset + l as u64));
                        }
                    }
                }
            }
            pos += l;
            register = None;
            continue;
        }
        if pos + l < buf.len() {
            // Roll on in a tight loop while the filter rules out every window, up
            // to the end of the range, of the buffer, or (before the end of the
            // file) the point where the outer loop reads more.
            let end_pos = usize::try_from(end - buf_start).unwrap_or(usize::MAX);
            let mut r = ctx.roller.roll(reg, buf[pos], buf[pos + l]);
            pos += 1;
            while pos < end_pos
                && pos + l < buf.len()
                && (eof || buf.len() - pos >= wanted)
                && !filter.may_contain(ctx.roller.crc(r))
            {
                r = ctx.roller.roll(r, buf[pos], buf[pos + l]);
                pos += 1;
            }
            register = Some(r);
        } else if eof {
            break;
        } else {
            register = Some(reg);
        }
    }
    Ok(found)
}

/// Looks for short slices the rolling window cannot see: one ending the file (a
/// renamed, shifted or partly deleted file), and, for a file of the set (`own`), its
/// own short last slice at its original offset.
fn scan_ends(
    path: &Path,
    ctx: &Context,
    length: u64,
    own: Option<usize>,
) -> io::Result<Vec<(usize, u64)>> {
    let mut found = Vec::new();
    let mut file = File::open(path)?;
    // A zero-padded short slice of length n ending the file is the window of one
    // slice size that starts n bytes before the end of "file + zeros": roll a window
    // over the tail followed by zeros to get every suffix's CRC in one pass.
    let tail_len = ctx
        .short_lengths
        .last()
        .map_or(0, |&n| n.min(length) as usize);
    if tail_len > 0 {
        let l = ctx.slice_len;
        let mut stream = read_at(&mut file, length - tail_len as u64, tail_len)?;
        let tail_len = stream.len();
        stream.resize(tail_len + l, 0);
        let mut register = ctx.roller.register(crc32fast::hash(&stream[..l]));
        for k in 0..tail_len {
            if k > 0 {
                register = ctx.roller.roll(register, stream[k - 1], stream[k + l - 1]);
            }
            let n = (tail_len - k) as u64;
            if !ctx.is_short_length[n as usize] {
                continue;
            }
            let Some(candidates) = ctx.short.get(&(n, ctx.roller.crc(register))) else {
                continue;
            };
            let data = &stream[k..tail_len];
            for &g in candidates {
                if ctx.slices[g]
                    .sum
                    .as_ref()
                    .is_some_and(|s| ctx.padded_matches(data, s))
                {
                    found.push((g, length - n));
                }
            }
        }
    }
    let own_slices = own.and_then(|f| {
        let first = ctx.first_slice.get(f).copied().flatten()?;
        let last = (first..ctx.slices.len())
            .take_while(|&g| ctx.slices[g].file == f)
            .last()?;
        Some((first, last))
    });
    if let Some((first, g)) =
        own_slices.filter(|&(_, g)| ctx.slices[g].data_len < ctx.slice_len as u64)
    {
        let offset = (g - first) as u64 * ctx.slice_len as u64;
        let len = ctx.slices[g].data_len as usize;
        if offset + len as u64 <= length {
            let data = read_at(&mut file, offset, len)?;
            if ctx.short_matches(&data).contains(&g) {
                found.push((g, offset));
            }
        }
    }
    Ok(found)
}

/// The full-size slices of a file of the set to check at their original offsets.
#[derive(Debug)]
struct Recheck {
    input: usize,
    /// Global slice numbers and offsets.
    slices: Vec<(usize, u64)>,
}

/// Checks slices of a file of the set at their original offsets.
///
/// The rolling search jumps one slice ahead after every match. When data repeats
/// (a periodic pattern, runs of equal slices), a window that matches one slice at
/// the wrong offset can start a chain of such matches that steps over the real
/// slices, intact at their own offsets. This finds them again.
fn check_in_place(
    path: &Path,
    ctx: &Context,
    slices: &[(usize, u64)],
    share: &mut Share<'_>,
) -> io::Result<Vec<(usize, u64)>> {
    let mut found = Vec::new();
    let mut file = File::open(path)?;
    let mut data = vec![0u8; ctx.slice_len];
    for &(g, offset) in slices {
        let Some(sum) = ctx.slices[g].sum else {
            continue;
        };
        file.seek(SeekFrom::Start(offset))?;
        let n = job::read_full(&mut file, &mut data, share)?;
        let data = &data[..n];
        if crc32fast::hash(data) == sum.crc32 && crate::hash::md5(data) == sum.md5 {
            found.push((g, offset));
        }
    }
    Ok(found)
}

/// Checks that a stored name is a safe relative path, and turns it into a path
/// under `base`.
fn target_path(base: &Path, name: &str) -> Result<PathBuf, &'static str> {
    crate::create::check_name(name)?;
    let mut path = base.to_path_buf();
    for part in name.split('/') {
        // Each part must stay one plain component: on Windows, "C:x" would be a
        // drive prefix that replaces the base directory.
        let mut components = Path::new(part).components();
        let plain = matches!(components.next(), Some(std::path::Component::Normal(c)) if c == part)
            && components.next().is_none();
        if !plain {
            return Err("not a plain path component on this system");
        }
        if cfg!(windows) {
            windows_component_problem(part)?;
        }
        path.push(part);
    }
    Ok(path)
}

/// Why `part` cannot be a file or directory name on Windows, if it cannot: reserved
/// characters (a `:` would also open an alternate data stream), a trailing dot or
/// space, or a device name such as `CON` or `com1.txt`.
fn windows_component_problem(part: &str) -> Result<(), &'static str> {
    if part
        .chars()
        .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\'))
    {
        return Err("contains a character Windows does not allow");
    }
    if part.ends_with('.') || part.ends_with(' ') {
        return Err("ends with a dot or a space, which Windows does not allow");
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if device {
        return Err("is a reserved device name on Windows");
    }
    Ok(())
}

/// Builds the report entry and scanning info for one file.
fn make_target(
    base: &Path,
    file_id: FileId,
    entry: &FileEntry,
    slice_size: u64,
    in_recovery_set: bool,
) -> Option<Target> {
    let desc = entry.description.as_ref()?;
    let name = entry.display_name().unwrap_or_default();
    let slice_count = desc.length.div_ceil(slice_size);
    let has_slice_checksums = entry
        .checksums
        .as_ref()
        .is_some_and(|c| c.checksums.len() as u64 == slice_count);
    let (path, status) = match target_path(base, &name) {
        Ok(path) => (Some(path), FileStatus::Missing),
        Err(reason) => (None, FileStatus::UnsafeName(reason)),
    };
    Some(Target {
        report: FileReport {
            file_id,
            name,
            path,
            length: desc.length,
            status,
            in_recovery_set,
            has_slice_checksums,
            slice_count,
            slices_found_here: 0,
            matches: None,
        },
        md5: desc.md5,
        first_slice: None,
    })
}

/// A file to read: a file of the set that exists, or an extra file.
#[derive(Debug)]
struct Input {
    path: PathBuf,
    length: u64,
    /// The target index, when this is a file of the set.
    own: Option<usize>,
}

/// A unit of work for the reading threads.
#[derive(Debug, Clone, Copy)]
enum Work {
    /// The MD5 of a whole input.
    Md5 { input: usize },
    /// The slice search for windows starting in `start..end`. The last segment of
    /// an input also checks its ends.
    Scan {
        input: usize,
        start: u64,
        end: u64,
        last: bool,
    },
    /// The exhaustive search for the slices still missing, for windows starting
    /// in `start..end` (see [`scan_range`]).
    Rescan { input: usize, start: u64, end: u64 },
}

/// The result of one [`Work`].
#[derive(Debug)]
enum Done {
    Md5(Md5Hash),
    Found(Vec<(usize, u64)>),
}

fn run_work(
    work: Work,
    inputs: &[Input],
    ctx: &Context,
    share: &mut Share<'_>,
) -> io::Result<Done> {
    match work {
        Work::Md5 { input } => hash_file(&inputs[input].path, share).map(|(_, md5)| Done::Md5(md5)),
        Work::Scan {
            input,
            start,
            end,
            last,
        } => {
            let i = &inputs[input];
            let mut found = scan_range(&i.path, ctx, start, end, false, share)?;
            if last {
                found.extend(scan_ends(&i.path, ctx, i.length, i.own)?);
            }
            Ok(Done::Found(found))
        }
        Work::Rescan { input, start, end } => {
            scan_range(&inputs[input].path, ctx, start, end, true, share).map(Done::Found)
        }
    }
}

/// Adds the results of `work` to what is known of each input: slices found, MD5,
/// first error.
fn gather(
    work: &[Work],
    results: Vec<Option<io::Result<Done>>>,
    found: &mut [Vec<(usize, u64)>],
    md5s: &mut [Option<Md5Hash>],
    errors: &mut [Option<String>],
) {
    for (w, result) in work.iter().zip(results) {
        let input = match *w {
            Work::Md5 { input } | Work::Scan { input, .. } | Work::Rescan { input, .. } => input,
        };
        match result {
            Some(Ok(Done::Md5(md5))) => md5s[input] = Some(md5),
            Some(Ok(Done::Found(f))) => found[input].extend(f),
            Some(Err(e)) => {
                errors[input].get_or_insert(e.to_string());
            }
            None => {
                errors[input].get_or_insert("internal error: work not done".to_owned());
            }
        }
    }
}

/// Bytes that `work` goes through.
fn work_size(work: &Work, inputs: &[Input]) -> u64 {
    match *work {
        Work::Md5 { input } => inputs[input].length,
        Work::Scan { start, end, .. } | Work::Rescan { start, end, .. } => end - start,
    }
}

/// Runs `work` on `threads` threads as one stage of the job; the results are in the order of `work`.
fn run_all(
    work: &[Work],
    inputs: &[Input],
    ctx: &Context,
    threads: usize,
    (job, stage): (&Job, Stage),
) -> Result<Vec<Option<io::Result<Done>>>, Cancelled> {
    let meter = job.begin(stage, work.iter().map(|w| work_size(w, inputs)).sum())?;
    let results: Vec<Mutex<Option<io::Result<Done>>>> =
        (0..work.len()).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..threads.clamp(1, work.len().max(1)) {
            scope.spawn(|| {
                loop {
                    let job = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&w) = work.get(job) else { break };
                    if meter.check().is_err() {
                        break;
                    }
                    let mut share = meter.share(work_size(&w, inputs));
                    let done = run_work(w, inputs, ctx, &mut share);
                    if meter.check().is_ok() {
                        share.complete();
                    }
                    if let Ok(mut slot) = results[job].lock() {
                        *slot = Some(done);
                    }
                }
            });
        }
    });
    // Once cancelled, some results are missing or are errors: none can be used.
    meter.finish()?;
    Ok(results
        .into_iter()
        .map(|r| r.into_inner().ok().flatten())
        .collect())
}

/// Segments of a file scanned by one thread: a multiple of the slice size, so an
/// intact file is checked slice by slice in place.
const SEGMENT_BYTES: u64 = 32 << 20;

/// Upper bound on the reading buffers of all threads together.
const MEMORY_BUDGET: u64 = 1 << 30;

/// Verifies the files of `set`.
///
/// Never modifies anything. File-level problems (missing, damaged, unreadable) are
/// reported in the result; only an unusable Main packet is an error, or cancelling
/// `job`, which can be done at any time.
pub fn verify_set(
    set: &RecoverySet,
    options: &VerifyOptions,
    job: &Job,
) -> Result<VerifyReport, VerifyError> {
    verify_with_segments(set, options, SEGMENT_BYTES, job)
}

/// [`verify_set`] with a chosen segment size, so tests can cut files into many
/// segments.
fn verify_with_segments(
    set: &RecoverySet,
    options: &VerifyOptions,
    segment_bytes: u64,
    job: &Job,
) -> Result<VerifyReport, VerifyError> {
    let main = set.main.as_ref().ok_or(VerifyError::NoMainPacket)?;
    let slice_size = main.slice_size;
    if slice_size == 0 || !slice_size.is_multiple_of(4) || usize::try_from(slice_size).is_err() {
        return Err(VerifyError::InvalidSliceSize(slice_size));
    }
    let slice_len = slice_size as usize;

    // The files, recovery set first (Main order), and the global slice table.
    let mut targets: Vec<Target> = Vec::new();
    let mut missing_descriptions = Vec::new();
    let empty = FileEntry::default();
    for &id in &main.recovery_file_ids {
        match make_target(
            &options.base_dir,
            id,
            set.files.get(&id).unwrap_or(&empty),
            slice_size,
            true,
        ) {
            Some(t) => targets.push(t),
            None => missing_descriptions.push(id),
        }
    }
    for &id in &main.non_recovery_file_ids {
        if let Some(t) = make_target(
            &options.base_dir,
            id,
            set.files.get(&id).unwrap_or(&empty),
            slice_size,
            false,
        ) {
            targets.push(t);
        }
    }

    // Without every description, global slice numbers are unknown.
    let layout_known = missing_descriptions.is_empty();
    let mut slices: Vec<SliceInfo> = Vec::new();
    let mut first_slice = vec![None; targets.len()];
    if layout_known {
        for (index, target) in targets.iter_mut().enumerate() {
            if !target.report.in_recovery_set {
                continue;
            }
            target.first_slice = Some(slices.len());
            first_slice[index] = Some(slices.len());
            let checksums = set
                .files
                .get(&target.report.file_id)
                .and_then(|e| e.checksums.as_ref())
                .filter(|_| target.report.has_slice_checksums);
            for i in 0..target.report.slice_count {
                let data_len = (target.report.length - i * slice_size).min(slice_size);
                slices.push(SliceInfo {
                    file: index,
                    data_len,
                    sum: checksums.and_then(|c| c.checksums.get(i as usize).copied()),
                });
            }
        }
    }

    let mut full: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut short: HashMap<(u64, u32), Vec<usize>> = HashMap::new();
    for (g, s) in slices.iter().enumerate() {
        if let Some(sum) = s.sum {
            if s.data_len == slice_size {
                full.entry(sum.crc32).or_default().push(g);
            } else {
                short.entry((s.data_len, sum.crc32)).or_default().push(g);
            }
        }
    }
    let mut short_lengths: Vec<u64> = short.keys().map(|&(len, _)| len).collect();
    short_lengths.sort_unstable();
    short_lengths.dedup();
    let mut is_short_length = vec![false; slice_len];
    for &n in &short_lengths {
        is_short_length[n as usize] = true;
    }
    let mut ctx = Context {
        slice_len,
        roller: RollingCrc::new(slice_size),
        slices,
        full_filter: CrcFilter::new(full.keys().copied()),
        full,
        short,
        short_lengths,
        is_short_length,
        first_slice,
        wanted: HashMap::new(),
        wanted_filter: CrcFilter::default(),
    };
    // Files whose slices can all be checked one by one. The others are compared by
    // whole-file MD5.
    let by_slices: Vec<bool> = targets
        .iter()
        .map(|t| t.first_slice.is_some() && t.report.has_slice_checksums)
        .collect();

    // What exists.
    let mut statuses: Vec<FileStatus> = targets.iter().map(|t| t.report.status.clone()).collect();
    let mut inputs: Vec<Input> = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        let Some(path) = &target.report.path else {
            continue;
        };
        match std::fs::metadata(path) {
            Ok(m) if m.is_file() => inputs.push(Input {
                path: path.clone(),
                length: m.len(),
                own: Some(index),
            }),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => statuses[index] = FileStatus::Unreadable(e.to_string()),
        }
    }
    let mut extra_errors: Vec<Option<String>> = Vec::new();
    let mut extra_input: Vec<Option<usize>> = Vec::new();
    for path in &options.extra_files {
        match std::fs::metadata(path) {
            Ok(m) if m.is_file() => {
                extra_errors.push(None);
                extra_input.push(Some(inputs.len()));
                inputs.push(Input {
                    path: path.clone(),
                    length: m.len(),
                    own: None,
                });
            }
            Ok(_) => {
                extra_errors.push(Some("not a regular file".to_owned()));
                extra_input.push(None);
            }
            Err(e) => {
                extra_errors.push(Some(e.to_string()));
                extra_input.push(None);
            }
        }
    }

    // The work: whole-file MD5s only where a file without slice checksums has the
    // same length; slice searches in segments.
    let md5_lengths: HashSet<u64> = targets
        .iter()
        .zip(&by_slices)
        .filter(|&(_, &by)| !by)
        .map(|(t, _)| t.report.length)
        .collect();
    let target_lengths: HashSet<u64> = targets.iter().map(|t| t.report.length).collect();
    let mut work = Vec::new();
    for (input, i) in inputs.iter().enumerate() {
        let whole_extra = options.whole_extras_only && i.own.is_none();
        if md5_lengths.contains(&i.length)
            || (options.full_hash && i.own.is_some())
            || (whole_extra && target_lengths.contains(&i.length))
        {
            work.push(Work::Md5 { input });
        }
    }
    let searchable = !ctx.full.is_empty() || !ctx.short.is_empty();
    let segment = segment_bytes.div_ceil(slice_size).max(1) * slice_size;
    for (input, i) in inputs.iter().enumerate() {
        if !searchable || i.length == 0 || (options.whole_extras_only && i.own.is_none()) {
            continue;
        }
        let mut start = 0;
        while start < i.length {
            let end = start.saturating_add(segment).min(i.length);
            work.push(Work::Scan {
                input,
                start,
                end,
                last: end == i.length,
            });
            start = end;
        }
    }

    // Do it in parallel.
    let per_thread = 2 * (READ_CHUNK as u64 + 2 * slice_size + 1);
    // MD5 is a chain of dependent instructions, so two hardware threads per core
    // keep it busier: unlike the encoder, verification uses every logical CPU.
    let threads = options
        .threads
        .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from))
        .min((MEMORY_BUDGET / per_thread).max(1) as usize);

    // Gather per input: slices found (in file order), MD5, first error.
    let mut found: Vec<Vec<(usize, u64)>> = vec![Vec::new(); inputs.len()];
    let mut md5s: Vec<Option<Md5Hash>> = vec![None; inputs.len()];
    let mut errors: Vec<Option<String>> = vec![None; inputs.len()];
    let results = run_all(&work, &inputs, &ctx, threads, (job, Stage::Scanning))?;
    gather(&work, results, &mut found, &mut md5s, &mut errors);

    // Slices of a file of the set not found anywhere in it: also try them in place.
    let mut rechecks: Vec<Recheck> = Vec::new();
    for (i, input) in inputs.iter().enumerate() {
        let Some(t) = input.own else { continue };
        let Some(first) = targets[t].first_slice else {
            continue;
        };
        if errors[i].is_some() || !by_slices[t] {
            continue;
        }
        let seen: HashSet<usize> = found[i].iter().map(|&(g, _)| g).collect();
        let slices: Vec<(usize, u64)> = (0..targets[t].report.slice_count)
            .map(|k| (first + k as usize, k * slice_size))
            .filter(|&(g, offset)| {
                !seen.contains(&g)
                    && ctx.slices[g].data_len == slice_size
                    && offset + slice_size <= input.length
            })
            .collect();
        if !slices.is_empty() {
            rechecks.push(Recheck { input: i, slices });
        }
    }
    if !rechecks.is_empty() {
        let size = |r: &Recheck| r.slices.len() as u64 * slice_size;
        let meter: Meter<'_> = job.begin(Stage::Rechecking, rechecks.iter().map(size).sum())?;
        for r in &rechecks {
            let mut share = meter.share(size(r));
            let result = check_in_place(&inputs[r.input].path, &ctx, &r.slices, &mut share);
            meter.check()?;
            share.complete();
            match result {
                Ok(more) => found[r.input].extend(more),
                Err(e) => errors[r.input] = Some(e.to_string()),
            }
        }
        meter.finish()?;
    }

    // Second pass, when full-size slices are still missing: search the inputs that
    // are not intact again, at every offset, for those slices only.
    let seen: HashSet<usize> = found.iter().flatten().map(|&(g, _)| g).collect();
    for (g, s) in ctx.slices.iter().enumerate() {
        if let Some(sum) = s
            .sum
            .filter(|_| s.data_len == slice_size && !seen.contains(&g))
        {
            ctx.wanted.entry(sum.crc32).or_default().push(g);
        }
    }
    ctx.wanted_filter = CrcFilter::new(ctx.wanted.keys().copied());
    if !ctx.wanted.is_empty() {
        let mut rescan = Vec::new();
        for (input, i) in inputs.iter().enumerate() {
            let skipped = errors[input].is_some()
                || i.length < slice_size
                || (options.whole_extras_only && i.own.is_none());
            // A file of the set whose slices are all in place has nothing else.
            let intact = i.own.is_some_and(|t| {
                targets[t].first_slice.is_some_and(|first| {
                    if !by_slices[t] || i.length != targets[t].report.length {
                        return false;
                    }
                    let here: HashSet<(usize, u64)> = found[input].iter().copied().collect();
                    (0..targets[t].report.slice_count)
                        .all(|k| here.contains(&(first + k as usize, k * slice_size)))
                })
            });
            if skipped || intact {
                continue;
            }
            let mut start = 0;
            while start < i.length {
                let end = start.saturating_add(segment).min(i.length);
                rescan.push(Work::Rescan { input, start, end });
                start = end;
            }
        }
        if !rescan.is_empty() {
            let results = run_all(&rescan, &inputs, &ctx, threads, (job, Stage::Rescanning))?;
            gather(&rescan, results, &mut found, &mut md5s, &mut errors);
        }
    }

    let found_sets: Vec<HashSet<(usize, u64)>> =
        found.iter().map(|f| f.iter().copied().collect()).collect();
    // Whether input `i` holds the whole content of target `t`.
    let is_copy_of = |i: usize, t: usize| -> bool {
        let target = &targets[t];
        if inputs[i].length != target.report.length || errors[i].is_some() {
            return false;
        }
        if let Some(md5) = md5s[i] {
            return md5 == target.md5;
        }
        if by_slices[t] {
            let Some(first) = target.first_slice else {
                return false;
            };
            (0..target.report.slice_count)
                .all(|k| found_sets[i].contains(&(first + k as usize, k * slice_size)))
        } else {
            md5s[i] == Some(target.md5)
        }
    };

    // Merge, files of the set first (Main order), then extras: the first location
    // found for a slice wins.
    let mut by_length: HashMap<u64, Vec<usize>> = HashMap::new();
    for (t, target) in targets.iter().enumerate() {
        by_length.entry(target.report.length).or_default().push(t);
    }
    let mut located: Vec<Option<SliceLocation>> = vec![None; ctx.slices.len()];
    let mut sources: Vec<PathBuf> = Vec::new();
    let mut matches: Vec<Option<usize>> = vec![None; inputs.len()];
    let mut complete: Vec<bool> = vec![false; inputs.len()];
    for (i, input) in inputs.iter().enumerate() {
        complete[i] = input.own.is_some_and(|t| is_copy_of(i, t));
        if !complete[i] && input.length > 0 {
            matches[i] = by_length.get(&input.length).and_then(|ts| {
                ts.iter()
                    .copied()
                    .find(|&t| Some(t) != input.own && is_copy_of(i, t))
            });
        }
        let mut source = None;
        let mut locate = |g: usize, offset: u64, sources: &mut Vec<PathBuf>| {
            if located[g].is_none() {
                let s = *source.get_or_insert_with(|| {
                    sources.push(input.path.clone());
                    sources.len() - 1
                });
                located[g] = Some(SliceLocation { source: s, offset });
            }
        };
        for &(g, offset) in &found[i] {
            locate(g, offset, &mut sources);
        }
        // A whole copy supplies every slice, even without slice checksums.
        let whole = if complete[i] { input.own } else { matches[i] };
        if let Some(first) = whole.and_then(|t| targets[t].first_slice) {
            for k in 0..targets[whole.unwrap_or_default()].report.slice_count {
                locate(first + k as usize, k * slice_size, &mut sources);
            }
        }
    }

    let mut input_of: Vec<Option<usize>> = vec![None; targets.len()];
    for (i, input) in inputs.iter().enumerate() {
        if let Some(t) = input.own {
            input_of[t] = Some(i);
        }
    }
    let mut files = Vec::with_capacity(targets.len());
    for (index, target) in targets.iter().enumerate() {
        let mut report = target.report.clone();
        report.status = statuses[index].clone();
        if let Some(i) = input_of[index] {
            report.status = match &errors[i] {
                Some(e) => FileStatus::Unreadable(e.clone()),
                None if complete[i] => FileStatus::Complete,
                None => FileStatus::Damaged,
            };
            report.matches = matches[i].map(|t| targets[t].report.file_id);
            if let Some(first) = target.first_slice {
                let own = first..first + report.slice_count as usize;
                let mut mine: Vec<usize> = found[i]
                    .iter()
                    .map(|&(g, _)| g)
                    .filter(|g| own.contains(g))
                    .collect();
                mine.sort_unstable();
                mine.dedup();
                report.slices_found_here = mine.len() as u64;
                if complete[i] {
                    report.slices_found_here = report.slice_count;
                }
            }
        }
        files.push(report);
    }
    let extras = options
        .extra_files
        .iter()
        .zip(extra_errors)
        .zip(extra_input)
        .map(|((path, error), input)| {
            let (slices_found, matches, error) = match input {
                Some(i) => {
                    let mut distinct: Vec<usize> = found[i].iter().map(|&(g, _)| g).collect();
                    distinct.sort_unstable();
                    distinct.dedup();
                    (
                        distinct.len() as u64,
                        matches[i].map(|t| targets[t].report.file_id),
                        errors[i].clone(),
                    )
                }
                None => (0, None, error),
            };
            ExtraReport {
                path: path.clone(),
                matches,
                slices_found,
                error,
            }
        })
        .collect();

    let recovery_slices = set
        .recovery_slices
        .values()
        .filter(|loc| loc.slice.data_len == slice_size)
        .count() as u64;
    Ok(VerifyReport {
        slice_size,
        files,
        extras,
        sources,
        slices: if layout_known { located } else { Vec::new() },
        recovery_slices,
        missing_descriptions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_names_cannot_leave_the_base_directory() {
        let base = Path::new("base");
        assert_eq!(
            target_path(base, "dir/file.txt"),
            Ok(base.join("dir").join("file.txt"))
        );
        for bad in [
            "../x",
            "a/../../x",
            "/etc/passwd",
            "a\\b",
            "",
            "a//b",
            "./a",
        ] {
            assert!(target_path(base, bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn windows_names_are_checked() {
        for ok in ["a.txt", "notes", "cone.d", "COM0", "LPT", "x y", ".hidden"] {
            assert_eq!(windows_component_problem(ok), Ok(()), "{ok}");
        }
        for bad in [
            "C:evil", "a:stream", "a<b", "a?", "a*", "q\"", "trail.", "trail ", "CON", "nul.txt",
            "com1", "Lpt9.log", "tab\t",
        ] {
            assert!(windows_component_problem(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn padded_short_slices_match() {
        let data = b"hello world";
        let mut padded = data.to_vec();
        padded.resize(64, 0);
        let sum = SliceChecksum {
            md5: crate::hash::md5(&padded),
            crc32: crc32fast::hash(&padded),
        };
        let ctx = Context {
            slice_len: 64,
            roller: RollingCrc::new(64),
            slices: vec![SliceInfo {
                file: 0,
                data_len: data.len() as u64,
                sum: Some(sum),
            }],
            full: HashMap::new(),
            full_filter: CrcFilter::default(),
            short: HashMap::from([((data.len() as u64, sum.crc32), vec![0])]),
            short_lengths: vec![data.len() as u64],
            is_short_length: (0..64).map(|n| n == data.len()).collect(),
            first_slice: vec![Some(0)],
            wanted: HashMap::new(),
            wanted_filter: CrcFilter::default(),
        };
        assert!(ctx.padded_matches(data, &sum));
        assert_eq!(ctx.short_matches(data), vec![0]);
        assert!(ctx.short_matches(b"hello worle").is_empty());
        assert!(ctx.short_matches(b"hello worl").is_empty());
    }

    /// Cutting files into segments of one slice must find the same slices as reading
    /// each file in one piece.
    #[test]
    fn segments_do_not_change_the_result() {
        use crate::{CreateOptions, Redundancy, Slicing, create_set, load_with_volumes};
        let dir = std::env::temp_dir().join(format!("oxipar-segments-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut seed = 0x1234_5678_9ABC_DEF1u64;
        let mut bytes = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect()
        };
        let files = [
            ("a", bytes(40 * 256 + 77)),
            ("b", bytes(9 * 256)),
            ("c", bytes(100)),
        ];
        let paths: Vec<PathBuf> = files
            .iter()
            .map(|(name, data)| {
                let path = dir.join(name);
                std::fs::write(&path, data).unwrap();
                path
            })
            .collect();
        let options = CreateOptions {
            slicing: Slicing::Size(256),
            redundancy: Redundancy::Count(3),
            ..CreateOptions::default()
        };
        create_set(&dir.join("set.par2"), &paths, &options, &Job::new()).unwrap();
        // Shift a by one byte, cut a hole in it, and append b and c to it.
        let mut a = std::fs::read(&paths[0]).unwrap();
        a.insert(0, 0xAA);
        a.drain(3000..3100);
        a.extend_from_slice(&files[1].1);
        a.extend_from_slice(&files[2].1);
        std::fs::write(&paths[0], a).unwrap();
        std::fs::remove_file(&paths[1]).unwrap();

        let loaded = load_with_volumes(dir.join("set.par2"), &Job::new()).unwrap();
        let set = loaded.primary_set().unwrap();
        let options = VerifyOptions {
            base_dir: dir.clone(),
            ..VerifyOptions::default()
        };
        let whole = verify_with_segments(set, &options, u64::MAX / 2, &Job::new()).unwrap();
        for segment in [1, 256, 1000, 4096] {
            let cut = verify_with_segments(set, &options, segment, &Job::new()).unwrap();
            assert_eq!(cut.slices, whole.slices, "segment {segment}");
            assert_eq!(cut.files, whole.files, "segment {segment}");
        }
        // The hole spans the boundary of slices 11 and 12 of a; everything else is found.
        assert_eq!(whole.missing_slices(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
