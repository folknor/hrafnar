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
//! the status the first signal stands for. SIGKILL cannot be passed on: the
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
/// `sent` runs once the broker holds its own copies of `stdio`. Returns the
/// exit status to end with.
pub async fn run(
    path: &Path,
    hello: &Hello,
    stdio: [BorrowedFd<'_>; wire::STDIO],
    mut signals: tokio::sync::mpsc::UnboundedReceiver<i32>,
    sent: impl FnOnce(),
    force_wait: Duration,
) -> anyhow::Result<i32> {
    let signalled = |sig| CommandExit::Signalled(sig).code();
    // Signalled before the request is in: nothing was started, and this
    // ends as a direct call signalled during its startup would.
    let conn = match connect_to(path, &mut signals).await? {
        Ok(conn) => conn,
        Err(sig) => return Ok(signalled(sig)),
    };
    let hello = wire::encode(&ClientPacket::Hello(hello.clone()));
    tokio::select! {
        biased;
        // A signal already in cancels before anything is started.
        Some(sig) = signals.recv() => return Ok(signalled(sig)),
        result = send(&conn, &hello, &stdio) => result?,
    }
    sent();

    let mut first = None;
    let mut seen = 0u32;
    let mut outbox = std::collections::VecDeque::new();
    let mut deadline = None;
    let mut exit = None;
    let diagnostics = Diagnostics::default();
    loop {
        let signal_packet = outbox
            .front()
            .map(|&sig| wire::encode(&ClientPacket::Signal(sig)));
        tokio::select! {
            biased;
            // A reply already in wins over the deadline.
            packet = next_packet(&conn), if exit.is_none() => match packet {
                Ok(Some(ServerPacket::Stderr(text))) => diagnostics.write(text),
                // Forced, the command's status is taken as it is; otherwise
                // what the broker said is written out first.
                Ok(Some(ServerPacket::Exit(code))) if deadline.is_some() => return Ok(code),
                Ok(Some(ServerPacket::Exit(code))) => exit = Some(code),
                // Said through the same writer, behind what the broker said,
                // rather than returned for a caller to print: a stderr nobody
                // drains must not hold this process past a signal.
                Ok(None) | Err(_) => {
                    let why = match packet {
                        Err(e) => e.to_string(),
                        Ok(_) => "the hrafnar that launched this session closed the \
                                  connection without a result"
                            .to_string(),
                    };
                    diagnostics.write(format!("error: {why}\n"));
                    exit = Some(CommandExit::Failed.code());
                }
            },
            () = diagnostics.drained(), if exit.is_some() => {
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
            () = sleep_until(deadline), if deadline.is_some() && exit.is_none() => {
                return Ok(signalled(first.unwrap_or(libc::SIGTERM)));
            }
        }
    }
}

/// What the broker itself says, written to stderr in order on a thread of
/// its own: a stderr nobody drains holds that thread, never a signal or the
/// forced exit's deadline, and does not keep the process from exiting.
#[derive(Default)]
struct Diagnostics {
    queue: std::sync::OnceLock<std::sync::mpsc::Sender<String>>,
    pending: std::sync::Arc<(std::sync::atomic::AtomicUsize, tokio::sync::Notify)>,
}

impl Diagnostics {
    fn write(&self, text: String) {
        use std::sync::atomic::Ordering;
        let queue = self.queue.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            let pending = std::sync::Arc::clone(&self.pending);
            std::thread::spawn(move || {
                while let Ok(text) = rx.recv() {
                    crate::out::stderr(&text);
                    pending.0.fetch_sub(1, Ordering::SeqCst);
                    pending.1.notify_waiters();
                }
            });
            tx
        });
        self.pending.0.fetch_add(1, Ordering::SeqCst);
        if queue.send(text).is_err() {
            self.pending.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Resolves once everything queued has been written.
    async fn drained(&self) {
        use std::sync::atomic::Ordering;
        loop {
            let notified = self.pending.1.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.pending.0.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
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
    for (kind, sig) in [
        (SignalKind::interrupt(), libc::SIGINT),
        (SignalKind::terminate(), libc::SIGTERM),
    ] {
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
