//! The operator's instructions, read from stdin: required for a run or a
//! message, and capped at `MAX_STDIN_BYTES`.

use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Read};

use crate::supervisor::Lifecycle;

pub const MAX_STDIN_BYTES: usize = 20_000;

/// `nothing` says what a stop during the read left undone.
pub async fn read_stdin(lifecycle: &Lifecycle, nothing: &str) -> Result<String> {
    match read_stdin_optional(lifecycle, nothing).await? {
        Some(s) => Ok(s),
        None => bail!(
            "no instructions provided on stdin\n\n\
             Pipe your instructions via stdin, e.g.:\n  \
             echo \"review for security issues\" | hrafnar"
        ),
    }
}

/// Read stdin if piped; return None if stdin is a terminal or empty.
///
/// `is_terminal()` alone is not enough: when invoked from a non-interactive
/// parent (Claude Code's Bash tool, scripts, CI, xargs), stdin is not a TTY
/// but also has no data. Treat an empty read as "no input."
pub async fn read_stdin_optional(lifecycle: &Lifecycle, nothing: &str) -> Result<Option<String>> {
    if std::io::stdin().is_terminal() {
        return Ok(None);
    }
    read_until_stopped(std::io::stdin(), lifecycle, nothing).await
}

/// Read `source` to its end, unless `lifecycle` is told to stop first: its
/// writer can keep it open for as long as it likes.
///
/// A blocking read cannot be given up, so it is made on a thread of its own,
/// which a stop leaves behind for the process's exit to end. Not a tokio
/// blocking task, which runtime shutdown would wait for, and not a
/// non-blocking or polled read: `O_NONBLOCK` would change the caller's
/// descriptor too, after a poll another reader can still empty the pipe, and
/// epoll takes no regular file.
async fn read_until_stopped(
    source: impl Read + Send + 'static,
    lifecycle: &Lifecycle,
    nothing: &str,
) -> Result<Option<String>> {
    let stopped = || lifecycle.stopped(|cause| format!("{cause}.\n  {nothing}"));
    if lifecycle.stop_requested() {
        return Err(stopped());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || {
            let _ = tx.send(read_capped(source));
        })
        .context("failed to start reading stdin")?;
    let mut stop = lifecycle.subscribe();
    tokio::select! {
        biased;
        _ = stop.wait_for(|s| *s) => Err(stopped()),
        read = rx => read.context("the stdin reader died")?,
    }
}

pub(crate) fn read_capped(source: impl Read) -> Result<Option<String>> {
    let mut buf = String::new();
    source
        .take(MAX_STDIN_BYTES as u64 + 1)
        .read_to_string(&mut buf)
        .context("failed to read from stdin")?;
    if buf.len() > MAX_STDIN_BYTES {
        bail!("stdin instructions exceed {MAX_STDIN_BYTES} byte limit");
    }
    if buf.is_empty() {
        return Ok(None);
    }
    Ok(Some(buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::{StopCause, Stopped};

    #[tokio::test]
    async fn a_stop_ends_the_read_while_the_writer_holds_the_pipe_open() {
        let (reader, _writer) = std::io::pipe().expect("pipe");
        let lifecycle = Lifecycle::default();
        let reading = tokio::spawn({
            let lifecycle = lifecycle.clone();
            async move { read_until_stopped(reader, &lifecycle, "Nothing was sent.").await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!reading.is_finished());
        lifecycle.stop_for(StopCause::Deadline { secs: 9 });
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), reading)
            .await
            .expect("the read ended")
            .expect("no panic")
            .expect_err("stopped");
        let stopped = err.downcast_ref::<Stopped>().expect("typed");
        assert_eq!(stopped.cause(), StopCause::Deadline { secs: 9 });
        assert!(err.to_string().ends_with("Nothing was sent."), "{err}");
    }

    #[tokio::test]
    async fn what_was_piped_is_read_whole_and_held_to_the_limit() {
        let lifecycle = Lifecycle::default();
        let read = async |text: String| {
            read_until_stopped(std::io::Cursor::new(text), &lifecycle, "").await
        };
        let full = "x".repeat(MAX_STDIN_BYTES);
        assert_eq!(read(full.clone()).await.expect("fits"), Some(full.clone()));
        assert!(read(full + "x").await.is_err());
        assert_eq!(read(String::new()).await.expect("empty"), None);
    }
}
