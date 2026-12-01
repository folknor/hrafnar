//! Nested runs from inside a sandbox.
//!
//! A session hrafnar launched under a sandbox cannot run `hrafnar` itself:
//! the harness it would start needs its own home writable (codex opens
//! `~/.codex/installation_id` read-write on every start; claude writes its
//! transcript under `~/.claude`), and the sandbox forbids that. So the outer
//! hrafnar process, which is unsandboxed and alive for the whole run, serves
//! a broker, and a nested `hrafnar` hands its whole command to it: the
//! arguments, the working directory and stdin. The broker runs that command
//! as an ordinary `hrafnar` outside the sandbox and relays its output and
//! exit status. A nested call is therefore exactly the call the operator
//! would make: same profiles, sandboxes, roots and environment, any verb.
//!
//! What the broker adds is plumbing, not policy: it identifies which run a
//! request came from, stamps the relayed command with that run's id so what
//! it records names its parent (`RelayContext`), stops a relayed command when
//! that run ends, and lets the run's turn hand off only once the commands it
//! relayed have settled.
//!
//! - `peer`: who sent each packet, and which run that sender belongs to.
//! - `wire`: the packets.
//! - `server`: the listener the outer hrafnar serves, and run registration.
//! - `client`: what a nested `hrafnar` becomes.
//! - `fence`: a session whose relayed commands were not confirmed settled.
//!
//! The transport is a `SOCK_SEQPACKET` socket. hrafnar runs codex with
//! network enabled at both sandbox levels (`harness::codex` says why), so
//! codex installs no seccomp filter that would block `connect` from inside.

pub mod client;
pub mod fence;
pub mod peer;
pub mod server;
pub mod wire;

pub use server::{Admission, Broker, Caller, Executor, Handle, Settlement};

/// The variable carrying how many relayed levels deep a hrafnar process
/// runs: 0, or unset, for one the operator started.
pub const DEPTH_ENV: &str = "HRAFNAR_BROKER_DEPTH";

/// This process's depth, from `DEPTH_ENV`.
pub fn own_depth() -> u32 {
    std::env::var(DEPTH_ENV)
        .ok()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0)
}

/// The invocation (`RunId`) of the run whose harness asked for a relayed
/// command. Set by `relay` alone, on the process it spawns.
pub const PARENT_ENV: &str = "HRAFNAR_PARENT_RUN";
/// The broker's resolved data base (the XDG data home, before `hrafnar/`),
/// absolute, so a relayed command records into the broker's own store even
/// when the inherited `XDG_DATA_HOME` or `HOME` is relative to another cwd.
pub const DATA_ENV: &str = "HRAFNAR_RELAY_DATA";

/// What the broker told a relayed `hrafnar` about where it came from.
#[derive(Clone, Debug, Default)]
pub struct RelayContext {
    /// The run that relayed this command: every row this process records
    /// names it as `parent_run`. The edge is stamped by the broker from its
    /// registration, never taken from anything the requesting agent sent.
    pub parent_run: Option<crate::sessions::handoff::RunId>,
    pub data_base: Option<std::path::PathBuf>,
}

static RELAY: std::sync::OnceLock<RelayContext> = std::sync::OnceLock::new();

/// Read the relay variables and remove them from the environment, so no
/// process this `hrafnar` starts - a harness, the claude token command, a
/// hook - inherits a parent edge that is not its own. Call first thing in
/// `main`, before any thread exists.
pub fn capture_relay_context() {
    let take = |name: &str| {
        let value = std::env::var_os(name);
        // SAFETY: called from `main` before the runtime or any other thread
        // is started, so nothing reads the environment concurrently.
        unsafe { std::env::remove_var(name) };
        value
    };
    let parent_run = take(PARENT_ENV)
        .and_then(|v| v.into_string().ok())
        .and_then(|v| crate::sessions::handoff::RunId::try_from(v).ok());
    let data_base = take(DATA_ENV)
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute());
    let _ = RELAY.set(RelayContext {
        parent_run,
        data_base,
    });
}

/// The context `capture_relay_context` read; empty when it never ran (tests)
/// or this process was not relayed.
pub fn relay_context() -> &'static RelayContext {
    RELAY.get_or_init(RelayContext::default)
}
