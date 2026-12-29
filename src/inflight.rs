//! In-flight run markers.
//!
//! # Why this exists
//!
//! The sidecar log (`sessions.rs`) is written *after* a run returns, so a run
//! that is still going (or one that is wedged and will never return) is
//! completely invisible to `hrafnar sessions`, which would show a long codex
//! turn at its last touch with the *previous* turn's response: exactly what
//! "nothing is happening" looks like. The touch count only increments on
//! detected completion, so it cannot tell working from wedged.
//!
//! A marker file is written as soon as the session id is known and retained
//! through recording and handoff publication, which gives `hrafnar sessions` a third state to report:
//! "turn in flight since <time>".
//!
//! Each marker is `SESSION.RUN_ID.json`, one per invocation, carrying the
//! owner's and the keeper's process identity. An exact `SESSION.RUN_ID.interrupt`
//! request is consumed when the run's lease closes, and closing turns its
//! markers `HandoffPending` rather than removing them; the receipt is
//! `sessions::handoff`.
//!
//! # Why a file rather than a sidecar row
//!
//! The row would have to be written from `harness`, which has the session id
//! but none of the audit metadata (`audit_id`, `private`, archetype) that a
//! sidecar row requires, and threading all of it down just to mark liveness is a
//! lot of plumbing for a fact that is worthless once the run ends. A marker file
//! is naturally self-cleaning, and its staleness is independently checkable via
//! the recorded pid.
//!
//! # Staleness
//!
//! Removal is best-effort: `Drop` covers normal returns, errors and panics, but
//! not `SIGKILL` of `hrafnar` itself. Each marker therefore records the `hrafnar`
//! that owns it (pid and start time, so a reused pid is not mistaken for it),
//! and readers treat a marker whose owner is gone as stale rather than as a
//! live turn, unless the run's keeper is still alive, tearing down what the
//! run started, in which case the marker reads as cleanup pending until it is
//! not. Invocation namespace reservation failures refuse before launching.
//!
//! Markers say what is running and which run to interrupt; they gate nothing.
//! A reclaimed marker is no evidence that its run's processes are over, so
//! whether a session may be continued is decided by its claim
//! (`crate::claims`), which no reader ever reclaims. Marker writes after
//! admission are best-effort visibility.

// Markers, requests and launch locks deliberately share this store. The lock
// protocol is operator-owned; splitting just markers/requests would divide the
// directory and identity rules without introducing an independent store rule.
// The frozen LaunchLock API intentionally remains a validated string facade.
// Known Lease identities stay typed; raw stream/history evidence is preserved.
// Executable SessionId conversion belongs at action boundaries, not in serde
// for historical markers, whose original strings must remain readable.
pub use crate::process::identity_alive;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Running,
    HandoffPending,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "MarkerWire")]
pub struct Marker {
    pub session_id: String,
    /// On disk as `provider`: the marker file format keeps that key name.
    #[serde(rename = "provider")]
    pub harness: String,
    pub project: String,
    pub started_epoch: u64,
    pub owner: crate::process::ProcessIdentity,
    pub keeper: Option<crate::process::ProcessIdentity>,
    pub signal_ready: bool,
    pub run_id: String,
    pub protocol: u32,
    pub phase: Phase,
    pub predecessor: Option<crate::sessions::handoff::RunId>,
    /// The launch the run belongs to, whose claim gates the session after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<String>,
    /// Claude only: the session's credential source
    /// (`harness::claude_token::CREDENTIAL_*`), so `hrafnar message` can
    /// prepare the credential before it interrupts a first turn that has no
    /// row yet. Absent on markers written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// Codex only: the latest retry notice the run printed, and when, so
    /// `hrafnar sessions` can show a turn waiting on retries rather than
    /// working. A diagnostic: the notice can predate a recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_notice: Option<RetryNoticeMark>,
    /// When the harness last printed something, heartbeats left out
    /// (`harness::lifecycle::Lease::output`). Absent until it has, for grok,
    /// whose output comes all at the end, and on markers written before it
    /// existed. A diagnostic: a harness is also silent through a long command
    /// or a long thought.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_epoch: Option<u64>,
    /// Where the harness keeps this session's transcript (codex's home,
    /// claude's config directory, agy's data directory), exactly as the run resolved it before
    /// launch: the only record of it until the invocation's row is written,
    /// so `hrafnar transcript` can read a first turn in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<crate::recorded_path::RecordedPath>,
    /// The message mailbox protocol the owner takes messages by
    /// (`MAILBOX`); 0 on markers written before it existed. A sender
    /// publishes only to an owner that takes under the session lock: an older
    /// owner reads and then removes the slot unlocked, and can remove a later
    /// sender's message while running a withdrawn one.
    #[serde(default)]
    pub mailbox: u32,
    /// The session's profile has `nested = "required"`
    /// (`broker::nested_required`), so `hrafnar message` can hold to it
    /// before it interrupts a first turn that has no row yet. Written only
    /// when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested_required: bool,
}

/// The mailbox protocol this build's owners take messages by
/// (`take_message`): read and accept under the session lock, acceptance a
/// rename to `SESSION.RUN.accepted`.
pub const MAILBOX: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetryNoticeMark {
    pub message: String,
    pub epoch: u64,
}
// Old active markers remain visible. Their duplicate child_pid is readiness
// evidence only when it names the keeper, never a second signal identity.
#[derive(Deserialize)]
struct MarkerWire {
    session_id: String,
    #[serde(rename = "provider")]
    harness: String,
    project: String,
    started_epoch: u64,
    #[serde(default)]
    owner: Option<crate::process::ProcessIdentity>,
    #[serde(default)]
    keeper: Option<serde_json::Value>,
    #[serde(default)]
    signal_ready: bool,
    #[serde(default)]
    run_id: String,
    #[serde(default)]
    protocol: u32,
    #[serde(default)]
    phase: Phase,
    #[serde(default)]
    predecessor: Option<crate::sessions::handoff::RunId>,
    #[serde(default)]
    launch: Option<String>,
    #[serde(default)]
    credential: Option<String>,
    #[serde(default)]
    retry_notice: Option<RetryNoticeMark>,
    #[serde(default)]
    last_output_epoch: Option<u64>,
    #[serde(default)]
    home: Option<crate::recorded_path::RecordedPath>,
    #[serde(default)]
    mailbox: u32,
    #[serde(default)]
    nested_required: bool,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    pid_start: Option<u64>,
    #[serde(default)]
    keeper_start: Option<u64>,
    #[serde(default)]
    child_pid: Option<u32>,
}
impl TryFrom<MarkerWire> for Marker {
    type Error = String;
    fn try_from(w: MarkerWire) -> Result<Self, Self::Error> {
        let owner = w
            .owner
            .or_else(|| {
                w.pid
                    .and_then(|p| crate::process::ProcessIdentity::recorded(p, w.pid_start))
            })
            .ok_or("invalid marker owner")?;
        let keeper = match w.keeper {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::Number(n)) => Some(
                crate::process::ProcessIdentity::recorded(
                    n.as_u64()
                        .and_then(|p| u32::try_from(p).ok())
                        .ok_or("invalid keeper pid")?,
                    w.keeper_start,
                )
                .ok_or("invalid keeper pid")?,
            ),
            Some(v) => Some(serde_json::from_value(v).map_err(|e| e.to_string())?),
        };
        let signal_ready = if w.protocol == 0 {
            keeper.is_some_and(|k| Some(k.pid()) == w.child_pid)
        } else {
            w.signal_ready
        };
        Ok(Self {
            session_id: w.session_id,
            harness: w.harness,
            project: w.project,
            started_epoch: w.started_epoch,
            owner,
            keeper,
            signal_ready,
            run_id: w.run_id,
            protocol: w.protocol,
            phase: w.phase,
            predecessor: w.predecessor,
            launch: w.launch,
            credential: w.credential,
            retry_notice: w.retry_notice,
            last_output_epoch: w.last_output_epoch,
            home: w.home,
            mailbox: w.mailbox,
            nested_required: w.nested_required,
        })
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    Running,
    CleanupPending,
}
#[derive(Clone)]
pub struct Live {
    pub marker: Marker,
    pub state: RunState,
}
impl std::ops::Deref for Live {
    type Target = Marker;
    fn deref(&self) -> &Marker {
        &self.marker
    }
}
impl Live {
    pub fn cleanup_pending(&self) -> bool {
        self.state == RunState::CleanupPending
    }
}

/// Where markers live. `data_root` overrides the real XDG location and exists so
/// the test harness cannot leave stub markers in the operator's actual
/// `~/.local/share/hrafnar/inflight`: redirecting `CODEX_HOME` only redirects
/// the *child*, not the paths `hrafnar` itself resolves.
fn dir(data_root: Option<&Path>) -> Option<PathBuf> {
    crate::data::DataDir::from_override(data_root).inflight()
}

/// Is `id` safe to use as a path component for a session?
///
/// The session id reaches here straight from `hrafnar message <id>` on the command
/// line or historical evidence. Launches use checked SessionId values, but
/// these string-facing forensic APIs must also reject unsafe input. Using it
/// unchecked as a path component let `hrafnar message ../foo` escape the marker
/// directory and write (and then, via `Guard::drop`, *delete*) a file elsewhere
/// under the data dir.
///
/// Harness session ids are opaque, so allow ASCII alphanumerics, dashes and
/// underscores while excluding `/`, `.` and anything else that could traverse.
/// An allowlist rather than a "reject `..`" denylist because only the former is
/// safe by construction.
pub(crate) fn is_safe_session_id(id: &str) -> bool {
    crate::harness::SessionId::is_safe(id)
}

/// Reserve the invocation namespace before a harness can launch, including a
/// fresh Codex run whose session is not known until output arrives. Reservation
/// collisions fail launch; there is never a fallback to a shared marker path.
pub struct Reservation {
    path: PathBuf,
    markers: std::sync::Mutex<Vec<PathBuf>>,
    /// The session of every marker registered, kept after the markers are
    /// removed: the sessions this invocation ran in, which a panicked launch
    /// must fence (`crate::launches`).
    sessions: std::sync::Mutex<Vec<String>>,
}
impl Reservation {
    pub(crate) fn register(&self, guard: &Guard) {
        if let Some((path, marker)) = &guard.0 {
            self.markers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(path.clone());
            self.sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(marker.session_id.clone());
        }
    }
    pub(crate) fn sessions(&self) -> Vec<String> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    /// Only paths exclusively created by this invocation are ours to remove.
    /// Called after receipt publication, or by the last reservation owner.
    pub(crate) fn complete(&self) {
        let mut paths = self
            .markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        paths.retain(|path| match std::fs::remove_file(path) {
            Ok(()) => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                errln!(
                    "warning: failed to remove owned marker {}: {e}",
                    path.display()
                );
                true
            }
        });
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.complete();
        let _ = std::fs::remove_file(&self.path);
    }
}
pub(crate) fn reserve(
    data: &crate::data::DataDir,
    id: &crate::sessions::handoff::RunId,
) -> std::io::Result<Option<Reservation>> {
    let Some(dir) = data.inflight() else {
        return Ok(None);
    };
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.lease", id.as_str()));
    let _file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let reservation = Reservation {
        path,
        markers: std::sync::Mutex::new(Vec::new()),
        sessions: std::sync::Mutex::new(Vec::new()),
    };
    for extension in ["result", "result.tmp"] {
        match std::fs::symlink_metadata(dir.join(format!("{}.{extension}", id.as_str()))) {
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "invocation result namespace already exists",
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    // A crashed owner's reservation persists. Also refuse historical/stale
    // marker residue rather than adopt its namespace if a file was removed.
    let suffix = format!(".{}.json", id.as_str());
    for entry in std::fs::read_dir(&dir)? {
        if entry?.file_name().to_str().is_some_and(|s| {
            s.ends_with(&suffix)
                || s.ends_with(&format!("{suffix}.tmp"))
                || s.ends_with(&format!(".{}.interrupt", id.as_str()))
        }) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "invocation markers already exist",
            ));
        }
    }
    Ok(Some(reservation))
}

/// Exclusively owns a per-invocation path. No other run can rewrite or remove
/// it, so cleanup needs no check-then-act comparison with a shared session file.
pub struct Guard(Option<(PathBuf, Marker)>, bool);
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some((path, _)) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}
impl Guard {
    /// The reservation already registered this exact owned path. Even a failed
    /// phase rewrite transfers deletion authority without an unlink window.
    pub(crate) fn handoff(&mut self) {
        if let Some((path, mut marker)) = self.0.take() {
            marker.phase = Phase::HandoffPending;
            marker.signal_ready = false;
            if let Err(e) = write_marker(&path, &marker) {
                errln!("warning: failed to mark pending handoff: {e}");
            }
        }
    }
    pub(crate) fn collision(&self) -> bool {
        self.1
    }
    pub fn record_keeper(&mut self, keeper: u32) {
        if let Some((path, marker)) = self.0.as_mut() {
            marker.keeper = crate::process::ProcessIdentity::observe(keeper);
            if let Err(e) = write_marker(path, marker) {
                errln!("warning: failed to update inflight marker: {e}");
            }
        }
    }
    pub fn record_retry_notice(&mut self, notice: &RetryNoticeMark) {
        if let Some((path, marker)) = self.0.as_mut() {
            marker.retry_notice = Some(notice.clone());
            if let Err(e) = write_marker(path, marker) {
                errln!("warning: failed to update inflight marker: {e}");
            }
        }
    }
    pub fn record_output(&mut self, epoch: u64) {
        if let Some((path, marker)) = self.0.as_mut() {
            marker.last_output_epoch = Some(epoch);
            if let Err(e) = write_marker(path, marker) {
                errln!("warning: failed to update inflight marker: {e}");
            }
        }
    }
    pub fn record_ready(&mut self, ready: bool) {
        if let Some((path, marker)) = self.0.as_mut() {
            marker.signal_ready = ready;
            if let Err(e) = write_marker(path, marker) {
                errln!("warning: failed to update inflight marker: {e}");
            }
        }
    }
    pub(crate) fn take_request(&self, data: &crate::data::DataDir) -> bool {
        self.0.as_ref().is_some_and(|(_, marker)| {
            marker
                .request_path(data)
                .is_some_and(|p| std::fs::remove_file(p).is_ok())
        })
    }
}
impl Marker {
    pub(crate) fn request_path(&self, data: &crate::data::DataDir) -> Option<PathBuf> {
        let sid = crate::harness::SessionId::parse(&self.session_id).ok()?;
        let run: crate::sessions::handoff::RunId = self.run_id.clone().try_into().ok()?;
        Some(
            data.inflight()?
                .join(format!("{}.{}.interrupt", sid.as_str(), run.as_str())),
        )
    }
    pub(crate) fn request(&self, data: &crate::data::DataDir) -> std::io::Result<()> {
        std::fs::write(
            self.request_path(data)
                .ok_or_else(|| std::io::Error::other("unsafe run identity"))?,
            "",
        )
    }

    /// Leave `text` for this exact run to continue its session with
    /// (`take_message`). The caller holds the session's launch lock and has
    /// observed this marker `Running` under it. Written whole under a name of
    /// the sender's own and hard-linked into the run's slot, so the owner
    /// never reads half a message; the sender keeps its own link, which is
    /// how it later tells its message from another sender's (`settle`). The
    /// slot link fails rather than replace a message already waiting: `None`
    /// then, since another message is being delivered to this run.
    pub(crate) fn publish(
        &self,
        data: &crate::data::DataDir,
        text: &str,
    ) -> std::io::Result<Option<Submission>> {
        let sid = crate::harness::SessionId::parse(&self.session_id)
            .map_err(|_| std::io::Error::other("unsafe session identity"))?;
        let run: crate::sessions::handoff::RunId = self
            .run_id
            .clone()
            .try_into()
            .map_err(|_| std::io::Error::other("unsafe run identity"))?;
        let (slot, accepted) = mailbox_paths(data, &sid, &run)
            .ok_or_else(|| std::io::Error::other("no inflight directory"))?;
        // Named for this process, so a sweep can tell when no sender is left
        // to settle it (`reclaim_mailboxes`).
        let own = slot.with_extension(format!(
            "mailbox.{}.{}.tmp",
            sender_tag(),
            crate::ids::generate_uuid()
        ));
        // Owned before it is written, so a write that fails partway leaves
        // no copy behind.
        let submission = Submission {
            session_id: sid,
            own,
            slot,
            accepted,
        };
        std::fs::write(&submission.own, text)?;
        match std::fs::hard_link(&submission.own, &submission.slot) {
            Ok(()) => Ok(Some(submission)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// A message `Marker::publish` left in a run's slot, until it is settled.
/// Dropping it removes only the sender's own link: whether the message was
/// taken is decided by `settle`, never guessed.
pub(crate) struct Submission {
    session_id: crate::harness::SessionId,
    own: PathBuf,
    slot: PathBuf,
    accepted: PathBuf,
}

/// What became of a published message.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    /// The owner took it, and continues the session with it.
    Accepted,
    /// It was still in the slot and is now withdrawn: the owner never takes it.
    Withdrawn,
    /// Neither: the slot and the acceptance hold no link of this message,
    /// or reading them failed. Only an owner outside the mailbox protocol,
    /// or an I/O failure, gets here; the owner may have taken it.
    Unknown(String),
}

impl Drop for Submission {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.own);
    }
}

impl Submission {
    /// Decide, under the session's launch lock, whether the owner took this
    /// message, withdrawing it if not. By inode, not by name: a later sender
    /// may have linked its own message into the slot after the owner took
    /// this one, and removing that by name would both misreport this one as
    /// withdrawn and destroy the other. The lock serializes this against the
    /// owner's `take_message` and other senders' `publish`, so the check and
    /// the removal cannot be split by either.
    pub(crate) fn settle(self, data: &crate::data::DataDir) -> Settled {
        let _lock = match lock_session(self.session_id.as_str(), data) {
            Ok(lock) => lock,
            Err(e) => return Settled::Unknown(format!("could not lock the session: {e}")),
        };
        let own = match std::fs::symlink_metadata(&self.own) {
            Ok(meta) => meta,
            Err(e) => return Settled::Unknown(format!("its own copy is unreadable: {e}")),
        };
        let mine = |path: &Path| -> std::io::Result<bool> {
            use std::os::unix::fs::MetadataExt;
            match std::fs::symlink_metadata(path) {
                Ok(meta) => Ok(meta.dev() == own.dev() && meta.ino() == own.ino()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            }
        };
        match mine(&self.slot) {
            Ok(true) => {
                return match std::fs::remove_file(&self.slot) {
                    Ok(()) => Settled::Withdrawn,
                    Err(e) => Settled::Unknown(format!("could not withdraw it: {e}")),
                };
            }
            Ok(false) => {}
            Err(e) => return Settled::Unknown(format!("its slot is unreadable: {e}")),
        }
        match mine(&self.accepted) {
            Ok(true) => {
                // The acknowledgement is read only by this sender.
                let _ = std::fs::remove_file(&self.accepted);
                Settled::Accepted
            }
            Ok(false) => Settled::Unknown("the run neither left it nor acknowledged it".into()),
            Err(e) => Settled::Unknown(format!("its acknowledgement is unreadable: {e}")),
        }
    }
}

/// Where a message for one exact run waits, beside its interrupt request,
/// and where the owner moves it once taken. The slot is `.mailbox`, a name
/// no sender outside this protocol writes (those use `.message`, linked and
/// removed by name without the lock), so such a sender can never touch a
/// submission of this protocol or put its own under an acceptance.
fn mailbox_paths(
    data: &crate::data::DataDir,
    sid: &crate::harness::SessionId,
    run: &crate::sessions::handoff::RunId,
) -> Option<(PathBuf, PathBuf)> {
    let dir = data.inflight()?;
    let stem = format!("{}.{}", sid.as_str(), run.as_str());
    Some((
        dir.join(format!("{stem}.mailbox")),
        dir.join(format!("{stem}.accepted")),
    ))
}

/// This process as a sender names itself in its own link: `PID-START`, or
/// just `PID` when its start time cannot be read.
fn sender_tag() -> String {
    let pid = std::process::id();
    match crate::process::stat_ppid_start(pid) {
        Some((_, start)) => format!("{pid}-{start}"),
        None => pid.to_string(),
    }
}

/// The sender a `sender_tag` names. Only the exact forms it writes parse; a
/// malformed `PID-START` never falls back to the PID alone.
fn parse_sender_tag(tag: &str) -> Option<crate::process::ProcessIdentity> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match tag.split_once('-') {
        Some((pid, start)) if digits(pid) && digits(start) => {
            crate::process::ProcessIdentity::recorded(pid.parse().ok()?, Some(start.parse().ok()?))
        }
        Some(_) => None,
        None if digits(tag) => crate::process::ProcessIdentity::recorded(tag.parse().ok()?, None),
        None => None,
    }
}

/// Remove the mailbox files no one can read again (`scan` with `sweep`). A
/// sender settles only through its own link, and an owner takes only while
/// its marker is up, so:
///
/// 1. A sender's own link whose sender is gone goes: nobody can settle it.
///    Its name is unique, so no lock is needed. One whose name carries no
///    parsable sender (written before senders were named) is never removed;
///    one whose sender's presence is unknown stays.
/// 2. Then a `SESSION.RUN.accepted` with one link goes: its sender's own
///    link is gone, and `settle` holds that link until it has finished. An
///    acceptance has at most one occupant per run (the owner takes once), so
///    the name cannot be replaced between the stat and the unlink.
/// 3. A `SESSION.RUN.mailbox` with one link goes only when that run's marker
///    file is exactly absent, checked with the stat and the unlink under the
///    session lock: unlocked, the owner could take the orphan and a live
///    sender publish into the freed slot before the marker went, and that
///    sender's message would be removed. While the marker is up the owner
///    may still take a gone sender's message, and that delivery is left alone.
///    A contended lock skips the session, which is also what keeps `publish`,
///    whose own observation scans while holding the lock, from waiting on
///    itself.
///
/// Sound only where every sender and sweeper share one PID namespace, the
/// assumption the marker sweep already makes.
fn reclaim_mailboxes(dir: &Path, data: &crate::data::DataDir) {
    use std::os::unix::fs::MetadataExt;
    let names = |dir: &Path| -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default()
    };
    for name in names(dir) {
        let Some(rest) = name.strip_suffix(".tmp") else {
            continue;
        };
        let Some((_, rest)) = rest.split_once(".mailbox.") else {
            continue;
        };
        let Some((tag, _uuid)) = rest.split_once('.') else {
            continue;
        };
        if parse_sender_tag(tag).is_some_and(crate::process::ProcessIdentity::is_gone) {
            let _ = std::fs::remove_file(dir.join(&name));
        }
    }
    let single = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|m| m.nlink() == 1);
    for name in names(dir) {
        if let Some(stem) = name.strip_suffix(".accepted") {
            if run_stem(stem).is_some() && single(&dir.join(&name)) {
                let _ = std::fs::remove_file(dir.join(&name));
            }
        } else if let Some(stem) = name.strip_suffix(".mailbox") {
            let Some(session) = run_stem(stem) else {
                continue;
            };
            let Ok(Some(_lock)) = try_lock_session(session, data) else {
                continue;
            };
            let marker_gone = matches!(
                std::fs::symlink_metadata(dir.join(format!("{stem}.json"))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
            let slot = dir.join(&name);
            if marker_gone && single(&slot) {
                let _ = std::fs::remove_file(slot);
            }
        }
    }
}

/// The session of a `SESSION.RUN` stem, when it is one `mailbox_paths` writes.
fn run_stem(stem: &str) -> Option<&str> {
    let (session, run) = stem.split_once('.')?;
    (crate::harness::SessionId::is_safe(session) && !run.is_empty() && !run.contains('.'))
        .then_some(session)
}

/// Take the message `Marker::publish` left for `run` of `sid`, if any: the
/// owning run continues its session with it. Under the session's launch
/// lock, so no sender publishes or settles in between: read whole first,
/// then accepted by renaming it to `SESSION.RUN.accepted`, which its sender
/// recognises by inode. A read or rename that fails takes nothing and
/// acknowledges nothing, so the sender withdraws it. Called at most once
/// per run, so a message linked after this is never taken and its sender
/// withdraws it.
pub(crate) fn take_message(
    data: &crate::data::DataDir,
    sid: &crate::harness::SessionId,
    run: &crate::sessions::handoff::RunId,
) -> Option<String> {
    let (slot, accepted) = mailbox_paths(data, sid, run)?;
    if !slot.exists() {
        return None;
    }
    let decision = crate::finish::Decision::lock(data, run).ok()?;
    if decision.finished().ok()? {
        return None;
    }
    decision.ended().ok()?;
    let _lock = lock_session(sid.as_str(), data).ok()?;
    let text = std::fs::read_to_string(&slot).ok()?;
    std::fs::rename(&slot, &accepted).ok()?;
    Some(text)
}

/// Write a marker via a rename, so a concurrent reader never sees it
/// half-written: a marker that briefly failed to parse would read as "no run
/// in flight" to `hrafnar interrupt`. The temporary file's extension keeps it out
/// of `read_live`.
fn write_marker(path: &Path, marker: &Marker) -> std::io::Result<()> {
    let json = serde_json::to_string(marker).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

/// Record that `session_id` is running now. Returns a guard that removes the
/// marker when dropped. Late marker IO failures degrade visibility; invocation
/// namespace reservation is checked independently before harness launch.
pub fn mark(
    session_id: &str,
    harness: crate::harness::Harness,
    project: &str,
    data_root: Option<&Path>,
) -> Guard {
    mark_in(
        session_id,
        harness,
        project,
        &crate::data::DataDir::from_override(data_root),
    )
}

pub(crate) fn mark_in(
    session_id: &str,
    harness: crate::harness::Harness,
    project: &str,
    data: &crate::data::DataDir,
) -> Guard {
    let Ok(id) = crate::harness::SessionId::parse(session_id) else {
        errln!("warning: session id is not a safe filename; skipping in-flight marker");
        return Guard(None, false);
    };
    mark_checked(
        &id,
        harness,
        project,
        data,
        &crate::sessions::handoff::RunId::default(),
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn mark_for(
    session_id: &crate::harness::SessionId,
    harness: crate::harness::Harness,
    project: &str,
    data: &crate::data::DataDir,
    run_id: &crate::sessions::handoff::RunId,
    predecessor: Option<&crate::sessions::handoff::RunId>,
    credential: Option<&str>,
    home: Option<&Path>,
) -> Guard {
    mark_checked(
        session_id,
        harness,
        project,
        data,
        run_id,
        predecessor,
        credential,
        home,
    )
}

#[allow(clippy::too_many_arguments)]
fn mark_checked(
    session_id: &crate::harness::SessionId,
    harness: crate::harness::Harness,
    project: &str,
    data: &crate::data::DataDir,
    run_id: &crate::sessions::handoff::RunId,
    predecessor: Option<&crate::sessions::handoff::RunId>,
    credential: Option<&str>,
    home: Option<&Path>,
) -> Guard {
    let session_id = session_id.as_str();
    let Some(dir) = data.inflight() else {
        return Guard(None, false);
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        errln!("warning: failed to create inflight dir: {e}");
        return Guard(None, false);
    }
    // Validated above as a bare filename component, so this cannot escape `dir`.
    let path = dir.join(format!("{session_id}.{}.json", run_id.as_str()));
    let marker = Marker {
        session_id: session_id.to_owned(),
        harness: harness.as_str().to_owned(),
        project: project.to_owned(),
        started_epoch: crate::harness::now_epoch_secs(),
        owner: crate::process::ProcessIdentity::observe(std::process::id())
            .expect("own positive pid"),
        keeper: None,
        signal_ready: false,
        phase: Phase::Running,
        predecessor: predecessor.cloned(),
        run_id: run_id.as_str().to_owned(),
        protocol: crate::sessions::handoff::PROTOCOL,
        launch: crate::launches::current().map(|id| id.as_str().to_owned()),
        credential: credential.map(str::to_owned),
        retry_notice: None,
        last_output_epoch: None,
        home: home.map(Into::into),
        mailbox: MAILBOX,
        nested_required: crate::broker::nested_required(),
    };
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
    {
        Ok(file) => file,
        Err(e) => {
            errln!("warning: failed to create inflight marker: {e}");
            return Guard(None, e.kind() == std::io::ErrorKind::AlreadyExists);
        }
    };
    let bytes = serde_json::to_vec(&marker).expect("marker serializes");
    let published = file
        .write_all(&bytes)
        .and_then(|()| std::fs::hard_link(&tmp, &path));
    let _ = std::fs::remove_file(tmp);
    if let Err(e) = published {
        errln!("warning: failed to publish inflight marker: {e}");
        return Guard(None, e.kind() == std::io::ErrorKind::AlreadyExists);
    }
    Guard(Some((path, marker)), false)
}

/// Every currently-live in-flight marker. Markers whose owning `hrafnar` process
/// and keeper are established gone are stale and cleaned up here. Unknown
/// process observations preserve the marker. Requests are never swept from an
/// observation snapshot: a concurrent marker may have been missed.
///
/// `data_root` is `None` everywhere but tests: `hrafnar sessions` and `hrafnar
/// interrupt` are operator-facing and read the real location.
pub fn read_live(data_root: Option<&Path>) -> Vec<Live> {
    scan(data_root, true).live
}

/// `read_live` for a reader that must leave the directory as it found it: a
/// marker it would remove (owner and keeper both gone) is left in place and
/// left out.
pub fn observe_live(data_root: Option<&Path>) -> Vec<Live> {
    scan(data_root, false).live
}

/// One pass over the marker directory: the live markers, and every piece of
/// it that could not be read. Callers that steer a session must consult
/// `unreadable`, since a lost marker otherwise reads as no run in flight.
pub struct Scan {
    pub live: Vec<Live>,
    pub unreadable: Vec<Unreadable>,
}

/// A marker that exists but could not be read or parsed, or a directory that
/// could not be listed. A file vanishing between listing and reading is churn
/// and never lands here. Markers are published whole (`write_marker`,
/// `mark_checked`), so a parse failure is persistent damage, not a half-write:
/// it stays until the operator removes the file, and no sweep removes it,
/// because its owner cannot be known.
#[derive(Debug, Clone)]
pub struct Unreadable {
    /// The session named by the marker's file name (`SESSION.RUN.json`, or a
    /// legacy `SESSION.json`); `None` when the directory itself failed, which
    /// leaves every session unobserved.
    pub session: Option<String>,
    /// The run named by a modern file name, so a run whose receipt is already
    /// published can be told apart from one still in flight.
    pub run: Option<String>,
    pub path: PathBuf,
    pub error: String,
}

impl Unreadable {
    /// Whether this failure hides what `session_id` is doing.
    pub fn affects(&self, session_id: &str) -> bool {
        self.session.as_deref().is_none_or(|s| s == session_id)
    }
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.error)
    }
}

fn unreadable(path: &Path, error: String) -> Option<Unreadable> {
    let name = path.file_name()?.to_str()?.strip_suffix(".json")?;
    let (session, run) = match name.split_once('.') {
        Some((s, r)) => (s, Some(r)),
        None => (name, None),
    };
    // hrafnar writes no other name; a file it cannot attribute is no lost
    // marker of any session.
    if !crate::harness::SessionId::is_safe(session) {
        return None;
    }
    Some(Unreadable {
        session: Some(session.to_owned()),
        run: run.filter(|r| !r.is_empty()).map(str::to_owned),
        path: path.to_owned(),
        error,
    })
}

enum Read {
    Marker(Box<Marker>),
    Vanished,
    Failed(String),
}

fn read_marker(path: &Path) -> Read {
    match std::fs::read_to_string(path) {
        Ok(s) => match serde_json::from_str::<Marker>(&s) {
            Ok(m) => Read::Marker(Box::new(m)),
            Err(e) => Read::Failed(format!("not a marker: {e}")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Read::Vanished,
        Err(e) => Read::Failed(e.to_string()),
    }
}

pub fn scan(data_root: Option<&Path>, sweep: bool) -> Scan {
    let mut out = Scan {
        live: Vec::new(),
        unreadable: Vec::new(),
    };
    let Some(dir) = dir(data_root) else {
        return out;
    };
    let dir_failed = |out: &mut Scan, e: std::io::Error| {
        out.unreadable.push(Unreadable {
            session: None,
            run: None,
            path: dir.clone(),
            error: e.to_string(),
        });
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            dir_failed(&mut out, e);
            return out;
        }
    };
    for entry in entries {
        // An error mid-listing names no file, so it proves nothing vanished.
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                dir_failed(&mut out, e);
                continue;
            }
        };
        let path = entry.path();
        match path.extension().and_then(|e| e.to_str()) {
            Some("json") => {}
            _ => continue,
        }
        let marker = match read_marker(&path) {
            Read::Marker(m) => *m,
            Read::Vanished => continue,
            Read::Failed(e) => {
                out.unreadable.extend(unreadable(&path, e));
                continue;
            }
        };
        if !marker.owner.is_gone() {
            out.live.push(Live {
                marker,
                state: RunState::Running,
            });
            continue;
        }
        // The keeper may have been published after our first read but before
        // owner death. Reread only now, when that owner can no longer update.
        // Vanishing here is not churn: the run can unlink its marker before
        // its keeper exits, so the first read still stands as a teardown.
        let latest = match read_marker(&path) {
            Read::Marker(m) => *m,
            Read::Vanished => {
                out.live.push(Live {
                    marker,
                    state: RunState::CleanupPending,
                });
                continue;
            }
            Read::Failed(e) => {
                out.unreadable.extend(unreadable(&path, e));
                continue;
            }
        };
        if latest.owner != marker.owner || latest.run_id != marker.run_id {
            out.live.push(Live {
                marker,
                state: RunState::CleanupPending,
            });
        } else if latest.keeper.is_some_and(|keeper| !keeper.is_gone()) {
            out.live.push(Live {
                marker: latest,
                state: RunState::CleanupPending,
            });
        } else if sweep {
            let _ = std::fs::remove_file(&path);
        }
    }
    // Absence from a directory scan is not proof of absence: never delete a
    // request here. Exact orphan requests cannot affect another invocation.
    if sweep {
        reclaim_mailboxes(&dir, &crate::data::DataDir::from_override(data_root));
    }
    out
}

/// The live marker for `session_id`, if a run of it is in flight on this host.
pub fn live_marker(session_id: &str, data_root: Option<&Path>) -> Option<Live> {
    let id = crate::harness::SessionId::parse(session_id).ok()?;
    let session_id = id.as_str();
    let mut matching = read_live(data_root)
        .into_iter()
        .filter(|m| m.session_id == session_id);
    let first = matching.next()?;
    matching.next().is_none().then_some(first)
}

/// A session's launch lock, held for one short admission transaction:
/// observing its markers and claims and, when it is free, writing a claim
/// (`crate::claims`). Never held across a wait: the run a waiter waits for
/// may need the same lock to record and release. Released by dropping it.
pub struct LaunchLock {
    /// Closing it releases the `flock`.
    _file: std::fs::File,
    path: PathBuf,
}

impl Drop for LaunchLock {
    /// Unlink the file while the lock is still held, then close it. Safe
    /// because only a holder that verified the path names its inode ever
    /// unlinks, and every acquirer re-verifies after locking: one that
    /// locked this inode before the unlink sees it gone and retries.
    fn drop(&mut self) {
        // `_file` is closed after this body, so the unlink happens under the lock.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Take `session_id`'s launch lock (`SESSION.launch` beside its markers).
/// Blocking, but only ever briefly, since every holder only reads and writes
/// a few small files.
///
/// The holder unlinks the file on release, so none accumulate. That is only
/// safe because an acquirer, after locking, checks that the path still names
/// the inode it locked and retries if not: otherwise one that locked the old
/// inode before the unlink and a later one that created a new inode would
/// both believe they hold the session.
pub fn lock_session(session_id: &str, data: &crate::data::DataDir) -> std::io::Result<LaunchLock> {
    open_session_lock(session_id, data, false)
        .map(|lock| lock.expect("a blocking flock returns held"))
}

/// `lock_session` without waiting: `None` while another holds it, so an
/// async caller can retry and stay cancellable.
pub fn try_lock_session(
    session_id: &str,
    data: &crate::data::DataDir,
) -> std::io::Result<Option<LaunchLock>> {
    open_session_lock(session_id, data, true)
}

fn open_session_lock(
    session_id: &str,
    data: &crate::data::DataDir,
    nonblocking: bool,
) -> std::io::Result<Option<LaunchLock>> {
    if !is_safe_session_id(session_id) {
        return Err(std::io::Error::other("session id is not a safe filename"));
    }
    let dir = data
        .inflight()
        .ok_or_else(|| std::io::Error::other("no data directory"))?;
    open_lock(dir.join(format!("{session_id}.launch")), nonblocking)
}

pub(crate) fn open_lock(path: PathBuf, nonblocking: bool) -> std::io::Result<Option<LaunchLock>> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;
    std::fs::create_dir_all(path.parent().expect("lock has a directory"))?;
    let operation = if nonblocking {
        libc::LOCK_EX | libc::LOCK_NB
    } else {
        libc::LOCK_EX
    };
    loop {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        // SAFETY: flock on a descriptor we own; released when the file is closed.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } != 0 {
            let e = std::io::Error::last_os_error();
            if nonblocking && e.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(e);
        }
        // A previous holder may have unlinked the inode we locked: then the
        // path is gone or names a newer inode, and holding ours means nothing.
        let held = file.metadata()?;
        match std::fs::metadata(&path) {
            Ok(now) if now.dev() == held.dev() && now.ino() == held.ino() => {
                return Ok(Some(LaunchLock { _file: file, path }));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
}

/// Is `session_id`'s interrupt request still waiting for its run to consume it?
pub fn interrupt_pending(session_id: &str, data_root: Option<&Path>) -> bool {
    interrupt_path(session_id, data_root).is_some_and(|p| p.exists())
}

/// Path of `session_id`'s interrupt request, beside its marker.
fn interrupt_path(session_id: &str, data_root: Option<&Path>) -> Option<PathBuf> {
    let id = crate::harness::SessionId::parse(session_id).ok()?;
    interrupt_path_checked(&id, data_root)
}

fn interrupt_path_checked(
    session_id: &crate::harness::SessionId,
    data_root: Option<&Path>,
) -> Option<PathBuf> {
    interrupt_path_in(session_id, &crate::data::DataDir::from_override(data_root))
}

fn interrupt_path_in(
    session_id: &crate::harness::SessionId,
    data: &crate::data::DataDir,
) -> Option<PathBuf> {
    Some(
        data.inflight()?
            .join(format!("{}.interrupt", session_id.as_str())),
    )
}

/// Record that the operator asked for `session_id`'s run to be interrupted.
///
/// Written *before* the signal is sent, so the owning `hrafnar` (which checks
/// for it once codex has exited) can tell an interrupt it must honour from a
/// mid-turn death it should auto-resume past. The two look identical from the
/// exit status alone.
pub fn request_interrupt(session_id: &str, data_root: Option<&Path>) -> std::io::Result<()> {
    let path = interrupt_path(session_id, data_root).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "session id is not a safe filename",
        )
    })?;
    // Its existence is the whole message.
    std::fs::write(path, "")
}

/// Consume `session_id`'s interrupt request: whether one was pending. Called by
/// the owning run after codex exits, so a request never outlives the run it was
/// aimed at and cannot mark a later resume of the same session as interrupted.
/// Also how a request is withdrawn, with the result ignored.
pub fn take_interrupt_request(session_id: &str, data_root: Option<&Path>) -> bool {
    interrupt_path(session_id, data_root).is_some_and(|p| std::fs::remove_file(p).is_ok())
}

pub(crate) fn take_interrupt_request_in(session_id: &str, data: &crate::data::DataDir) -> bool {
    let Ok(id) = crate::harness::SessionId::parse(session_id) else {
        return false;
    };
    interrupt_path_in(&id, data).is_some_and(|path| std::fs::remove_file(path).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid())
    }

    #[test]
    fn an_interrupt_request_is_consumed_exactly_once() {
        let root = scratch_root();
        std::fs::create_dir_all(root.join("hrafnar/inflight")).expect("scratch dir");
        let sid = "019fefb0-227c-7c83-a398-380011b8e66a";

        assert!(
            !take_interrupt_request(sid, Some(&root)),
            "nothing pending yet"
        );
        request_interrupt(sid, Some(&root)).expect("request");
        assert!(
            take_interrupt_request(sid, Some(&root)),
            "the request is seen"
        );
        assert!(
            !take_interrupt_request(sid, Some(&root)),
            "and consumed, so a later run of the session is not marked interrupted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unreadable_marker_hides_its_session_and_never_reads_as_idle() {
        let root = scratch_root();
        let dir = root.join("hrafnar/inflight");
        std::fs::create_dir_all(&dir).expect("scratch dir");
        std::fs::write(dir.join("sick.run1.json"), "{not json").expect("write");
        std::fs::write(dir.join("not a session.json"), "{").expect("write");
        let scan = scan(Some(&root), true);
        assert!(scan.live.is_empty());
        assert_eq!(
            scan.unreadable.len(),
            1,
            "an unattributable name is no marker"
        );
        assert_eq!(scan.unreadable[0].session.as_deref(), Some("sick"));
        assert_eq!(scan.unreadable[0].run.as_deref(), Some("run1"));
        assert!(dir.join("sick.run1.json").exists(), "never swept");
        let observation = crate::sessions::query::Observation::capture(Some(&root));
        assert!(matches!(
            observation.state("sick"),
            crate::sessions::query::State::Ambiguous
        ));
        assert!(
            observation
                .ambiguous_reason("sick")
                .contains("cannot be read")
        );
        assert!(matches!(
            observation.state("healthy"),
            crate::sessions::query::State::Inactive
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A marker of run `run` of session `sid`, for the mailbox tests.
    fn mailbox_marker(sid: &str, run: &crate::sessions::handoff::RunId) -> Marker {
        serde_json::from_value(serde_json::json!({
            "session_id": sid, "provider": "codex", "project": "/p",
            "started_epoch": 1, "pid": std::process::id(), "run_id": run.as_str(),
            "mailbox": MAILBOX,
        }))
        .expect("marker")
    }

    fn mailbox_fixture() -> (
        PathBuf,
        crate::data::DataDir,
        crate::harness::SessionId,
        crate::sessions::handoff::RunId,
        Marker,
    ) {
        let root = scratch_root();
        let data = crate::data::DataDir::at(root.clone());
        std::fs::create_dir_all(data.inflight().expect("dir")).expect("scratch dir");
        let sid = crate::harness::SessionId::parse("mailbox-session").expect("id");
        let run = crate::sessions::handoff::RunId::default();
        let marker = mailbox_marker(sid.as_str(), &run);
        (root, data, sid, run, marker)
    }

    #[test]
    fn a_taken_message_settles_as_accepted_and_an_untaken_one_as_withdrawn() {
        let (root, data, sid, run, marker) = mailbox_fixture();
        let sub = marker
            .publish(&data, "first")
            .expect("io")
            .expect("slot free");
        assert_eq!(take_message(&data, &sid, &run).as_deref(), Some("first"));
        assert_eq!(sub.settle(&data), Settled::Accepted);

        let sub = marker
            .publish(&data, "second")
            .expect("io")
            .expect("slot free");
        assert_eq!(sub.settle(&data), Settled::Withdrawn);
        assert_eq!(
            take_message(&data, &sid, &run),
            None,
            "withdrawn is never taken"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finish_races_a_published_message_and_its_interrupt() {
        for order in [Some(true), Some(false), None] {
            let (root, data, sid, run, marker) = mailbox_fixture();
            let launch = crate::launches::LaunchId::try_from("holder".to_owned())
                .expect("finish race fixture");
            crate::finish::Decision::lock(&data, &run)
                .expect("finish race fixture")
                .begin()
                .expect("finish race fixture");
            // The sender is paused here, with its link in the mailbox but
            // without having committed the interrupt.
            let sub = {
                let _session = lock_session(sid.as_str(), &data).expect("finish race fixture");
                marker
                    .publish(&data, "handoff")
                    .expect("finish race fixture")
                    .expect("finish race fixture")
            };
            let finish = || {
                crate::finish::Decision::lock(&data, &run)
                    .expect("finish race fixture")
                    .reserve(&data, &launch)
            };
            let signal = || {
                crate::finish::Decision::lock(&data, &run)
                    .expect("finish race fixture")
                    .commit_signal()
                    .expect("finish race fixture")
            };
            let start = std::sync::Barrier::new(2);
            let (finished, committed) = match order {
                Some(true) => (finish().is_ok(), signal()),
                Some(false) => {
                    let committed = signal();
                    (finish().is_ok(), committed)
                }
                None => std::thread::scope(|scope| {
                    let holder = scope.spawn(|| {
                        start.wait();
                        finish().is_ok()
                    });
                    start.wait();
                    let committed = signal();
                    (holder.join().expect("holder finished"), committed)
                }),
            };
            assert_ne!(finished, committed);
            if finished {
                assert_eq!(take_message(&data, &sid, &run), None);
                assert_eq!(sub.settle(&data), Settled::Withdrawn);
                assert!(
                    crate::launches::read_closure(&data, &launch)
                        .expect("finish race fixture")
                        .is_some()
                );
            } else {
                assert_eq!(take_message(&data, &sid, &run).as_deref(), Some("handoff"));
                assert!(finish().is_err());
                assert_eq!(sub.settle(&data), Settled::Accepted);
                assert!(
                    crate::launches::read_closure(&data, &launch)
                        .expect("finish race fixture")
                        .is_none()
                );
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn the_sweep_reclaims_only_mailbox_files_no_one_can_read_again() {
        let (root, data, sid, run, marker) = mailbox_fixture();
        let dir = data.inflight().expect("dir");
        // A live sender's taken message is untouched until it settles.
        let live = marker.publish(&data, "live").expect("io").expect("free");
        assert!(take_message(&data, &sid, &run).is_some());
        let mut child = std::process::Command::new("true").spawn().expect("spawn");
        let gone = format!("{}-1", child.id());
        child.wait().expect("reaped");
        let link = |stem: &str, tail: &str| {
            let own = dir.join(format!("{stem}.mailbox.{gone}.u.tmp"));
            std::fs::write(&own, "x").expect("own");
            std::fs::hard_link(&own, dir.join(format!("{stem}.{tail}"))).expect("link");
        };
        // A gone sender's acceptance, its slot with a marker up, and its
        // slot with the marker gone.
        link("s.taken", "accepted");
        link("s.waiting", "mailbox");
        std::fs::write(dir.join("s.waiting.json"), "{}").expect("marker");
        link("s.ended", "mailbox");
        // An own link naming no sender is kept.
        std::fs::write(dir.join("s.old.mailbox.u.tmp"), "x").expect("old");
        let _ = scan(Some(&root), true);
        let exists = |n: &str| dir.join(n).exists();
        assert!(!exists("s.taken.accepted"));
        assert!(exists("s.waiting.mailbox"), "its owner may still take it");
        assert!(!exists("s.ended.mailbox"));
        assert!(!exists(&format!("s.taken.mailbox.{gone}.u.tmp")));
        assert!(exists("s.old.mailbox.u.tmp"));
        assert_eq!(
            live.settle(&data),
            Settled::Accepted,
            "a live sender's answer stands"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_sender_tag_parses_only_in_the_forms_written() {
        assert!(parse_sender_tag("12-34").is_some());
        assert!(parse_sender_tag("12").is_some());
        assert!(parse_sender_tag("12-").is_none());
        assert!(parse_sender_tag("12-99999999999999999999999").is_none());
        assert!(parse_sender_tag("uuid").is_none());
    }

    #[test]
    fn a_later_link_into_the_slot_does_not_change_either_senders_answer() {
        // A is taken; B links into the emptied slot of the same run, which
        // its owner never takes from again. Settling by name would remove
        // B's message and call A withdrawn.
        let (root, data, sid, run, marker) = mailbox_fixture();
        let a = marker.publish(&data, "a").expect("io").expect("slot free");
        assert!(
            marker.publish(&data, "b").expect("io").is_none(),
            "a waiting message keeps the slot"
        );
        assert_eq!(take_message(&data, &sid, &run).as_deref(), Some("a"));
        let b = marker.publish(&data, "b").expect("io").expect("slot free");
        assert_eq!(a.settle(&data), Settled::Accepted);
        assert_eq!(b.settle(&data), Settled::Withdrawn);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_message_removed_outside_the_protocol_is_unknown_never_withdrawn() {
        // An owner older than the mailbox protocol removes the slot without
        // acknowledging: the sender cannot tell whether it ran.
        let (root, data, sid, run, marker) = mailbox_fixture();
        let sub = marker.publish(&data, "m").expect("io").expect("slot free");
        let (slot, _) = mailbox_paths(&data, &sid, &run).expect("paths");
        std::fs::remove_file(slot).expect("old owner takes");
        assert!(matches!(sub.settle(&data), Settled::Unknown(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn per_run_markers_are_exclusive_and_independent() {
        let root = scratch_root();
        let data = crate::data::DataDir::at(root.clone());
        let sid = "same-session";
        let checked = crate::harness::SessionId::parse(sid).expect("id");
        let id = crate::sessions::handoff::RunId::default();
        let first = mark_for(
            &checked,
            crate::harness::Harness::Claude,
            "/p",
            &data,
            &id,
            None,
            None,
            None,
        );
        let collision = mark_for(
            &checked,
            crate::harness::Harness::Claude,
            "/p",
            &data,
            &id,
            None,
            None,
            None,
        );
        assert!(collision.collision());
        drop(collision);
        let second = mark(sid, crate::harness::Harness::Claude, "/p", Some(&root));
        assert_eq!(read_live(Some(&root)).len(), 2);
        drop(first);
        assert_eq!(read_live(Some(&root)).len(), 1);
        drop(second);
        assert!(read_live(Some(&root)).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_second_admission_waits_for_the_first_on_one_stable_file() {
        let root = scratch_root();
        let data = crate::data::DataDir::at(root.clone());
        let sid = "019fefb0-227c-7c83-a398-380011b8e66d";
        let first = lock_session(sid, &data).expect("lock");
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = {
            let data = data.clone();
            std::thread::spawn(move || {
                let second = lock_session(sid, &data).expect("lock");
                tx.send(()).expect("send");
                drop(second);
            })
        };
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "the second admission must wait for the first"
        );
        drop(first);
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the second proceeds once the first is done");
        waiter.join().expect("join");
        assert!(
            !data
                .inflight()
                .expect("dir")
                .join(format!("{sid}.launch"))
                .exists(),
            "the last holder collects the lock file"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn launch_lock_stays_exclusive_while_holders_unlink_it() {
        let root = scratch_root();
        let data = crate::data::DataDir::at(root.clone());
        let sid = "lk2";
        let inside = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let data = data.clone();
                let inside = std::sync::Arc::clone(&inside);
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        let lock = lock_session(sid, &data).expect("lock");
                        let n = inside.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        assert_eq!(n, 0, "two holders at once");
                        inside.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        drop(lock);
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().expect("join");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_marker_whose_owner_is_gone_but_keeper_lives_is_cleanup_pending() {
        let root = scratch_root();
        let me = std::process::id();
        let start = crate::process::stat_ppid_start(me).map(|(_, s)| s);
        let write = |sid: &str, keeper: Option<u32>| {
            let marker = Marker {
                session_id: sid.to_string(),
                harness: "codex".to_string(),
                project: "/p".to_string(),
                started_epoch: 0,
                // Our own pid with a start time that is not ours: an owner
                // whose pid has been reused, so gone.
                owner: crate::process::ProcessIdentity::recorded(me, start.map(|s| s + 1))
                    .expect("owner"),
                signal_ready: false,
                protocol: crate::sessions::handoff::PROTOCOL,
                phase: Phase::Running,
                predecessor: None,
                run_id: sid.to_string(),
                keeper: keeper.and_then(|p| crate::process::ProcessIdentity::recorded(p, start)),
                launch: None,
                credential: None,
                retry_notice: None,
                last_output_epoch: None,
                home: None,
                mailbox: MAILBOX,
                nested_required: false,
            };
            let path = dir(Some(&root)).expect("dir").join(format!("{sid}.json"));
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            write_marker(&path, &marker).expect("write");
            path
        };
        let pending = "019fefb0-227c-7c83-a398-380011b8e671";
        let stale = "019fefb0-227c-7c83-a398-380011b8e672";
        let pending_path = write(pending, Some(me));
        let stale_path = write(stale, None);
        let live = read_live(Some(&root));
        assert!(
            live.iter()
                .any(|m| m.session_id == pending && m.cleanup_pending()),
            "a live keeper keeps the marker, as cleanup pending"
        );
        assert!(pending_path.exists());
        assert!(
            !live.iter().any(|m| m.session_id == stale),
            "no owner and no keeper: stale"
        );
        assert!(!stale_path.exists(), "and removed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_interrupt_request_refuses_an_unsafe_id() {
        assert!(request_interrupt("../escape", Some(Path::new("unused"))).is_err());
    }

    #[test]
    fn a_marker_from_before_child_pid_still_parses() {
        let old =
            r#"{"session_id":"s","provider":"codex","project":"/p","started_epoch":1,"pid":2}"#;
        let marker: Marker = serde_json::from_str(old).expect("old marker parses");
        assert!(!marker.signal_ready);
        assert_eq!(marker.protocol, 0);
    }

    #[test]
    fn accepts_harness_session_ids() {
        assert!(is_safe_session_id("019fefb0-227c-7c83-a398-380011b8e66a"));
        assert!(is_safe_session_id("abc_123-DEF"));
    }

    #[test]
    fn rejects_path_traversal() {
        // `hrafnar message ../sessions` would otherwise write and then delete a file
        // outside the marker directory.
        assert!(!is_safe_session_id("../sessions"));
        assert!(!is_safe_session_id("../../etc/passwd"));
        assert!(!is_safe_session_id("a/b"));
        assert!(!is_safe_session_id("."));
        assert!(!is_safe_session_id(".."));
        assert!(!is_safe_session_id("with.dot"));
        assert!(!is_safe_session_id(""));
    }

    #[test]
    fn rejects_absurdly_long_ids() {
        assert!(!is_safe_session_id(&"a".repeat(129)));
    }
}

#[cfg(test)]
mod exact_run_tests {
    use super::*;
    #[test]
    fn requests_cannot_be_taken_by_another_run_or_swept_by_observation() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let sid = crate::harness::SessionId::parse("session").expect("id");
        let first = mark_for(
            &sid,
            crate::harness::Harness::Claude,
            "/p",
            &data,
            &crate::sessions::handoff::RunId::default(),
            None,
            None,
            None,
        );
        let second = mark_for(
            &sid,
            crate::harness::Harness::Claude,
            "/p",
            &data,
            &crate::sessions::handoff::RunId::default(),
            None,
            None,
            None,
        );
        let marker = &first.0.as_ref().expect("first marker").1;
        marker.request(&data).expect("request");
        assert!(!second.take_request(&data));
        assert!(first.take_request(&data));
        marker.request(&data).expect("late request");
        let orphan = marker.request_path(&data).expect("request path");
        let id: crate::sessions::handoff::RunId = marker.run_id.clone().try_into().expect("run id");
        drop(first);
        assert_eq!(read_live(Some(&root)).len(), 1);
        assert!(
            orphan.exists(),
            "scanning cannot prove an absent marker was not concurrently published"
        );
        assert!(
            reserve(&data, &id).is_err(),
            "orphan requests prevent namespace reuse"
        );
        assert!(!second.take_request(&data));
        drop(second);
        let _ = std::fs::remove_dir_all(root);
    }
    #[test]
    fn reservation_rejects_temporary_result_residue_and_legacy_readiness_is_not_a_second_pid() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let id = crate::sessions::handoff::RunId::default();
        let reservation = reserve(&data, &id).expect("reserve");
        assert!(reserve(&data, &id).is_err());
        drop(reservation);
        let tmp = data
            .inflight()
            .expect("inflight")
            .join(format!("{}.result.tmp", id.as_str()));
        std::fs::write(tmp, "partial").expect("partial publication");
        assert!(reserve(&data, &id).is_err());
        for (child, ready) in [(7, true), (8, false)] {
            let marker: Marker = serde_json::from_value(serde_json::json!({
                "session_id": "s", "provider": "claude", "project": "/p", "started_epoch": 1,
                "pid": 2, "keeper": 7, "keeper_start": 10, "child_pid": child,
            }))
            .expect("old marker");
            assert_eq!(marker.signal_ready, ready);
            assert_eq!(marker.keeper.expect("keeper").pid(), 7);
            assert_eq!(marker.protocol, 0);
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
