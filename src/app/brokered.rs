//! Relayed commands: a nested `hrafnar` inside a session hands its command
//! to the outer one (`crate::broker`), and this runs it.
//!
//! The command runs as an ordinary `hrafnar` process outside the sandbox,
//! with the arguments, working directory and stdin the nested call had, and
//! this process's environment. That is the whole point: a nested call does
//! exactly what the same call does typed by hand. The relayed `hrafnar`
//! serves a broker of its own, so what it launches can nest further.
//!
//! Stopping a relayed command goes through the same signals an operator
//! would use: SIGINT ends its turns and records them, a second signal tears
//! its runs down, and SIGKILL is the last resort.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::broker::wire::{Reply, Request};
use crate::broker::{self, Caller, Executor};
use crate::supervisor::Lifecycle;

/// How long a relayed command gets after each signal before the next.
const SIGNAL_GRACE: Duration = Duration::from_secs(30);

/// Start the broker for a run, or say why not and run without one: a run
/// works without it, only nested calls inside it do not.
pub(super) fn start(data: &crate::data::DataDir, lifecycle: &Lifecycle) -> Option<broker::Broker> {
    let dir = data.root()?.join("broker");
    let base = data.absolute_base();
    let exec: Executor = Arc::new(move |request, caller, scope| {
        let base = base.clone();
        Box::pin(async move { relay(request, &caller, base.as_deref(), scope).await })
    });
    match broker::Broker::start(&dir, lifecycle, exec) {
        Ok(broker) => Some(broker),
        Err(e) => {
            eprintln!("warning: nested hrafnar calls unavailable for this run: {e}");
            None
        }
    }
}

fn failed(why: impl std::fmt::Display) -> Reply {
    Reply {
        stdout: String::new(),
        stderr: format!("error: {why}\n"),
        code: crate::exit::CommandExit::Failed.code(),
    }
}

fn signal(child: &tokio::process::Child, sig: libc::c_int) {
    if let Some(pid) = child.id().and_then(|p| libc::pid_t::try_from(p).ok()) {
        // SAFETY: signalling our own unreaped child.
        unsafe { libc::kill(pid, sig) };
    }
}

async fn relay(
    request: Request,
    caller: &Caller,
    data_base: Option<&std::path::Path>,
    scope: Lifecycle,
) -> Reply {
    let hello = request.hello;
    let mut command = tokio::process::Command::new("/proc/self/exe");
    command
        .args(&hello.args)
        .current_dir(&hello.cwd)
        // An ordinary `hrafnar` from here on, one level deeper.
        .env_remove(broker::client::ENV)
        .env(broker::DEPTH_ENV, (caller.depth + 1).to_string())
        // Where it came from, stamped from the registration rather than from
        // anything in the request, so whatever it records names its parent
        // run, and in the same store as that parent.
        .env(broker::PARENT_ENV, caller.run_id.as_str());
    let (runs, launches) = broker::lineage_for(caller);
    command
        .env(broker::ANCESTOR_RUNS_ENV, runs)
        .env(broker::ANCESTOR_LAUNCHES_ENV, launches);
    match data_base {
        Some(base) => command.env(broker::DATA_ENV, base),
        None => command.env_remove(broker::DATA_ENV),
    };
    // A relay dropped before its child is reaped (a panic, an abort) kills
    // the child rather than leaving it to admit launches nobody waits for;
    // that ending is still reported as unconfirmed.
    command.kill_on_drop(true);
    command
        .stdin(if hello.stdin {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return failed(format!("could not start hrafnar: {e}")),
    };
    // Settles `exit_unconfirmed` on every path out that does not reach a
    // confirmed wait, a panic included.
    let mut confirmed = Unconfirmed(Some(caller));
    if let Some(mut stdin) = child.stdin.take() {
        let prompt = request.prompt.into_bytes();
        tokio::spawn(async move {
            let _ = stdin.write_all(&prompt).await;
        });
    }
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    });
    let err = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(s) = stderr.as_mut() {
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    });

    let mut stop = scope.subscribe();
    let finished = tokio::select! {
        status = child.wait() => Some(status),
        _ = stop.wait_for(|s| *s) => None,
    };
    let status = match finished {
        Some(status) => status,
        None => {
            // The session that asked has ended, or this hrafnar is stopping:
            // end the command's turns as Ctrl-C would, then escalate if it
            // does not finish.
            signal(&child, libc::SIGINT);
            for next in [libc::SIGTERM, libc::SIGKILL] {
                if tokio::time::timeout(SIGNAL_GRACE, child.wait())
                    .await
                    .is_ok()
                {
                    break;
                }
                signal(&child, next);
            }
            child.wait().await
        }
    };
    let stdout = String::from_utf8_lossy(&out.await.unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err.await.unwrap_or_default()).into_owned();
    let code = match status {
        Ok(status) => {
            // Reaped: it can admit nothing more.
            confirmed.0 = None;
            use std::os::unix::process::ExitStatusExt;
            status
                .code()
                .or_else(|| status.signal().map(|s| 128 + s))
                .unwrap_or(1)
        }
        // Its exit was never observed, so it may still be running and still
        // admit nested launches under this caller; the guard says so.
        Err(e) => return failed(format!("lost track of hrafnar: {e}")),
    };
    Reply {
        stdout,
        stderr,
        code,
    }
}

/// Marks its caller's request as ended unconfirmed when dropped armed.
struct Unconfirmed<'a>(Option<&'a Caller>);

impl Drop for Unconfirmed<'_> {
    fn drop(&mut self) {
        if let Some(caller) = self.0 {
            caller.exit_unconfirmed();
        }
    }
}
