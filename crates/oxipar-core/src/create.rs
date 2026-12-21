//! Creation of a recovery set: the critical packets (Main, File Description, IFSC,
//! Creator), the index `.par2` file and the recovery volumes.
//!
//! The packet layout and order follow par2cmdline. For the same input files and slice
//! size, the Main, File Description and IFSC packets are byte-identical to the ones
//! par2cmdline writes.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::body::SliceChecksum;
use crate::body::{CreatorPacket, FileDescPacket, IfscPacket, MainPacket, UnicodeNamePacket};
use crate::encoder::RecoveryEncoder;
use crate::hash::{FileId, Md5Hash, RecoverySetId, md5};
use crate::hashing::{FileHashes, MD5_16K_LEN, SliceHasherPool, WholeFileHasher};
use crate::packet::{PacketType, encode_packet};
use crate::recovery::{
    PlanError, VolumePlan, VolumeScheme, plan_volumes, slices_for_percent, volume_file_names,
    write_volume,
};
use crate::volume::split_par2_name;

/// Maximum number of input slices in a recovery set (16-bit Reed-Solomon, as
/// restricted by the spec's choice of constants).
pub const MAX_SLICES: u64 = 32768;

/// Default target number of input slices, the same default par2cmdline uses.
pub const DEFAULT_SLICE_COUNT: u64 = 2000;

/// Errors specific to creating a recovery set.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CreateError {
    /// No input files were given, or all of them were empty.
    #[error("no non-empty input files")]
    NoFiles,
    /// The slice size is zero or not a multiple of 4.
    #[error("slice size {0} is not a positive multiple of 4")]
    InvalidSliceSize(u64),
    /// The input needs more slices than PAR2 allows.
    #[error("{slices} input slices exceed the PAR2 limit of 32768; use a larger slice size")]
    TooManySlices {
        /// The number of slices the input needs.
        slices: u64,
    },
    /// The requested slice count is lower than the number of files (each file needs
    /// at least one slice).
    #[error("a slice count of {count} is too low for {files} files")]
    SliceCountTooLow {
        /// The requested slice count.
        count: u64,
        /// The number of non-empty files.
        files: usize,
    },
    /// A file name cannot be stored in a PAR2 set.
    #[error("invalid file name {name:?}: {reason}")]
    InvalidName {
        /// The offending name or path.
        name: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// Two input files map to the same name in the set.
    #[error("file name {0:?} appears more than once")]
    DuplicateName(String),
    /// The hashes given for a file do not match the slice size.
    #[error("hashes of {0:?} were computed with a different slice size")]
    SliceMismatch(String),
    /// An empty file was passed to [`IndexSet::new`]. Empty files carry no data,
    /// and par2cmdline leaves them out of the set, so they must be filtered first.
    #[error("{0:?} is empty; empty files cannot be part of a recovery set")]
    EmptyFile(String),
    /// An output file already exists.
    #[error("{0} already exists")]
    OutputExists(PathBuf),
    /// An input file changed while it was being read.
    #[error("{0} changed while it was being read")]
    InputChanged(PathBuf),
    /// The recovery slices cannot be laid out as requested.
    #[error(transparent)]
    Plan(#[from] PlanError),
    /// An I/O error.
    #[error(transparent)]
    Io(#[from] crate::Error),
}

/// The default Creator text.
pub fn default_creator() -> String {
    format!("Created by oxipar version {}.", env!("CARGO_PKG_VERSION"))
}

/// Checks a PAR2 file name: relative, `/`-separated, without `.`, `..` or empty
/// components, and without NUL bytes.
pub fn validate_name(name: &str) -> Result<(), CreateError> {
    check_name(name).map_err(|reason| CreateError::InvalidName {
        name: name.to_owned(),
        reason,
    })
}

/// The rules behind [`validate_name`], shared with verification and repair: a stored
/// name must be a relative path that cannot leave the base directory.
pub(crate) fn check_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("empty name");
    }
    if name.contains('\0') {
        return Err("contains a NUL byte");
    }
    if name.starts_with('/') {
        return Err("absolute path");
    }
    if name.contains('\\') {
        return Err("contains a backslash; use '/' as the separator");
    }
    if name
        .split('/')
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err("empty, '.' or '..' path component");
    }
    Ok(())
}

/// Converts `path` to the name it gets in the set: relative to `base`, with `/` as
/// the separator. Both paths are made absolute first, without resolving symlinks.
pub fn name_relative_to(base: &Path, path: &Path) -> Result<String, CreateError> {
    let display = path.display().to_string();
    let invalid = |reason| CreateError::InvalidName {
        name: display.clone(),
        reason,
    };
    let abs = |p: &Path| std::path::absolute(p).map_err(|e| crate::Error::io(&display, e));
    let base = normalize(&abs(base)?);
    let full = normalize(&abs(path)?);
    let rel = full
        .strip_prefix(&base)
        .map_err(|_| invalid("not inside the base path"))?;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                parts.push(part.to_str().ok_or_else(|| invalid("not valid UTF-8"))?)
            }
            _ => return Err(invalid("unsupported path component")),
        }
    }
    let name = parts.join("/");
    validate_name(&name)?;
    Ok(name)
}

/// Removes `.` components and resolves `..` lexically.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Number of slices a file of `length` bytes occupies.
pub fn slices_for(length: u64, slice_size: u64) -> u64 {
    length.div_ceil(slice_size.max(1))
}

/// par2cmdline's slice size when neither `-s` nor `-b` is given: the total input
/// size divided by [`DEFAULT_SLICE_COUNT`], rounded up to a multiple of 4.
///
/// The per-file rounding can push the slice count slightly past 2000, which
/// par2cmdline accepts. Matched par2cmdline 2.0.0 on 150 random input sets.
pub fn default_slice_size(lengths: &[u64]) -> Result<u64, CreateError> {
    let total: u64 = lengths.iter().sum();
    if total == 0 {
        return Err(CreateError::NoFiles);
    }
    Ok(total.div_ceil(DEFAULT_SLICE_COUNT).div_ceil(4) * 4)
}

/// Picks the smallest slice size (a multiple of 4) for which the files need at most
/// `target` slices in total. This is what par2cmdline does for an explicit `-b`.
///
/// Matched par2cmdline 2.0.0 on 270 random input sets.
pub fn choose_slice_size(lengths: &[u64], target: u64) -> Result<u64, CreateError> {
    let files = lengths.iter().filter(|&&l| l > 0).count();
    if files == 0 {
        return Err(CreateError::NoFiles);
    }
    let target = target.min(MAX_SLICES);
    if target < files as u64 {
        return Err(CreateError::SliceCountTooLow {
            count: target,
            files,
        });
    }
    let total = |size: u64| -> u64 { lengths.iter().map(|&l| slices_for(l, size)).sum() };
    // With a slice as large as the largest file, every file takes one slice.
    let max_len = lengths.iter().copied().max().unwrap_or(0);
    let (mut lo, mut hi) = (1u64, max_len.div_ceil(4).max(1));
    // Binary search over multiples of 4: the slice count only falls as the size grows.
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if total(mid * 4) <= target {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(lo * 4)
}

/// One file of a set being created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFile {
    /// Name in the set (`/`-separated, relative).
    pub name: String,
    /// The file's hashes, computed with the set's slice size.
    pub hashes: FileHashes,
}

/// The critical packets of a new recovery set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSet {
    /// The Recovery Set ID: MD5 of the Main packet body.
    pub set_id: RecoverySetId,
    /// The Main packet.
    pub main: MainPacket,
    /// File Description and IFSC packets, in Main order.
    pub files: Vec<(FileDescPacket, IfscPacket)>,
    /// Unicode Filename packets for the files whose names are not pure ASCII, in
    /// the order the files were given.
    pub unicode_names: Vec<UnicodeNamePacket>,
    /// The Creator packet.
    pub creator: CreatorPacket,
}

impl IndexSet {
    /// Builds the packets for `files`, all in the recovery set.
    ///
    /// The order of `files` only affects the order of the Unicode Filename packets.
    /// par2cmdline writes them in the order its file-hashing threads finish, which
    /// matches the command-line order when it runs with `-T1`.
    pub fn new(slice_size: u64, files: Vec<NewFile>, creator: &str) -> Result<Self, CreateError> {
        if slice_size == 0 || !slice_size.is_multiple_of(4) {
            return Err(CreateError::InvalidSliceSize(slice_size));
        }
        if files.is_empty() {
            return Err(CreateError::NoFiles);
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut total_slices = 0u64;
        let mut entries = Vec::with_capacity(files.len());
        let mut unicode_names = Vec::new();
        for file in files {
            validate_name(&file.name)?;
            if !seen.insert(file.name.clone()) {
                return Err(CreateError::DuplicateName(file.name));
            }
            let h = file.hashes;
            if h.length == 0 {
                return Err(CreateError::EmptyFile(file.name));
            }
            if h.slices.len() as u64 != slices_for(h.length, slice_size) {
                return Err(CreateError::SliceMismatch(file.name));
            }
            total_slices += h.slices.len() as u64;
            let mut desc = FileDescPacket {
                file_id: FileId::default(),
                md5: h.md5,
                md5_16k: h.md5_16k,
                length: h.length,
                name: file.name.into_bytes(),
            };
            desc.file_id = desc.compute_file_id();
            if let Ok(name) = std::str::from_utf8(&desc.name) {
                if !name.is_ascii() {
                    unicode_names.push(UnicodeNamePacket::new(desc.file_id, name));
                }
            }
            let ifsc = IfscPacket {
                file_id: desc.file_id,
                checksums: h.slices,
            };
            entries.push((desc, ifsc));
        }
        if total_slices > MAX_SLICES {
            return Err(CreateError::TooManySlices {
                slices: total_slices,
            });
        }
        // par2cmdline orders the files by file ID as a 128-bit little-endian number.
        entries.sort_by(|a, b| a.0.file_id.cmp_numeric(&b.0.file_id));
        let main = MainPacket {
            slice_size,
            recovery_file_ids: entries.iter().map(|(d, _)| d.file_id).collect(),
            non_recovery_file_ids: Vec::new(),
        };
        Ok(Self {
            set_id: RecoverySetId(md5(&main.to_body()).0),
            main,
            files: entries,
            unicode_names,
            creator: CreatorPacket {
                text: creator.as_bytes().to_vec(),
            },
        })
    }

    /// Total number of input slices.
    pub fn slice_count(&self) -> u64 {
        self.files
            .iter()
            .map(|(_, i)| i.checksums.len() as u64)
            .sum()
    }

    /// The encoded packets, in par2cmdline's order: Main, every File Description,
    /// every IFSC, every Unicode Filename, then Creator.
    pub fn packets(&self) -> Vec<Vec<u8>> {
        let id = self.set_id;
        let mut out = Vec::with_capacity(2 + 2 * self.files.len());
        out.push(encode_packet(id, PacketType::Main, &self.main.to_body()));
        for (desc, _) in &self.files {
            out.push(encode_packet(id, PacketType::FileDesc, &desc.to_body()));
        }
        for (_, ifsc) in &self.files {
            out.push(encode_packet(id, PacketType::Ifsc, &ifsc.to_body()));
        }
        for name in &self.unicode_names {
            out.push(encode_packet(id, PacketType::UniFileN, &name.to_body()));
        }
        out.push(encode_packet(
            id,
            PacketType::Creator,
            &self.creator.to_body(),
        ));
        out
    }

    /// Writes the index file contents (the critical packets, no recovery data).
    pub fn write_index<W: Write>(&self, mut out: W) -> io::Result<()> {
        for packet in self.packets() {
            out.write_all(&packet)?;
        }
        out.flush()
    }
}

/// Options for [`create_set`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateOptions {
    /// How the slice size is chosen.
    pub slicing: Slicing,
    /// How many recovery slices to create.
    pub redundancy: Redundancy,
    /// How recovery slices are spread over volume files.
    pub scheme: VolumeScheme,
    /// Directory the stored names are relative to. Defaults to the output file's
    /// directory.
    pub base_path: Option<PathBuf>,
    /// Creator text. Defaults to [`default_creator`].
    pub creator: Option<String>,
    /// Threads for the recovery computation. Defaults to one per physical core.
    pub threads: Option<usize>,
}

/// How the slice size is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slicing {
    /// par2cmdline's default (no `-s` or `-b`): see [`default_slice_size`].
    Auto,
    /// A fixed slice size in bytes.
    Size(u64),
    /// The smallest slice size that keeps the slice count at or below this number.
    Count(u64),
}

/// How many recovery slices to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redundancy {
    /// A percentage of the number of input slices (rounded like par2cmdline).
    Percent(u32),
    /// An exact number of recovery slices. Zero writes only the index file.
    Count(u32),
}

impl Default for CreateOptions {
    fn default() -> Self {
        Self {
            slicing: Slicing::Auto,
            redundancy: Redundancy::Percent(5),
            scheme: VolumeScheme::Variable,
            base_path: None,
            creator: None,
            threads: None,
        }
    }
}

/// What [`create_set`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateReport {
    /// The critical packets that were written.
    pub set: IndexSet,
    /// The index file.
    pub index_path: PathBuf,
    /// The recovery volumes, with their exponent ranges.
    pub volumes: Vec<(PathBuf, VolumePlan)>,
    /// Empty input files that were left out of the set.
    pub skipped_empty: Vec<PathBuf>,
}

impl CreateReport {
    /// Total number of recovery slices written.
    pub fn recovery_slices(&self) -> u32 {
        self.volumes.iter().map(|(_, p)| p.count).sum()
    }
}

/// An input file, once its name, length and file ID are known.
struct Planned<'a> {
    /// Position on the command line.
    order: usize,
    path: &'a Path,
    name: String,
    length: u64,
    file_id: FileId,
}

/// Reads up to `buf.len()` bytes, stopping early only at end of file.
fn read_full<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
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

/// Creates a recovery set: the index file `output` and its recovery volumes
/// (`base.volXX+YY.par2`, next to `output`).
///
/// Each input file is read once in full (plus its first 16 KiB beforehand, to
/// order the files). Empty files are left out and listed in the report, as
/// par2cmdline does. No output file may exist yet; if anything fails, the files
/// written so far are removed.
pub fn create_set(
    output: &Path,
    inputs: &[PathBuf],
    options: &CreateOptions,
) -> Result<CreateReport, CreateError> {
    let io_err = |p: &Path, e| crate::Error::io(&p.display().to_string(), e);
    let base = match &options.base_path {
        Some(b) => b.clone(),
        None => match output.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        },
    };

    // 1. Names, lengths, and file IDs (which need only the first 16 KiB).
    let mut planned = Vec::new();
    let mut skipped_empty = Vec::new();
    for (order, path) in inputs.iter().enumerate() {
        let meta = fs::metadata(path).map_err(|e| io_err(path, e))?;
        if !meta.is_file() {
            return Err(CreateError::InvalidName {
                name: path.display().to_string(),
                reason: "not a regular file",
            });
        }
        let name = name_relative_to(&base, path)?;
        if meta.len() == 0 {
            skipped_empty.push(path.clone());
            continue;
        }
        let mut head = vec![0u8; MD5_16K_LEN as usize];
        let mut file = File::open(path).map_err(|e| io_err(path, e))?;
        let n = read_full(&mut file, &mut head).map_err(|e| io_err(path, e))?;
        let desc = FileDescPacket {
            file_id: FileId::default(),
            md5: Md5Hash::default(),
            md5_16k: md5(&head[..n]),
            length: meta.len(),
            name: name.clone().into_bytes(),
        };
        planned.push(Planned {
            order,
            path,
            name,
            length: meta.len(),
            file_id: desc.compute_file_id(),
        });
    }
    planned.sort_by(|a, b| a.file_id.cmp_numeric(&b.file_id));

    // 2. Slice size and recovery layout.
    let lengths: Vec<u64> = planned.iter().map(|p| p.length).collect();
    let slice_size = match options.slicing {
        Slicing::Size(size) => size,
        Slicing::Auto => default_slice_size(&lengths)?,
        Slicing::Count(count) => choose_slice_size(&lengths, count)?,
    };
    if slice_size == 0 || !slice_size.is_multiple_of(4) {
        return Err(CreateError::InvalidSliceSize(slice_size));
    }
    let input_slices: u64 = lengths.iter().map(|&l| slices_for(l, slice_size)).sum();
    if input_slices > MAX_SLICES {
        return Err(CreateError::TooManySlices {
            slices: input_slices,
        });
    }
    let recovery_count = match options.redundancy {
        Redundancy::Percent(p) => slices_for_percent(input_slices, p),
        Redundancy::Count(c) => u64::from(c),
    };
    let recovery_count =
        u32::try_from(recovery_count).map_err(|_| PlanError::TooManySlices(u32::MAX))?;
    let plans = plan_volumes(recovery_count, options.scheme)?;
    let stem = output
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| split_par2_name(n).map(|(b, _)| b.to_owned()))
        .ok_or_else(|| CreateError::InvalidName {
            name: output.display().to_string(),
            reason: "output name must end in .par2",
        })?;
    let dir = output.parent().unwrap_or(Path::new(""));
    let volume_paths: Vec<PathBuf> = volume_file_names(&stem, &plans)
        .into_iter()
        .map(|n| dir.join(n))
        .collect();
    for path in std::iter::once(output).chain(volume_paths.iter().map(PathBuf::as_path)) {
        if path.exists() {
            return Err(CreateError::OutputExists(path.to_path_buf()));
        }
    }
    let slice_len =
        usize::try_from(slice_size).map_err(|_| CreateError::InvalidSliceSize(slice_size))?;

    // 3. One pass over every file, in Main order: hashes and recovery data.
    let threads = options
        .threads
        .unwrap_or_else(crate::cpus::default_threads)
        .max(1);
    let mut encoder = (recovery_count > 0).then(|| {
        RecoveryEncoder::with_threads(
            slice_len,
            input_slices as usize,
            (0..recovery_count).collect(),
            threads,
        )
    });
    // Slice checksums are computed on helper threads; the whole-file MD5, which is
    // sequential, stays on this thread.
    let hash_threads = threads.clamp(1, 4);
    let mut slice_hasher = SliceHasherPool::new(slice_size, hash_threads);
    let mut whole_files = Vec::with_capacity(planned.len());
    let mut next_slice = 0usize;
    let mut buf = vec![0u8; slice_len];
    for p in &planned {
        let file = File::open(p.path).map_err(|e| io_err(p.path, e))?;
        let mut reader = BufReader::with_capacity(slice_len.clamp(64 * 1024, 4 << 20), file);
        let mut whole = WholeFileHasher::new();
        let first_slice = next_slice;
        loop {
            let n = read_full(&mut reader, &mut buf).map_err(|e| io_err(p.path, e))?;
            if n == 0 {
                break;
            }
            whole.update(&buf[..n]);
            slice_hasher.submit(next_slice, buf[..n].to_vec());
            if let Some(enc) = encoder.as_mut() {
                enc.add_input_slice(next_slice, &buf[..n]);
            }
            next_slice += 1;
            if n < slice_len {
                break;
            }
        }
        let (length, md5, md5_16k) = whole.finish();
        if length != p.length {
            return Err(CreateError::InputChanged(p.path.to_path_buf()));
        }
        whole_files.push((p, length, md5, md5_16k, first_slice..next_slice));
    }
    let mut checksums = slice_hasher.finish();
    let mut files = Vec::with_capacity(planned.len());
    for (p, length, md5, md5_16k, range) in whole_files {
        let slices: Option<Vec<SliceChecksum>> = checksums
            .get_mut(range)
            .map(|sums| sums.iter_mut().map(Option::take).collect())
            .unwrap_or_default();
        let Some(slices) = slices else {
            // A slice never came back from the hashing threads.
            return Err(CreateError::InputChanged(p.path.to_path_buf()));
        };
        files.push((
            p.order,
            NewFile {
                name: p.name.clone(),
                hashes: FileHashes {
                    length,
                    md5,
                    md5_16k,
                    slices,
                },
            },
        ));
    }
    // Back to command-line order, which fixes the order of the Unicode names.
    files.sort_by_key(|(order, _)| *order);
    let files = files.into_iter().map(|(_, f)| f).collect();
    let creator = options.creator.clone().unwrap_or_else(default_creator);
    let set = IndexSet::new(slice_size, files, &creator)?;
    // The file IDs must not have changed between the two reads.
    if !set
        .main
        .recovery_file_ids
        .iter()
        .eq(planned.iter().map(|p| &p.file_id))
    {
        let path = planned
            .first()
            .map_or_else(PathBuf::new, |p| p.path.to_path_buf());
        return Err(CreateError::InputChanged(path));
    }
    let recovery = encoder.map(RecoveryEncoder::finish).unwrap_or_default();

    // 4. Write everything, removing partial output on failure.
    let mut written: Vec<PathBuf> = Vec::new();
    let result = write_outputs(&set, output, &volume_paths, &plans, &recovery, &mut written);
    if let Err(e) = result {
        for path in &written {
            let _ = fs::remove_file(path);
        }
        return Err(e);
    }
    Ok(CreateReport {
        set,
        index_path: output.to_path_buf(),
        volumes: volume_paths.into_iter().zip(plans).collect(),
        skipped_empty,
    })
}

/// Writes the index file and every volume, recording each file created.
fn write_outputs(
    set: &IndexSet,
    output: &Path,
    volume_paths: &[PathBuf],
    plans: &[VolumePlan],
    recovery: &[(u32, Vec<u8>)],
    written: &mut Vec<PathBuf>,
) -> Result<(), CreateError> {
    write_new_file(output, written, |w| set.write_index(w))?;
    for (path, plan) in volume_paths.iter().zip(plans) {
        let range = plan.first as usize..(plan.first + plan.count) as usize;
        let slices: Vec<(u32, &[u8])> = recovery
            .get(range)
            .unwrap_or_default()
            .iter()
            .map(|(e, data)| (*e, data.as_slice()))
            .collect();
        write_new_file(path, written, |w| write_volume(w, set, &slices))?;
    }
    Ok(())
}

/// Creates `path` (which must not exist), records it in `written`, and fills it.
fn write_new_file(
    path: &Path,
    written: &mut Vec<PathBuf>,
    fill: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> Result<(), CreateError> {
    let io_err = |e| crate::Error::io(&path.display().to_string(), e);
    let file = match File::create_new(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Err(CreateError::OutputExists(path.to_path_buf()));
        }
        Err(e) => return Err(io_err(e).into()),
    };
    written.push(path.to_path_buf());
    let mut writer = BufWriter::new(file);
    fill(&mut writer).map_err(io_err)?;
    writer.flush().map_err(io_err)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hashing::hash_reader;

    fn new_file(name: &str, data: &[u8], slice: u64) -> NewFile {
        NewFile {
            name: name.to_owned(),
            hashes: hash_reader(data, slice).unwrap(),
        }
    }

    #[test]
    fn names_are_validated() {
        for ok in ["a", "dir/a.txt", "a b/c", "...", ".hidden"] {
            assert!(validate_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "/abs", "a//b", "a/./b", "../x", "a/..", "a\\b", "a\0b", "a/",
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn relative_names() {
        let base = Path::new("/data/set");
        assert_eq!(
            name_relative_to(base, Path::new("/data/set/sub/x.bin")).unwrap(),
            "sub/x.bin"
        );
        assert_eq!(
            name_relative_to(base, Path::new("/data/set/./a/../b.txt")).unwrap(),
            "b.txt"
        );
        assert!(name_relative_to(base, Path::new("/data/other.txt")).is_err());
        assert!(name_relative_to(base, Path::new("/data/set")).is_err());
    }

    #[test]
    fn slice_size_choice() {
        assert_eq!(choose_slice_size(&[100], 2000).unwrap(), 4);
        assert_eq!(choose_slice_size(&[4000], 10).unwrap(), 400);
        assert_eq!(choose_slice_size(&[4001], 10).unwrap(), 404);
        // Each file needs at least one slice.
        assert_eq!(choose_slice_size(&[10, 10, 10], 3).unwrap(), 12);
        assert!(matches!(
            choose_slice_size(&[10, 10, 10], 2),
            Err(CreateError::SliceCountTooLow { .. })
        ));
        assert!(matches!(
            choose_slice_size(&[0, 0], 10),
            Err(CreateError::NoFiles)
        ));
        // The result always meets the target, and a size 4 bytes smaller does not.
        let lengths = [50_000, 16_090, 14, 1, 123_457];
        for target in [5, 6, 50, 999, 2000, 32768] {
            let s = choose_slice_size(&lengths, target).unwrap();
            let total = |s| lengths.iter().map(|&l| slices_for(l, s)).sum::<u64>();
            assert!(total(s) <= target);
            assert!(s == 4 || total(s - 4) > target, "target {target}");
        }
    }

    #[test]
    fn default_slice_size_matches_par2cmdline() {
        // Observed with par2cmdline 2.0.0 (no -s/-b): 156 bytes, 2002 slices.
        assert_eq!(
            default_slice_size(&[4096, 23057, 221_921, 40596, 22300]).unwrap(),
            156
        );
        assert_eq!(default_slice_size(&[1]).unwrap(), 4);
        assert_eq!(default_slice_size(&[8000]).unwrap(), 4);
        assert_eq!(default_slice_size(&[8001]).unwrap(), 8);
        assert!(matches!(default_slice_size(&[]), Err(CreateError::NoFiles)));
    }

    #[test]
    fn index_set_orders_files_and_derives_ids() {
        let set = IndexSet::new(
            8,
            vec![
                new_file("b.txt", b"hello world", 8),
                new_file("a.txt", b"x", 8),
            ],
            "test",
        )
        .unwrap();
        assert_eq!(set.files.len(), 2);
        assert_eq!(set.slice_count(), 3);
        let ids = &set.main.recovery_file_ids;
        assert!(ids[0].cmp_numeric(&ids[1]).is_lt());
        for ((desc, ifsc), id) in set.files.iter().zip(ids) {
            assert_eq!(desc.file_id, *id);
            assert_eq!(ifsc.file_id, *id);
            assert_eq!(desc.compute_file_id(), *id);
        }
        assert_eq!(set.set_id.0, md5(&set.main.to_body()).0);
        assert_eq!(set.packets().len(), 6);
    }

    #[test]
    fn index_set_rejects_bad_input() {
        let f = || new_file("a", b"data", 8);
        let big = vec![1u8; 4 * 32769];
        assert!(matches!(
            IndexSet::new(6, vec![f()], "t"),
            Err(CreateError::InvalidSliceSize(6))
        ));
        assert!(matches!(
            IndexSet::new(8, vec![], "t"),
            Err(CreateError::NoFiles)
        ));
        assert!(matches!(
            IndexSet::new(8, vec![f(), f()], "t"),
            Err(CreateError::DuplicateName(_))
        ));
        assert!(matches!(
            IndexSet::new(8, vec![new_file("e", b"", 8)], "t"),
            Err(CreateError::EmptyFile(_))
        ));
        assert!(matches!(
            // 20 bytes hashed with 8-byte slices (3), declared as 16-byte slices (2).
            IndexSet::new(16, vec![new_file("m", &[5; 20], 8)], "t"),
            Err(CreateError::SliceMismatch(_))
        ));
        assert!(matches!(
            IndexSet::new(4, vec![new_file("big", &big, 4)], "t"),
            Err(CreateError::TooManySlices { slices: 32769 })
        ));
    }

    #[test]
    fn written_index_parses_back() {
        let set = IndexSet::new(8, vec![new_file("a.txt", b"some data!", 8)], "me").unwrap();
        let mut bytes = Vec::new();
        set.write_index(&mut bytes).unwrap();
        let mut loader = crate::SetLoader::new();
        loader
            .add_reader("mem", std::io::Cursor::new(bytes))
            .unwrap();
        let result = loader.finish();
        assert!(result.issues.is_empty());
        let parsed = result.primary_set().unwrap();
        assert_eq!(parsed.id, set.set_id);
        assert_eq!(parsed.main.as_ref(), Some(&set.main));
        assert_eq!(parsed.creators[0].text, b"me");
        assert_eq!(parsed.id_matches_main(), Some(true));
    }
}
