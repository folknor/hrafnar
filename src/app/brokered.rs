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

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::broker::wire::{self, Reply, Request, ServerPacket};
use crate::broker::{self, AbortOnDrop, Caller, Executor, Output};
use crate::supervisor::Lifecycle;

/// How long a relayed command gets after each signal before the next.
const SIGNAL_GRACE: Duration = Duration::from_secs(30);

/// How long the output of a stopped command may stay open after its reap.
/// Short, so stop, both signal graces and this drain stay well inside the
/// caller's settlement deadline (`crate::broker`).
const STOPPED_DRAIN: Duration = Duration::from_secs(1);

const HELD: &str = "a process it started still holds its output open";

/// Start the broker for a run, or say why not and run without one: a run
/// works without it, only nested calls inside it do not.
pub(super) fn start(data: &crate::data::DataDir, lifecycle: &Lifecycle) -> Option<broker::Broker> {
    let dir = data.root()?.join("broker");
    let base = data.absolute_base();
    let exec: Executor = Arc::new(move |request, caller, scope, output| {
        let base = base.clone();
        Box::pin(async move { relay(request, &caller, base.as_deref(), scope, output).await })
    });
    match broker::Broker::start(&dir, lifecycle, exec) {
        Ok(broker) => Some(broker),
        Err(e) => {
            errln!("warning: nested hrafnar calls unavailable for this run: {e}");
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
    output: Output,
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
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return failed("hrafnar started without its output pipes");
    };
    // Each pipe is pumped to the client as it is written, so the caller sees
    // what a direct call shows while it runs, in the order it arrives.
    let (reaped, reaped_rx) = tokio::sync::watch::channel(false);
    let pumps = [
        (
            "stdout",
            AbortOnDrop(tokio::spawn(pump(
                stdout,
                output.clone(),
                ServerPacket::Stdout,
                scope.subscribe(),
                reaped_rx.clone(),
                SIGNAL_GRACE,
            ))),
        ),
        (
            "stderr",
            AbortOnDrop(tokio::spawn(pump(
                stderr,
                output,
                ServerPacket::Stderr,
                scope.subscribe(),
                reaped_rx,
                SIGNAL_GRACE,
            ))),
        ),
    ];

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
            let mut waited = None;
            for next in [libc::SIGTERM, libc::SIGKILL] {
                match tokio::time::timeout(SIGNAL_GRACE, child.wait()).await {
                    Ok(status) => {
                        waited = Some(status);
                        break;
                    }
                    Err(_) => signal(&child, next),
                }
            }
            match waited {
                Some(status) => status,
                None => child.wait().await,
            }
        }
    };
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
    // Reaped, so whatever still holds a pipe open is a descendant that
    // inherited it: the pumps' reads are bounded from here on.
    let _ = reaped.send(true);
    // A pump that could not finish lost output; say so after what did
    // arrive, in the reply, which follows every queued packet.
    let mut stderr = String::new();
    for (name, mut pump) in pumps {
        match (&mut pump.0).await {
            Ok(Ok(())) => {}
            Ok(Err(why)) => stderr.push_str(&format!("error: relayed {name} cut short: {why}\n")),
            Err(_) => stderr.push_str(&format!(
                "error: relayed {name} cut short: its reader failed\n"
            )),
        }
    }
    Reply {
        stdout: String::new(),
        stderr,
        code,
    }
}

/// Carries one pipe of the relayed command to the client until it ends.
///
/// Delivery waits for room in `output`, so a client that stops reading holds
/// the command back as a full pipe would, until the request is stopped: from
/// then on what does not fit is discarded, so a stalled client never keeps
/// the command from being reaped. Once `reaped` is set, the time spent
/// waiting on the pipe is bounded by `budget` in all (time waiting on the
/// client is not), so a descendant holding the pipe cannot hold the request.
async fn pump<R: AsyncRead + Unpin>(
    mut pipe: R,
    output: Output,
    packet: fn(String) -> ServerPacket,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut reaped: tokio::sync::watch::Receiver<bool>,
    mut budget: Duration,
) -> Result<(), String> {
    let mut text = Utf8Stream::default();
    let mut stopped = false;
    let mut after_reap = false;
    let mut buf = vec![0u8; 8 * 1024];
    loop {
        let read = if after_reap {
            // Checked before reading: a timeout polls its read first, so a
            // spent budget would otherwise still take a readable pipe's data.
            if budget.is_zero() {
                return Err(HELD.into());
            }
            let start = tokio::time::Instant::now();
            let read = tokio::time::timeout(budget, pipe.read(&mut buf)).await;
            budget = budget.saturating_sub(start.elapsed());
            read.map_err(|_| HELD.to_string())?
        } else {
            tokio::select! {
                read = pipe.read(&mut buf) => read,
                // Woken either way: a dropped sender means the relay is done.
                _ = reaped.wait_for(|r| *r) => {
                    after_reap = true;
                    // A stopped request has already spent its signal grace
                    // periods against its caller's settlement deadline; what
                    // is left of the output gets only a moment.
                    if *stop.borrow() {
                        budget = budget.min(STOPPED_DRAIN);
                    }
                    continue;
                }
            }
        };
        let n = read.map_err(|e| e.to_string())?;
        let decoded = if n == 0 {
            text.finish()
        } else {
            text.push(&buf[..n])
        };
        for chunk in wire::chunks(&decoded) {
            deliver(&output, packet(chunk.to_string()), &mut stop, &mut stopped).await;
        }
        if n == 0 {
            return Ok(());
        }
    }
}

/// Queue one packet: wait for room until the request is stopped, then only
/// take what fits. A closed channel means nobody is listening.
async fn deliver(
    output: &Output,
    packet: ServerPacket,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    stopped: &mut bool,
) {
    if !*stopped {
        tokio::select! {
            biased;
            permit = output.reserve() => {
                if let Ok(permit) = permit {
                    permit.send(packet);
                }
                return;
            }
            // Woken either way: a dropped sender means the scope is gone.
            _ = stop.wait_for(|s| *s) => *stopped = true,
        }
    }
    let _ = output.try_send(packet);
}

/// Decodes a byte stream as UTF-8 in pieces. A character split across two
/// reads is held until its rest arrives; anything malformed is replaced at
/// once, so no more than one incomplete character is ever held.
#[derive(Default)]
struct Utf8Stream {
    tail: Vec<u8>,
}

impl Utf8Stream {
    fn push(&mut self, bytes: &[u8]) -> String {
        let mut pending = std::mem::take(&mut self.tail);
        pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut rest = pending.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(e) => {
                    let (valid, bad) = rest.split_at(e.valid_up_to());
                    out.push_str(&String::from_utf8_lossy(valid));
                    match e.error_len() {
                        Some(len) => {
                            out.push(char::REPLACEMENT_CHARACTER);
                            rest = &bad[len..];
                        }
                        None => {
                            self.tail = bad.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// The end of the stream: an incomplete character left over is replaced.
    fn finish(&mut self) -> String {
        let tail = std::mem::take(&mut self.tail);
        String::from_utf8_lossy(&tail).into_owned()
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{mpsc, watch};

    #[test]
    fn split_characters_join_and_malformed_bytes_are_replaced_at_once() {
        let mut text = Utf8Stream::default();
        let e_acute = "\u{00e9}".as_bytes();
        assert_eq!(text.push(&[b'a', e_acute[0]]), "a");
        assert_eq!(text.push(&[e_acute[1], 0xff, b'b']), "\u{00e9}\u{fffd}b");
        assert_eq!(text.push(&[0xe2, 0x82]), "");
        assert_eq!(text.finish(), "\u{fffd}");
        assert_eq!(text.finish(), "");
    }

    fn pumping(
        pipe: tokio::io::DuplexStream,
        output: Output,
        stop: watch::Receiver<bool>,
        reaped: watch::Receiver<bool>,
        budget: Duration,
    ) -> tokio::task::JoinHandle<Result<(), String>> {
        tokio::spawn(pump(
            pipe,
            output,
            ServerPacket::Stdout,
            stop,
            reaped,
            budget,
        ))
    }

    /// A client that stops reading holds the pump back until the request is
    /// stopped; then the pump discards what does not fit and finishes.
    #[tokio::test]
    async fn a_stopped_request_is_not_held_by_a_stalled_client() {
        let (mut writer, pipe) = tokio::io::duplex(64);
        let (output, mut received) = mpsc::channel(1);
        let (stop, stop_rx) = watch::channel(false);
        let (_reaped, reaped_rx) = watch::channel(false);
        let pump = pumping(pipe, output, stop_rx, reaped_rx, SIGNAL_GRACE);
        let writing = tokio::spawn(async move {
            for _ in 0..20 {
                writer.write_all(b"line\n").await.expect("write");
                tokio::task::yield_now().await;
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!pump.is_finished(), "backpressure holds the pump");
        let _ = stop.send(true);
        writing.await.expect("writer");
        pump.await.expect("pump").expect("finished");
        assert!(received.recv().await.is_some(), "what fit was kept");
    }

    /// After the reap, a pipe a descendant keeps open ends the pump once the
    /// budget is spent, even when that descendant keeps writing.
    #[tokio::test]
    async fn a_pipe_held_open_after_the_reap_is_bounded() {
        let (mut writer, pipe) = tokio::io::duplex(64);
        let (output, mut received) = mpsc::channel(64);
        let (_stop, stop_rx) = watch::channel(false);
        let (reaped, reaped_rx) = watch::channel(false);
        let pump = pumping(pipe, output, stop_rx, reaped_rx, Duration::from_millis(300));
        let _ = reaped.send(true);
        let trickle = tokio::spawn(async move {
            loop {
                if writer.write_all(b"x").await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let ended = tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .expect("bounded")
            .expect("pump");
        assert!(ended.is_err(), "a held pipe is reported");
        assert!(received.recv().await.is_some());
        trickle.abort();
    }

    /// A pipe that never goes idle still ends the pump once the budget is
    /// spent: a spent budget is not one more read.
    #[tokio::test]
    async fn a_busy_pipe_after_the_reap_is_bounded() {
        let (mut writer, pipe) = tokio::io::duplex(64);
        let (output, mut received) = mpsc::channel(64);
        let (_stop, stop_rx) = watch::channel(false);
        let (reaped, reaped_rx) = watch::channel(false);
        let pump = pumping(pipe, output, stop_rx, reaped_rx, Duration::from_millis(300));
        let _ = reaped.send(true);
        let flood = tokio::spawn(async move { while writer.write_all(b"x").await.is_ok() {} });
        let drain = tokio::spawn(async move { while received.recv().await.is_some() {} });
        let ended = tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .expect("bounded")
            .expect("pump");
        assert!(ended.is_err(), "a held pipe is reported");
        flood.abort();
        drain.abort();
    }

    /// A pipe that closes delivers everything, a split character included.
    #[tokio::test]
    async fn a_closed_pipe_delivers_everything() {
        let (mut writer, pipe) = tokio::io::duplex(64);
        let (output, mut received) = mpsc::channel(64);
        let (_stop, stop_rx) = watch::channel(false);
        let (_reaped, reaped_rx) = watch::channel(false);
        let pump = pumping(pipe, output, stop_rx, reaped_rx, SIGNAL_GRACE);
        let e_acute = "\u{00e9}".as_bytes();
        writer.write_all(&[b'a', e_acute[0]]).await.expect("write");
        // The first half is consumed before the rest is written, so the
        // character is split across reads.
        assert_eq!(
            received.recv().await,
            Some(ServerPacket::Stdout("a".into()))
        );
        writer.write_all(&[e_acute[1], b'b']).await.expect("write");
        drop(writer);
        pump.await.expect("pump").expect("finished");
        let mut text = "a".to_string();
        while let Some(ServerPacket::Stdout(chunk)) = received.recv().await {
            text.push_str(&chunk);
        }
        assert_eq!(text, "a\u{00e9}b");
    }
}
