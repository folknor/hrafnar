//! `-H HOST`: run a hrafnar command on another host, over one ssh connection.
//!
//! The command is an independent submission to that host. The far
//! `hrafnar __serve` (`serve`) runs it as an ordinary hrafnar there, which
//! owns its execution, claims, deadline and records; this side (`client`)
//! owns only the observation: it streams what the command prints and reports
//! how it ended. Nothing about the far run joins this host's launch tree, so
//! this host's settlement makes no claim about it, exactly as if the operator
//! had typed `ssh HOST hrafnar ...` here.
//!
//! The connection:
//!
//! 1. The client starts the system ssh with no tty, no forwarding and no
//!    connection sharing, running a fixed `sh` wrapper that finds hrafnar on
//!    the far PATH or in `~/.cargo/bin`.
//! 2. The server writes a greeting line naming its source identity and the
//!    harness bounds it was compiled with. The client compares both with its
//!    own and sends nothing on a mismatch: the two must be the same build.
//! 3. The client sends one `Hello`: the arguments without `-H`, the working
//!    directory, stdin read in full beforehand, the time left of its
//!    deadline, a submission nonce, the launch id and its origin, and who the
//!    caller is. Nothing runs before a whole `Hello` is in.
//! 4. Frames follow both ways: the command's stdout and stderr, heartbeats,
//!    forwarded signals, and one final `Exit` carrying the far seal of this
//!    submission's admission.
//!
//! A lost link is an unknown outcome, never a guessed one. The far command
//! learns of it through its lifeline (`served`): at once on EOF, or once no
//! heartbeat has been seen for `CALLER_SILENCE`, it is stopped as a deadline
//! stops it, its turns ended and recorded (`StopCause::CallerLost`). The
//! client, having sent a `Hello` it got no `Exit` for, exits 3 naming the
//! launch and the nonce to look it up by.

pub mod client;
pub mod serve;

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::time::Duration;

/// The argument that starts the serving end, dispatched by `main` before the
/// runtime exists, like the keeper's.
pub const SERVE_ARG: &str = "__serve";

/// How often each side sends a heartbeat when it has nothing else to send.
pub const HEARTBEAT: Duration = Duration::from_secs(5);

/// How long a side waits without hearing anything before it takes the link
/// for lost. The far side then starts stopping its command; the client gives
/// up and reports the outcome unknown.
pub const CALLER_SILENCE: Duration = Duration::from_secs(120);

/// The largest frame either side accepts: well above a chunk of output or a
/// `Hello` with its full stdin, and small enough that a corrupt length cannot
/// make a side allocate without bound.
const MAX_FRAME: usize = 1 << 20;

/// How much of the command's output goes into one frame.
pub const CHUNK: usize = 16 * 1024;

/// The marker line the greeting starts with, after a newline that ends any
/// unterminated noise a login script printed.
pub const GREETING: &str = "hrafnar-serve";

/// What the `sh` wrapper prints when it finds no hrafnar on the far host.
pub const MISSING: &str = "hrafnar-serve-missing";

/// The kinds of frame. One byte, then a four-byte big-endian length, then
/// the payload: raw bytes for output, JSON for the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Hello = 1,
    Signal = 2,
    ClientHeartbeat = 3,
    Stdout = 11,
    Stderr = 12,
    ServerHeartbeat = 13,
    Exit = 14,
}

impl Kind {
    fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            1 => Self::Hello,
            2 => Self::Signal,
            3 => Self::ClientHeartbeat,
            11 => Self::Stdout,
            12 => Self::Stderr,
            13 => Self::ServerHeartbeat,
            14 => Self::Exit,
            _ => return None,
        })
    }
}

/// One frame.
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: Kind,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(kind: Kind, payload: Vec<u8>) -> Self {
        Self { kind, payload }
    }

    pub fn json<T: Serialize>(kind: Kind, value: &T) -> Self {
        // Serializing these plain types cannot fail.
        Self::new(kind, serde_json::to_vec(value).unwrap_or_default())
    }

    pub fn decode<T: for<'a> Deserialize<'a>>(&self) -> anyhow::Result<T> {
        serde_json::from_slice(&self.payload)
            .map_err(|e| anyhow::anyhow!("a malformed {:?} frame: {e}", self.kind))
    }

    /// The frame as written: kind, length, payload.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + self.payload.len());
        out.push(self.kind as u8);
        let len = u32::try_from(self.payload.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Write the whole frame, or fail: a frame is never left half written
    /// with something else after it.
    pub fn write_to(&self, to: &mut impl Write) -> std::io::Result<()> {
        to.write_all(&self.encode())?;
        to.flush()
    }

    /// Read one frame. `Ok(None)` at a clean end between frames.
    pub fn read_from(from: &mut impl Read) -> std::io::Result<Option<Self>> {
        let mut head = [0u8; 5];
        let mut got = 0;
        while got < head.len() {
            match from.read(&mut head[got..])? {
                0 if got == 0 => return Ok(None),
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                n => got += n,
            }
        }
        let kind = Kind::from_byte(head[0]).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "an unknown frame kind")
        })?;
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        if len > MAX_FRAME {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "a frame longer than any side sends",
            ));
        }
        let mut payload = vec![0u8; len];
        from.read_exact(&mut payload)?;
        Ok(Some(Self { kind, payload }))
    }
}

/// The request. See the module docs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The command's arguments as typed, without the program name and
    /// without `-H`.
    pub args: Vec<String>,
    /// The caller's working directory, as the same absolute path there.
    pub cwd: String,
    /// What the caller had on stdin, for a run or a message; `None` when it
    /// had nothing, a terminal included.
    pub stdin: Option<String>,
    /// What was left of the deadline when this was sent, in milliseconds.
    pub deadline_ms: Option<u64>,
    /// Made by the client before it sends this, recorded with the far
    /// admission: what tells this submission's record from another one that
    /// carries the same launch id.
    pub submission: String,
    pub launch: Option<LaunchName>,
    /// The Claude Code session the caller ran in, and the agent of it that
    /// sent this, both as this host knew them. Metadata for the record only.
    pub claude_code_session: Option<String>,
    pub caller: Option<crate::callers::Caller>,
    /// The host this came from, as it names itself.
    pub origin_host: String,
}

/// The launch id the far admission takes, and whether the operator chose it
/// (`--launch-id`) or the client minted it so it could name the launch even
/// when the link is lost.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchName {
    pub id: String,
    pub supplied: bool,
}

/// A signal for the command, numbered so the far side acts on each once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signal {
    pub seq: u32,
    pub signal: i32,
}

/// How the command ended, and what the far seal of this submission says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exit {
    pub code: i32,
    /// For a launch: whether its admission's seal certifies everything it
    /// started over. `None` for a command that is no launch.
    pub settled: Option<bool>,
    /// Whether the record under the launch id is this submission's. `None`
    /// when it could not be read, which is evidence of nothing.
    pub admitted: Option<bool>,
    /// Every byte the command printed was relayed. False when its output
    /// pipes stayed open past its exit, failed, or were drained after the
    /// link was lost.
    pub complete: bool,
    /// The `Hello`'s submission, echoed: this `Exit` is about that request.
    pub submission: String,
}

/// What `__serve` hands the command it runs, in `SERVED_ENV`: where it came
/// from and the lifeline that tells it its caller is gone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Served {
    pub submission: String,
    pub launch: Option<LaunchName>,
    pub claude_code_session: Option<String>,
    pub caller: Option<crate::callers::Caller>,
    pub origin_host: String,
    /// The read end of the lifeline: EOF on it, or a byte, means the caller
    /// is gone.
    pub lifeline: i32,
    /// The write end of the readiness pipe: the command writes one byte to it
    /// once its signal handling is in place, and `__serve` holds signals for
    /// it until then, since one that came sooner would kill it unrecorded.
    pub ready: i32,
}

pub const SERVED_ENV: &str = "HRAFNAR_SERVED";

static SERVED: std::sync::OnceLock<Option<Served>> = std::sync::OnceLock::new();

/// Read `SERVED_ENV` and remove it, so nothing this hrafnar starts inherits
/// it. Call from `main` before any thread exists.
pub fn capture_served() {
    let value = std::env::var(SERVED_ENV).ok();
    // SAFETY: called from `main` before any other thread is started.
    unsafe { std::env::remove_var(SERVED_ENV) };
    let served: Option<Served> = value.and_then(|v| serde_json::from_str(&v).ok());
    if let Some(served) = &served {
        // Not for anything this process starts: they are this process's to
        // watch and to answer on.
        for fd in [served.lifeline, served.ready] {
            if fd >= 0 {
                // SAFETY: fcntl on a descriptor `__serve` handed this process.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
        }
    }
    let _ = SERVED.set(served);
}

/// Tell `__serve` this process can take signals now, once.
pub fn say_ready() {
    use std::os::fd::FromRawFd;
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(fd) = served().map(|s| s.ready) else {
        return;
    };
    if fd < 0 || SAID.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    // SAFETY: the descriptor `__serve` handed this process, taken once.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let _ = file.write_all(b"r");
}

/// The context this process was served with, when `__serve` started it.
pub fn served() -> Option<&'static Served> {
    SERVED.get_or_init(|| None).as_ref()
}

/// A line to add where a harness was not found on this process's PATH, when
/// `__serve` started it, and empty otherwise. That PATH is the one an ssh
/// command gets on this host, run by the user's shell non-interactively, so it
/// lacks whatever only an interactive shell's startup file adds; an operator
/// who sees the harness in their own shell here would otherwise read the
/// refusal as false. A harness looked up on a profile entry's `env.PATH`
/// instead must not get it.
pub fn ssh_path_note() -> String {
    match served() {
        Some(served) => format!(
            "\n  This command came over ssh from {}, so it has the PATH an ssh command \
             gets on this host, which lacks what only an interactive shell adds. \
             See `hrafnar man remote`.",
            served.origin_host
        ),
        None => String::new(),
    }
}

/// The lifeline's read end, once: whoever takes it watches it.
pub fn take_lifeline() -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    static TAKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let fd = served()?.lifeline;
    if fd < 0 || TAKEN.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    // SAFETY: the descriptor `__serve` handed this process, taken once.
    Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// The identity a greeting names: this build's source, and its compiled
/// harness bounds, which are source too, but are what the two sides most need
/// to agree on.
pub fn greeting() -> String {
    format!("{GREETING} {} {}", crate::SOURCE_ID, bounds_id())
}

/// A short hash of every harness's compiled version bounds.
pub fn bounds_id() -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for harness in crate::harness::Harness::all() {
        let bounds = harness.version_bounds();
        let refused = bounds
            .refused_from
            .map_or_else(|| "-".to_owned(), |t| t.to_string());
        hash.update(format!("{} {} {refused}\n", harness.as_str(), bounds.minimum).as_bytes());
    }
    hash.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A host operand ssh can be given safely: not empty, no option, no space.
pub fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && !host.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_reads_back_as_written() {
        let frames = [
            Frame::new(Kind::Stdout, b"answer\n".to_vec()),
            Frame::json(Kind::Signal, &Signal { seq: 1, signal: 2 }),
            Frame::new(Kind::ServerHeartbeat, Vec::new()),
        ];
        let mut wire = Vec::new();
        for frame in &frames {
            frame.write_to(&mut wire).expect("write");
        }
        let mut read = wire.as_slice();
        for frame in &frames {
            assert_eq!(
                Frame::read_from(&mut read).expect("read").as_ref(),
                Some(frame)
            );
        }
        assert_eq!(Frame::read_from(&mut read).expect("end"), None);
    }

    /// A frame cut off by a lost link is an error, never a short frame.
    #[test]
    fn a_truncated_frame_is_an_error() {
        let wire = Frame::new(Kind::Stdout, b"answer".to_vec()).encode();
        for cut in 1..wire.len() {
            assert!(Frame::read_from(&mut &wire[..cut]).is_err(), "{cut}");
        }
        let mut huge = vec![Kind::Stdout as u8];
        huge.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(Frame::read_from(&mut huge.as_slice()).is_err());
    }

    #[test]
    fn a_host_operand_is_never_an_option() {
        assert!(valid_host("bygg"));
        assert!(valid_host("folk@bygg.example.ts.net"));
        for bad in ["", "-oProxyCommand=x", "a b", "a\nb"] {
            assert!(!valid_host(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_greeting_names_the_build_and_its_bounds() {
        let line = greeting();
        assert!(line.starts_with(GREETING));
        assert!(line.contains(crate::SOURCE_ID));
        assert_eq!(bounds_id().len(), 16);
    }
}
