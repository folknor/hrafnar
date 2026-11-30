//! The broker's packets. One JSON value per `SOCK_SEQPACKET` packet, so a
//! read is always exactly one message and never part of two.
//!
//! The client opens with a `Hello` naming the command (its arguments and
//! working directory), then sends its stdin in `Prompt` chunks until the byte
//! count the `Hello` announced is reached. Every client packet is
//! authenticated on its own (`peer`), so a chunk from a different sender than
//! the `Hello` ends the connection. The server answers with `Stdout` and
//! `Stderr` chunks and a final `Exit`.

use serde::{Deserialize, Serialize};

/// The largest packet either side sends. Well under the socket buffer, so a
/// send never has to be split by the kernel's message size limit.
pub const MAX_PACKET: usize = 64 * 1024;

/// Text per chunk, leaving room for the JSON around it (escaping can grow a
/// control character sixfold, so the payload stays far below `MAX_PACKET`).
const CHUNK: usize = 8 * 1024;

/// The largest stdin the broker accepts. Above `hrafnar`'s own limit, so an
/// oversized input reaches the relayed command and is refused there, with
/// the same error a direct call gets.
pub const MAX_PROMPT: usize = 16 << 20;

/// The command a nested `hrafnar` was called with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// Its arguments, without the program name.
    pub args: Vec<String>,
    /// Where it was run, so project discovery finds what a direct call would.
    pub cwd: String,
    /// Whether it reads stdin, which then follows as `Prompt` chunks. A
    /// command that does not is relayed with no stdin at all.
    pub stdin: bool,
    pub prompt_bytes: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientPacket {
    Hello(Hello),
    Prompt(String),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerPacket {
    Stdout(String),
    Stderr(String),
    Exit(i32),
}

/// A complete request, as the executor receives it.
#[derive(Clone, Debug)]
pub struct Request {
    pub hello: Hello,
    pub prompt: String,
}

/// What the executor hands back for the client to print and exit with.
#[derive(Debug, Default)]
pub struct Reply {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl Reply {
    /// A refusal: nothing ran, and the reason goes to stderr.
    pub fn refused(why: &str) -> Self {
        Self {
            stdout: String::new(),
            stderr: format!("error: nested run refused: {why}\n"),
            code: crate::exit::CommandExit::Failed.code(),
        }
    }

    pub fn packets(&self) -> Vec<ServerPacket> {
        let mut out: Vec<ServerPacket> = chunks(&self.stdout)
            .map(|c| ServerPacket::Stdout(c.to_string()))
            .collect();
        out.extend(chunks(&self.stderr).map(|c| ServerPacket::Stderr(c.to_string())));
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
        let packet = encode(&ClientPacket::Prompt(text));
        assert!(packet.len() <= MAX_PACKET, "{}", packet.len());
    }

    #[test]
    fn a_reply_ends_with_its_exit() {
        let reply = Reply {
            stdout: "out".into(),
            stderr: "err".into(),
            code: 3,
        };
        assert_eq!(
            reply.packets(),
            vec![
                ServerPacket::Stdout("out".into()),
                ServerPacket::Stderr("err".into()),
                ServerPacket::Exit(3)
            ]
        );
    }
}
