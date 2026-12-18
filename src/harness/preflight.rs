//! Running what a launch runs outside any attempt (`launches::Preflight`): a
//! harness's version probe and the operator's `claude_token_command`.
//!
//! Each runs under a keeper like a harness does, because either can fork,
//! with its stdin closed, its output bounded and a deadline. The launch
//! records it before it spawns and answers for its teardown until it
//! settles (`launches::Launch::begin_preflight`), so neither can leave
//! something running behind a launch that certifies as over.

use std::process::Stdio;
use std::time::Duration;

use crate::contained::{Evidence, Settings};
use crate::supervisor::Lifecycle;

/// One command to run, and the bounds it runs in.
pub(super) struct Preflight<'a> {
    pub what: crate::launches::Preflight,
    pub process: crate::keeper::Launch,
    /// Names it in the teardown report.
    pub label: &'a str,
    pub deadline: Duration,
    /// The most either of its streams may hold.
    pub output_max: usize,
    /// Its stderr is this process's own, live, rather than captured.
    pub stderr_inherited: bool,
    pub lifecycle: &'a Lifecycle,
    pub teardown: &'a Settings,
}

/// How it ended.
pub(super) enum Ran {
    /// It was never started, or could not be executed.
    NotStarted,
    /// It was ended at its deadline.
    Timeout,
    Exited {
        status: crate::process::Exit,
        stdout: Drained,
        /// Empty when inherited.
        stderr: Drained,
    },
}

/// Why nothing it did may be read.
#[derive(Debug)]
pub(super) enum Void {
    /// `launch` could not record that it was about to start, so it was not.
    Unrecorded(String),
    /// `hrafnar` was told to stop, before, during or right after it.
    Stopped,
    /// What it started could not be confirmed over.
    TeardownUnknown,
}

/// What one of its streams gave.
#[derive(Default)]
pub(super) struct Drained {
    pub kept: Vec<u8>,
    /// It held more than `Preflight::output_max`; the rest was dropped.
    pub over: bool,
    /// It was read to its end.
    pub whole: bool,
}

/// Run it for `launch` (`None` outside one: a dry run, a listing, a test).
/// What it established is returned only once its teardown is confirmed and
/// recorded, and never when a stop was asked for meanwhile: whatever it
/// printed, nothing may follow it then.
pub(super) async fn run(
    preflight: Preflight<'_>,
    launch: Option<&crate::launches::Launch>,
) -> Result<Ran, Void> {
    let lifecycle = preflight.lifecycle;
    if lifecycle.stop_requested() {
        return Err(Void::Stopped);
    }
    let recorded = match launch {
        Some(launch) => Some(
            launch
                .begin_preflight(preflight.what)
                .map_err(|e| Void::Unrecorded(e.to_string()))?,
        ),
        None => None,
    };
    let evidence = Evidence::default();
    let ran = execute(preflight, &evidence).await;
    let teardown = evidence.verdict();
    let over = teardown.is_ok();
    if let Some(recorded) = recorded {
        recorded.over(teardown);
    }
    if lifecycle.stop_requested() {
        return Err(Void::Stopped);
    }
    if !over {
        return Err(Void::TeardownUnknown);
    }
    Ok(ran)
}

async fn execute(preflight: Preflight<'_>, evidence: &Evidence) -> Ran {
    let Preflight {
        process,
        label,
        deadline,
        output_max,
        stderr_inherited,
        lifecycle,
        teardown,
        ..
    } = preflight;
    let stderr = if stderr_inherited {
        Stdio::inherit()
    } else {
        Stdio::piped()
    };
    // Never our stdin: a command that reads it would block, and could eat
    // the prompt.
    let Ok(mut contained) = crate::contained::spawn_with_stderr(
        lifecycle,
        process,
        Stdio::null(),
        stderr,
        teardown,
        label,
        None,
        Some(evidence),
    ) else {
        return Ran::NotStarted;
    };
    let stdout = contained.child.stdout.take();
    let stderr = contained.child.stderr.take();
    let mut stop = lifecycle.subscribe();
    let run = async {
        let launched = contained.go().await.is_ok();
        if !launched {
            // A keeper refused its launch byte still waits for one.
            contained.terminate();
        }
        let (stdout, stderr, status) = tokio::join!(
            drain(stdout, output_max),
            drain(stderr, output_max),
            contained.wait()
        );
        (launched, stdout, stderr, status)
    };
    let ended = tokio::select! {
        done = tokio::time::timeout(deadline, run) => done.ok(),
        _ = stop.wait_for(|stopped| *stopped) => None,
    };
    let Some((launched, stdout, stderr, status)) = ended else {
        // Given the keeper's own teardown bound; past that `contained` is
        // dropped, which records an unknown outcome.
        contained.terminate();
        if let Ok(status) = tokio::time::timeout(teardown.terminate_bound(), contained.wait()).await
        {
            contained.finish(&status).await;
        }
        return Ran::Timeout;
    };
    let finished = contained.finish(&status).await;
    if !launched {
        return Ran::NotStarted;
    }
    Ran::Exited {
        status: finished.status,
        stdout,
        stderr,
    }
}

/// Read `pipe` to its end, keeping at most `max`: a command blocked on a
/// full pipe would never exit, and its keeper never start the teardown.
async fn drain<R: tokio::io::AsyncRead + Unpin>(pipe: Option<R>, max: usize) -> Drained {
    use tokio::io::AsyncReadExt;
    let mut out = Drained::default();
    let Some(mut pipe) = pipe else {
        return out;
    };
    let mut chunk = [0u8; 1024];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) => {
                out.whole = true;
                return out;
            }
            Ok(n) => {
                let room = max.saturating_sub(out.kept.len());
                out.over |= n > room;
                out.kept.extend_from_slice(&chunk[..n.min(room)]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return out,
        }
    }
}
