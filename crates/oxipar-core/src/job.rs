//! Progress and cancellation of a running operation.
//!
//! The caller and the operation share a [`Job`]: the operation counts its work in it,
//! and the caller, from another thread, reads the counters or asks it to stop.
//!
//! ```no_run
//! use std::{path::Path, thread, time::Duration};
//! use oxipar_core::{CreateOptions, Job, create_set};
//!
//! let job = Job::new();
//! let result = thread::scope(|scope| {
//!     let (output, inputs) = (Path::new("a.par2"), ["a.bin".into()]);
//!     let options = CreateOptions::default();
//!     let work = scope.spawn({
//!         let job = &job;
//!         move || create_set(output, &inputs, &options, job)
//!     });
//!     while !work.is_finished() {
//!         if let Some(p) = job.progress() {
//!             println!("{}: {} of {}", p.stage, p.done, p.total);
//!         }
//!         thread::sleep(Duration::from_millis(200));
//!     }
//!     work.join()
//! });
//! ```

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Most bytes read without checking for cancellation.
const READ_CHUNK: usize = 4 << 20;

/// A handle to follow and cancel an operation. Clones share the same state.
///
/// One job can go through several operations one after the other, such as loading,
/// verifying and repairing. It should not be given to two operations at once: their
/// stages would mix.
#[derive(Clone, Default)]
pub struct Job(Arc<Shared>);

#[derive(Default)]
struct Shared {
    cancelled: AtomicBool,
    current: Mutex<Option<Current>>,
    /// Called after every change, so tests can observe and cancel at exact points.
    #[cfg(test)]
    hook: std::sync::OnceLock<Hook>,
}

#[cfg(test)]
type Hook = Box<dyn Fn(&Job) + Send + Sync>;

/// The stage in progress. Each stage has a counter of its own, so a thread that ends
/// late cannot count its work in the next stage.
struct Current {
    step: u32,
    stage: Stage,
    total: u64,
    done: Arc<AtomicU64>,
}

impl fmt::Debug for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Job")
            .field("cancelled", &self.is_cancelled())
            .field("progress", &self.progress())
            .finish()
    }
}

impl Job {
    /// A job that has not started.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks the operation to stop. It cleans up and returns a `Cancelled` error, or
    /// finishes normally if it was past the point where it can stop. This cannot be
    /// undone: later operations with this job stop at once.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
    }

    /// Whether [`Job::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    /// The current stage, or the last one when nothing is running. `None` before the
    /// first stage. Successive calls never go back: `(step, done)` only grows.
    pub fn progress(&self) -> Option<Progress> {
        self.current().as_ref().map(|c| Progress {
            step: c.step,
            stage: c.stage,
            done: c.done.load(Ordering::Relaxed).min(c.total),
            total: c.total,
        })
    }

    fn current(&self) -> MutexGuard<'_, Option<Current>> {
        self.0
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn check(&self) -> Result<(), Cancelled> {
        if self.is_cancelled() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    /// Starts a stage, unless the job is cancelled. The check is made under the lock:
    /// after `cancel`, whoever sees a stage in `progress` knows no later one starts.
    pub(crate) fn begin(&self, stage: Stage, total: u64) -> Result<Meter<'_>, Cancelled> {
        let done = Arc::new(AtomicU64::new(0));
        {
            let mut current = self.current();
            self.check()?;
            *current = Some(Current {
                step: current.as_ref().map_or(1, |c| c.step + 1),
                stage,
                total,
                done: Arc::clone(&done),
            });
        }
        self.observed();
        Ok(Meter {
            job: self,
            total,
            done,
        })
    }

    #[cfg(not(test))]
    fn observed(&self) {}

    #[cfg(test)]
    fn observed(&self) {
        if let Some(hook) = self.0.hook.get() {
            hook(self);
        }
    }

    /// A job that calls `hook` whenever its progress changes.
    #[cfg(test)]
    pub(crate) fn with_hook(hook: impl Fn(&Job) + Send + Sync + 'static) -> Self {
        let job = Self::new();
        let _ = job.0.hook.set(Box::new(hook));
        job
    }
}

/// How far an operation is, from [`Job::progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Progress {
    /// Number of the stage, from 1. Grows by one with every stage started.
    pub step: u32,
    /// What is being done.
    pub stage: Stage,
    /// Work done in this stage, at most `total`.
    pub done: u64,
    /// Work in this stage, in the unit [`Stage::unit`] gives. It can be zero.
    pub total: u64,
}

/// A stage of an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Stage {
    /// Load: reading the PAR2 files.
    Loading,
    /// Create: looking at the input files.
    Preparing,
    /// Create: reading and hashing the input files, and computing the recovery data
    /// (all of it, or the part that fits in the memory limit).
    Hashing,
    /// Create: writing the PAR2 files.
    Writing,
    /// Create, when the recovery data does not fit in the memory limit: the other
    /// passes over the input files.
    Computing,
    /// Create and repair: waiting for the files to reach the disk.
    Flushing,
    /// Verify: searching the files for slices.
    Scanning,
    /// Verify, when slices are missing: checking them at their original offsets.
    Rechecking,
    /// Verify, when slices are still missing: searching damaged and extra files again.
    Rescanning,
    /// Repair: solving for the missing slices.
    Solving,
    /// Repair: writing the rebuilt files under temporary names.
    Rebuilding,
    /// Repair: checking the rebuilt files.
    Checking,
    /// Repair: moving the files into place. The only stage that cannot be cancelled.
    Committing,
}

impl Stage {
    /// What [`Progress::done`] and [`Progress::total`] count.
    pub fn unit(self) -> Unit {
        match self {
            Self::Preparing | Self::Flushing | Self::Committing => Unit::Files,
            Self::Solving => Unit::Steps,
            _ => Unit::Bytes,
        }
    }
}

/// The stage's name, such as `Loading`.
impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Self::Loading => "Loading",
            Self::Preparing => "Preparing",
            Self::Hashing => "Hashing",
            Self::Writing => "Writing",
            Self::Computing => "Computing",
            Self::Flushing => "Flushing",
            Self::Scanning => "Scanning",
            Self::Rechecking => "Rechecking",
            Self::Rescanning => "Rescanning",
            Self::Solving => "Solving",
            Self::Rebuilding => "Rebuilding",
            Self::Checking => "Checking",
            Self::Committing => "Committing",
        })
    }
}

/// The unit of a stage's work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Unit {
    /// Bytes read or written.
    Bytes,
    /// Files.
    Files,
    /// Equal steps of a computation, with no meaning of their own.
    Steps,
}

/// The job was cancelled. Travels inside an [`io::Error`] through code that only
/// knows I/O errors; the public error types have a `Cancelled` variant for it.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("cancelled")]
pub(crate) struct Cancelled;

impl From<Cancelled> for io::Error {
    fn from(cancelled: Cancelled) -> Self {
        io::Error::other(cancelled)
    }
}

/// Whether an I/O error is a cancellation.
pub(crate) fn is_cancellation(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<Cancelled>())
}

/// Counts the work of one stage. Can be shared by several threads.
pub(crate) struct Meter<'a> {
    job: &'a Job,
    total: u64,
    done: Arc<AtomicU64>,
}

impl fmt::Debug for Meter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Meter({:?} of {})", self.done, self.total)
    }
}

impl Meter<'_> {
    pub(crate) fn check(&self) -> Result<(), Cancelled> {
        self.job.check()
    }

    pub(crate) fn total(&self) -> u64 {
        self.total
    }

    pub(crate) fn add(&self, work: u64) {
        self.done.fetch_add(work, Ordering::Relaxed);
        self.job.observed();
    }

    /// Raises the count to `done`, if it is lower.
    pub(crate) fn raise_to(&self, done: u64) {
        self.done.fetch_max(done, Ordering::Relaxed);
        self.job.observed();
    }

    /// Ends the stage, unless the job is cancelled.
    pub(crate) fn finish(self) -> Result<(), Cancelled> {
        self.check()?;
        self.complete();
        Ok(())
    }

    /// Ends the stage, even if the job is cancelled.
    pub(crate) fn complete(self) {
        self.raise_to(self.total);
    }

    /// A part of the stage's work, `size` units, done by one thread.
    pub(crate) fn share(&self, size: u64) -> Share<'_> {
        Share {
            meter: self,
            size,
            done: 0,
        }
    }
}

/// A part of a stage's work. Never counts more than its size, even when a file grows
/// or is read twice, so that the parts always add up to the total.
#[derive(Debug)]
pub(crate) struct Share<'a> {
    meter: &'a Meter<'a>,
    size: u64,
    done: u64,
}

impl Share<'_> {
    pub(crate) fn check(&self) -> Result<(), Cancelled> {
        self.meter.check()
    }

    /// Counts the work up to `done` units from the start of the part.
    pub(crate) fn advance_to(&mut self, done: u64) {
        let done = done.min(self.size);
        if done > self.done {
            self.meter.add(done - self.done);
            self.done = done;
        }
    }

    pub(crate) fn advance(&mut self, work: u64) {
        self.advance_to(self.done.saturating_add(work));
    }

    /// Counts whatever is left, such as the end of a file that shrank.
    pub(crate) fn complete(mut self) {
        self.advance_to(self.size);
    }
}

/// Reads until `buf` is full or the end of the file; returns the bytes read. Fails
/// with a cancellation when the job is cancelled.
pub(crate) fn read_full(
    reader: &mut impl Read,
    buf: &mut [u8],
    share: &mut Share<'_>,
) -> io::Result<usize> {
    let mut filled = 0;
    for piece in buf.chunks_mut(READ_CHUNK) {
        share.check()?;
        let n = crate::verify::read_full(reader, piece)?;
        share.advance(n as u64);
        filled += n;
        if n < piece.len() {
            break;
        }
    }
    Ok(filled)
}

/// A reader that counts how far into the stream it has read, and that fails when the
/// job is cancelled. Bytes read again are not counted twice.
#[derive(Debug)]
pub(crate) struct CountingReader<'a, R> {
    pub(crate) reader: R,
    pub(crate) share: Share<'a>,
    pub(crate) position: u64,
}

impl<R: Read> Read for CountingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.share.check()?;
        let len = buf.len().min(READ_CHUNK);
        let n = self.reader.read(&mut buf[..len])?;
        self.position += n as u64;
        self.share.advance_to(self.position);
        Ok(n)
    }
}

impl<R: Seek> Seek for CountingReader<'_, R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.position = self.reader.seek(to)?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests;
