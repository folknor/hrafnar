//! Nested runs from inside a sandbox.
//!
//! A session hrafnar launched under a sandbox cannot run `hrafnar` itself:
//! the harness it would start needs its own home writable (codex opens
//! `~/.codex/installation_id` read-write on every start; claude writes its
//! transcript under `~/.claude`), and the sandbox forbids that. So the outer
//! hrafnar process, which is unsandboxed and alive for the whole run, serves
//! a broker, and a nested `hrafnar` hands its whole command to it: the
//! arguments, the working directory, and its own stdin, stdout and stderr as
//! descriptors. The broker runs that command as an ordinary `hrafnar` outside
//! the sandbox on those descriptors and relays its exit status. A nested
//! call is therefore exactly the call the operator would make: same
//! profiles, sandboxes, roots and environment, any verb, the same stdio.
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
//!
//! A relayed command also learns its lineage (`RelayContext`): a steering
//! command that would wait on a run it runs inside of refuses instead, since
//! that run cannot hand off before the command exits.
//!
//! The transport is a `SOCK_SEQPACKET` socket. hrafnar runs codex with
//! network enabled at both sandbox levels (`harness::codex` says why), so
//! codex installs no seccomp filter that would block `connect` from inside.
//! agy's terminal sandbox allows the `connect` but hides hrafnar's data
//! directory, so a contained agy run is granted the socket's directory
//! (`Permissions::agy_args`).

pub mod client;
pub mod peer;
pub mod server;
pub mod wire;

pub use server::{Admission, Broker, Caller, Executor, Handle, Settlement, Signals};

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

/// Set on every harness hrafnar starts, to that run's id
/// (`harness::lifecycle`): a process that sees it runs inside a session
/// hrafnar launched, broker or none. Never removed on capture: it is the
/// harness's own, and each level sets its own.
///
/// A contract with tools outside hrafnar too (`docs/nested.md`): set and not
/// empty for every harness process, resumed or fresh, over any profile's
/// value. shepr's claude hooks do nothing when they see it, or they would
/// report a worker as the agent of the pane it was started from, and its Stop
/// hook would hold the worker's turn open.
pub const WORKER_ENV: &str = "HRAFNAR_WORKER_RUN";

/// Whether this process runs inside a harness hrafnar started.
pub fn inside_worker() -> bool {
    std::env::var_os(WORKER_ENV).is_some_and(|v| !v.is_empty())
}

/// The invocation (`RunId`) of the run whose harness asked for a relayed
/// command. Set by `relay` alone, on the process it spawns.
pub const PARENT_ENV: &str = "HRAFNAR_PARENT_RUN";
/// The broker's resolved data base (the XDG data home, before `hrafnar/`),
/// absolute, so a relayed command records into the broker's own store even
/// when the inherited `XDG_DATA_HOME` or `HOME` is relative to another cwd.
pub const DATA_ENV: &str = "HRAFNAR_RELAY_DATA";

/// Every run above a relayed command, and every run whose handoff waits on
/// one of them (a recovered run's predecessor), comma-separated.
pub const ANCESTOR_RUNS_ENV: &str = "HRAFNAR_ANCESTOR_RUNS";
/// Every launch above a relayed command, comma-separated.
pub const ANCESTOR_LAUNCHES_ENV: &str = "HRAFNAR_ANCESTOR_LAUNCHES";

/// When the nested call a command is relayed for runs out of its
/// `--deadline-secs` (`wire::Hello::deadline`); unset when it gave none.
pub const DEADLINE_ENV: &str = "HRAFNAR_RELAY_DEADLINE";

/// What the broker told a relayed `hrafnar` about where it came from.
#[derive(Clone, Debug, Default)]
pub struct RelayContext {
    /// The run that relayed this command: every row this process records
    /// names it as `parent_run`. The edge is stamped by the broker from its
    /// registration, never taken from anything the requesting agent sent.
    pub parent_run: Option<crate::sessions::handoff::RunId>,
    pub data_base: Option<std::path::PathBuf>,
    /// The runs and launches this command runs inside of. A steering command
    /// may never wait on one of them: their turn cannot end, and their
    /// handoff cannot be published, before this command has exited.
    pub ancestor_runs: Vec<crate::sessions::handoff::RunId>,
    pub ancestor_launches: Vec<crate::launches::LaunchId>,
    /// `DEADLINE_ENV`.
    pub deadline: Option<u64>,
}

impl RelayContext {
    /// Whether steering run `run` (recovering `predecessor`, of `launch`), or
    /// waiting on it, would wait on this command itself.
    pub fn cycle(&self, run: &str, predecessor: Option<&str>, launch: Option<&str>) -> bool {
        self.ancestor_runs
            .iter()
            .any(|r| r.as_str() == run || Some(r.as_str()) == predecessor)
            || launch.is_some_and(|l| self.ancestor_launches.iter().any(|a| a.as_str() == l))
    }

    /// Whether a claim by `launch` belongs to a command this one runs inside.
    pub fn claim_cycle(&self, launch: &str) -> bool {
        self.ancestor_launches.iter().any(|a| a.as_str() == launch)
    }
}

/// The lineage to hand a command relayed for `caller`: this process's own,
/// then the caller's run (and the run it recovers), then this launch.
pub fn lineage_for(caller: &Caller) -> (String, String) {
    let own = relay_context();
    let mut runs: Vec<&str> = own
        .ancestor_runs
        .iter()
        .map(crate::sessions::handoff::RunId::as_str)
        .collect();
    runs.push(caller.run_id.as_str());
    if let Some(p) = &caller.predecessor {
        runs.push(p.as_str());
    }
    let mut launches: Vec<&str> = own
        .ancestor_launches
        .iter()
        .map(crate::launches::LaunchId::as_str)
        .collect();
    if let Some(id) = crate::launches::current() {
        launches.push(id.as_str());
    }
    (runs.join(","), launches.join(","))
}

/// Whether the session this process drives was started from a profile with
/// `nested = "required"`. A `hrafnar` process drives one session (a fresh
/// run and its retries, or one message), so this is set once by the command
/// that decided it, and every marker and row the process writes carries it:
/// a message to the session inherits it from them, not from a profile.
static NESTED_REQUIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn require_nested() {
    NESTED_REQUIRED.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn nested_required() -> bool {
    NESTED_REQUIRED.load(std::sync::atomic::Ordering::SeqCst)
}

static RELAY: std::sync::OnceLock<RelayContext> = std::sync::OnceLock::new();

/// Read the relay variables and remove them from the environment, so no
/// process this `hrafnar` starts (a harness, the claude token command, a
/// hook) inherits a parent edge that is not its own. Call first thing in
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
    let list = |name: &str| -> Vec<String> {
        take(name)
            .and_then(|v| v.into_string().ok())
            .map(|v| {
                v.split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let ancestor_runs = list(ANCESTOR_RUNS_ENV)
        .into_iter()
        .filter_map(|v| crate::sessions::handoff::RunId::try_from(v).ok())
        .collect();
    let ancestor_launches = list(ANCESTOR_LAUNCHES_ENV)
        .into_iter()
        .filter_map(|v| crate::launches::LaunchId::try_from(v).ok())
        .collect();
    let deadline = take(DEADLINE_ENV)
        .and_then(|v| v.into_string().ok())
        .and_then(|v| v.parse().ok());
    let _ = RELAY.set(RelayContext {
        deadline,
        parent_run,
        data_base,
        ancestor_runs,
        ancestor_launches,
    });
}

/// The context `capture_relay_context` read; empty when it never ran (tests)
/// or this process was not relayed.
pub fn relay_context() -> &'static RelayContext {
    RELAY.get_or_init(RelayContext::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_never_waits_on_a_run_or_launch_it_runs_inside() {
        let parent = crate::sessions::handoff::RunId::default();
        let recovered = crate::sessions::handoff::RunId::default();
        let launch = crate::launches::LaunchId::mint();
        let context = RelayContext {
            ancestor_runs: vec![parent.clone(), recovered.clone()],
            ancestor_launches: vec![launch.clone()],
            ..RelayContext::default()
        };
        assert!(context.cycle(parent.as_str(), None, None), "its own parent");
        assert!(
            context.cycle("replacement", Some(recovered.as_str()), None),
            "the recovery of a run above it"
        );
        assert!(
            context.cycle("other", None, Some(launch.as_str())),
            "any run of a launch above it"
        );
        assert!(context.claim_cycle(launch.as_str()));
        assert!(!context.cycle("unrelated", None, Some("elsewhere")));
        assert!(
            !RelayContext::default().cycle(parent.as_str(), None, None),
            "a command typed by hand runs inside nothing"
        );
    }
}
