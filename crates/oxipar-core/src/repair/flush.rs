//! Flushing the rebuilt files to disk while the rest of the work goes on.
//!
//! No damaged file is replaced before its rebuilt copy is on the disk, whatever the
//! speed of the disk. Threads of their own start on that as soon as there is something
//! to flush, so most of the waiting overlaps with rebuilding and checking. There are
//! several because flushing many small files is mostly waiting, one file at a time.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::Scope;

use super::RepairError;
use crate::job::{Job, Stage};

/// Files waiting to be flushed. Each is an open file, so there cannot be many.
const QUEUE: usize = 16;

/// Files flushed at the same time.
const THREADS: usize = 8;

/// A file to flush.
struct Request {
    path: PathBuf,
    file: File,
    /// Whether the file is written: if not, this is only a head start.
    written: bool,
}

/// Flushes files on several threads. When it is dropped, files still in the queue are not
/// flushed: something failed, and they are about to be deleted.
#[derive(Debug)]
pub(super) struct Flusher {
    /// `None` once everything was queued.
    queue: Option<SyncSender<Request>>,
    /// For every file flushed, whether it was a written one.
    results: Receiver<Result<bool, RepairError>>,
    stop: Arc<AtomicBool>,
}

impl Flusher {
    pub(super) fn start<'scope>(scope: &'scope Scope<'scope, '_>, job: &'scope Job) -> Self {
        let (queue, requests) = sync_channel::<Request>(QUEUE);
        let (sender, results) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(requests));
        for _ in 0..THREADS {
            let (requests, sender) = (Arc::clone(&requests), sender.clone());
            let stopped = Arc::clone(&stop);
            scope.spawn(move || {
                loop {
                    // The lock is held while waiting, and released before flushing.
                    let request = requests
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .recv();
                    let Ok(r) = request else { break };
                    if stopped.load(Ordering::SeqCst) || job.is_cancelled() {
                        continue;
                    }
                    let flushed = if r.written {
                        r.file.sync_all()
                    } else {
                        r.file.sync_data()
                    };
                    // The system may report a failed write only once, so the error of a
                    // head start counts as much as any other.
                    let result = flushed
                        .map(|()| r.written)
                        .map_err(|e| RepairError::io(&r.path, e));
                    let _ = sender.send(result);
                }
            });
        }
        Self {
            queue: Some(queue),
            results,
            stop,
        }
    }

    /// Starts flushing what was written to `file` so far, unless the threads are behind.
    pub(super) fn head_start(&self, path: &Path, file: &File) -> io::Result<()> {
        let request = Request {
            path: path.to_path_buf(),
            file: file.try_clone()?,
            written: false,
        };
        if let Some(queue) = &self.queue {
            let _ = queue.try_send(request);
        }
        Ok(())
    }

    /// Flushes `file`, which is closed afterwards. Waits when the queue is full.
    pub(super) fn written(&self, path: PathBuf, file: File) -> io::Result<()> {
        let request = Request {
            path,
            file,
            written: true,
        };
        self.queue
            .as_ref()
            .and_then(|queue| queue.send(request).ok())
            .ok_or_else(|| io::Error::other("the flushing threads ended"))
    }

    /// Waits until everything is on the disk. `files` is the number of files.
    pub(super) fn finish(mut self, files: u64, job: &Job) -> Result<(), RepairError> {
        let meter = job.begin(Stage::Flushing, files)?;
        drop(self.queue.take());
        for result in &self.results {
            if result? {
                meter.add(1);
            }
        }
        // Once cancelled, some files were not flushed.
        Ok(meter.finish()?)
    }
}

impl Drop for Flusher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::{fs, thread};

    use super::*;

    /// Runs `work` with a flusher and a new file.
    fn with_file<T>(tag: &str, job: &Job, work: impl FnOnce(Flusher, PathBuf, File) -> T) -> T {
        let path = std::env::temp_dir().join(format!("oxipar-flush-{tag}-{}", std::process::id()));
        let file = File::create(&path).unwrap();
        let result = thread::scope(|scope| work(Flusher::start(scope, job), path.clone(), file));
        fs::remove_file(&path).unwrap();
        result
    }

    #[test]
    fn counts_the_written_files_only() {
        let job = Job::new();
        with_file("count", &job, |flusher, path, mut file| {
            for _ in 0..3 * QUEUE {
                file.write_all(b"data").unwrap();
                flusher.head_start(&path, &file).unwrap();
            }
            flusher.written(path, file).unwrap();
            flusher.finish(1, &job).unwrap();
        });
        let progress = job.progress().unwrap();
        assert_eq!((progress.done, progress.total), (1, 1));
    }

    #[test]
    fn cancelling_is_not_a_success() {
        let job = Job::new();
        let result = with_file("cancel", &job, |flusher, path, file| {
            flusher.written(path, file).unwrap();
            job.cancel();
            flusher.finish(1, &job)
        });
        assert!(matches!(result, Err(RepairError::Cancelled)), "{result:?}");
    }

    /// A device that cannot be flushed stands for a disk that fails.
    #[cfg(unix)]
    #[test]
    fn a_failed_head_start_is_an_error() {
        let job = Job::new();
        let result = with_file("fail", &job, |flusher, path, file| {
            let device = File::open("/dev/null").unwrap();
            flusher.head_start(Path::new("/dev/null"), &device).unwrap();
            flusher.written(path, file).unwrap();
            flusher.finish(1, &job)
        });
        assert!(
            matches!(&result, Err(RepairError::Io { path, .. }) if path == Path::new("/dev/null")),
            "{result:?}"
        );
    }
}
