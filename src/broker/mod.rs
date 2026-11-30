//! Nested runs from inside a sandbox.
//!
//! A session hrafnar launched under a sandbox cannot launch a nested run
//! itself: the nested harness needs its own home writable (codex opens
//! `~/.codex/installation_id` read-write on every start; claude writes its
//! transcript under `~/.claude`), and granting a harness home to a sandbox
//! hands it the config, rules and credentials that switch that sandbox off.
//! So the outer hrafnar process, which is unsandboxed and alive for the whole
//! run, serves a broker. A nested `hrafnar` inside the session sends the
//! broker its request and the broker runs it.
//!
//! - `peer`: who sent each packet, and which run that sender belongs to.
//! - `policy`: what that run may have launched for it.
//! - `wire`: the packets.
//! - `server`: the listener the outer hrafnar serves, and run registration.
//! - `client`: what a nested `hrafnar` becomes.
//!
//! The transport is a `SOCK_SEQPACKET` socket. hrafnar runs codex with
//! network enabled at both sandbox levels (`harness::codex` says why), so
//! codex installs no seccomp filter that would block `connect` from inside.

pub mod client;
pub mod fence;
pub mod host;
pub mod peer;
pub mod policy;
pub mod server;
pub mod wire;

pub use server::{Admission, Broker, Caller, Executor, Handle, Settlement};
