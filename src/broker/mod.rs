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
//! request came from, stops a relayed command when that run ends, and lets
//! the run's turn hand off only once the commands it relayed have settled.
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
