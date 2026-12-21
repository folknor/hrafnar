//! The process's own stdout and stderr. Every byte `hrafnar` prints goes
//! through here, by `outln!`, `out!`, `errln!` and `err!`; clippy's
//! `print_stdout`, `print_stderr` and `disallowed_methods` (`clippy.toml`)
//! refuse any other route.
//!
//! The Rust runtime ignores SIGPIPE, so `println!` on a closed pipe
//! (`hrafnar sessions | head`) panics. Here a failed write is a fact about
//! delivery that the command decides on, never a panic and never an early
//! exit: a run that has recorded its turn still owes its teardown verdict and
//! its launch seal.
//!
//! stdout: the first failed write ends delivery for good, so a truncated
//! document is never appended to and `hrafnar` issues no further stdout
//! writes. A closed pipe is the reader's choice and leaves the command's
//! status alone. Any other failure is held for `app::run`, which fails an
//! otherwise successful command before sealing its launch and reports the
//! error after, so a stalled stderr cannot hold up the record. Every write
//! flushes, so a buffered error surfaces at the call that caused it, in time
//! for that verdict.
//!
//! stderr is best effort: a diagnostic that cannot be written has nowhere
//! else to go. It also never holds the process up: its reader can be alive and
//! no longer reading, and a write to a full pipe then blocks for good, in
//! front of a teardown or a launch's seal. So one thread writes everything, in
//! order. Only clap's usage errors go around it (`exit_with_clap`), before
//! there is anything to hold up. `errln!` waits for its own
//! text, which keeps it in order with stdout, but at most
//! `timings::STDERR_WAIT`; once that has passed, nothing waits again until the
//! thread has caught up. Teardown and exit use `post`, which never waits. Text
//! queued behind a slow reader is kept, so whoever ends the process decides
//! how long to wait for it (`drained`). A thread rather than a non-blocking
//! or polled write: `O_NONBLOCK` would change the caller's descriptor too, and
//! after a poll another writer can still fill the pipe.
//!
//! Text is formatted before a stream's lock is taken, so a `Display` that
//! prints or panics cannot deadlock or poison the sink.

use std::io::Write as _;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

enum Sink {
    Open,
    Closed,
    /// The error is taken once, by `settle`.
    Failed(Option<std::io::Error>),
}

static STDOUT: Mutex<Sink> = Mutex::new(Sink::Open);

/// Print to stdout, newline included in `text` if wanted.
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::out::stdout(&::std::format!($($arg)*))
    };
}

/// Print a line to stdout.
#[macro_export]
macro_rules! outln {
    () => {
        $crate::out::stdout("\n")
    };
    ($($arg:tt)*) => {
        $crate::out::stdout(&{
            let mut line = ::std::format!($($arg)*);
            line.push('\n');
            line
        })
    };
}

/// Print to stderr, best effort.
#[macro_export]
macro_rules! err {
    ($($arg:tt)*) => {
        $crate::out::stderr(&::std::format!($($arg)*))
    };
}

/// Print a line to stderr, best effort.
#[macro_export]
macro_rules! errln {
    () => {
        $crate::out::stderr("\n")
    };
    ($($arg:tt)*) => {
        $crate::out::stderr(&{
            let mut line = ::std::format!($($arg)*);
            line.push('\n');
            line
        })
    };
}

/// Write `text` to stdout and flush, unless delivery has already ended.
#[allow(clippy::disallowed_methods)]
pub fn stdout(text: &str) {
    if text.is_empty() {
        return;
    }
    let mut sink = STDOUT.lock().unwrap_or_else(PoisonError::into_inner);
    if !matches!(*sink, Sink::Open) {
        return;
    }
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        *sink = if e.kind() == std::io::ErrorKind::BrokenPipe {
            Sink::Closed
        } else {
            Sink::Failed(Some(e))
        };
    }
}

/// Write bytes another hrafnar printed to its stdout (`remote`), as `stdout`
/// writes text: a closed pipe ends delivery, and the bytes after it are
/// dropped.
#[allow(clippy::disallowed_methods)]
pub fn stdout_bytes(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let mut sink = STDOUT.lock().unwrap_or_else(PoisonError::into_inner);
    if !matches!(*sink, Sink::Open) {
        return;
    }
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(bytes).and_then(|()| out.flush()) {
        *sink = if e.kind() == std::io::ErrorKind::BrokenPipe {
            Sink::Closed
        } else {
            Sink::Failed(Some(e))
        };
    }
}

/// Queue bytes another hrafnar printed to its stderr (`remote`), as `post`
/// queues text: never waiting for a reader.
pub fn post_bytes(bytes: &[u8]) {
    post(&String::from_utf8_lossy(bytes));
}

/// Descriptor 2 itself: std's stderr would hold its lock for as long as a
/// write blocks, and anything in the process taking that lock would block too.
struct Descriptor;

impl std::io::Write for Descriptor {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // SAFETY: writes from a live buffer to a descriptor nothing closes.
        let n = unsafe { libc::write(libc::STDERR_FILENO, bytes.as_ptr().cast(), bytes.len()) };
        usize::try_from(n).map_err(|_| std::io::Error::last_os_error())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Queue {
    text: Vec<u8>,
    /// Bytes ever queued, and how many of those the writer is done with.
    queued: u64,
    done: u64,
    /// Somebody waited `STDERR_WAIT` in vain and the writer has not caught up
    /// since.
    stalled: bool,
}

/// Text on its way to a descriptor, written by a thread of its own. Nothing
/// done under the lock can panic, so the panic hook can always take it.
#[derive(Default)]
struct Outlet {
    queue: Mutex<Queue>,
    more: Condvar,
    progress: Condvar,
    async_progress: tokio::sync::Notify,
}

impl Outlet {
    fn start(mut to: impl std::io::Write + Send + 'static) -> std::io::Result<Arc<Self>> {
        let outlet = Arc::new(Self::default());
        let writer = Arc::clone(&outlet);
        std::thread::Builder::new()
            .name("stderr".into())
            .spawn(move || {
                loop {
                    let mut queue = writer
                        .more
                        .wait_while(writer.lock(), |q| q.text.is_empty())
                        .unwrap_or_else(PoisonError::into_inner);
                    let text = std::mem::take(&mut queue.text);
                    drop(queue);
                    let _ = to.write_all(&text).and_then(|()| to.flush());
                    let mut queue = writer.lock();
                    queue.done += text.len() as u64;
                    queue.stalled &= queue.done < queue.queued;
                    drop(queue);
                    writer.progress.notify_all();
                    writer.async_progress.notify_waiters();
                }
            })?;
        Ok(outlet)
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `text`; returns the count `Queue::done` reaches once it is out.
    fn post(&self, text: &str) -> u64 {
        let mut queue = self.lock();
        queue.text.extend_from_slice(text.as_bytes());
        queue.queued += text.len() as u64;
        self.more.notify_one();
        queue.queued
    }

    /// Queue `text` and wait for it to be out, at most `bound`, and not at
    /// all behind a stall.
    fn write(&self, text: &str, bound: Duration) {
        let end = self.post(text);
        let (mut queue, _) = self
            .progress
            .wait_timeout_while(self.lock(), bound, |q| q.done < end && !q.stalled)
            .unwrap_or_else(PoisonError::into_inner);
        if queue.done < end && !queue.stalled {
            queue.stalled = true;
            drop(queue);
            // Whoever began waiting later has waited on the same stall.
            self.progress.notify_all();
        }
    }

    fn is_drained(&self) -> bool {
        let queue = self.lock();
        queue.done == queue.queued
    }

    async fn drained(&self) {
        loop {
            let progress = self.async_progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            if self.is_drained() {
                return;
            }
            progress.await;
        }
    }
}

/// `None` when its thread could not be started. `init` starts it before the
/// tokio runtime, which needs threads of its own, so a command that gets as
/// far as having something to tear down has it.
fn outlet() -> Option<&'static Outlet> {
    static STDERR: OnceLock<Option<Arc<Outlet>>> = OnceLock::new();
    STDERR
        .get_or_init(|| Outlet::start(Descriptor).ok())
        .as_deref()
}

/// Write `text` to stderr, ignoring any failure, and wait for it within
/// bounds (see the module docs).
pub fn stderr(text: &str) {
    if text.is_empty() {
        return;
    }
    match outlet() {
        Some(outlet) => outlet.write(text, crate::timings::STDERR_WAIT),
        None => {
            let _ = Descriptor.write_all(text.as_bytes());
        }
    }
}

/// Queue `text` for stderr without waiting for it: for code that a reader
/// that stopped reading must not delay at all.
pub fn post(text: &str) {
    match outlet() {
        Some(outlet) => {
            outlet.post(text);
        }
        None => stderr(text),
    }
}

/// Resolves once everything queued for stderr has been written. Never, if its
/// reader has stopped reading: select it against whatever ends the wait.
pub async fn drained() {
    if let Some(outlet) = outlet() {
        outlet.drained().await;
    }
}

/// Start the stderr writer, and have panics print through it. The default
/// hook writes to stderr itself: on a full pipe it would block before the
/// panic unwinds, and the launch it ends would never be sealed.
pub fn init() {
    let _ = outlet();
    std::panic::set_hook(Box::new(|info| {
        use std::backtrace::{Backtrace, BacktraceStatus};
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        let backtrace = Backtrace::capture();
        let trace = if backtrace.status() == BacktraceStatus::Captured {
            format!("stack backtrace:\n{backtrace}")
        } else {
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"
                .to_string()
        };
        post(&format!("\nthread '{name}' {info}\n{trace}\n"));
    }));
}

/// Held by `main` for its whole body: a panic out of it ends the process with
/// nobody left to wait for what the panic printed.
pub struct FlushOnPanic;

impl Drop for FlushOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(outlet) = outlet()
        {
            let _ = outlet.progress.wait_timeout_while(
                outlet.lock(),
                crate::timings::STDERR_WAIT,
                |q| q.done < q.queued,
            );
        }
    }
}

/// Whether stdout still takes writes: a view can stop producing what nobody
/// will read.
pub fn stdout_open() -> bool {
    matches!(
        *STDOUT.lock().unwrap_or_else(PoisonError::into_inner),
        Sink::Open
    )
}

/// Wait between snapshots, returning false if the reader left. An idle
/// stream may never write again to discover a broken pipe.
pub(crate) fn reader_still_connected(interval: Duration) -> std::io::Result<bool> {
    // The remote client's writer may hold the lock on a full pipe. Its
    // heartbeat and signal loop must never wait for that write.
    if STDOUT
        .try_lock()
        .is_ok_and(|sink| !matches!(*sink, Sink::Open))
    {
        return Ok(false);
    }
    let mut fd = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        // Only errors and hangups, never ordinary write readiness.
        events: 0,
        revents: 0,
    };
    let ms = i32::try_from(interval.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: one writable pollfd, valid for the duration of the call.
    match unsafe { libc::poll(&mut fd, 1, ms) } {
        0 => Ok(true),
        -1 => {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                Ok(true)
            } else {
                Err(error)
            }
        }
        _ => Ok(false),
    }
}

/// The command's status once its stdout delivery is known, and the write
/// error to report, if any. A closed pipe changes nothing. A failed delivery
/// turns a success into a failure, since the caller did not get what it ran
/// for; a failure, a usage error or leftovers keep their own status, which
/// says more. Called once, before the launch is sealed.
pub fn settle(
    result: anyhow::Result<crate::exit::CommandExit>,
) -> (
    anyhow::Result<crate::exit::CommandExit>,
    Option<std::io::Error>,
) {
    let error = match &mut *STDOUT.lock().unwrap_or_else(PoisonError::into_inner) {
        Sink::Failed(error) => error.take(),
        Sink::Open | Sink::Closed => None,
    };
    fold(result, error)
}

fn fold(
    result: anyhow::Result<crate::exit::CommandExit>,
    error: Option<std::io::Error>,
) -> (
    anyhow::Result<crate::exit::CommandExit>,
    Option<std::io::Error>,
) {
    use crate::exit::CommandExit;
    match (result, error) {
        (Ok(CommandExit::Success), Some(e)) => (Ok(CommandExit::Failed), Some(e)),
        (result, error) => (result, error),
    }
}

/// Print a clap parse result (help, or a usage error) and exit with clap's
/// status. clap writes stdout itself without flushing, so the flush here is
/// what makes a failed write visible; help that could not be written fails
/// the command, while a closed pipe and stderr-bound errors keep clap's code.
#[allow(clippy::disallowed_methods)]
pub fn exit_with_clap(e: &clap::Error) -> ! {
    let code = e.exit_code();
    let printed = e.print().and_then(|()| std::io::stdout().flush());
    let code = match printed {
        Err(err) if err.kind() != std::io::ErrorKind::BrokenPipe && !e.use_stderr() => {
            crate::exit::CommandExit::Failed.code()
        }
        _ => code,
    };
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit::CommandExit;

    #[test]
    fn a_failed_delivery_fails_only_a_success() {
        let status = |result: CommandExit, failed: bool| {
            let error = failed.then(|| std::io::Error::other("disk full"));
            let (folded, kept) = fold(Ok(result), error);
            assert_eq!(kept.is_some(), failed, "the error is kept for the report");
            folded.expect("an Ok stays Ok")
        };
        assert_eq!(status(CommandExit::Success, true), CommandExit::Failed);
        assert_eq!(status(CommandExit::Usage, true), CommandExit::Usage);
        assert_eq!(
            status(CommandExit::LeftRunning, true),
            CommandExit::LeftRunning
        );
        assert_eq!(status(CommandExit::Success, false), CommandExit::Success);
    }

    /// More than a pipe holds.
    const FLOOD: usize = 1 << 20;

    /// A reader that stopped reading costs one bounded wait, not one per
    /// message, and loses nothing once it reads again.
    #[tokio::test]
    async fn a_stalled_reader_is_waited_for_once_and_loses_nothing() {
        use std::io::Read as _;
        let (mut reader, writer) = std::io::pipe().expect("pipe");
        let outlet = Outlet::start(writer).expect("writer thread");
        let bound = Duration::from_millis(200);
        let started = std::time::Instant::now();
        outlet.write(&"x".repeat(FLOOD), bound);
        assert!(started.elapsed() >= bound, "the first write is waited for");

        let started = std::time::Instant::now();
        outlet.write("second\n", Duration::from_secs(60));
        outlet.post("third\n");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), outlet.drained())
                .await
                .is_err(),
            "nobody has read anything"
        );

        let expected = FLOOD + "second\nthird\n".len();
        let read = std::thread::spawn(move || {
            let mut text = vec![0; expected];
            reader.read_exact(&mut text).expect("all of it");
            text
        });
        outlet.drained().await;
        let text = read.join().expect("reader");
        assert!(text.ends_with(b"xsecond\nthird\n"), "in order");
        assert!(!outlet.lock().stalled, "caught up, so waited for again");
    }

    /// Everyone waiting when the stall is declared stops waiting with it.
    #[test]
    fn a_stall_ends_every_wait_in_progress() {
        let (_reader, writer) = std::io::pipe().expect("pipe");
        let outlet = Outlet::start(writer).expect("writer thread");
        outlet.post(&"x".repeat(FLOOD));
        let other = Arc::clone(&outlet);
        let waiting = std::thread::spawn(move || other.write("b", Duration::from_secs(60)));
        outlet.write("a", Duration::from_millis(100));
        let started = std::time::Instant::now();
        waiting.join().expect("the other writer");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_failed_write_counts_as_done() {
        let (reader, writer) = std::io::pipe().expect("pipe");
        drop(reader);
        let outlet = Outlet::start(writer).expect("writer thread");
        outlet.write("nobody reads this", Duration::from_secs(60));
        outlet.drained().await;
    }
}
