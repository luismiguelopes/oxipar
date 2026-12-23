//! Aggregation of packets from one or more PAR2 files into recovery sets.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

use crate::body::{CreatorPacket, FileDescPacket, IfscPacket, MainPacket, UnicodeNamePacket};
use crate::error::Error;
use crate::hash::{FileId, RecoverySetId};
use crate::job::{CountingReader, Job, Share, Stage};
use crate::packet::PacketType;
use crate::scanner::{PacketBody, PacketDefect, PacketScanner, RecoverySliceRef, ScanEvent};

/// Index of a source in [`LoadResult::sources`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceId(pub usize);

/// Summary of one scanned source (usually one `.par2` file).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourceInfo {
    /// Display name given when the source was added (for files, the path).
    pub name: String,
    /// The file, when the source is one ([`SetLoader::add_file`], [`load_files`]).
    pub path: Option<PathBuf>,
    /// Total size of the source in bytes.
    pub len: u64,
    /// Number of valid packets found.
    pub valid_packets: usize,
    /// Number of rejected packet candidates.
    pub rejected_packets: usize,
    /// Bytes that belonged to no valid packet.
    pub skipped_bytes: u64,
}

/// A recovery slice and the source that holds its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoverySliceLocation {
    /// The source holding the data.
    pub source: SourceId,
    /// Location of the data inside the source.
    pub slice: RecoverySliceRef,
}

/// A packet that was found but not used.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PacketIssue {
    /// The source where the packet was found.
    pub source: SourceId,
    /// Absolute offset of the packet in the source.
    pub offset: u64,
    /// The type from the header, when known.
    pub packet_type: Option<PacketType>,
    /// What is wrong with it.
    pub kind: IssueKind,
}

/// The kind of a [`PacketIssue`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum IssueKind {
    /// The packet was damaged or malformed and was ignored.
    #[error("{0}")]
    Defect(PacketDefect),
    /// A valid packet whose contents conflict with an earlier valid packet with the
    /// same key (same type and file ID, or same exponent). The first one is kept.
    #[error("conflicts with an earlier packet; the earlier one is kept")]
    Conflict,
    /// A File Description packet whose stored file ID does not match its contents.
    #[error("file ID does not match the packet contents")]
    FileIdMismatch,
}

/// A packet of an unknown type, recorded but not interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnknownPacket {
    /// The source holding the packet.
    pub source: SourceId,
    /// Absolute offset of the packet.
    pub offset: u64,
    /// Total packet length.
    pub length: u64,
    /// The raw type field.
    pub packet_type: [u8; 16],
}

/// Everything known about one file of the set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileEntry {
    /// The File Description packet, if one was found.
    pub description: Option<FileDescPacket>,
    /// The slice checksums, if an IFSC packet was found.
    pub checksums: Option<IfscPacket>,
    /// The Unicode name, if a Unicode Filename packet was found.
    pub unicode_name: Option<UnicodeNamePacket>,
}

impl FileEntry {
    /// The best available name: the Unicode name if present, else the ASCII one.
    pub fn display_name(&self) -> Option<String> {
        match (&self.unicode_name, &self.description) {
            (Some(u), _) => Some(u.name_lossy()),
            (None, Some(d)) => Some(d.name_lossy().into_owned()),
            (None, None) => None,
        }
    }
}

/// All valid packets that share one Recovery Set ID.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoverySet {
    /// The Recovery Set ID.
    pub id: RecoverySetId,
    /// The Main packet, if one was found.
    pub main: Option<MainPacket>,
    /// Per-file packets, keyed by file ID.
    pub files: BTreeMap<FileId, FileEntry>,
    /// Recovery slices by exponent. The first copy found is kept.
    pub recovery_slices: BTreeMap<u32, RecoverySliceLocation>,
    /// Distinct Creator texts, in order of discovery.
    pub creators: Vec<CreatorPacket>,
    /// Packets of unknown type.
    pub unknown_packets: Vec<UnknownPacket>,
    /// Number of valid packets that were exact duplicates of packets already seen.
    pub duplicate_packets: usize,
}

impl RecoverySet {
    fn new(id: RecoverySetId) -> Self {
        Self {
            id,
            main: None,
            files: BTreeMap::new(),
            recovery_slices: BTreeMap::new(),
            creators: Vec::new(),
            unknown_packets: Vec::new(),
            duplicate_packets: 0,
        }
    }

    /// Slice size from the Main packet.
    pub fn slice_size(&self) -> Option<u64> {
        self.main.as_ref().map(|m| m.slice_size)
    }

    /// Whether the Recovery Set ID equals the MD5 of the Main packet body, as the
    /// spec requires. `None` if no Main packet was found.
    pub fn id_matches_main(&self) -> Option<bool> {
        self.main
            .as_ref()
            .map(|m| crate::hash::md5(&m.to_body()).0 == self.id.0)
    }

    /// Recovery slices whose data length differs from the slice size.
    pub fn mis_sized_recovery_slices(&self) -> impl Iterator<Item = &RecoverySliceLocation> {
        let size = self.slice_size();
        self.recovery_slices
            .values()
            .filter(move |loc| size.is_some_and(|s| s != loc.slice.data_len))
    }

    /// Adds one valid packet to the set, recording conflicts in `issues`.
    fn absorb(
        &mut self,
        source: SourceId,
        offset: u64,
        length: u64,
        body: PacketBody,
        issues: &mut Vec<PacketIssue>,
    ) {
        let mut issue = |packet_type, kind| {
            issues.push(PacketIssue {
                source,
                offset,
                packet_type: Some(packet_type),
                kind,
            });
        };
        match body {
            PacketBody::Main(main) => match &self.main {
                None => self.main = Some(main),
                Some(existing) if *existing == main => self.duplicate_packets += 1,
                Some(_) => issue(PacketType::Main, IssueKind::Conflict),
            },
            PacketBody::FileDesc(desc) => {
                if desc.compute_file_id() != desc.file_id {
                    issue(PacketType::FileDesc, IssueKind::FileIdMismatch);
                    return;
                }
                let entry = self.files.entry(desc.file_id).or_default();
                match &entry.description {
                    None => entry.description = Some(desc),
                    Some(existing) if *existing == desc => self.duplicate_packets += 1,
                    Some(_) => issue(PacketType::FileDesc, IssueKind::Conflict),
                }
            }
            PacketBody::Ifsc(ifsc) => {
                let entry = self.files.entry(ifsc.file_id).or_default();
                match &entry.checksums {
                    None => entry.checksums = Some(ifsc),
                    Some(existing) if *existing == ifsc => self.duplicate_packets += 1,
                    Some(_) => issue(PacketType::Ifsc, IssueKind::Conflict),
                }
            }
            PacketBody::UniFileN(name) => {
                let entry = self.files.entry(name.file_id).or_default();
                match &entry.unicode_name {
                    None => entry.unicode_name = Some(name),
                    Some(existing) if *existing == name => self.duplicate_packets += 1,
                    Some(_) => issue(PacketType::UniFileN, IssueKind::Conflict),
                }
            }
            PacketBody::RecvSlic(slice) => {
                // Two copies with the same exponent are interchangeable if intact, and
                // we cannot compare their data cheaply here. Keep the first one.
                match self.recovery_slices.entry(slice.exponent) {
                    Entry::Occupied(_) => self.duplicate_packets += 1,
                    Entry::Vacant(v) => {
                        v.insert(RecoverySliceLocation { source, slice });
                    }
                }
            }
            PacketBody::Creator(creator) => {
                if self.creators.contains(&creator) {
                    self.duplicate_packets += 1;
                } else {
                    self.creators.push(creator);
                }
            }
            PacketBody::Unknown(packet_type) => self.unknown_packets.push(UnknownPacket {
                source,
                offset,
                length,
                packet_type,
            }),
        }
    }
}

/// The outcome of loading one or more sources.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoadResult {
    /// Every source, indexed by [`SourceId`].
    pub sources: Vec<SourceInfo>,
    /// Recovery sets by ID. Usually there is exactly one.
    pub sets: BTreeMap<RecoverySetId, RecoverySet>,
    /// Damaged, malformed and conflicting packets.
    pub issues: Vec<PacketIssue>,
}

impl LoadResult {
    /// The set most likely to be the one the user means: the set with a Main packet
    /// that has the most recovery slices and files, falling back to the largest set.
    pub fn primary_set(&self) -> Option<&RecoverySet> {
        self.sets.values().max_by_key(|s| {
            (
                s.main.is_some(),
                s.files.len(),
                s.recovery_slices.len(),
                std::cmp::Reverse(s.id),
            )
        })
    }

    /// Path of a source: the file, or the name given for a source that is not one.
    pub(crate) fn source_path(&self, id: SourceId) -> PathBuf {
        let path = self.sources.get(id.0).and_then(|s| s.path.clone());
        path.unwrap_or_else(|| PathBuf::from(self.source_name(id)))
    }

    /// Name of a source.
    pub fn source_name(&self, id: SourceId) -> &str {
        self.sources
            .get(id.0)
            .map_or("<unknown>", |s| s.name.as_str())
    }
}

/// Collects packets from any number of sources into [`RecoverySet`]s.
#[derive(Debug, Default)]
pub struct SetLoader {
    result: LoadResult,
}

impl SetLoader {
    /// Creates an empty loader.
    pub fn new() -> Self {
        Self::default()
    }

    /// Scans one source and adds its packets.
    ///
    /// `name` is used only for reporting. Damaged data never causes an error. Only
    /// I/O errors do, and the packets read before the error are kept.
    pub fn add_reader<R: Read + Seek>(
        &mut self,
        name: impl Into<String>,
        reader: R,
    ) -> Result<SourceId, Error> {
        let name = name.into();
        let source = SourceId(self.result.sources.len());
        let scanner = PacketScanner::new(reader).map_err(|e| Error::io(&name, e))?;
        self.result.sources.push(SourceInfo {
            name: name.clone(),
            path: None,
            len: scanner.stream_len(),
            valid_packets: 0,
            rejected_packets: 0,
            skipped_bytes: 0,
        });
        for event in scanner {
            let event = event.map_err(|e| Error::io(&name, e))?;
            self.absorb(source, event);
        }
        Ok(source)
    }

    /// Opens and scans a file.
    pub fn add_file(&mut self, path: impl AsRef<Path>) -> Result<SourceId, Error> {
        let path = path.as_ref();
        let name = path.display().to_string();
        let file = File::open(path).map_err(|e| Error::io(&name, e))?;
        // The scanner reads in large chunks of its own: no BufReader needed.
        let first = self.result.sources.len();
        let added = self.add_reader(name, file);
        if let Some(source) = self.result.sources.get_mut(first) {
            source.path = Some(path.to_path_buf());
        }
        added
    }

    fn absorb(&mut self, source: SourceId, event: ScanEvent) {
        let Some(info) = self.result.sources.get_mut(source.0) else {
            return;
        };
        match event {
            ScanEvent::Skipped { len, .. } => info.skipped_bytes += len,
            ScanEvent::Rejected(rejected) => {
                info.rejected_packets += 1;
                self.result.issues.push(PacketIssue {
                    source,
                    offset: rejected.offset,
                    packet_type: rejected.claimed_type,
                    kind: IssueKind::Defect(rejected.defect),
                });
            }
            ScanEvent::Packet(packet) => {
                info.valid_packets += 1;
                let id = packet.header.set_id;
                self.result
                    .sets
                    .entry(id)
                    .or_insert_with(|| RecoverySet::new(id))
                    .absorb(
                        source,
                        packet.offset,
                        packet.header.length,
                        packet.body,
                        &mut self.result.issues,
                    );
            }
        }
    }

    /// Finishes loading.
    pub fn finish(self) -> LoadResult {
        self.result
    }
}

/// Loads `path` together with the recovery volumes next to it.
///
/// See [`crate::discover_volumes`] for how volumes are found.
pub fn load_with_volumes(path: impl AsRef<Path>, job: &Job) -> Result<LoadResult, Error> {
    load_files(&crate::discover_volumes(path.as_ref())?, job)
}

/// Loads exactly the given files, in order.
pub fn load_files<P: AsRef<Path>>(paths: &[P], job: &Job) -> Result<LoadResult, Error> {
    // Scan the files in parallel, then add their packets in the order given, so the
    // result does not depend on timing.
    let paths: Vec<&Path> = paths.iter().map(AsRef::as_ref).collect();
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .clamp(1, paths.len().max(1));
    let sizes: Vec<u64> = paths
        .iter()
        .map(|p| std::fs::metadata(p).map_or(0, |m| m.len()))
        .collect();
    let meter = job.begin(Stage::Loading, sizes.iter().sum())?;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<Result<Scanned, Error>>>> =
        paths.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(path) = paths.get(i) else { break };
                    let scanned = scan_file(path, meter.share(sizes[i]));
                    if let Ok(mut slot) = slots[i].lock() {
                        *slot = Some(scanned);
                    }
                }
            });
        }
    });
    meter.check()?;
    let mut loader = SetLoader::new();
    for (path, slot) in paths.iter().zip(slots) {
        let name = path.display().to_string();
        let scanned = slot
            .into_inner()
            .ok()
            .flatten()
            .unwrap_or_else(|| Err(Error::io(&name, std::io::ErrorKind::Other.into())))?;
        let source = SourceId(loader.result.sources.len());
        loader.result.sources.push(SourceInfo {
            name,
            path: Some(path.to_path_buf()),
            len: scanned.len,
            valid_packets: 0,
            rejected_packets: 0,
            skipped_bytes: 0,
        });
        for event in scanned.events {
            loader.absorb(source, event);
        }
    }
    meter.finish()?;
    Ok(loader.finish())
}

/// Every event of one scanned file.
#[derive(Debug)]
struct Scanned {
    len: u64,
    events: Vec<ScanEvent>,
}

fn scan_file(path: &Path, share: Share<'_>) -> Result<Scanned, Error> {
    let name = path.display().to_string();
    let file = File::open(path).map_err(|e| Error::io(&name, e))?;
    let reader = CountingReader {
        reader: file,
        share,
        position: 0,
    };
    let mut scanner = PacketScanner::new(reader).map_err(|e| Error::io(&name, e))?;
    let len = scanner.stream_len();
    let events = scanner
        .by_ref()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| Error::io(&name, e))?;
    scanner.into_inner().share.complete();
    Ok(Scanned { len, events })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::hash::Md5Hash;
    use crate::packet::encode_packet;

    fn desc(name: &[u8]) -> FileDescPacket {
        let mut d = FileDescPacket {
            file_id: FileId::default(),
            md5: Md5Hash([1; 16]),
            md5_16k: Md5Hash([2; 16]),
            length: 100,
            name: name.to_vec(),
        };
        d.file_id = d.compute_file_id();
        d
    }

    /// Builds a small consistent set and returns (set id, bytes).
    fn sample_set() -> (RecoverySetId, Vec<u8>, FileDescPacket) {
        let file = desc(b"a.bin");
        let main = MainPacket {
            slice_size: 8,
            recovery_file_ids: vec![file.file_id],
            non_recovery_file_ids: vec![],
        };
        let set = RecoverySetId(crate::hash::md5(&main.to_body()).0);
        let ifsc = IfscPacket {
            file_id: file.file_id,
            checksums: vec![],
        };
        let mut recv = 0u32.to_le_bytes().to_vec();
        recv.extend([9u8; 8]);
        let mut data = Vec::new();
        data.extend(encode_packet(set, PacketType::Main, &main.to_body()));
        data.extend(encode_packet(set, PacketType::FileDesc, &file.to_body()));
        data.extend(encode_packet(set, PacketType::Ifsc, &ifsc.to_body()));
        data.extend(encode_packet(set, PacketType::RecvSlic, &recv));
        data.extend(encode_packet(set, PacketType::Creator, b"test"));
        (set, data, file)
    }

    #[test]
    fn aggregates_a_complete_set() {
        let (set_id, data, file) = sample_set();
        let mut loader = SetLoader::new();
        loader.add_reader("one", Cursor::new(data)).unwrap();
        let result = loader.finish();
        assert!(result.issues.is_empty());
        let set = result.primary_set().unwrap();
        assert_eq!(set.id, set_id);
        assert_eq!(set.slice_size(), Some(8));
        assert_eq!(set.id_matches_main(), Some(true));
        assert_eq!(set.files[&file.file_id].description, Some(file));
        assert!(set.files.values().all(|f| f.checksums.is_some()));
        assert_eq!(set.recovery_slices.len(), 1);
        assert_eq!(set.creators[0].text, b"test");
        assert_eq!(set.mis_sized_recovery_slices().count(), 0);
    }

    #[test]
    fn duplicates_across_sources_are_merged() {
        let (_, data, _) = sample_set();
        let mut loader = SetLoader::new();
        loader.add_reader("a", Cursor::new(data.clone())).unwrap();
        let second = loader.add_reader("b", Cursor::new(data)).unwrap();
        let result = loader.finish();
        let set = result.primary_set().unwrap();
        assert_eq!(set.duplicate_packets, 5);
        assert_eq!(set.recovery_slices[&0].source, SourceId(0));
        assert_eq!(result.source_name(second), "b");
        assert!(result.issues.is_empty());
    }

    #[test]
    fn conflicting_file_desc_is_reported() {
        let (set, mut data, file) = sample_set();
        let mut other = file.clone();
        other.md5 = Md5Hash([0xEE; 16]); // file ID unaffected: it excludes the full MD5
        data.extend(encode_packet(set, PacketType::FileDesc, &other.to_body()));
        let mut loader = SetLoader::new();
        loader.add_reader("x", Cursor::new(data)).unwrap();
        let result = loader.finish();
        assert_eq!(result.issues.len(), 1);
        assert_eq!(result.issues[0].kind, IssueKind::Conflict);
    }

    #[test]
    fn wrong_file_id_is_reported() {
        let (set, _, file) = sample_set();
        let mut bad = file;
        bad.file_id = FileId([0x42; 16]);
        let data = encode_packet(set, PacketType::FileDesc, &bad.to_body());
        let mut loader = SetLoader::new();
        loader.add_reader("x", Cursor::new(data)).unwrap();
        let result = loader.finish();
        assert_eq!(result.issues[0].kind, IssueKind::FileIdMismatch);
    }

    #[test]
    fn packets_of_other_sets_are_kept_apart() {
        let (set, mut data, _) = sample_set();
        let other = RecoverySetId([0x99; 16]);
        data.extend(encode_packet(other, PacketType::Creator, b"stranger"));
        let mut loader = SetLoader::new();
        loader.add_reader("x", Cursor::new(data)).unwrap();
        let result = loader.finish();
        assert_eq!(result.sets.len(), 2);
        assert_eq!(result.primary_set().unwrap().id, set);
    }

    #[test]
    fn source_statistics() {
        let (_, packets, _) = sample_set();
        let mut data = vec![0u8; 12];
        data.extend(packets);
        let mut loader = SetLoader::new();
        loader.add_reader("x", Cursor::new(data)).unwrap();
        let info = &loader.finish().sources[0];
        assert_eq!(info.valid_packets, 5);
        assert_eq!(info.rejected_packets, 0);
        assert_eq!(info.skipped_bytes, 12);
    }
}
