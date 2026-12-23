//! Hashing of input files: everything the File Description and IFSC packets need.

use std::collections::HashMap;
#[cfg(test)]
use std::io::{self, Read};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use md5::{Digest, Md5};

use crate::body::SliceChecksum;
use crate::hash::Md5Hash;

/// Number of leading bytes covered by the "MD5-16k" hash of a file.
pub const MD5_16K_LEN: u64 = 16 * 1024;

/// Read buffer size used by [`hash_reader`].
#[cfg(test)]
const READ_CHUNK: usize = 1024 * 1024;

/// Zero bytes used to pad the last slice of a file.
const ZEROS: [u8; 4096] = [0; 4096];

/// The hashes of one input file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHashes {
    /// File length in bytes.
    pub length: u64,
    /// MD5 of the whole file.
    pub md5: Md5Hash,
    /// MD5 of the first 16 KiB (the whole file if it is shorter).
    pub md5_16k: Md5Hash,
    /// MD5 and CRC32 of each slice. The last slice is zero-padded to the slice size.
    pub slices: Vec<SliceChecksum>,
}

/// Every hash of a file in one sequential pass: the reference that the tests compare
/// the pools with. Feed the file contents in any number of pieces.
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct FileHasher {
    slice_size: u64,
    length: u64,
    full: Md5,
    head: Md5,
    slice_md5: Md5,
    slice_crc: crc32fast::Hasher,
    /// Bytes already fed into the current slice.
    in_slice: u64,
    slices: Vec<SliceChecksum>,
}

#[cfg(test)]
impl FileHasher {
    /// Creates a hasher for the given slice size, which must be non-zero.
    pub fn new(slice_size: u64) -> Self {
        Self {
            slice_size: slice_size.max(1),
            length: 0,
            full: Md5::new(),
            head: Md5::new(),
            slice_md5: Md5::new(),
            slice_crc: crc32fast::Hasher::new(),
            in_slice: 0,
            slices: Vec::new(),
        }
    }

    /// Feeds the next bytes of the file.
    pub fn update(&mut self, mut data: &[u8]) {
        self.full.update(data);
        if self.length < MD5_16K_LEN {
            let take = (MD5_16K_LEN - self.length).min(data.len() as u64) as usize;
            self.head.update(&data[..take]);
        }
        self.length += data.len() as u64;

        while !data.is_empty() {
            let room = self.slice_size - self.in_slice;
            let take = room.min(data.len() as u64) as usize;
            let (piece, rest) = data.split_at(take);
            self.slice_md5.update(piece);
            self.slice_crc.update(piece);
            self.in_slice += take as u64;
            data = rest;
            if self.in_slice == self.slice_size {
                self.finish_slice();
            }
        }
    }

    fn finish_slice(&mut self) {
        let md5 = std::mem::take(&mut self.slice_md5);
        let crc = std::mem::take(&mut self.slice_crc);
        self.slices.push(SliceChecksum {
            md5: Md5Hash(md5.finalize().into()),
            crc32: crc.finalize(),
        });
        self.in_slice = 0;
    }

    /// Finishes hashing, zero-padding the last partial slice.
    pub fn finish(mut self) -> FileHashes {
        if self.in_slice > 0 {
            let mut missing = self.slice_size - self.in_slice;
            while missing > 0 {
                let n = missing.min(ZEROS.len() as u64) as usize;
                self.slice_md5.update(&ZEROS[..n]);
                self.slice_crc.update(&ZEROS[..n]);
                missing -= n as u64;
            }
            self.finish_slice();
        }
        FileHashes {
            length: self.length,
            md5: Md5Hash(self.full.finalize().into()),
            md5_16k: Md5Hash(self.head.finalize().into()),
            slices: self.slices,
        }
    }
}

/// Hashes everything `reader` yields.
#[cfg(test)]
pub fn hash_reader<R: Read>(mut reader: R, slice_size: u64) -> io::Result<FileHashes> {
    let mut hasher = FileHasher::new(slice_size);
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finish())
}

/// Checksums of one slice of data, zero-padded to `slice_size`.
pub fn slice_checksum(data: &[u8], slice_size: u64) -> SliceChecksum {
    let data = &data[..data.len().min(slice_size as usize)];
    let mut md5 = Md5::new();
    let mut crc = crc32fast::Hasher::new();
    md5.update(data);
    crc.update(data);
    let mut missing = slice_size - data.len() as u64;
    while missing > 0 {
        let n = missing.min(ZEROS.len() as u64) as usize;
        md5.update(&ZEROS[..n]);
        crc.update(&ZEROS[..n]);
        missing -= n as u64;
    }
    SliceChecksum {
        md5: Md5Hash(md5.finalize().into()),
        crc32: crc.finalize(),
    }
}

/// MD5 of a whole file and of its first 16 KiB, without the per-slice work.
#[derive(Debug, Clone, Default)]
pub struct WholeFileHasher {
    length: u64,
    full: Md5,
    head: Md5,
}

impl WholeFileHasher {
    /// Feeds the next bytes of the file.
    pub fn update(&mut self, data: &[u8]) {
        self.full.update(data);
        if self.length < MD5_16K_LEN {
            let take = (MD5_16K_LEN - self.length).min(data.len() as u64) as usize;
            self.head.update(&data[..take]);
        }
        self.length += data.len() as u64;
    }

    /// Returns `(length, md5, md5_16k)`.
    pub fn finish(self) -> WholeHashes {
        (
            self.length,
            Md5Hash(self.full.finalize().into()),
            Md5Hash(self.head.finalize().into()),
        )
    }
}

/// A message for a [`WholeFilePool`] worker.
enum WholeJob {
    /// The next bytes of file `.0`.
    Data(usize, Arc<[u8]>),
    /// File `.0` is complete.
    End(usize),
}

/// What [`WholeFileHasher::finish`] returns: length, MD5 and MD5 of the first 16 KiB.
pub type WholeHashes = (u64, Md5Hash, Md5Hash);

/// Computes whole-file MD5s on background threads, one file per worker at a time.
///
/// The MD5 of one file is sequential, but different files can be hashed in parallel,
/// and moving the work off the reading thread lets reading, slice hashing and
/// encoding overlap with it. File `f` always goes to worker `f % workers`, so its
/// bytes arrive in order.
#[derive(Debug)]
pub(crate) struct WholeFilePool {
    senders: Vec<mpsc::SyncSender<WholeJob>>,
    workers: Vec<thread::JoinHandle<Vec<(usize, WholeHashes)>>>,
}

impl std::fmt::Debug for WholeJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Data(file, data) => write!(f, "Data({file}, {} bytes)", data.len()),
            Self::End(file) => write!(f, "End({file})"),
        }
    }
}

impl WholeFilePool {
    /// Starts `threads` workers (at least 1). `queue` bounds the chunks waiting per
    /// worker.
    pub fn new(threads: usize, queue: usize) -> Self {
        let mut senders = Vec::new();
        let mut workers = Vec::new();
        for _ in 0..threads.max(1) {
            let (tx, rx) = mpsc::sync_channel::<WholeJob>(queue.max(1));
            senders.push(tx);
            workers.push(thread::spawn(move || {
                let mut open: HashMap<usize, WholeFileHasher> = HashMap::new();
                let mut done = Vec::new();
                for job in rx {
                    match job {
                        WholeJob::Data(file, data) => open.entry(file).or_default().update(&data),
                        WholeJob::End(file) => {
                            done.push((file, open.remove(&file).unwrap_or_default().finish()));
                        }
                    }
                }
                done
            }));
        }
        Self { senders, workers }
    }

    fn sender(&self, file: usize) -> Option<&mpsc::SyncSender<WholeJob>> {
        self.senders.get(file % self.senders.len().max(1))
    }

    /// Feeds the next bytes of file `file`.
    pub fn update(&self, file: usize, data: Arc<[u8]>) {
        if let Some(tx) = self.sender(file) {
            let _ = tx.send(WholeJob::Data(file, data));
        }
    }

    /// Marks file `file` as complete.
    pub fn end(&self, file: usize) {
        if let Some(tx) = self.sender(file) {
            let _ = tx.send(WholeJob::End(file));
        }
    }

    /// Waits for the workers and returns the hashes of every ended file, indexed by
    /// file number (`None` for numbers never ended).
    pub fn finish(mut self) -> Vec<Option<WholeHashes>> {
        self.senders.clear();
        let mut out: Vec<Option<WholeHashes>> = Vec::new();
        for worker in self.workers.drain(..) {
            match worker.join() {
                Ok(done) => {
                    for (file, hashes) in done {
                        if out.len() <= file {
                            out.resize(file + 1, None);
                        }
                        out[file] = Some(hashes);
                    }
                }
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        out
    }
}

/// Leaves no thread behind when the work is given up.
impl Drop for WholeFilePool {
    fn drop(&mut self) {
        self.senders.clear();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// A job for the slice hashing threads: a global slice number and its bytes.
type SliceJob = (usize, Arc<[u8]>);

/// Computes slice checksums (MD5 and CRC32 of each zero-padded slice) on
/// background threads, while the caller keeps reading.
///
/// Slices are independent, so they can be hashed in any order and in parallel. The
/// MD5 of the whole file is inherently sequential and stays with the caller (see
/// [`WholeFileHasher`]).
#[derive(Debug)]
pub(crate) struct SliceHasherPool {
    jobs: Option<mpsc::SyncSender<SliceJob>>,
    results: mpsc::Receiver<(usize, SliceChecksum)>,
    workers: Vec<thread::JoinHandle<()>>,
    submitted: usize,
}

/// Leaves no thread behind when the work is given up.
impl Drop for SliceHasherPool {
    fn drop(&mut self) {
        self.jobs = None;
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl SliceHasherPool {
    /// Starts `threads` workers (at least 1) for slices of `slice_size` bytes. At
    /// most `queue` slices wait for a worker (never more than 4 per worker).
    pub fn new(slice_size: u64, threads: usize, queue: usize) -> Self {
        let queue = queue.clamp(1, 4 * threads.max(1));
        let (job_tx, job_rx) = mpsc::sync_channel::<SliceJob>(queue);
        let job_rx = Arc::new(Mutex::new(job_rx));
        let (result_tx, results) = mpsc::channel();
        let workers = (0..threads.max(1))
            .map(|_| {
                let job_rx = Arc::clone(&job_rx);
                let result_tx = result_tx.clone();
                thread::spawn(move || {
                    loop {
                        // A poisoned lock means another worker panicked: stop.
                        let job = match job_rx.lock() {
                            Ok(rx) => rx.recv(),
                            Err(_) => return,
                        };
                        let Ok((index, data)) = job else { return };
                        let sum = slice_checksum(&data, slice_size);
                        if result_tx.send((index, sum)).is_err() {
                            return;
                        }
                    }
                })
            })
            .collect();
        Self {
            jobs: Some(job_tx),
            results,
            workers,
            submitted: 0,
        }
    }

    /// Queues slice number `index`. Blocks while the workers are far behind.
    #[cfg(test)]
    pub fn submit(&mut self, index: usize, data: Vec<u8>) {
        self.submit_shared(index, data.into());
    }

    /// Queues slice number `index`, shared with other consumers. Blocks while the
    /// workers are far behind.
    pub fn submit_shared(&mut self, index: usize, data: Arc<[u8]>) {
        if let Some(jobs) = &self.jobs {
            if jobs.send((index, data)).is_ok() {
                self.submitted += 1;
            }
        }
    }

    /// Waits for every queued slice and returns the checksums, indexed by slice
    /// number (`None` for numbers that were never submitted).
    pub fn finish(mut self) -> Vec<Option<SliceChecksum>> {
        self.jobs = None; // closes the queue: workers exit once it is drained
        let mut out = Vec::new();
        for (index, sum) in self.results.iter().take(self.submitted) {
            if out.len() <= index {
                out.resize(index + 1, None);
            }
            out[index] = Some(sum);
        }
        for worker in self.workers.drain(..) {
            if let Err(payload) = worker.join() {
                std::panic::resume_unwind(payload);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::md5;

    fn padded(data: &[u8], size: usize) -> Vec<u8> {
        let mut v = data.to_vec();
        v.resize(size, 0);
        v
    }

    #[test]
    fn crc32_is_the_pkzip_variant() {
        // Standard check value of CRC-32/ISO-HDLC.
        let mut h = crc32fast::Hasher::new();
        h.update(b"123456789");
        assert_eq!(h.finalize(), 0xCBF4_3926);
    }

    #[test]
    fn empty_input() {
        let h = hash_reader(&b""[..], 8).unwrap();
        assert_eq!(h.length, 0);
        assert_eq!(h.md5, md5(b""));
        assert_eq!(h.md5_16k, md5(b""));
        assert!(h.slices.is_empty());
    }

    #[test]
    fn slices_and_padding() {
        let data: Vec<u8> = (0..21u8).collect();
        let h = hash_reader(&data[..], 8).unwrap();
        assert_eq!(h.length, 21);
        assert_eq!(h.md5, md5(&data));
        assert_eq!(h.slices.len(), 3);
        assert_eq!(h.slices[0].md5, md5(&data[0..8]));
        assert_eq!(h.slices[1].md5, md5(&data[8..16]));
        assert_eq!(h.slices[2].md5, md5(&padded(&data[16..], 8)));
        assert_eq!(h.slices[2].crc32, crc32fast::hash(&padded(&data[16..], 8)));
    }

    #[test]
    fn exact_multiple_has_no_padding_slice() {
        let data = [7u8; 16];
        let h = hash_reader(&data[..], 8).unwrap();
        assert_eq!(h.slices.len(), 2);
    }

    #[test]
    fn md5_16k_covers_only_the_head() {
        let data: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let h = hash_reader(&data[..], 4096).unwrap();
        assert_eq!(h.md5_16k, md5(&data[..16384]));
        assert_eq!(h.md5, md5(&data));
    }

    #[test]
    fn piecewise_updates_match_one_shot() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i * 7 % 256) as u8).collect();
        let one = hash_reader(&data[..], 1000).unwrap();
        let mut hasher = FileHasher::new(1000);
        for piece in data.chunks(333) {
            hasher.update(piece);
        }
        assert_eq!(hasher.finish(), one);
    }

    #[test]
    fn pool_matches_sequential_hashing() {
        let data: Vec<u8> = (0..50_000u32).map(|i| (i * 13 % 256) as u8).collect();
        let expected = hash_reader(&data[..], 4096).unwrap();
        let mut pool = SliceHasherPool::new(4096, 3, 12);
        let mut whole = WholeFileHasher::default();
        for (i, chunk) in data.chunks(4096).enumerate() {
            whole.update(chunk);
            pool.submit(i, chunk.to_vec());
        }
        let sums: Vec<SliceChecksum> = pool.finish().into_iter().map(Option::unwrap).collect();
        assert_eq!(sums, expected.slices);
        assert_eq!(
            whole.finish(),
            (expected.length, expected.md5, expected.md5_16k)
        );
    }

    #[test]
    fn single_slice_checksum() {
        let c = slice_checksum(b"abc", 8);
        assert_eq!(c.md5, md5(b"abc\0\0\0\0\0"));
        assert_eq!(c.crc32, crc32fast::hash(b"abc\0\0\0\0\0"));

        // Full slices, and padding longer than the block of zeros.
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 7 % 256) as u8).collect();
        for len in [1, 5_903, 5_904, 5_905, 9_999, 10_000] {
            let c = slice_checksum(&data[..len], 10_000);
            let full = padded(&data[..len], 10_000);
            assert_eq!(c.md5, md5(&full), "{len} bytes");
            assert_eq!(c.crc32, crc32fast::hash(&full), "{len} bytes");
        }
    }
}
