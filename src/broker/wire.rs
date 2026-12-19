//! The broker's packets. One JSON value per `SOCK_SEQPACKET` packet, so a
//! read is always exactly one message and never part of two.
//!
//! The client sends one `Hello` naming the command (its arguments and
//! working directory) and carrying its stdin, stdout and stderr as
//! descriptors (`SCM_RIGHTS`), which the relayed command then uses as its
//! own. The `Hello` is authenticated by its sender (`peer`). After it, the
//! client sends a `Signal` for the first two signals it receives (a third
//! ends the client itself), each going to the command that `Hello` started
//! and nowhere else. The server answers with
//! `Stderr` chunks only for what it has to say itself (a refusal, a relay
//! failure), and a final `Exit`.

use std::os::fd::OwnedFd;

use serde::{Deserialize, Serialize};

/// The largest packet either side sends. Well under the socket buffer, so a
/// send never has to be split by the kernel's message size limit.
pub const MAX_PACKET: usize = 64 * 1024;

/// Text per chunk, leaving room for the JSON around it (escaping can grow a
/// control character sixfold, so the payload stays far below `MAX_PACKET`).
const CHUNK: usize = 8 * 1024;

/// The descriptors a `Hello` carries: stdin, stdout and stderr, in order.
pub const STDIO: usize = 3;

/// The command a nested `hrafnar` was called with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// Its arguments, without the program name.
    pub args: Vec<String>,
    /// Where it was run, so project discovery finds what a direct call would.
    pub cwd: String,
    /// When its `--deadline-secs` runs out (`deadline::Deadline::at_ns`):
    /// counted from the nested call's start, which the command cannot know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientPacket {
    Hello(Hello),
    /// A signal the nested `hrafnar` received, for the relayed command: it
    /// gets what a direct call would have, SIGINT or SIGTERM. Anything else
    /// is ignored.
    Signal(i32),
}

/// The signals a nested `hrafnar` passes on: the two its signal supervisor
/// handles, a first one as a graceful stop and a further one as forcing the
/// exit.
pub const FORWARDED: [i32; 2] = [libc::SIGINT, libc::SIGTERM];

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerPacket {
    Stderr(String),
    Exit(i32),
}

/// A complete request, as the executor receives it: the command, and the
/// caller's own stdin, stdout and stderr for it to run with.
#[derive(Debug)]
pub struct Request {
    pub hello: Hello,
    pub stdio: [OwnedFd; STDIO],
}

/// What the executor hands back: what the broker itself has to say, and the
/// status for the client to exit with.
#[derive(Debug, Default)]
pub struct Reply {
    pub stderr: String,
    pub code: i32,
}

impl Reply {
    /// A refusal: nothing ran, and the reason goes to stderr.
    pub fn refused(why: &str) -> Self {
        Self {
            stderr: format!("error: nested run refused: {why}\n"),
            code: crate::exit::CommandExit::Failed.code(),
        }
    }

    pub fn packets(&self) -> Vec<ServerPacket> {
        let mut out: Vec<ServerPacket> = chunks(&self.stderr)
            .map(|c| ServerPacket::Stderr(c.to_string()))
            .collect();
        out.push(ServerPacket::Exit(self.code));
        out
    }
}

/// `text` in pieces of at most `CHUNK` bytes, split on character boundaries.
pub fn chunks(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut end = rest.len().min(CHUNK);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (head, tail) = rest.split_at(end);
        rest = tail;
        Some(head)
    })
}

pub fn encode<T: Serialize>(packet: &T) -> Vec<u8> {
    // Serializing these plain types cannot fail.
    serde_json::to_vec(packet).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_respect_character_boundaries_and_reassemble() {
        let text = "a".repeat(CHUNK - 1) + "\u{00e9}" + &"b".repeat(CHUNK * 2);
        let pieces: Vec<&str> = chunks(&text).collect();
        assert!(pieces.iter().all(|p| p.len() <= CHUNK));
        assert_eq!(pieces.concat(), text);
        assert_eq!(chunks("").count(), 0);
    }

    /// The worst case for JSON growth is a chunk of control characters,
    /// each escaped as six bytes; it must still fit one packet.
    #[test]
    fn a_worst_case_chunk_fits_one_packet() {
        let text = "\u{0001}".repeat(CHUNK);
        let packet = encode(&ServerPacket::Stderr(text));
        assert!(packet.len() <= MAX_PACKET, "{}", packet.len());
    }

    #[test]
    fn a_reply_ends_with_its_exit() {
        let reply = Reply {
            stderr: "err".into(),
            code: 3,
        };
        assert_eq!(
            reply.packets(),
            vec![ServerPacket::Stderr("err".into()), ServerPacket::Exit(3)]
        );
    }
}
