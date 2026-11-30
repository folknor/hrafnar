//! A nested `hrafnar`: send the request to the broker, print what comes
//! back, exit with its status.
//!
//! Plain blocking I/O, run before the signal supervisor is installed: killed,
//! the client simply dies, its socket closes, and the broker stops the run it
//! asked for, which ends its turn and records it.

use std::io::Write as _;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;

use super::server::{connect, send_raw, seqpacket};
use super::wire::{self, ClientPacket, Hello, ServerPacket};

/// The environment variable a run's harness carries when it may call the
/// broker: the socket path. Not a secret: the broker authenticates every
/// packet by its sender.
pub const ENV: &str = "HRAFNAR_BROKER";
/// Set instead of `ENV` when the run may not call the broker: why not.
pub const ENV_REFUSED: &str = "HRAFNAR_BROKER_REFUSED";

fn recv(fd: &OwnedFd, buf: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: recv into a live buffer.
    let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n.unsigned_abs())
    }
}

/// Run `hello` with `prompt` through the broker at `path`, printing its
/// output as it arrives. Returns the exit status to end with.
pub fn run(path: &Path, hello: Hello, prompt: &str) -> anyhow::Result<i32> {
    let fd = seqpacket(false)?;
    connect(&fd, path).map_err(|e| {
        anyhow::anyhow!(
            "cannot reach the hrafnar that launched this session ({}): {e}",
            path.display()
        )
    })?;
    send_raw(&fd, &wire::encode(&ClientPacket::Hello(hello)))?;
    for chunk in wire::chunks(prompt) {
        // A refusal can come before the prompt is read, and the broker then
        // stops reading: stop sending and read what it said.
        if send_raw(&fd, &wire::encode(&ClientPacket::Prompt(chunk.to_string()))).is_err() {
            break;
        }
    }
    let mut buf = vec![0u8; wire::MAX_PACKET];
    loop {
        let n = recv(&fd, &mut buf)?;
        if n == 0 {
            anyhow::bail!(
                "the hrafnar that launched this session closed the connection without a result"
            );
        }
        match serde_json::from_slice(&buf[..n])? {
            ServerPacket::Stdout(text) => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(text.as_bytes());
                let _ = out.flush();
            }
            ServerPacket::Stderr(text) => {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(text.as_bytes());
            }
            ServerPacket::Exit(code) => return Ok(code),
        }
    }
}
