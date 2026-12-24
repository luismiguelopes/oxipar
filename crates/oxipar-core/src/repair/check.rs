//! The check of the rebuilt files, before any of them is moved into place.
//!
//! The files are read back and compared slice by slice, on several threads: the MD5 of
//! a whole file can only be computed on one. Files whose slice checksums are not in the
//! set are checked by that MD5.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use md5::{Digest, Md5};

use super::RepairError;
use crate::body::SliceChecksum;
use crate::hash::Md5Hash;
use crate::job::{Meter, Share, read_full};

/// Bytes read at a time.
const BUFFER: usize = 256 << 10;

/// Slices are given to the threads in runs of about this many bytes.
const RUN_BYTES: u64 = 8 << 20;

/// A rebuilt file, and what it must contain.
#[derive(Debug)]
pub(super) struct Rebuilt<'a> {
    /// The stored name.
    pub(super) name: &'a str,
    /// Where its content is now.
    pub(super) path: &'a Path,
    pub(super) length: u64,
    pub(super) md5: Md5Hash,
    /// The checksums of all its slices, if the set has them.
    pub(super) slices: Option<&'a [SliceChecksum]>,
}

/// A part of a file for one thread to check.
#[derive(Debug, Clone, Copy)]
enum Part<'a> {
    /// The slices from index `first`.
    Slices {
        first: u64,
        sums: &'a [SliceChecksum],
    },
    /// The whole file, by its MD5.
    Whole,
}

/// Checks that every file has the right content. The error is that of the first file,
/// in the order of `files`, that does not or that cannot be read.
///
/// `meter` counts the bytes of all the files.
pub(super) fn check(
    files: &[Rebuilt<'_>],
    slice_size: u64,
    threads: usize,
    meter: &Meter<'_>,
) -> Result<(), RepairError> {
    let per_run = (RUN_BYTES / slice_size).max(1) as usize;
    let mut work: Vec<(&Rebuilt<'_>, Part<'_>)> = Vec::new();
    for file in files {
        match file.slices {
            // An empty file has no slices to compare.
            Some(sums) if !sums.is_empty() => {
                work.extend(sums.chunks(per_run).enumerate().map(|(i, sums)| {
                    let first = (i * per_run) as u64;
                    (file, Part::Slices { first, sums })
                }));
            }
            _ => work.push((file, Part::Whole)),
        }
    }
    let next = AtomicUsize::new(0);
    // The failure with the lowest index: the result does not depend on the threads.
    let failure: Mutex<Option<(usize, RepairError)>> = Mutex::new(None);
    thread::scope(|scope| {
        for _ in 0..threads.clamp(1, work.len().max(1)) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((file, part)) = work.get(i) else {
                        break;
                    };
                    if meter.check().is_err() {
                        break;
                    }
                    let error = match check_part(file, *part, slice_size, meter) {
                        Ok(true) => continue,
                        Ok(false) => RepairError::Mismatch {
                            name: file.name.to_owned(),
                        },
                        Err(error) => RepairError::io(file.path, error),
                    };
                    let mut first = failure.lock().unwrap_or_else(|e| e.into_inner());
                    if first.as_ref().is_none_or(|(j, _)| i < *j) {
                        *first = Some((i, error));
                    }
                }
            });
        }
    });
    // Once cancelled, some parts were not checked.
    meter.check()?;
    match failure.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some((_, error)) => Err(error),
        None => Ok(()),
    }
}

/// Whether `part` of `file` is correct.
fn check_part(
    file: &Rebuilt<'_>,
    part: Part<'_>,
    slice_size: u64,
    meter: &Meter<'_>,
) -> io::Result<bool> {
    if fs::metadata(file.path)?.len() != file.length {
        return Ok(false);
    }
    let mut reader = File::open(file.path)?;
    match part {
        Part::Whole => {
            let mut share = meter.share(file.length);
            let sums = checksums(&mut reader, file.length, 0, &mut share)?;
            Ok(sums.is_some_and(|s| s.md5 == file.md5))
        }
        Part::Slices { first, sums } => {
            let start = first * slice_size;
            let end = file.length.min(start + sums.len() as u64 * slice_size);
            let mut share = meter.share(end - start);
            reader.seek(SeekFrom::Start(start))?;
            for (k, sum) in sums.iter().enumerate() {
                let len = (end - start - k as u64 * slice_size).min(slice_size);
                if checksums(&mut reader, len, slice_size - len, &mut share)? != Some(*sum) {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }
}

/// The checksums of the next `len` bytes of `reader`, followed by `zeros` zero bytes.
/// `None` if the file ends before.
fn checksums(
    reader: &mut impl Read,
    len: u64,
    zeros: u64,
    share: &mut Share<'_>,
) -> io::Result<Option<SliceChecksum>> {
    let mut md5 = Md5::new();
    let mut crc = crc32fast::Hasher::new();
    let mut buffer = vec![0u8; len.max(zeros).min(BUFFER as u64) as usize];
    let mut left = len;
    while left > 0 {
        let n = left.min(buffer.len() as u64) as usize;
        let data = &mut buffer[..n];
        if read_full(reader, data, share)? != n {
            return Ok(None);
        }
        md5.update(&*data);
        crc.update(data);
        left -= n as u64;
    }
    buffer.fill(0);
    let mut left = zeros;
    while left > 0 {
        let n = left.min(buffer.len() as u64) as usize;
        md5.update(&buffer[..n]);
        crc.update(&buffer[..n]);
        left -= n as u64;
    }
    Ok(Some(SliceChecksum {
        md5: Md5Hash(md5.finalize().into()),
        crc32: crc.finalize(),
    }))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::hashing::hash_reader;
    use crate::job::{Job, Stage};

    const SLICE: u64 = 1000;

    /// A directory with files `0`, `1`, ... removed at the end.
    struct Fixture {
        dir: PathBuf,
        files: Vec<(PathBuf, Vec<u8>, Md5Hash, Vec<SliceChecksum>)>,
    }

    impl Fixture {
        fn new(tag: &str, slice_size: u64, lengths: &[usize]) -> Self {
            let dir =
                std::env::temp_dir().join(format!("oxipar-check-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let mut seed = 7u32;
            let files = lengths
                .iter()
                .enumerate()
                .map(|(i, &len)| {
                    let data: Vec<u8> = (0..len)
                        .map(|_| {
                            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            (seed >> 24) as u8
                        })
                        .collect();
                    let path = dir.join(i.to_string());
                    fs::write(&path, &data).unwrap();
                    let hashes = hash_reader(&data[..], slice_size).unwrap();
                    (path, data, hashes.md5, hashes.slices)
                })
                .collect();
            Self { dir, files }
        }

        fn rebuilt(&self, with_slices: bool) -> Vec<Rebuilt<'_>> {
            self.files
                .iter()
                .map(|(path, data, md5, slices)| Rebuilt {
                    name: path.file_name().unwrap().to_str().unwrap(),
                    path,
                    length: data.len() as u64,
                    md5: *md5,
                    slices: with_slices.then_some(slices),
                })
                .collect()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Runs the check; the name of the file that failed.
    fn run(files: &[Rebuilt<'_>], slice_size: u64, threads: usize) -> Option<String> {
        let job = Job::new();
        let total = files.iter().map(|f| f.length).sum();
        let meter = job.begin(Stage::Checking, total).unwrap();
        match check(files, slice_size, threads, &meter) {
            Ok(()) => {
                assert_eq!(job.progress().unwrap().done, total);
                None
            }
            Err(RepairError::Mismatch { name }) => Some(name),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn correct_files_pass() {
        // Empty, shorter than a slice, whole slices, a short last slice.
        let lengths = [0, 1, 999, 1000, 1001, 5000, 5432];
        let f = Fixture::new("pass", SLICE, &lengths);
        for threads in [1, 3, 8] {
            assert_eq!(run(&f.rebuilt(true), SLICE, threads), None);
            assert_eq!(run(&f.rebuilt(false), SLICE, threads), None);
        }
        assert_eq!(run(&[], SLICE, 4), None);
        // Slices larger than the buffer, and several runs of slices.
        let big = 3 << 20;
        let f = Fixture::new("big", big, &[20_000_000]);
        assert_eq!(run(&f.rebuilt(true), big, 4), None);
        assert_eq!(run(&f.rebuilt(false), big, 4), None);
    }

    #[test]
    fn a_wrong_byte_anywhere_is_found() {
        let f = Fixture::new("byte", SLICE, &[2000, 3456, 10]);
        for (i, (path, data, ..)) in f.files.iter().enumerate() {
            for at in (0..data.len()).step_by(500).chain([data.len() - 1]) {
                let mut bad = data.clone();
                bad[at] ^= 1;
                fs::write(path, &bad).unwrap();
                for slices in [true, false] {
                    let got = run(&f.rebuilt(slices), SLICE, 3);
                    assert_eq!(got, Some(i.to_string()), "file {i}, byte {at}");
                }
            }
            fs::write(path, data).unwrap();
        }
    }

    #[test]
    fn slices_in_the_wrong_place_are_found() {
        let f = Fixture::new("place", SLICE, &[3000]);
        let (path, data, ..) = &f.files[0];
        let swapped = [&data[1000..2000], &data[..1000], &data[2000..]].concat();
        fs::write(path, swapped).unwrap();
        assert_eq!(run(&f.rebuilt(true), SLICE, 2), Some("0".into()));
    }

    #[test]
    fn a_wrong_length_is_found() {
        let f = Fixture::new("length", SLICE, &[2500, 0]);
        for (path, data, ..) in &f.files {
            // Zeros after the end give the same checksum of the last slice.
            let longer = [&data[..], &[0; 3]].concat();
            fs::write(path, longer).unwrap();
            assert!(run(&f.rebuilt(true), SLICE, 2).is_some());
            fs::write(path, data).unwrap();
        }
        let (path, data, ..) = &f.files[0];
        fs::write(path, &data[..2400]).unwrap();
        assert_eq!(run(&f.rebuilt(true), SLICE, 2), Some("0".into()));
    }

    /// Like `verify`: slices that match are enough.
    #[test]
    fn slice_checksums_come_before_the_md5() {
        let f = Fixture::new("order", SLICE, &[2500]);
        let mut files = f.rebuilt(true);
        files[0].md5 = Md5Hash([0; 16]);
        assert_eq!(run(&files, SLICE, 2), None);
        files[0].slices = None;
        assert_eq!(run(&files, SLICE, 2), Some("0".into()));
    }

    #[test]
    fn the_first_bad_file_is_reported() {
        let f = Fixture::new("many", SLICE, &[1500; 60]);
        for bad in [17, 18, 40, 59] {
            fs::write(&f.files[bad].0, [0; 1500]).unwrap();
        }
        for _ in 0..20 {
            assert_eq!(run(&f.rebuilt(true), SLICE, 8), Some("17".into()));
        }
    }

    #[test]
    fn an_unreadable_file_is_an_error() {
        let f = Fixture::new("gone", SLICE, &[1500]);
        fs::remove_file(&f.files[0].0).unwrap();
        let job = Job::new();
        let meter = job.begin(Stage::Checking, 1500).unwrap();
        let error = check(&f.rebuilt(true), SLICE, 2, &meter).unwrap_err();
        assert!(matches!(error, RepairError::Io { path, .. } if path == f.files[0].0));
    }

    /// A cancelled check never passes, nor blames a file.
    #[test]
    fn cancelling_stops_the_check() {
        let f = Fixture::new("cancel", SLICE, &[1500, 1500]);
        fs::write(&f.files[1].0, [0; 1500]).unwrap();
        for slices in [true, false] {
            let job = Job::new();
            let meter = job.begin(Stage::Checking, 3000).unwrap();
            job.cancel();
            let result = check(&f.rebuilt(slices), SLICE, 2, &meter);
            assert!(matches!(result, Err(RepairError::Cancelled)));
        }
    }
}
