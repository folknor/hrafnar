//! A nested `hrafnar`: hand the command and this process's own stdin, stdout
//! and stderr to the broker, print what the broker itself says, exit with
//! the command's status.
//!
//! The relayed command reads and writes the caller's descriptors directly,
//! so what it prints arrives as it is written and in order, a write error on
//! the caller's stdout is its own (and decides how its launch is sealed),
//! and it reads stdin itself, with a direct call's limits and errors.
//!
//! Plain blocking I/O, run before the signal supervisor is installed: killed,
//! the client simply dies, its socket closes, and the broker stops the run it
//! asked for, which ends its turn and records it.

use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::path::Path;

use super::server::{connect, send_with_fds, seqpacket};
use super::wire::{self, ClientPacket, Hello, ServerPacket};

/// The environment variable a run's harness carries: the broker's socket
/// path. Not a secret: the broker authenticates every packet by its sender.
pub const ENV: &str = "HRAFNAR_BROKER";

fn recv(fd: &OwnedFd, buf: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: recv into a live buffer.
    let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n.unsigned_abs())
    }
}

/// Send `hello` to the broker at `path` with `stdio` (stdin, stdout,
/// stderr) for the command to use as its own. Once this returns, the broker
/// holds its own copies, and the connection is waiting for `outcome`.
pub fn request(
    path: &Path,
    hello: &Hello,
    stdio: [BorrowedFd<'_>; wire::STDIO],
) -> anyhow::Result<OwnedFd> {
    let fd = seqpacket(false)?;
    connect(&fd, path).map_err(|e| {
        anyhow::anyhow!(
            "cannot reach the hrafnar that launched this session ({}): {e}",
            path.display()
        )
    })?;
    send_with_fds(
        &fd,
        &wire::encode(&ClientPacket::Hello(hello.clone())),
        &stdio,
    )?;
    Ok(fd)
}

/// Print what the broker says and return the exit status to end with.
pub fn outcome(fd: &OwnedFd) -> anyhow::Result<i32> {
    let mut buf = vec![0u8; wire::MAX_PACKET];
    loop {
        let n = recv(fd, &mut buf)?;
        if n == 0 {
            anyhow::bail!(
                "the hrafnar that launched this session closed the connection without a result"
            );
        }
        match serde_json::from_slice(&buf[..n])? {
            ServerPacket::Stderr(text) => crate::out::stderr(&text),
            ServerPacket::Exit(code) => return Ok(code),
        }
    }
}
