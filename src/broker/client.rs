//! A nested `hrafnar`: hand the command and this process's own stdin, stdout
//! and stderr to the broker, pass on the signals this process receives,
//! print what the broker itself says, exit with the command's status.
//!
//! The relayed command reads and writes the caller's descriptors directly,
//! so what it prints arrives as it is written and in order, a write error on
//! the caller's stdout is its own (and decides how its launch is sealed),
//! and it reads stdin itself, with a direct call's limits and errors.
//!
//! Signals behave as on a direct call. A SIGINT or SIGTERM is passed to the
//! command, which ends its turns and records them, and this process waits
//! for its status. A second one is passed on too, forcing the command's
//! exit, and this process waits only as long as a forced exit can take
//! (`force_wait`); a third, or that wait running out, ends it at once with
//! the status the first signal stands for. What the broker says goes to
//! stderr unwaited (`out::post`), so a stderr nobody reads holds up neither a
//! signal nor that deadline; once the command's status is in, that text is
//! waited for, only briefly if a signal came, and no longer at the next one.
//! A `--deadline-secs` goes along with the request and is the command's to
//! keep. Only until the request is in does this process hold itself to it
//! (nothing was started), and after that only as a backstop (`Limit`).
//!
//! SIGKILL cannot be passed on: the
//! client dies, its socket closes, and the broker stops the command, which
//! ends its turn and records it.

use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::path::Path;
use std::time::Duration;

use tokio::io::unix::AsyncFd;

use super::server::{async_fd, connect, send_raw, send_with_fds, seqpacket};
use super::wire::{self, ClientPacket, Hello, ServerPacket};
use crate::exit::CommandExit;

/// The environment variable a run's harness carries: the broker's socket
/// path. Not a secret: the broker authenticates every packet by its sender.
pub const ENV: &str = "HRAFNAR_BROKER";

/// How often a connect to a broker whose backlog is full is retried.
const CONNECT_RETRY: Duration = Duration::from_millis(20);

fn recv(fd: &OwnedFd, buf: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: recv into a live buffer.
    let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n.unsigned_abs())
    }
}

/// One packet from the broker, or `None` once it has closed the connection.
async fn next_packet(conn: &AsyncFd<OwnedFd>) -> anyhow::Result<Option<ServerPacket>> {
    let mut buf = vec![0u8; wire::MAX_PACKET];
    loop {
        let mut ready = conn.readable().await?;
        match recv(conn.get_ref(), &mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => ready.clear_ready(),
            Err(e) => return Err(e.into()),
            Ok(0) => return Ok(None),
            Ok(n) => return Ok(Some(serde_json::from_slice(&buf[..n])?)),
        }
    }
}

/// Send one packet, passing `fds` with it, waiting for room as needed.
async fn send(
    conn: &AsyncFd<OwnedFd>,
    bytes: &[u8],
    fds: &[BorrowedFd<'_>],
) -> std::io::Result<()> {
    loop {
        let mut ready = conn.writable().await?;
        let sent = if fds.is_empty() {
            send_raw(conn.get_ref(), bytes)
        } else {
            send_with_fds(conn.get_ref(), bytes, fds)
        };
        match sent {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => ready.clear_ready(),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

/// What a nested call's deadline means for the call itself.
#[derive(Clone, Copy)]
pub struct Limit {
    /// The deadline.
    pub at: tokio::time::Instant,
    /// When the command, which ends itself by the deadline and then reports,
    /// is given up on: later than it can take to force its own exit, or this
    /// would cut off the report it is about to make.
    pub backstop: tokio::time::Instant,
}

/// Connect without blocking: a broker whose backlog is full is retried, and
/// a signal meanwhile ends the wait.
async fn connect_to(
    path: &Path,
    signals: &mut tokio::sync::mpsc::UnboundedReceiver<i32>,
) -> anyhow::Result<Result<AsyncFd<OwnedFd>, i32>> {
    loop {
        let fd = seqpacket(true)?;
        match connect(&fd, path) {
            Ok(()) => return Ok(Ok(async_fd(fd)?)),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => anyhow::bail!(
                "cannot reach the hrafnar that launched this session ({}): {e}",
                path.display()
            ),
        }
        tokio::select! {
            () = tokio::time::sleep(CONNECT_RETRY) => {}
            Some(sig) = signals.recv() => return Ok(Err(sig)),
        }
    }
}

/// Run `hello` through the broker at `path` with `stdio` (stdin, stdout,
/// stderr) as the command's own, passing on each signal `signals` yields.
/// `sent` runs once the broker holds its own copies of `stdio`, and `limit`
/// is the call's deadline, which `hello` carries. Returns the
/// exit status to end with, at once: whatever stderr was owed has been waited
/// for here.
pub async fn run(
    path: &Path,
    hello: &Hello,
    stdio: [BorrowedFd<'_>; wire::STDIO],
    signals: &mut tokio::sync::mpsc::UnboundedReceiver<i32>,
    sent: impl FnOnce(),
    force_wait: Duration,
    limit: Option<Limit>,
) -> anyhow::Result<i32> {
    let signalled = |sig| CommandExit::Signalled(sig).code();
    let hello = wire::encode(&ClientPacket::Hello(hello.clone()));
    // Signalled before the request is in: nothing was started, and this
    // ends as a direct call signalled during its startup would. So it does at
    // the deadline.
    let request = async {
        let conn = match connect_to(path, signals).await? {
            Ok(conn) => conn,
            Err(sig) => return Ok(Err(signalled(sig))),
        };
        tokio::select! {
            biased;
            // A signal already in cancels before anything is started.
            Some(sig) = signals.recv() => return Ok(Err(signalled(sig))),
            result = send(&conn, &hello, &stdio) => result?,
        }
        anyhow::Ok(Ok(conn))
    };
    let conn = tokio::select! {
        biased;
        requested = request => match requested? {
            Ok(conn) => conn,
            Err(code) => return Ok(code),
        },
        () = sleep_until(limit.map(|l| l.at)) => {
            say("error: the deadline passed before the hrafnar that launched this session \
                 took the command.\n  Nothing was started.\n").await;
            return Ok(CommandExit::DeadlinePassed.code());
        }
    };
    sent();

    let mut first = None;
    let mut seen = 0u32;
    let mut outbox = std::collections::VecDeque::new();
    // For a forced exit, then for a stderr still unwritten after the status.
    let mut deadline = None;
    let mut exit = None;
    loop {
        let signal_packet = outbox
            .front()
            .map(|&sig| wire::encode(&ClientPacket::Signal(sig)));
        tokio::select! {
            biased;
            // A reply already in wins over the deadline.
            packet = next_packet(&conn), if exit.is_none() => match packet {
                Ok(Some(ServerPacket::Stderr(text))) => crate::out::post(&text),
                Ok(Some(ServerPacket::Exit(_))) | Ok(None) | Err(_) => {
                    let code = match packet {
                        Ok(Some(ServerPacket::Exit(code))) => code,
                        ended => {
                            let why = match ended {
                                Err(e) => e.to_string(),
                                Ok(_) => "the hrafnar that launched this session closed the \
                                          connection without a result"
                                    .to_string(),
                            };
                            crate::out::post(&format!("error: {why}\n"));
                            CommandExit::Failed.code()
                        }
                    };
                    let now = tokio::time::Instant::now();
                    let late = limit.map(|l| l.at.max(now));
                    deadline = if seen > 0 { Some(now) } else { late }
                        .map(|from| from + crate::timings::STDERR_WAIT);
                    exit = Some(code);
                }
            },
            () = crate::out::drained(), if exit.is_some() => {
                return Ok(exit.unwrap_or_default());
            }
            // Queued signals go out whenever the socket takes them, ahead of
            // a further signal, which could otherwise end this first.
            result = send(&conn, signal_packet.as_deref().unwrap_or_default(), &[]),
                if signal_packet.is_some() && exit.is_none() =>
            {
                // A send that fails means the broker is gone; reading the
                // connection says so.
                let _ = result;
                outbox.pop_front();
            }
            Some(sig) = signals.recv() => {
                // The command is done: a signal only stops waiting on a
                // diagnostic nobody drains.
                if let Some(code) = exit {
                    return Ok(code);
                }
                seen += 1;
                let first = *first.get_or_insert(sig);
                match seen {
                    1 => outbox.push_back(sig),
                    2 => {
                        outbox.push_back(sig);
                        deadline = Some(tokio::time::Instant::now() + force_wait);
                    }
                    _ => return Ok(signalled(first)),
                }
            }
            () = sleep_until(deadline), if deadline.is_some() => {
                return Ok(exit.unwrap_or_else(|| signalled(first.unwrap_or(libc::SIGTERM))));
            }
            () = sleep_until(limit.map(|l| l.backstop)), if limit.is_some() => {
                // A status already in stands, and a signal has its own.
                if let Some(code) = exit.or(first.map(signalled)) {
                    return Ok(code);
                }
                say("error: the deadline passed and the hrafnar that launched this session has \
                     not said how the command ended; what it started may still be running\n").await;
                return Ok(CommandExit::LeftRunning.code());
            }
        }
    }
}

/// Post `text` and give stderr its usual moment to take it: the last word
/// before this process ends.
async fn say(text: &str) {
    crate::out::post(text);
    let _ = tokio::time::timeout(crate::timings::STDERR_WAIT, crate::out::drained()).await;
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The signals a nested `hrafnar` passes on, as they arrive. Installed
/// before connecting, so none of them can kill this process from then on.
pub fn signals() -> std::io::Result<tokio::sync::mpsc::UnboundedReceiver<i32>> {
    use tokio::signal::unix::{SignalKind, signal};
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    // A closed terminal's SIGHUP is passed on as the SIGTERM it stands for,
    // since the broker forwards only those two; left alone under `nohup`.
    let mut kinds = vec![
        (SignalKind::interrupt(), libc::SIGINT),
        (SignalKind::terminate(), libc::SIGTERM),
    ];
    if !crate::process::ignored(libc::SIGHUP) {
        kinds.push((SignalKind::hangup(), libc::SIGTERM));
    }
    for (kind, sig) in kinds {
        let mut stream = signal(kind)?;
        let tx = tx.clone();
        tokio::spawn(async move {
            while stream.recv().await.is_some() {
                if tx.send(sig).is_err() {
                    return;
                }
            }
        });
    }
    Ok(rx)
}
