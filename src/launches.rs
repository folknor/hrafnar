//! Launches: one `hrafnar` command that runs a harness (a fresh run, or a
//! message), recorded from the moment it is admitted, so a caller can name
//! every invocation its own command made, and its nested runs, in one query.
//!
//! A launch can make several invocations (an automatic recovery, a claude
//! token retry), and dies, when it dies, at any point: before any invocation,
//! mid-turn, between recording steps. The session and audit logs are written
//! only when an invocation ends, so neither can say what a launch did. This
//! store is written as the launch goes, and says what it saw and what it did
//! not:
//!
//! - `launches/ids/ID`: the receipt, the one commit point of admission.
//!   Published by linking a fully written file into place, so a reader never
//!   sees it partial and two admissions of one id cannot both win. It holds
//!   no project, so it can be written before the project is known.
//! - `launches/ids/ID.end`: the seal, published the same way when the command
//!   ends, with its exit status and whether its subtree settled.
//! - `launches/ids/ID.closed`: the launch takes no new message (`Closure`),
//!   published the same way, at most once, while it still runs.
//! - `launches/children/RUN/ID`: a candidate edge from the invocation `RUN`
//!   that relayed this launch. Created before the receipt; only an edge whose
//!   receipt exists and names `RUN` as its parent counts. A candidate whose
//!   receipt never committed is ignored, never cleaned: cleaning it could
//!   race the writer about to commit it.
//! - `launches/journal/ID.jsonl` (`journal-private/` for a private project):
//!   the project-bearing lines, in order: the resolved target, anything it
//!   ran outside an attempt (`Preflight`) before that spawns, any turn this
//!   launch interrupted, each automatic recovery before its replacement is
//!   admitted and what became of it, each attempt before it spawns, each attempt's
//!   outcome before its session and audit rows are written, and what became
//!   of each of those writes. No prompt or response text goes here.
//!
//! Which ids are reachable from a launch is decided by these files alone, so
//! the query reads the launch's own tree and nothing else.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::data::{DataDir, LogFamily};
use crate::sessions::handoff::{self, RunId};

pub const SCHEMA: u32 = 1;
/// The seal's own schema. A seal of schema 1 certified only that the broker
/// shut down; it never counts as settled.
pub const SEAL_SCHEMA: u32 = 2;

/// This process's launch: a `hrafnar` process is at most one launch, and the
/// markers its runs write name it, so a steering command can find the claim
/// that gates the session after the run.
static CURRENT: std::sync::OnceLock<LaunchId> = std::sync::OnceLock::new();

/// This process's launch id, once admitted.
pub fn current() -> Option<&'static LaunchId> {
    CURRENT.get()
}

/// A launch's id: the same syntax as a run id, single-use for ever.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LaunchId(String);

impl LaunchId {
    pub fn mint() -> Self {
        Self(crate::ids::generate_uuid())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for LaunchId {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        crate::harness::SessionId::parse(&value)
            .map_err(|_| anyhow::anyhow!("launch id {value:?}: use letters, digits, - and _"))?;
        Ok(Self(value))
    }
}

impl From<LaunchId> for String {
    fn from(id: LaunchId) -> Self {
        id.0
    }
}

impl std::fmt::Display for LaunchId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    Run,
    Message,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub schema: u32,
    pub launch: LaunchId,
    pub verb: Verb,
    pub hostname: String,
    pub owner: crate::process::ProcessIdentity,
    pub started_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<String>,
    #[serde(default, flatten)]
    pub tags: Tags,
}

/// What a launch is tagged with, captured once at admission and copied onto
/// its receipt and every row it writes, so they agree across its attempts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tags {
    /// `--label KEY=VALUE`, as given: never inferred. What a query takes a
    /// row's labels to be when it has none of its own is `sessions::labels`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
    /// `CLAUDE_CODE_SESSION_ID` from this process's environment: the Claude
    /// Code session at the entry to this hrafnar tree. A nested `hrafnar` is
    /// relayed to the outer one and run with its environment, so every
    /// descendant carries the entry session, never the worker that relayed
    /// it (that one is `parent_run`). A join key, not an item boundary: one
    /// Claude Code session can drive several items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_session: Option<String>,
    /// Which Claude Code agent sent this launch (`crate::callers`), resolved
    /// at admission; absent when that is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<crate::callers::Caller>,
    /// For a launch submitted from another host (`hrafnar -H`): the nonce its
    /// client made before sending it, which tells this submission's record
    /// from another under the same launch id. The caller and session above
    /// are then as that host knew them, taken as given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<String>,
    /// The host such a launch was submitted from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_host: Option<String>,
}

impl Tags {
    /// Copy the launch's provenance onto a row it writes. The one path every
    /// row takes (a finished attempt, a failed launch's audit row, a
    /// panicked attempt's outcome), so they cannot disagree. A message's
    /// row carries its own sender, never its session opener's.
    pub fn stamp(&self, row: &mut crate::sessions::SessionRow) {
        row.labels = self.labels.clone();
        row.claude_code_session = self.claude_code_session.clone();
        row.caller = self.caller.clone();
    }

    /// The variable Claude Code names its session by, in the commands it runs.
    pub const SESSION_VAR: &'static str = "CLAUDE_CODE_SESSION_ID";

    /// Tags from `--label` arguments and this process's environment.
    pub fn observe(labels: &[String]) -> anyhow::Result<Self> {
        Ok(Self {
            labels: parse_labels(labels)?,
            claude_code_session: std::env::var(Self::SESSION_VAR)
                .ok()
                .filter(|id| crate::harness::SessionId::is_safe(id)),
            caller: None,
            submission: None,
            origin_host: None,
        })
    }
}

/// `KEY=VALUE` labels: a key of 1 to 64 lowercase letters, digits, `_`, `.`
/// or `-`, a value of 1 to 256 characters with no control characters, each
/// key once.
pub fn parse_labels(
    labels: &[String],
) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    let mut out = std::collections::BTreeMap::new();
    for label in labels {
        let Some((key, value)) = label.split_once('=') else {
            anyhow::bail!("--label {label}: write KEY=VALUE");
        };
        let key_ok = (1..=64).contains(&key.len())
            && key.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-')
            });
        if !key_ok {
            anyhow::bail!("--label {label}: a key is 1 to 64 lowercase letters, digits, _, . or -");
        }
        if value.is_empty() || value.chars().count() > 256 || value.chars().any(char::is_control) {
            anyhow::bail!(
                "--label {label}: a value is 1 to 256 characters, none of them control characters"
            );
        }
        if out.insert(key.to_owned(), value.to_owned()).is_some() {
            anyhow::bail!("--label {key} is given twice");
        }
    }
    Ok(out)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Seal {
    pub schema: u32,
    pub exit_code: i32,
    /// No further attempt of this launch can be admitted, every keeper it
    /// started reported a clean teardown, and everything its attempts
    /// relayed is confirmed over, recursively. Independent of whether its
    /// claims were released: a recording failure blocks a session without
    /// meaning anything is still running.
    pub settled: bool,
    pub ended_epoch: u64,
    /// The typed reason the command refused before its harness started,
    /// when it ended on one. Only a seal the command's own normal exit
    /// publishes carries it; a forced or panic seal never does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Refusal>,
    /// The run id of the invocation whose result the command reported, when
    /// it made one: after a recovery, the attempt selected over the other.
    /// Only a seal the command's own normal exit publishes carries it; a
    /// forced or panic seal, and a launch that admitted no attempt, never
    /// does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
}

/// Which automatic recovery a launch ran for one of its attempts
/// (`Event::RecoveryIntent`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryKind {
    /// A claude refused its login before any work, relaunched as a new
    /// session on a `claude_token_command` token.
    ClaudeToken,
    /// A codex death resumed once.
    AutoResume,
    /// Read only: a value written by a newer hrafnar. Never written.
    #[serde(other)]
    Unknown,
}

/// What the evidence says of whether a replacement reached its harness
/// (`Event::RecoveryOutcome`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Entry {
    /// The harness printed a recognized protocol event, or refused it in
    /// its own recognized words.
    Entered,
    /// Neither, but a process may have run: whatever it did is unknown.
    Uncertain,
    /// Nothing of it ran.
    NotStarted,
    /// Read only: a value written by a newer hrafnar. Never written.
    #[serde(other)]
    Unknown,
}

/// Why a launch refused before its harness started: part of the contract
/// `sessions --launch --json` exposes, so readers can classify a refusal
/// without its prose. Additive within `SEAL_SCHEMA`: an older reader that
/// meets a value it does not know decodes it as `Unknown`, so a newer reason
/// never makes a seal unreadable or stops it certifying its launch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Refusal {
    pub reason: RefusalReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<RefusalDetail>,
    /// The version check a `harness_version_*` reason rests on, whole: a
    /// reader on any host shows the refusal from it
    /// (`VersionCheck::describe`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<crate::harness::VersionCheck>,
}

impl Refusal {
    /// The refusal of a harness whose version check did not pass.
    pub fn of_version(check: crate::harness::VersionCheck) -> Self {
        use crate::harness::Verdict;
        Self {
            reason: match check.verdict {
                Verdict::BelowMinimum => RefusalReason::HarnessVersionBelowMinimum,
                Verdict::NotYetSupported => RefusalReason::HarnessVersionNotYetSupported,
                // A supported harness is admitted, and `Unknown` is never
                // written, so neither is refused here.
                Verdict::Unavailable | Verdict::Supported | Verdict::Unknown => {
                    RefusalReason::HarnessVersionUnavailable
                }
            },
            detail: None,
            harness_version: Some(check),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// The profile has `nested = "required"` and the broker that relays the
    /// session's nested `hrafnar` calls could not start.
    RequiredNestedBrokerUnavailable,
    /// The harness is older than hrafnar supports.
    HarnessVersionBelowMinimum,
    /// The harness is newer than this hrafnar supports.
    HarnessVersionNotYetSupported,
    /// The harness's version could not be established.
    HarnessVersionUnavailable,
    /// Read only: a value written by a newer hrafnar. Never written.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalDetail {
    /// The broker's socket path exceeds the kernel's limit: the data
    /// directory's path is too long.
    SocketPathTooLong,
    /// Read only: a value written by a newer hrafnar. Never written.
    #[serde(other)]
    Unknown,
}

impl Seal {
    /// Whether this seal certifies its launch's subtree over.
    pub fn certifies(&self) -> bool {
        self.schema == SEAL_SCHEMA && self.settled
    }
}

/// What became of one write an attempt owes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    NotAttempted,
    InProgress,
    Done,
    Skipped,
    Failed,
    /// It was under way when the launch panicked: it may or may not have
    /// landed.
    Unknown,
    /// The handoff published after a panic: it wakes the waiters with a
    /// refusal and authorizes nothing.
    FailureReceipt,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Obligation {
    Audit,
    Sidecar,
    Handoff,
}

/// What a launch runs outside any attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preflight {
    /// `--version` of the harness, before it is admitted
    /// (`harness::admission`).
    VersionCheck,
    /// The operator's `claude_token_command`.
    ClaudeTokenCommand,
    /// Read only: a value written by a newer hrafnar. Never written.
    #[serde(other)]
    Unknown,
}

impl Preflight {
    fn name(self) -> &'static str {
        match self {
            Self::VersionCheck => "the harness version check",
            Self::ClaudeTokenCommand => "claude_token_command",
            Self::Unknown => "a preflight",
        }
    }
}

/// One journal line. A build that does not know an event reads its line as
/// unreadable: the launch then never certifies a dead child as empty
/// (`journal_spawned_nothing`) and never shows complete, so adding one is
/// safe, if noisy, for an older hrafnar on the same store.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The project the launch runs in, and for a message the session it was
    /// first resolved to. A run also names the harness and profile entry it
    /// selected, so `hrafnar ps` can show them before any row exists; absent
    /// on a message, and in journals written before they were recorded.
    Resolved {
        project: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<crate::harness::ProfileOrigin>,
    },
    /// About to interrupt this run's turn; `interrupted` follows.
    Interrupting {
        session: String,
        run_id: String,
    },
    Interrupted {
        session: String,
        effective: bool,
    },
    /// About to spawn something that belongs to no attempt. Written before
    /// it spawns, which does not happen when this cannot be written. Nothing
    /// says it ended: only a seal does.
    PreflightStarted {
        what: Preflight,
        epoch: u64,
    },
    /// Admitted before anything of it can run: reserved, not yet spawned.
    Attempt {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        predecessor: Option<String>,
        /// `fresh` or `resume`.
        start: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        /// When the attempt was admitted (`Launch::attempt`); absent in
        /// journals written before it was recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_epoch: Option<u64>,
    },
    /// What the attempt's row says, minus prompts and response, written
    /// before that row. `panicked` when the launch died before it ended.
    Outcome {
        run_id: String,
        row: Box<crate::sessions::SessionRow>,
        #[serde(default)]
        panicked: bool,
    },
    Disposition {
        run_id: String,
        obligation: Obligation,
        state: State,
    },
    /// About to admit a replacement for the attempt `source`. Written
    /// before the replacement is admitted, which does not happen when this
    /// cannot be written. A `recovery_outcome` follows unless the launch
    /// died or could not write it.
    RecoveryIntent {
        source: String,
        kind: RecoveryKind,
    },
    /// What became of that replacement: its run id, null when it was refused
    /// before it got one; whether it reached its harness, for a recovery
    /// whose harness can say (`claude_token`); and whether its result was
    /// selected over the source's.
    RecoveryOutcome {
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replacement: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<Entry>,
        selected: bool,
    },
}

fn ids_dir(data: &DataDir) -> Option<PathBuf> {
    Some(data.root()?.join("launches").join("ids"))
}
fn children_dir(data: &DataDir, run: &str) -> Option<PathBuf> {
    Some(data.root()?.join("launches").join("children").join(run))
}
fn journal_path(data: &DataDir, family: LogFamily, id: &LaunchId) -> Option<PathBuf> {
    let dir = match family {
        LogFamily::Public => "journal",
        LogFamily::Private => "journal-private",
    };
    Some(
        data.root()?
            .join("launches")
            .join(dir)
            .join(format!("{}.jsonl", id.as_str())),
    )
}

/// Write `bytes` to `path` atomically, refusing an existing file: the whole
/// content becomes visible at once, or nothing does.
fn publish_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no parent"))?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".tmp-{}", crate::ids::generate_uuid()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        std::fs::hard_link(&tmp, path)
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> std::io::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(std::io::Error::other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn read_receipt(data: &DataDir, id: &LaunchId) -> std::io::Result<Option<Receipt>> {
    let Some(dir) = ids_dir(data) else {
        return Err(std::io::Error::other("no data directory"));
    };
    read_json(&dir.join(id.as_str()))
}

pub fn read_seal(data: &DataDir, id: &LaunchId) -> std::io::Result<Option<Seal>> {
    let Some(dir) = ids_dir(data) else {
        return Err(std::io::Error::other("no data directory"));
    };
    read_json(&dir.join(format!("{}.end", id.as_str())))
}

/// Why a launch's runs take no new message (`Closure`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Declines {
    /// It has taken as many messages as one launch takes.
    Cap,
    /// Its `hrafnar` was told to stop.
    Stopping,
    /// The running tool requested a finish.
    Finished,
}

/// `launches/ids/ID.closed`: the launch's promise that no run of it takes a
/// message submitted from now on, published by its owner the moment that is
/// certain, so a sender can refuse before interrupting a turn for nothing.
/// Closure is monotonic for the launch: the owner counts its takes, a stop
/// is never lifted, and a finish reservation is irrevocable.
///
/// Cap and stop refuse new submissions. A take already past its checks when
/// that closure is published still accepts the message it found, which its sender
/// learns by settling, as always. The owner's own checks
/// (`app::launch::take_message`) stay the authority; the closure is written
/// only once they would already decline, and a failed write leaves the
/// sender to learn the decline after the turn, as from an older owner. A
/// finish reservation also prevents the exact invocation from taking a
/// message already in the slot, through the invocation decision lock.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Closure {
    pub declines: Declines,
    pub epoch: u64,
}

impl Closure {
    pub fn describe(&self, id: &LaunchId) -> String {
        match self.declines {
            Declines::Cap => format!(
                "launch {id} has taken as many messages as one launch takes, and takes no more"
            ),
            Declines::Stopping => format!("launch {id} is stopping, and takes no more messages"),
            Declines::Finished => format!("launch {id} is finishing, and takes no more messages"),
        }
    }
}

pub fn read_closure(data: &DataDir, id: &LaunchId) -> std::io::Result<Option<Closure>> {
    let Some(dir) = ids_dir(data) else {
        return Err(std::io::Error::other("no data directory"));
    };
    read_json(&dir.join(format!("{}.closed", id.as_str())))
}

pub(crate) fn close_mailbox(
    data: &DataDir,
    id: &LaunchId,
    declines: Declines,
) -> std::io::Result<()> {
    let dir = ids_dir(data).ok_or_else(|| std::io::Error::other("no data directory"))?;
    let closure = Closure {
        declines,
        epoch: crate::harness::now_epoch_secs(),
    };
    let bytes = serde_json::to_vec(&closure).map_err(std::io::Error::other)?;
    match publish_new(&dir.join(format!("{id}.closed")), &bytes) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

/// One attempt as this process saw it, kept above the panic boundary: its
/// reservation (so unwinding the launch task cannot drop the last one and
/// take the markers with it), what it was sent, the session it asked for, and
/// what it still owes.
pub struct Attempt {
    pub run_id: RunId,
    harness: crate::harness::Harness,
    /// In memory only: the journal holds no prompt text.
    sent: crate::harness::Sent,
    pub requested_session: Option<String>,
    /// When it was admitted: the same value its journal line and every row
    /// of it carry, a panicked attempt's included.
    started_epoch: u64,
    reservation: Option<Arc<crate::inflight::Reservation>>,
    outcome: State,
    audit: State,
    sidecar: State,
    handoff: State,
    /// The handoff exactly as computed, once it is.
    payload: Option<handoff::Handoff>,
    /// The result, once the attempt returned to its recorder.
    result: Option<AttemptFacts>,
    /// What its invocation established about its processes, once it
    /// returned (`harness::invoke`). Absent means nobody saw them end.
    verdict: Option<Verdict>,
}

/// What one invocation established about everything it started.
#[derive(Clone)]
struct Verdict {
    /// Every keeper it admitted reported a clean teardown, or never launched.
    teardown: Result<(), String>,
    /// Nested runs not yet confirmed settled when it returned. Rechecked when
    /// the launch decides its claims, by which time its broker has shut down.
    nested: Vec<crate::broker::Settlement>,
}

/// Enough of an attempt's result to record it after a panic: its whole row,
/// prompts included, as its recorder built it.
#[derive(Clone)]
struct AttemptFacts {
    session_id: Option<String>,
    row: crate::sessions::SessionRow,
}

struct Inner {
    data: DataDir,
    id: LaunchId,
    tags: Tags,
    family: Mutex<Option<LogFamily>>,
    attempts: Mutex<Vec<Attempt>>,
    /// Every preflight begun (`begin_preflight`).
    preflights: Mutex<Vec<PreflightState>>,
    settled: Mutex<Settlement>,
    /// Every session this launch claimed (`crate::claims`).
    claims: Mutex<Vec<crate::harness::SessionId>>,
    /// Ids a fresh attempt produced that could not be bound: never recorded.
    unbindable: Mutex<std::collections::HashSet<String>>,
    /// The one terminal publisher (`Launch::seal`).
    terminal: Mutex<Terminal>,
    sealed: tokio::sync::watch::Sender<bool>,
    /// Why the claims were kept, once decided.
    claims_kept: Mutex<Option<Option<String>>>,
    /// The launch's task panicked (`reconcile_panic`).
    panicked: std::sync::atomic::AtomicBool,
    /// The attempt whose result the command reports (`select`).
    selected: Mutex<Option<RunId>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Terminal {
    Open,
    Publishing,
    /// A forced exit took the seal: nothing may release a claim after it.
    Forced,
    Done,
}

/// Whether the commands this launch's sessions relayed are confirmed over.
#[derive(Clone, Copy)]
enum Settlement {
    /// No broker was served: nothing could be relayed.
    NoBroker,
    /// A broker is serving and has not shut down: a launch sealed now (a
    /// panic) cannot claim anything it relayed has exited.
    Serving,
    Shutdown(bool),
}

/// The handle a launch is recorded through. Cloned into every invocation.
#[derive(Clone)]
pub struct Launch(Arc<Inner>);

struct PreflightState {
    what: Preflight,
    /// What its teardown established; `None` until it has reported.
    teardown: Option<Result<(), String>>,
}

/// A preflight its launch answers for, from before it spawns. Dropped
/// without `over`, nobody saw what it started end, and the launch never
/// settles.
#[must_use = "a preflight whose end is never reported keeps its launch unsettled"]
pub struct BegunPreflight {
    launch: Launch,
    index: usize,
}

impl BegunPreflight {
    /// What its teardown established.
    pub fn over(self, teardown: Result<(), String>) {
        if let Some(slot) = lock(&self.launch.0.preflights).get_mut(self.index) {
            slot.teardown = Some(teardown);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Launch {
    /// Admit a launch: the candidate edge first, then the receipt, which is
    /// the commit. `requested` is the caller's id; otherwise one is minted.
    pub fn admit(
        data: &DataDir,
        requested: Option<LaunchId>,
        verb: Verb,
        parent_run: Option<&RunId>,
    ) -> anyhow::Result<Launch> {
        Self::admit_tagged(data, requested, verb, parent_run, Tags::default())
    }

    /// `admit`, with the launch's `Tags`.
    pub fn admit_tagged(
        data: &DataDir,
        requested: Option<LaunchId>,
        verb: Verb,
        parent_run: Option<&RunId>,
        mut tags: Tags,
    ) -> anyhow::Result<Launch> {
        // A caller-chosen id is what a Claude Code hook could have seen on
        // the command line (`crate::callers`). Held until the receipt is
        // published, so the receipt reflects every observation made before
        // it. A launch entering from Claude Code is resolved against its
        // entry session; a relayed one against the hook hrafnar registered
        // in its parent invocation's claude worker, never the entry session,
        // which did not send it.
        let scope = match (parent_run, &tags.claude_code_session) {
            (Some(run), _) => Some(crate::callers::Scope::Run { run: run.as_str() }),
            (None, Some(session)) => Some(crate::callers::Scope::Root { session }),
            (None, None) => None,
        };
        // A submission from another host carries its caller as that host
        // resolved it; this host's hook store knows nothing about it.
        let held = match (&requested, scope) {
            (Some(id), Some(_)) if tags.submission.is_none() => {
                crate::callers::hold(data, id.as_str())
            }
            _ => None,
        };
        if let (Some(held), Some(scope)) = (&held, scope) {
            tags.caller = held.caller(scope);
        }
        let id = requested.unwrap_or_else(LaunchId::mint);
        let dir = ids_dir(data).ok_or_else(|| anyhow::anyhow!("no data directory for launches"))?;
        if let Some(parent) = parent_run {
            let edge_dir = children_dir(data, parent.as_str())
                .ok_or_else(|| anyhow::anyhow!("no data directory for launches"))?;
            std::fs::create_dir_all(&edge_dir)?;
            // An identical candidate a dead contender left is fine: the
            // receipt decides.
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(edge_dir.join(id.as_str()))
            {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let receipt = Receipt {
            schema: SCHEMA,
            launch: id.clone(),
            verb,
            hostname: crate::config::hostname().to_string(),
            owner: crate::process::ProcessIdentity::observe(std::process::id())
                .expect("own positive pid"),
            started_epoch: crate::harness::now_epoch_secs(),
            parent_run: parent_run.map(|r| r.as_str().to_owned()),
            tags: tags.clone(),
        };
        let bytes = serde_json::to_vec(&receipt)?;
        match publish_new(&dir.join(id.as_str()), &bytes) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                anyhow::bail!(
                    "launch id {id} was already used: an id names one launch, for ever. Nothing was run."
                )
            }
            Err(e) => anyhow::bail!("could not record the launch: {e}. Nothing was run."),
        }
        drop(held);
        let _ = CURRENT.set(id.clone());
        Ok(Launch(Arc::new(Inner {
            data: data.clone(),
            id,
            tags,
            family: Mutex::new(None),
            attempts: Mutex::new(Vec::new()),
            preflights: Mutex::new(Vec::new()),
            settled: Mutex::new(Settlement::NoBroker),
            claims: Mutex::new(Vec::new()),
            unbindable: Mutex::new(std::collections::HashSet::new()),
            terminal: Mutex::new(Terminal::Open),
            sealed: tokio::sync::watch::channel(false).0,
            claims_kept: Mutex::new(None),
            panicked: std::sync::atomic::AtomicBool::new(false),
            selected: Mutex::new(None),
        })))
    }

    /// Claim `session` before an attempt may advance it (`crate::claims`):
    /// before `go` of a resume, and before its first sidecar row.
    pub fn claim(&self, session: &crate::harness::SessionId) -> Result<(), String> {
        if lock(&self.0.unbindable).contains(session.as_str()) {
            return Err(format!(
                "session {} could not be bound to this launch",
                session.as_str()
            ));
        }
        crate::claims::claim(&self.0.data, session, self.0.id.as_str())?;
        let mut claims = lock(&self.0.claims);
        if !claims.contains(session) {
            claims.push(session.clone());
        }
        Ok(())
    }

    /// Write this launch's claim on `session`, which the caller found free
    /// under the session lock it holds.
    pub fn claim_locked(&self, session: &crate::harness::SessionId) -> std::io::Result<()> {
        crate::claims::write_locked(&self.0.data, session, self.0.id.as_str())?;
        let mut claims = lock(&self.0.claims);
        if !claims.contains(session) {
            claims.push(session.clone());
        }
        Ok(())
    }

    /// Bind an id a fresh attempt produced, before its first reuse or row:
    /// it must be new (no row of it exists) and claimable. One that is not
    /// is never recorded and never resumed by this launch.
    pub fn bind_fresh(&self, session: &str) -> Result<(), String> {
        let bound = crate::harness::SessionId::parse(session)
            .map_err(|e| format!("invalid session id {session:?}: {e}"))
            .and_then(|id| {
                // Under the session lock, with the claim: every row is
                // written under a claim, so none can appear in between.
                let data = &self.0.data;
                crate::claims::claim_if(data, &id, self.0.id.as_str(), || {
                    match crate::sessions::may_have_row(data, session) {
                        Ok(false) => Ok(()),
                        Ok(true) => Err(format!(
                            "session {session} was reported for a fresh run but is already \
                             recorded"
                        )),
                        Err(e) => Err(format!(
                            "session {session}: could not check that it is new: {e}"
                        )),
                    }
                })?;
                let mut claims = lock(&self.0.claims);
                if !claims.contains(&id) {
                    claims.push(id);
                }
                Ok(())
            });
        if bound.is_err() {
            lock(&self.0.unbindable).insert(session.to_owned());
        }
        bound
    }

    /// Publish that this launch takes no new message (`Closure`). The first
    /// reason stands; a failure is only warned about.
    pub fn close_mailbox(&self, declines: Declines) {
        if let Err(e) = close_mailbox(&self.0.data, &self.0.id, declines) {
            errln!(
                "warning: could not record that launch {} takes no more messages: {e}",
                self.0.id
            );
        }
    }

    /// Whether `session` is an id this launch could not bind: never to be
    /// resumed by it, an automatic recovery included.
    pub fn unbindable(&self, session: &str) -> bool {
        lock(&self.0.unbindable).contains(session)
    }

    /// The invocation for `run_id` launched nothing: nothing of it can still
    /// be running.
    pub fn launched_nothing(&self, run_id: &RunId) {
        self.verdict(run_id, Ok(()), Vec::new());
    }

    /// Whether a sidecar row for `session` may be written: the session is
    /// claimed by this launch, claiming it now if need be.
    pub fn may_record(&self, session: &str) -> Result<(), String> {
        let id = crate::harness::SessionId::parse(session)
            .map_err(|e| format!("invalid session id {session:?}: {e}"))?;
        self.claim(&id)
    }

    /// What one invocation established about its processes.
    pub fn verdict(
        &self,
        run_id: &RunId,
        teardown: Result<(), String>,
        nested: Vec<crate::broker::Settlement>,
    ) {
        self.with_attempt(run_id.as_str(), |a| {
            a.verdict = Some(Verdict { teardown, nested });
        });
    }

    /// Record that something outside any attempt is about to spawn, whose
    /// teardown this launch then answers for. The caller does not spawn it on
    /// an error: a launch that died could otherwise be taken to have run
    /// nothing (`children_settled`).
    pub fn begin_preflight(&self, what: Preflight) -> std::io::Result<BegunPreflight> {
        self.append(&Event::PreflightStarted {
            what,
            epoch: crate::harness::now_epoch_secs(),
        })?;
        let mut preflights = lock(&self.0.preflights);
        preflights.push(PreflightState {
            what,
            teardown: None,
        });
        Ok(BegunPreflight {
            launch: self.clone(),
            index: preflights.len() - 1,
        })
    }

    /// Whether everything this launch started is confirmed over: its
    /// preflights, every attempt's keepers, and its nested runs as they stand
    /// now.
    fn processes_over(&self) -> Result<(), String> {
        for preflight in lock(&self.0.preflights).iter() {
            match &preflight.teardown {
                Some(Ok(())) => {}
                Some(Err(why)) => return Err(why.clone()),
                None => {
                    return Err(format!(
                        "{} ended before its teardown was confirmed",
                        preflight.what.name()
                    ));
                }
            }
        }
        let attempts = lock(&self.0.attempts);
        for a in attempts.iter() {
            let Some(verdict) = &a.verdict else {
                return Err(format!(
                    "run {} ended before its teardown was confirmed",
                    a.run_id
                ));
            };
            verdict
                .teardown
                .clone()
                .map_err(|why| format!("run {}: {why}", a.run_id))?;
            if verdict.nested.iter().any(|s| !s.settled_now())
                || !children_settled(&self.0.data, std::slice::from_ref(&a.run_id))
            {
                return Err(format!(
                    "run {}: nested runs it started were not confirmed settled",
                    a.run_id
                ));
            }
        }
        Ok(())
    }

    /// Whether every write the launch owed for a session landed.
    fn recorded(&self) -> Result<(), String> {
        let owed = |s: State| matches!(s, State::Done | State::Skipped | State::FailureReceipt);
        for a in lock(&self.0.attempts).iter() {
            if !owed(a.audit) {
                return Err(format!("run {}: its audit row was not recorded", a.run_id));
            }
            if !owed(a.sidecar) {
                return Err(format!(
                    "run {}: its session row was not recorded",
                    a.run_id
                ));
            }
            if !owed(a.handoff) {
                return Err(format!("run {}: its handoff was not published", a.run_id));
            }
        }
        Ok(())
    }

    /// Decide every claim: lifted only when everything the launch started
    /// is over and recorded, otherwise kept, refusing continuation, with
    /// why. Call once, after the last receipt and the broker's shutdown.
    /// Returns why the claims were kept, if they were.
    pub fn release_claims(&self) -> Option<String> {
        if let Some(decided) = lock(&self.0.claims_kept).clone() {
            return decided;
        }
        // Held for the whole decision: a forced exit either came first and
        // the claims stay as they are, held by an owner about to be gone,
        // which refuses; or it waits until they are decided.
        let terminal = lock(&self.0.terminal);
        if *terminal == Terminal::Forced {
            return Some("hrafnar was forced to exit".into());
        }
        let unbindable: Vec<String> = lock(&self.0.unbindable).iter().cloned().collect();
        // A panic lost what its attempts still owed: nothing they saw can
        // stand in for a positive verdict, a clean teardown included.
        let panicked = if self.0.panicked.load(std::sync::atomic::Ordering::SeqCst) {
            Err("hrafnar failed internally (a panic) before it could confirm the run".to_owned())
        } else {
            Ok(())
        };
        let verdict = panicked
            .and_then(|()| self.processes_over())
            .and_then(|()| self.recorded())
            .and_then(|()| match unbindable.as_slice() {
                [] => Ok(()),
                ids => Err(format!(
                    "session {} could not be bound to its run, so it was not recorded",
                    ids.join(", ")
                )),
            });
        let claims = lock(&self.0.claims).clone();
        let mut kept = verdict.clone().err();
        for session in &claims {
            let id = self.0.id.as_str();
            let result = match &verdict {
                Ok(()) => crate::claims::release(&self.0.data, session, id),
                Err(why) => crate::claims::block(&self.0.data, session, id, why),
            };
            if let Err(e) = result {
                errln!(
                    "warning: session {}: could not update its claim ({e}); it stays refused",
                    session.as_str()
                );
                kept.get_or_insert_with(|| format!("its claim could not be updated: {e}"));
            }
        }
        *lock(&self.0.claims_kept) = Some(kept.clone());
        drop(terminal);
        kept
    }

    pub fn tags(&self) -> &Tags {
        &self.0.tags
    }

    pub fn id(&self) -> &LaunchId {
        &self.0.id
    }

    /// Fix the project and log family. The journal opens here; nothing
    /// project-bearing is written before.
    pub fn resolve(
        &self,
        family: LogFamily,
        project: &Path,
        session: Option<&str>,
    ) -> anyhow::Result<()> {
        self.resolve_selected(family, project, session, None)
    }

    /// `resolve` for a run, naming the harness and profile entry it selected.
    pub fn resolve_selected(
        &self,
        family: LogFamily,
        project: &Path,
        session: Option<&str>,
        selected: Option<(
            crate::harness::Harness,
            Option<&crate::harness::ProfileOrigin>,
        )>,
    ) -> anyhow::Result<()> {
        {
            let mut current = lock(&self.0.family);
            match *current {
                Some(f) if f != family => {
                    anyhow::bail!("the project's audit privacy changed while this launch ran")
                }
                Some(_) => return Ok(()),
                None => *current = Some(family),
            }
        }
        self.append(&Event::Resolved {
            project: project.to_string_lossy().into_owned(),
            session: session.map(str::to_owned),
            harness: selected.map(|(harness, _)| harness.as_str().to_owned()),
            profile: selected.and_then(|(_, profile)| profile.cloned()),
        })
        .map_err(|e| anyhow::anyhow!("could not record the launch's target: {e}"))
    }

    fn append(&self, event: &Event) -> std::io::Result<()> {
        let family = lock(&self.0.family)
            .ok_or_else(|| std::io::Error::other("the launch's project is not resolved yet"))?;
        let path = journal_path(&self.0.data, family, &self.0.id)
            .ok_or_else(|| std::io::Error::other("no data directory"))?;
        let bytes = serde_json::to_vec(event).map_err(std::io::Error::other)?;
        crate::fsutil::append_jsonl(&path, &bytes)
    }

    /// Best effort: a line this launch could not write is reported, and the
    /// query shows the gap as the absence of that line.
    fn note(&self, event: &Event) {
        if let Err(e) = self.append(event) {
            errln!(
                "warning: launch {}: could not record to its journal: {e}",
                self.0.id
            );
        }
    }

    /// Record the turn about to be interrupted. An interrupt the launch
    /// cannot name must not happen: the caller refuses on an error.
    pub fn interrupting(&self, session: &str, run_id: &str) -> anyhow::Result<()> {
        self.append(&Event::Interrupting {
            session: session.to_owned(),
            run_id: run_id.to_owned(),
        })
        .map_err(|e| {
            anyhow::anyhow!(
                "could not record the interrupt in launch {}: {e}. Nothing was interrupted.",
                self.0.id
            )
        })
    }

    pub fn interrupted(&self, session: &str, effective: bool) {
        self.note(&Event::Interrupted {
            session: session.to_owned(),
            effective,
        });
    }

    /// Admit one attempt. Called after its run id is reserved and before
    /// anything of it can be observed or spawned; an attempt this cannot
    /// record must not run. `started_epoch` is the instant it began, which
    /// its result carries too (`harness::invoke`): one value for the journal
    /// and every row, so they cannot disagree. Taken after any launch lock
    /// wait, it is when this invocation began, not when its launch did.
    pub fn attempt(
        &self,
        run_id: &RunId,
        predecessor: Option<&RunId>,
        spec: &crate::harness::LaunchSpec,
        reservation: Option<Arc<crate::inflight::Reservation>>,
        started_epoch: u64,
    ) -> std::io::Result<()> {
        let session = match &spec.start {
            crate::harness::SessionStart::Resume(id) => Some(id.as_str().to_owned()),
            crate::harness::SessionStart::Fresh { .. } => None,
        };
        self.append(&Event::Attempt {
            run_id: run_id.as_str().to_owned(),
            predecessor: predecessor.map(|p| p.as_str().to_owned()),
            start: match &spec.start {
                crate::harness::SessionStart::Resume(_) => "resume".into(),
                crate::harness::SessionStart::Fresh { .. } => "fresh".into(),
            },
            session: session.clone(),
            started_epoch: Some(started_epoch),
        })?;
        lock(&self.0.attempts).push(Attempt {
            run_id: run_id.clone(),
            harness: spec.harness,
            sent: spec.sent(),
            requested_session: session,
            started_epoch,
            reservation,
            outcome: State::NotAttempted,
            audit: State::NotAttempted,
            sidecar: State::NotAttempted,
            handoff: State::NotAttempted,
            payload: None,
            result: None,
            verdict: None,
        });
        Ok(())
    }

    fn with_attempt<R>(&self, run_id: &str, f: impl FnOnce(&mut Attempt) -> R) -> Option<R> {
        lock(&self.0.attempts)
            .iter_mut()
            .find(|a| a.run_id.as_str() == run_id)
            .map(f)
    }

    /// The outcome line, before the attempt's session and audit rows. Only
    /// the first call per attempt writes.
    pub fn outcome(
        &self,
        row: &crate::sessions::SessionRow,
        result: &crate::harness::HarnessResult,
    ) {
        let Some(run_id) = row.run_id.clone() else {
            return;
        };
        let owed = self
            .with_attempt(&run_id, |a| {
                a.result = Some(AttemptFacts {
                    session_id: result.session_id.clone(),
                    row: row.clone(),
                });
                let owed = a.outcome == State::NotAttempted;
                if owed {
                    a.outcome = State::InProgress;
                }
                owed
            })
            .unwrap_or(false);
        if !owed {
            return;
        }
        let state = match self.append(&Event::Outcome {
            run_id: run_id.clone(),
            row: Box::new(journal_row(row)),
            panicked: false,
        }) {
            Ok(()) => State::Done,
            Err(e) => {
                errln!(
                    "warning: launch {}: could not record an outcome: {e}",
                    self.0.id
                );
                State::Failed
            }
        };
        self.with_attempt(&run_id, |a| a.outcome = state);
    }

    /// Record that a replacement for `source` is about to be admitted. A
    /// replacement this cannot record must not be admitted: the caller
    /// refuses on an error.
    pub fn recovery_intent(&self, source: &RunId, kind: RecoveryKind) -> std::io::Result<()> {
        self.append(&Event::RecoveryIntent {
            source: source.as_str().to_owned(),
            kind,
        })
    }

    /// Record what became of the replacement for `source`. Checked, but an
    /// error stops nothing: the replacement has run and keeps its result,
    /// and the caller reports the failure.
    pub fn recovery_outcome(
        &self,
        source: &RunId,
        replacement: Option<&RunId>,
        entry: Option<Entry>,
        selected: bool,
    ) -> std::io::Result<()> {
        self.append(&Event::RecoveryOutcome {
            source: source.as_str().to_owned(),
            replacement: replacement.map(|r| r.as_str().to_owned()),
            entry,
            selected,
        })
    }

    /// The attempt whose result the command reports, for its seal. The last
    /// call stands.
    pub fn select(&self, run_id: &RunId) {
        *lock(&self.0.selected) = Some(run_id.clone());
    }

    /// Mark one write as under way, before it starts.
    pub fn begin(&self, run_id: Option<&RunId>, obligation: Obligation) {
        if let Some(run_id) = run_id {
            self.with_attempt(run_id.as_str(), |a| {
                *slot(a, obligation) = State::InProgress;
            });
        }
    }

    /// Record how one write ended.
    pub fn settle(&self, run_id: Option<&RunId>, obligation: Obligation, state: State) {
        let Some(run_id) = run_id else {
            return;
        };
        self.with_attempt(run_id.as_str(), |a| *slot(a, obligation) = state);
        self.note(&Event::Disposition {
            run_id: run_id.as_str().to_owned(),
            obligation,
            state,
        });
    }

    /// Keep the handoff as computed, before it is published.
    pub fn payload(&self, handoff: &handoff::Handoff) {
        self.with_attempt(handoff.requested.as_str(), |a| {
            a.payload = Some(handoff.clone());
        });
    }

    /// Every run id this launch admitted, in order.
    pub fn run_ids(&self) -> Vec<RunId> {
        lock(&self.0.attempts)
            .iter()
            .map(|a| a.run_id.clone())
            .collect()
    }

    /// A broker started serving this launch's sessions.
    pub fn serving(&self) {
        let mut current = lock(&self.0.settled);
        if matches!(*current, Settlement::NoBroker) {
            *current = Settlement::Serving;
        }
    }

    /// What the broker's shutdown confirmed. A false is never undone.
    pub fn set_settled(&self, settled: bool) {
        let mut current = lock(&self.0.settled);
        *current = match *current {
            Settlement::Shutdown(before) => Settlement::Shutdown(before && settled),
            Settlement::NoBroker | Settlement::Serving => Settlement::Shutdown(settled),
        };
    }

    /// Take the one right to publish the seal. False when it is taken.
    fn take_terminal(&self, forced: bool) -> bool {
        let mut terminal = lock(&self.0.terminal);
        if *terminal != Terminal::Open {
            return false;
        }
        *terminal = if forced {
            Terminal::Forced
        } else {
            Terminal::Publishing
        };
        true
    }

    fn end_terminal(&self) {
        let mut terminal = lock(&self.0.terminal);
        if *terminal == Terminal::Publishing {
            *terminal = Terminal::Done;
        }
        self.0.sealed.send_replace(true);
    }

    /// Publish the seal, once: the first caller decides it. A launch that
    /// never served a broker had nothing relayed to settle; one whose broker
    /// never shut down cannot say; and either way every keeper and nested run
    /// it started must be confirmed over.
    /// Names no selected attempt: what a panic seals with, which never knows
    /// what the command would have reported.
    pub fn seal(&self, exit_code: i32) {
        if !self.take_terminal(false) {
            return;
        }
        self.publish_seal(exit_code, self.unsettled().is_none(), None, None);
        self.end_terminal();
    }

    /// The command's own normal exit: `seal`, recording the refusal it
    /// ended on, if any, and the attempt it reported (`select`).
    pub fn seal_with(&self, exit_code: i32, refusal: Option<Refusal>) {
        if !self.take_terminal(false) {
            return;
        }
        let selected = lock(&self.0.selected)
            .as_ref()
            .map(|r| r.as_str().to_owned());
        self.publish_seal(exit_code, self.unsettled().is_none(), refusal, selected);
        self.end_terminal();
    }

    /// Why this launch cannot confirm that everything it started is over, as
    /// it stands now; `None` when it can. What its seal says of `settled`,
    /// and, asked once the broker has shut down, what its exit status does.
    pub fn unsettled(&self) -> Option<String> {
        match *lock(&self.0.settled) {
            Settlement::NoBroker | Settlement::Shutdown(true) => self.processes_over().err(),
            Settlement::Serving => Some("nested runs may still be running".into()),
            Settlement::Shutdown(false) => {
                Some("nested runs it started were not confirmed settled".into())
            }
        }
    }

    /// A forced exit: seal as unsettled if nobody has begun to, and report
    /// whether this call did. Never waits on a seal in progress.
    pub fn seal_forced(&self, exit_code: i32) -> bool {
        if !self.reserve_forced() {
            return false;
        }
        self.write_forced_seal(exit_code);
        true
    }

    /// Take the seal for a forced exit, at once: from here nothing releases
    /// a claim or publishes another seal. Never blocks: the terminal is held
    /// while the main flow decides its claims, which does file I/O, and a
    /// forced exit must not wait on a stuck filesystem. Held, or taken,
    /// means the main flow owns the outcome.
    pub fn reserve_forced(&self) -> bool {
        let mut terminal = match self.0.terminal.try_lock() {
            Ok(terminal) => terminal,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        if *terminal != Terminal::Open {
            return false;
        }
        *terminal = Terminal::Forced;
        true
    }

    /// Write the unsettled seal a successful `reserve_forced` owes.
    pub fn write_forced_seal(&self, exit_code: i32) {
        self.publish_seal(exit_code, false, None, None);
        self.end_terminal();
    }

    /// Wait until the seal has been published, or its publication failed.
    pub async fn wait_sealed(&self) {
        let mut sealed = self.0.sealed.subscribe();
        let _ = sealed.wait_for(|s| *s).await;
    }

    fn publish_seal(
        &self,
        exit_code: i32,
        settled: bool,
        refusal: Option<Refusal>,
        selected: Option<String>,
    ) {
        let seal = Seal {
            schema: SEAL_SCHEMA,
            exit_code,
            settled,
            ended_epoch: crate::harness::now_epoch_secs(),
            refusal,
            selected,
        };
        let result = ids_dir(&self.0.data)
            .ok_or_else(|| std::io::Error::other("no data directory"))
            .and_then(|dir| {
                let bytes = serde_json::to_vec(&seal).map_err(std::io::Error::other)?;
                publish_new(&dir.join(format!("{}.end", self.0.id.as_str())), &bytes)
            });
        if let Err(e) = result {
            // `errln!` never panics, which matters here: this runs from a
            // drop during a panic, where a second panic would abort.
            errln!(
                "warning: launch {}: could not record its end ({e}); it will read as still open",
                self.0.id
            );
        }
    }

    /// After the launch's task panicked: settle what each attempt still owes,
    /// from what this process saw, without repeating a write that may have
    /// landed. Returns each attempt's run id and session for the caller's
    /// report.
    ///
    /// An attempt whose handoff is owed gets one, and its reservation is
    /// leaked, so its markers stay while this process lives. Nothing here
    /// releases a session for another turn: its claim does not lift without
    /// the attempt's verdict, which a panicked attempt never has.
    pub fn reconcile_panic(&self, why: &str, record: &Recorder<'_>) {
        self.0
            .panicked
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut attempts = std::mem::take(&mut *lock(&self.0.attempts));
        for attempt in &mut attempts {
            self.reconcile_one(attempt, why, record);
        }
        *lock(&self.0.attempts) = attempts;
    }

    fn reconcile_one(&self, a: &mut Attempt, why: &str, record: &Recorder<'_>) {
        let run = a.run_id.clone();
        let session = a
            .result
            .as_ref()
            .and_then(|r| r.session_id.clone())
            .or_else(|| a.requested_session.clone())
            .or_else(|| {
                a.reservation
                    .as_ref()
                    .and_then(|r| r.sessions().into_iter().next())
            });
        // The outcome first: what the launch knows of this attempt.
        if a.outcome == State::NotAttempted {
            let mut row = crate::sessions::SessionRow::blank();
            self.0.tags.stamp(&mut row);
            row.started_epoch = Some(a.started_epoch);
            row.run_id = Some(run.as_str().to_owned());
            row.session_id = session.clone().unwrap_or_default();
            row.harness = a.harness.as_str().to_owned();
            row.kind = a.sent.kind.clone();
            row.error = Some(why.to_owned());
            a.outcome = match self.append(&Event::Outcome {
                run_id: run.as_str().to_owned(),
                row: Box::new(row),
                panicked: true,
            }) {
                Ok(()) => State::Done,
                Err(_) => State::Failed,
            };
        } else if a.outcome == State::InProgress {
            a.outcome = State::Unknown;
        }
        // The audit row, independently: it is what keeps a nested run's
        // parent resolvable.
        match a.audit {
            State::NotAttempted => {
                let state = if record(&PanicRecord {
                    run: &run,
                    session: session.as_deref(),
                    harness: a.harness,
                    sent: &a.sent,
                    row: a.result.as_ref().map(|r| &r.row),
                    why,
                    started_epoch: a.started_epoch,
                }) {
                    State::Done
                } else {
                    State::Failed
                };
                a.audit = state;
                self.disposition(&run, Obligation::Audit, state);
            }
            State::InProgress => {
                a.audit = State::Unknown;
                self.disposition(&run, Obligation::Audit, State::Unknown);
            }
            _ => {}
        }
        // Never written by the fallback.
        match a.sidecar {
            State::NotAttempted => {
                a.sidecar = State::Skipped;
                self.disposition(&run, Obligation::Sidecar, State::Skipped);
            }
            State::InProgress => {
                a.sidecar = State::Unknown;
                self.disposition(&run, Obligation::Sidecar, State::Unknown);
            }
            _ => {}
        }
        // The handoff: read back an in-progress one before deciding.
        if a.handoff == State::InProgress {
            match handoff::read(&self.0.data, &run) {
                Ok(Some(found)) => {
                    let matches = a.payload.as_ref() == Some(&found);
                    if !matches {
                        errln!(
                            "warning: run {run}: a handoff was published that this launch did not compute"
                        );
                    }
                    a.handoff = State::Done;
                    self.disposition(&run, Obligation::Handoff, State::Done);
                }
                Ok(None) => a.handoff = State::NotAttempted,
                Err(e) => {
                    errln!("warning: run {run}: could not read its handoff: {e}");
                    a.handoff = State::Unknown;
                    self.disposition(&run, Obligation::Handoff, State::Unknown);
                }
            }
        }
        if a.handoff != State::NotAttempted {
            return;
        }
        // Owed. Whatever session the attempt may have advanced is claimed
        // already (a resume before `go`, a fresh id before its row), and the
        // attempt has no verdict, so `release_claims` keeps every claim:
        // the receipt below authorizes nothing. The markers stay too: the
        // reservation is never completed or dropped by this process.
        if let Some(reservation) = a.reservation.take() {
            std::mem::forget(reservation);
        }
        let (receipt, state) = match a.payload.take() {
            Some(payload) => (payload, State::Done),
            None => (
                handoff::Handoff {
                    schema: handoff::PROTOCOL,
                    requested: run.clone(),
                    interrupted: false,
                    answered: false,
                    final_session: None,
                    sidecar_written: false,
                    final_run: None,
                    audit_only: false,
                    delivery: None,
                },
                State::FailureReceipt,
            ),
        };
        let state = match handoff::publish(&self.0.data, &receipt) {
            Ok(()) => state,
            Err(e) => {
                errln!("warning: run {run}: could not publish its handoff: {e}");
                State::Failed
            }
        };
        a.handoff = state;
        self.disposition(&run, Obligation::Handoff, state);
    }

    fn disposition(&self, run: &RunId, obligation: Obligation, state: State) {
        self.note(&Event::Disposition {
            run_id: run.as_str().to_owned(),
            obligation,
            state,
        });
    }
}

/// What a panicked launch knows of an attempt whose audit row is owed.
pub struct PanicRecord<'a> {
    pub run: &'a RunId,
    pub session: Option<&'a str>,
    pub harness: crate::harness::Harness,
    /// What this attempt itself was sent, never the launch's first prompt.
    pub sent: &'a crate::harness::Sent,
    /// The attempt's own row, when it returned before the panic: written as
    /// it is, since the attempt itself ended normally.
    pub row: Option<&'a crate::sessions::SessionRow>,
    pub why: &'a str,
    /// When the attempt was admitted (`Attempt::started_epoch`).
    pub started_epoch: u64,
}

/// Writes the audit row for an attempt the launch could not record itself.
/// True when written.
pub type Recorder<'a> = dyn Fn(&PanicRecord<'_>) -> bool + 'a;

fn slot(a: &mut Attempt, obligation: Obligation) -> &mut State {
    match obligation {
        Obligation::Audit => &mut a.audit,
        Obligation::Sidecar => &mut a.sidecar,
        Obligation::Handoff => &mut a.handoff,
    }
}

/// A row as the journal keeps it: every fact, no prompt or response text.
fn journal_row(row: &crate::sessions::SessionRow) -> crate::sessions::SessionRow {
    let mut row = row.clone();
    row.operator_prompt = String::new();
    row.assembled_prompt = String::new();
    row.response = None;
    row
}

/// Whether every launch relayed from one of `runs` is confirmed over: sealed
/// with a certified subtree, or its owner gone and its journal, read cleanly,
/// holding neither an attempt nor a preflight (each is journaled before
/// anything of it can spawn, so none of either means it ran nothing). A
/// relayed command that admitted no launch at all ran nothing either.
/// Anything unreadable is not over.
pub fn children_settled(data: &DataDir, runs: &[RunId]) -> bool {
    runs.iter().all(|run| {
        let Some(dir) = children_dir(data, run.as_str()) else {
            return false;
        };
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        };
        entries.into_iter().all(|entry| {
            let Ok(entry) = entry else {
                return false;
            };
            let Some(child) = entry
                .file_name()
                .to_str()
                .and_then(|s| LaunchId::try_from(s.to_owned()).ok())
            else {
                return true;
            };
            match read_receipt(data, &child) {
                // A candidate never committed, or one under another parent.
                Ok(None) => true,
                Ok(Some(r)) if r.parent_run.as_deref() != Some(run.as_str()) => true,
                Ok(Some(r)) => match read_seal(data, &child) {
                    Ok(Some(seal)) => seal.certifies(),
                    Ok(None) => {
                        r.owner.presence() == crate::process::Presence::Gone
                            && journal_spawned_nothing(data, &child)
                    }
                    Err(_) => false,
                },
                Err(_) => false,
            }
        })
    })
}

/// Whether a launch's journal, read cleanly, shows it never got to spawning
/// anything. An event this build does not know could be a spawn, so it
/// counts as one.
fn journal_spawned_nothing(data: &DataDir, id: &LaunchId) -> bool {
    [LogFamily::Public, LogFamily::Private]
        .into_iter()
        .all(|family| {
            let Some(path) = journal_path(data, family, id) else {
                return false;
            };
            let read = crate::fsutil::for_each_jsonl_line(&path, |_, line| {
                if line.is_empty() {
                    return std::ops::ControlFlow::Continue(());
                }
                match serde_json::from_slice::<Event>(line) {
                    Ok(
                        Event::Resolved { .. }
                        | Event::Interrupting { .. }
                        | Event::Interrupted { .. }
                        | Event::Outcome { .. }
                        | Event::Disposition { .. }
                        | Event::RecoveryIntent { .. }
                        | Event::RecoveryOutcome { .. },
                    ) => std::ops::ControlFlow::Continue(()),
                    Ok(Event::Attempt { .. } | Event::PreflightStarted { .. }) | Err(_) => {
                        std::ops::ControlFlow::Break(())
                    }
                }
            });
            match read {
                Ok(flow) => flow.is_continue(),
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            }
        })
}

// ---- The query ----------------------------------------------------------

/// Whether the process that owns a launch is still running, sampled when
/// the query ran.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Liveness {
    Alive,
    Gone,
    Unknown,
}

#[derive(Serialize)]
pub struct LaunchView {
    pub launch: String,
    pub verb: Verb,
    pub hostname: String,
    pub started_epoch: u64,
    pub parent_run: Option<String>,
    /// The receipt's tags, so a launch that failed before any attempt still
    /// shows what it was labelled with.
    #[serde(flatten)]
    pub tags: Tags,
    /// The seal, absent while the launch is open or when its owner died.
    pub end: Option<Seal>,
    /// The launch and every launch reachable below it have sealed with a
    /// settled subtree, and every file on the way read cleanly.
    pub complete: bool,
    /// The owning process, sampled now; meaningful while `end` is absent.
    pub owner: Liveness,
    pub project: Option<String>,
    pub session: Option<String>,
    pub interrupted: Vec<InterruptView>,
    pub attempts: Vec<AttemptView>,
    pub recovery: Vec<RecoveryView>,
    /// Files this query could not read; any entry makes `complete` false.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<String>,
}

/// Recovery intent and outcome as the journal recorded them. An outcome
/// without its intent can still be read when part of the journal is lost.
#[derive(Serialize)]
pub struct RecoveryView {
    pub source: String,
    pub kind: Option<RecoveryKind>,
    pub outcome: Option<RecoveryResultView>,
}

#[derive(Serialize)]
pub struct RecoveryResultView {
    pub replacement: Option<String>,
    pub entry: Option<Entry>,
    pub selected: bool,
}

#[derive(Serialize)]
pub struct InterruptView {
    pub session: String,
    pub run_id: String,
    /// `None` when the launch ended before it saw whether it took effect.
    pub effective: Option<bool>,
}

#[derive(Serialize)]
pub struct AttemptView {
    pub run_id: String,
    pub predecessor: Option<String>,
    pub start: String,
    /// When the attempt began, after any launch lock wait; null in journals
    /// written before it was recorded.
    pub started_epoch: Option<u64>,
    /// The session the attempt asked for (a resume), or ran in.
    pub session: Option<String>,
    pub harness: Option<String>,
    pub kind: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub served_model: Option<String>,
    pub cost_usd: Option<f64>,
    pub digest: Option<crate::harness::DigestSummary>,
    #[serde(flatten)]
    pub(crate) refusal: crate::harness::RefusalEvidence,
    /// What this attempt alone spent, per model (claude and codex). A codex
    /// digest's tokens are the session's running total, so this is the only
    /// per-attempt figure for codex.
    pub usage_ledger: Option<crate::harness::UsageLedger>,
    /// `SessionRow::claudemd` of this attempt.
    pub claudemd: Option<Vec<String>>,
    /// `SessionRow::harness_version` and `SessionRow::reported_version` of
    /// this attempt; null in journals written before they were recorded.
    pub harness_version: Option<crate::harness::VersionCheck>,
    pub reported_version: Option<String>,
    pub error: Option<String>,
    /// The launch died before this attempt ended.
    pub panicked: bool,
    /// No outcome line: the launch died, or could not write it.
    pub recorded: bool,
    pub audit: Option<State>,
    pub sidecar: Option<State>,
    pub handoff: Option<State>,
    /// The session's transcript; it can hold other launches' turns too.
    pub(crate) transcript: Option<crate::harness::TranscriptView>,
    pub children: Vec<LaunchView>,
}

/// One launch and everything reachable below it.
pub fn tree(data: &DataDir, id: &LaunchId) -> anyhow::Result<LaunchView> {
    let Some(receipt) = read_receipt(data, id)? else {
        anyhow::bail!("no launch {id} recorded on this host");
    };
    // One snapshot of the session log for the whole tree: each attempt's
    // transcript is then the same session-wide lookup `hrafnar sessions ID`
    // and `hrafnar transcript ID` make.
    let snapshot = crate::sessions::query::Snapshot::read_elided_in(data);
    Ok(view(data, &snapshot, receipt, 0))
}

/// Every journal line of `id`, from both families, in order. A file or line
/// that cannot be read is named in `unreadable` and the rest are kept.
fn read_events(data: &DataDir, id: &LaunchId, unreadable: &mut Vec<String>) -> Vec<Event> {
    let mut events = Vec::new();
    for family in [LogFamily::Public, LogFamily::Private] {
        let Some(path) = journal_path(data, family, id) else {
            continue;
        };
        // A file that fails part way is named once, as unread, with nothing
        // taken from its lines.
        let (events_before, unreadable_before) = (events.len(), unreadable.len());
        let read = crate::fsutil::for_each_jsonl_line(&path, |_, line| {
            if !line.is_empty() {
                match serde_json::from_slice::<Event>(line) {
                    Ok(event) => events.push(event),
                    Err(e) => unreadable.push(format!("{}: {e}", path.display())),
                }
            }
            std::ops::ControlFlow::Continue(())
        });
        match read {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                events.truncate(events_before);
                unreadable.truncate(unreadable_before);
                unreadable.push(format!("{}: {e}", path.display()));
            }
        }
    }
    events
}

/// A launch whose command has not ended, as its own records show it now
/// (`open`). What its runs are doing is the inflight markers' to say; this
/// is the launch's identity and what its journal holds.
#[derive(Serialize)]
pub struct Open {
    pub launch: String,
    pub verb: Verb,
    pub started_epoch: u64,
    pub parent_run: Option<String>,
    #[serde(flatten)]
    pub tags: Tags,
    /// The `hrafnar` that runs it, sampled now: `alive` or `unknown`.
    pub owner: Liveness,
    /// Null until the launch has resolved its project.
    pub project: Option<String>,
    /// A message's target as first resolved. A `--launch` message can follow
    /// its receiver onto another session; the journal keeps the first.
    pub target: Option<String>,
    /// A run's selected harness and profile entry; null on a message and in
    /// older journals.
    pub harness: Option<String>,
    pub profile: Option<crate::harness::ProfileOrigin>,
    pub attempts: Vec<OpenAttempt>,
    /// Journal files or lines that could not be read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<String>,
}

/// One invocation an open launch journaled.
#[derive(Serialize)]
pub struct OpenAttempt {
    pub run_id: String,
    pub predecessor: Option<String>,
    /// `fresh` or `resume`.
    pub start: String,
    pub started_epoch: Option<u64>,
    /// The session it asked for, or the one its outcome names.
    pub session: Option<String>,
    /// Whether its outcome line was journaled. False while it runs, and
    /// for good if that write failed or the launch died.
    pub outcome: bool,
}

/// Every open launch on this host, and what kept any launch from being read.
pub struct OpenScan {
    pub launches: Vec<Open>,
    pub unreadable: Vec<String>,
}

/// The launches whose command is running now: a receipt of this host with no
/// seal, whose owner is not known to be gone. A sealed launch has ended,
/// whatever its seal says: `.end` is published whole (`publish_new`), so its
/// name alone proves it. An owner that is gone without a seal is a crash; it
/// steers nothing any more, and every one ever stays in the store, so it is
/// left out. The seal is looked for again after the journal is read, so a
/// launch that ended meanwhile is not shown open. Oldest first.
pub fn open(data: &DataDir) -> OpenScan {
    let mut scan = OpenScan {
        launches: Vec::new(),
        unreadable: Vec::new(),
    };
    let Some(dir) = ids_dir(data) else {
        return scan;
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return scan,
        Err(e) => {
            scan.unreadable.push(format!("{}: {e}", dir.display()));
            return scan;
        }
    };
    let mut names = std::collections::HashSet::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                if let Ok(name) = entry.file_name().into_string() {
                    names.insert(name);
                }
            }
            Err(e) => scan.unreadable.push(format!("{}: {e}", dir.display())),
        }
    }
    let host = crate::config::hostname();
    let sealed = |id: &LaunchId| -> std::io::Result<bool> {
        dir.join(format!("{}.end", id.as_str())).try_exists()
    };
    for name in &names {
        // `.end`, `.closed` and the publishing temporaries hold a dot, which
        // no launch id does.
        let Ok(id) = LaunchId::try_from(name.clone()) else {
            continue;
        };
        if names.contains(&format!("{name}.end")) {
            continue;
        }
        let receipt = match read_receipt(data, &id) {
            Ok(Some(receipt)) => receipt,
            Ok(None) => continue,
            Err(e) => {
                scan.unreadable
                    .push(format!("{}: {e}", dir.join(name).display()));
                continue;
            }
        };
        if crate::host::Host::new(&receipt.hostname) != host {
            continue;
        }
        let owner = match receipt.owner.presence() {
            crate::process::Presence::Alive => Liveness::Alive,
            crate::process::Presence::Gone => continue,
            crate::process::Presence::Unknown => Liveness::Unknown,
        };
        let mut unreadable = Vec::new();
        let events = read_events(data, &id, &mut unreadable);
        match sealed(&id) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => unreadable.push(format!("{}.end: {e}", dir.join(name).display())),
        }
        let mut open = Open {
            launch: id.as_str().to_owned(),
            verb: receipt.verb,
            started_epoch: receipt.started_epoch,
            parent_run: receipt.parent_run,
            tags: receipt.tags,
            owner,
            project: None,
            target: None,
            harness: None,
            profile: None,
            attempts: Vec::new(),
            unreadable,
        };
        for event in events {
            match event {
                Event::Resolved {
                    project,
                    session,
                    harness,
                    profile,
                } => {
                    // The first stands, as `Launch::resolve` writes it.
                    if open.project.is_none() {
                        open.project = Some(project);
                        open.target = session;
                        open.harness = harness;
                        open.profile = profile;
                    }
                }
                Event::Attempt {
                    run_id,
                    predecessor,
                    start,
                    session,
                    started_epoch,
                } => open.attempts.push(OpenAttempt {
                    run_id,
                    predecessor,
                    start,
                    started_epoch,
                    session,
                    outcome: false,
                }),
                Event::Outcome { run_id, row, .. } => {
                    if let Some(a) = open.attempts.iter_mut().find(|a| a.run_id == run_id) {
                        a.outcome = true;
                        if !row.session_id.is_empty() {
                            a.session = Some(row.session_id.clone());
                        }
                    }
                }
                Event::Interrupting { .. }
                | Event::Interrupted { .. }
                | Event::PreflightStarted { .. }
                | Event::Disposition { .. }
                | Event::RecoveryIntent { .. }
                | Event::RecoveryOutcome { .. } => {}
            }
        }
        scan.launches.push(open);
    }
    scan.launches
        .sort_by(|a, b| (a.started_epoch, &a.launch).cmp(&(b.started_epoch, &b.launch)));
    scan
}

/// Nesting is bounded by the broker's depth limit; this only guards the
/// reader against a damaged store that loops.
const MAX_DEPTH: usize = 32;

fn view(
    data: &DataDir,
    snapshot: &crate::sessions::query::Snapshot<crate::sessions::Elided>,
    receipt: Receipt,
    depth: usize,
) -> LaunchView {
    let id = receipt.launch.clone();
    let mut unreadable = Vec::new();
    // The seal first: read before the journal and the edges, a positive seal
    // proves nothing was added after them.
    let end = match read_seal(data, &id) {
        Ok(end) => end,
        Err(e) => {
            unreadable.push(format!("{id}.end: {e}"));
            None
        }
    };
    let events = read_events(data, &id, &mut unreadable);
    let owner = match receipt.owner.presence() {
        crate::process::Presence::Alive => Liveness::Alive,
        crate::process::Presence::Gone => Liveness::Gone,
        crate::process::Presence::Unknown => Liveness::Unknown,
    };
    let mut project = None;
    let mut session = None;
    let mut interrupted: Vec<InterruptView> = Vec::new();
    let mut attempts: Vec<AttemptView> = Vec::new();
    let mut recovery: Vec<RecoveryView> = Vec::new();
    for event in events {
        match event {
            Event::Resolved {
                project: p,
                session: s,
                ..
            } => {
                project = Some(p);
                session = s;
            }
            Event::Interrupting { session: s, run_id } => interrupted.push(InterruptView {
                session: s,
                run_id,
                effective: None,
            }),
            Event::Interrupted {
                session: s,
                effective,
            } => {
                if let Some(i) = interrupted
                    .iter_mut()
                    .rev()
                    .find(|i| i.session == s && i.effective.is_none())
                {
                    i.effective = Some(effective);
                }
            }
            Event::PreflightStarted { .. } => {}
            Event::RecoveryIntent { source, kind } => recovery.push(RecoveryView {
                source,
                kind: Some(kind),
                outcome: None,
            }),
            Event::RecoveryOutcome {
                source,
                replacement,
                entry,
                selected,
            } => {
                let outcome = Some(RecoveryResultView {
                    replacement,
                    entry,
                    selected,
                });
                if let Some(intent) = recovery
                    .iter_mut()
                    .rev()
                    .find(|r| r.source == source && r.outcome.is_none())
                {
                    intent.outcome = outcome;
                } else {
                    recovery.push(RecoveryView {
                        source,
                        kind: None,
                        outcome,
                    });
                }
            }
            Event::Attempt {
                run_id,
                predecessor,
                start,
                session: s,
                started_epoch,
            } => attempts.push(AttemptView {
                run_id,
                predecessor,
                start,
                started_epoch,
                session: s,
                harness: None,
                kind: None,
                model: None,
                effort: None,
                served_model: None,
                cost_usd: None,
                digest: None,
                refusal: Default::default(),
                usage_ledger: None,
                claudemd: None,
                harness_version: None,
                reported_version: None,
                error: None,
                panicked: false,
                recorded: false,
                audit: None,
                sidecar: None,
                handoff: None,
                transcript: None,
                children: Vec::new(),
            }),
            Event::Outcome {
                run_id,
                row,
                panicked,
            } => {
                if let Some(a) = attempts.iter_mut().find(|a| a.run_id == run_id) {
                    if !row.session_id.is_empty() {
                        a.session = Some(row.session_id.clone());
                    }
                    a.harness = (!row.harness.is_empty()).then(|| row.harness.clone());
                    // Journals of an older hrafnar call every panicked
                    // attempt a run, so its start is what says.
                    a.kind = Some(if panicked && a.start == "resume" {
                        crate::sessions::SessionKind::Resume.to_string()
                    } else {
                        row.kind.to_string()
                    });
                    a.model = row.model.clone();
                    a.effort = row.effort.clone();
                    a.served_model = row.served_model.clone();
                    a.cost_usd = row.cost_usd;
                    a.digest = row.digest.clone();
                    a.refusal = crate::harness::RefusalEvidence {
                        blocked: row.blocked.clone(),
                        auth_inputs: row.auth_inputs.clone(),
                        credential: row.credential.clone(),
                    };
                    a.usage_ledger = row.usage_ledger.clone();
                    a.claudemd = row.claudemd.clone();
                    a.harness_version = row.harness_version.clone();
                    a.reported_version = row.reported_version.clone();
                    a.error = row.error.clone();
                    a.panicked = panicked;
                    a.recorded = true;
                }
            }
            Event::Disposition {
                run_id,
                obligation,
                state,
            } => {
                if let Some(a) = attempts.iter_mut().find(|a| a.run_id == run_id) {
                    match obligation {
                        Obligation::Audit => a.audit = Some(state),
                        Obligation::Sidecar => a.sidecar = Some(state),
                        Obligation::Handoff => a.handoff = Some(state),
                    }
                }
            }
        }
    }
    // An attempt's transcript is its session's, however the attempt ended,
    // and only for a session the log holds: the journal's own row is not
    // session evidence (a resume that never ran a turn, an attempt abandoned
    // for a retry, are left out of the log on purpose), and a lookup over it
    // alone could call a transcript found that the session-wide one refuses.
    for a in &mut attempts {
        if let Some(session) = a
            .session
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|s| snapshot.find(s))
        {
            a.transcript = crate::harness::session_artifacts(session.latest(), &session.rows)
                .map(|artifacts| artifacts.view());
        }
    }
    // Every attempt must have its outcome: one whose line was never written
    // ended unseen, whatever the session log says.
    let mut complete = end.as_ref().is_some_and(Seal::certifies)
        && unreadable.is_empty()
        && attempts.iter().all(|a| a.recorded);
    for attempt in &mut attempts {
        if depth >= MAX_DEPTH {
            complete = false;
            break;
        }
        let Some(dir) = children_dir(data, &attempt.run_id) else {
            continue;
        };
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                unreadable.push(format!("{}: {e}", dir.display()));
                complete = false;
                continue;
            }
        };
        let mut children = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            let Some(child) = entry
                .file_name()
                .to_str()
                .and_then(|s| LaunchId::try_from(s.to_owned()).ok())
            else {
                continue;
            };
            match read_receipt(data, &child) {
                Ok(Some(r)) if r.parent_run.as_deref() == Some(attempt.run_id.as_str()) => {
                    children.push(view(data, snapshot, r, depth + 1));
                }
                // Never committed, or committed under another parent.
                Ok(_) => {}
                Err(e) => {
                    unreadable.push(format!("{child}: {e}"));
                    complete = false;
                }
            }
        }
        children.sort_by_key(|c| c.started_epoch);
        complete = complete && children.iter().all(|c| c.complete);
        attempt.children = children;
    }
    if !unreadable.is_empty() {
        complete = false;
    }
    LaunchView {
        launch: id.as_str().to_owned(),
        verb: receipt.verb,
        hostname: receipt.hostname,
        started_epoch: receipt.started_epoch,
        parent_run: receipt.parent_run,
        tags: receipt.tags,
        end,
        complete,
        owner,
        project,
        session,
        interrupted,
        attempts,
        recovery,
        unreadable,
    }
}

#[cfg(test)]
#[path = "launches_tests.rs"]
mod tests;
