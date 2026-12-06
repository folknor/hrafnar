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
//! else to go.
//!
//! Text is formatted before a stream's lock is taken, so a `Display` that
//! prints or panics cannot deadlock or poison the sink.

use std::io::Write as _;
use std::sync::{Mutex, PoisonError};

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

/// Write `text` to stderr, ignoring any failure.
#[allow(clippy::disallowed_methods)]
pub fn stderr(text: &str) {
    if text.is_empty() {
        return;
    }
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes()).and_then(|()| err.flush());
}

/// Whether stdout still takes writes: a view can stop producing what nobody
/// will read.
pub fn stdout_open() -> bool {
    matches!(
        *STDOUT.lock().unwrap_or_else(PoisonError::into_inner),
        Sink::Open
    )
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
}
