//! The progress bar and Ctrl-C: one thread that watches the [`Job`] of a command.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use oxipar_core::{Job, Progress, Stage, Unit};
use signal_hook::consts::SIGINT;

/// Time between two looks at the job.
const TICK: Duration = Duration::from_millis(100);
/// Shorter operations show no bar.
const BAR_DELAY: Duration = Duration::from_millis(500);
/// No estimate of the time left before a stage has run this long.
const ESTIMATE_DELAY: Duration = Duration::from_secs(2);
/// Characters between the brackets.
const BAR_WIDTH: usize = 14;

/// Watches the work of a command, from its start to the end of the process.
#[derive(Debug)]
pub struct Watcher {
    shared: Arc<Shared>,
    /// Dropped to stop the thread.
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct Shared {
    job: Job,
    /// Set by the signal handler.
    signal: Arc<AtomicBool>,
    bar: Mutex<Bar>,
}

/// What is on the terminal. Only drawn while an operation runs, so it never mixes
/// with the output of the command.
#[derive(Debug, Default)]
struct Bar {
    enabled: bool,
    /// When the current operation started.
    running: Option<Instant>,
    /// The number of the current stage, and when it was first seen.
    stage: Option<(u32, Instant)>,
    /// Characters of the line on screen.
    drawn: usize,
}

impl Watcher {
    /// Starts watching. With `bar`, shows the progress when stderr is a terminal.
    pub fn start(bar: bool) -> Self {
        let shared = Arc::new(Shared {
            job: Job::new(),
            signal: Arc::new(AtomicBool::new(false)),
            bar: Mutex::new(Bar {
                enabled: bar && std::io::stderr().is_terminal(),
                ..Bar::default()
            }),
        });
        let (stop, stopped) = mpsc::channel();
        let thread = {
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                let mut presses = 0;
                while stopped.recv_timeout(TICK) == Err(mpsc::RecvTimeoutError::Timeout) {
                    if shared.take_signal() {
                        presses += 1;
                    }
                    // The job is cancelled by now: if it is not moving files into
                    // place at this point, it will not start to.
                    let stage = shared.job.progress().map(|p| p.stage);
                    if presses > 1 && stage != Some(Stage::Committing) {
                        shared.bar().clear();
                        end_as_interrupted();
                    }
                    shared.bar().draw(&shared.job);
                }
            })
        };
        // Without a handler, Ctrl-C ends the process at once, as it always did.
        let _ = signal_hook::flag::register(SIGINT, Arc::clone(&shared.signal));
        Self {
            shared,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    /// Runs one operation of the job, with its progress on screen.
    pub fn run<T>(&self, operation: impl FnOnce(&Job) -> T) -> T {
        self.shared.bar().running = Some(Instant::now());
        let result = operation(&self.shared.job);
        let mut bar = self.shared.bar();
        bar.running = None;
        bar.clear();
        result
    }

    /// Whether Ctrl-C was pressed.
    pub fn interrupted(&self) -> bool {
        self.shared.take_signal();
        self.shared.job.is_cancelled()
    }

    /// Stops watching. If Ctrl-C was pressed, ends the process as interrupted.
    pub fn finish(mut self) {
        self.stop = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if self.interrupted() {
            end_as_interrupted();
        }
    }
}

impl Shared {
    fn bar(&self) -> MutexGuard<'_, Bar> {
        self.bar.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Cancels the job if Ctrl-C was pressed since the last call.
    fn take_signal(&self) -> bool {
        let pressed = self.signal.load(Ordering::SeqCst);
        if pressed {
            self.job.cancel();
            self.signal.store(false, Ordering::SeqCst);
        }
        pressed
    }
}

/// Ends the process the way Ctrl-C does without a handler, so that the shell sees it
/// and also stops a loop or a script.
fn end_as_interrupted() -> ! {
    #[cfg(unix)]
    let _ = signal_hook::low_level::emulate_default_handler(SIGINT);
    std::process::exit(130)
}

impl Bar {
    fn draw(&mut self, job: &Job) {
        let Some(started) = self.running.filter(|_| self.enabled) else {
            return;
        };
        if started.elapsed() < BAR_DELAY {
            return;
        }
        let line = if job.is_cancelled() {
            "Interrupted: cleaning up...".to_owned()
        } else {
            let Some(p) = job.progress() else { return };
            let since = match self.stage {
                Some((step, since)) if step == p.step => since,
                _ => {
                    let now = Instant::now();
                    self.stage = Some((p.step, now));
                    now
                }
            };
            render(&p, since.elapsed())
        };
        self.show(&line);
    }

    /// Replaces the line on screen. Failing to write to the terminal is not a reason
    /// to stop the work.
    fn show(&mut self, line: &str) {
        let width = self.drawn;
        let mut stderr = std::io::stderr().lock();
        let _ = write!(stderr, "\r{line:<width$}").and_then(|()| stderr.flush());
        self.drawn = line.chars().count();
    }

    fn clear(&mut self) {
        if self.drawn > 0 {
            self.show("");
            let _ = std::io::stderr().write_all(b"\r");
        }
    }
}

/// One line, under 80 characters: the stage, the bar, and what is known of the
/// amount, the speed and the time left in this stage.
fn render(p: &Progress, elapsed: Duration) -> String {
    let fraction = if p.total == 0 {
        1.0
    } else {
        p.done as f64 / p.total as f64
    };
    // Rounded down: 100% means that the stage is over.
    let percent = (fraction * 100.0) as u32;
    let filled = (fraction * BAR_WIDTH as f64) as usize;
    let mut line = format!(
        "{:<10} {percent:>3}% [{:<BAR_WIDTH$}]",
        p.stage,
        "=".repeat(filled)
    );
    let seconds = elapsed.as_secs_f64();
    match p.stage.unit() {
        Unit::Bytes => {
            line += &format!("  {}", amount(p.done, p.total));
            if seconds > 0.5 {
                line += &format!("  {:.0} MiB/s", p.done as f64 / seconds / MIB);
            }
        }
        Unit::Files => line += &format!("  {} of {} files", p.done, p.total),
        _ => {}
    }
    if elapsed >= ESTIMATE_DELAY && p.done > 0 && p.done < p.total {
        let left = seconds * (1.0 - fraction) / fraction;
        line += &format!("  {} left", duration(left));
    }
    line
}

const MIB: f64 = 1048576.0;

/// `done` and `total` in the unit that suits the total.
fn amount(done: u64, total: u64) -> String {
    let (done, total) = (done as f64 / MIB, total as f64 / MIB);
    const GIB: f64 = 1024.0;
    const TIB: f64 = 1024.0 * GIB;
    if total >= TIB {
        format!("{:.2} of {:.2} TiB", done / TIB, total / TIB)
    } else if total >= GIB {
        format!("{:.1} of {:.1} GiB", done / GIB, total / GIB)
    } else {
        format!("{done:.0} of {total:.0} MiB")
    }
}

/// `m:ss`, or `h:mm:ss` from one hour on.
fn duration(seconds: f64) -> String {
    let s = seconds.ceil() as u64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A progress of the library, whose fields cannot be set from here.
    fn progress(stage: Stage, done: u64, total: u64) -> Progress {
        let job = Job::new();
        let _ = oxipar_core::load_files::<&str>(&[], &job);
        let mut p = job.progress().unwrap();
        (p.stage, p.done, p.total) = (stage, done, total);
        p
    }

    #[test]
    fn lines() {
        let line = |stage, done, total, seconds| {
            render(
                &progress(stage, done, total),
                Duration::from_secs_f64(seconds),
            )
        };
        const M: u64 = 1 << 20;
        assert_eq!(
            line(Stage::Hashing, 30 * 1024 * M, 73 * 1024 * M, 300.0),
            "Hashing     41% [=====         ]  30.0 of 73.0 GiB  102 MiB/s  7:11 left"
        );
        assert_eq!(
            line(Stage::Scanning, 100 * M, 101 * M - 1, 1.0),
            "Scanning    99% [============= ]  100 of 101 MiB  100 MiB/s"
        );
        assert_eq!(
            line(Stage::Flushing, 1, 4, 3.0),
            "Flushing    25% [===           ]  1 of 4 files  0:09 left"
        );
        assert_eq!(
            line(Stage::Solving, 5, 5, 3.0),
            "Solving    100% [==============]"
        );
        assert_eq!(
            line(Stage::Loading, 0, 0, 0.0),
            "Loading    100% [==============]  0 of 0 MiB"
        );
    }

    #[test]
    fn durations() {
        assert_eq!(duration(0.2), "0:01");
        assert_eq!(duration(61.0), "1:01");
        assert_eq!(duration(3661.0), "1:01:01");
    }

    #[test]
    fn realistic_lines_fit_in_80_columns() {
        const G: u64 = 1 << 30;
        for (done, total, seconds) in [(200, 1023, 200), (800, 1023, 2000), (3000, 99_000, 4000)] {
            let p = progress(Stage::Rechecking, done * G, total * G);
            let line = render(&p, Duration::from_secs(seconds));
            assert!(line.len() < 80, "{} {line}", line.len());
        }
    }
}
