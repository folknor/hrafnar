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
//! - `launches/children/RUN/ID`: a candidate edge from the invocation `RUN`
//!   that relayed this launch. Created before the receipt; only an edge whose
//!   receipt exists and names `RUN` as its parent counts. A candidate whose
//!   receipt never committed is ignored, never cleaned: cleaning it could
//!   race the writer about to commit it.
//! - `launches/journal/ID.jsonl` (`journal-private/` for a private project):
//!   the project-bearing lines, in order: the resolved target, any turn this
//!   launch interrupted, each attempt before it spawns, each attempt's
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
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Seal {
    pub schema: u32,
    pub exit_code: i32,
    /// No further attempt of this launch can be admitted, and every command
    /// its attempts relayed was confirmed to have exited.
    pub settled: bool,
    pub ended_epoch: u64,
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

/// One journal line.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The project the launch runs in, and for a message its session.
    Resolved {
        project: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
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
    /// Admitted before anything of it can run: reserved, not yet spawned.
    Attempt {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        predecessor: Option<String>,
        /// `fresh` or `resume`.
        start: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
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

/// One attempt as this process saw it, kept above the panic boundary: its
/// reservation (so unwinding the launch task cannot drop the last one and
/// take the markers with it), the session it asked for, and what it still
/// owes.
pub struct Attempt {
    pub run_id: RunId,
    pub requested_session: Option<String>,
    reservation: Option<Arc<crate::inflight::Reservation>>,
    outcome: State,
    audit: State,
    sidecar: State,
    handoff: State,
    /// The handoff exactly as computed, once it is.
    payload: Option<handoff::Handoff>,
    /// The result, once the attempt returned to its recorder.
    result: Option<AttemptFacts>,
}

/// Enough of an attempt's result to record it after a panic: its whole row,
/// prompts included, as its recorder built it.
#[derive(Clone)]
struct AttemptFacts {
    harness: crate::harness::Harness,
    session_id: Option<String>,
    row: crate::sessions::SessionRow,
}

struct Inner {
    data: DataDir,
    id: LaunchId,
    family: Mutex<Option<LogFamily>>,
    attempts: Mutex<Vec<Attempt>>,
    settled: Mutex<Settlement>,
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
            hostname: crate::config::hostname(),
            owner: crate::process::ProcessIdentity::observe(std::process::id())
                .expect("own positive pid"),
            started_epoch: crate::harness::now_epoch_secs(),
            parent_run: parent_run.map(|r| r.as_str().to_owned()),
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
        Ok(Launch(Arc::new(Inner {
            data: data.clone(),
            id,
            family: Mutex::new(None),
            attempts: Mutex::new(Vec::new()),
            settled: Mutex::new(Settlement::NoBroker),
        })))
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
            eprintln!(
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
    /// record must not run.
    pub fn attempt(
        &self,
        run_id: &RunId,
        predecessor: Option<&RunId>,
        start: &crate::harness::SessionStart,
        reservation: Option<Arc<crate::inflight::Reservation>>,
    ) -> std::io::Result<()> {
        let session = match start {
            crate::harness::SessionStart::Resume(id) => Some(id.as_str().to_owned()),
            crate::harness::SessionStart::Fresh { .. } => None,
        };
        self.append(&Event::Attempt {
            run_id: run_id.as_str().to_owned(),
            predecessor: predecessor.map(|p| p.as_str().to_owned()),
            start: match start {
                crate::harness::SessionStart::Resume(_) => "resume".into(),
                crate::harness::SessionStart::Fresh { .. } => "fresh".into(),
            },
            session: session.clone(),
        })?;
        lock(&self.0.attempts).push(Attempt {
            run_id: run_id.clone(),
            requested_session: session,
            reservation,
            outcome: State::NotAttempted,
            audit: State::NotAttempted,
            sidecar: State::NotAttempted,
            handoff: State::NotAttempted,
            payload: None,
            result: None,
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
                    harness: result.harness,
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
                eprintln!(
                    "warning: launch {}: could not record an outcome: {e}",
                    self.0.id
                );
                State::Failed
            }
        };
        self.with_attempt(&run_id, |a| a.outcome = state);
    }

    /// Mark one write as under way, before it starts.
    pub fn begin(&self, run_id: Option<&RunId>, obligation: Obligation) {
        if let Some(run_id) = run_id {
            self.with_attempt(run_id.as_str(), |a| {
                *slot(a, obligation) = State::InProgress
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
            a.payload = Some(handoff::Handoff {
                schema: handoff.schema,
                requested: handoff.requested.clone(),
                interrupted: handoff.interrupted,
                final_session: handoff.final_session.clone(),
                sidecar_written: handoff.sidecar_written,
            });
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

    /// Publish the seal. A launch that never served a broker had nothing to
    /// settle; one whose broker never shut down cannot say.
    pub fn seal(&self, exit_code: i32) {
        let settled = match *lock(&self.0.settled) {
            Settlement::NoBroker => true,
            Settlement::Serving => false,
            Settlement::Shutdown(settled) => settled,
        };
        let seal = Seal {
            schema: SCHEMA,
            exit_code,
            settled,
            ended_epoch: crate::harness::now_epoch_secs(),
        };
        let result = ids_dir(&self.0.data)
            .ok_or_else(|| std::io::Error::other("no data directory"))
            .and_then(|dir| {
                let bytes = serde_json::to_vec(&seal).map_err(std::io::Error::other)?;
                publish_new(&dir.join(format!("{}.end", self.0.id.as_str())), &bytes)
            });
        if let Err(e) = result {
            // Fallible on purpose: this runs from a drop during a panic, where
            // a second panic on a closed stderr would abort.
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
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
    /// An attempt whose handoff is owed is fenced before anything is
    /// published (`crate::broker::fence`), and its reservation is leaked, so
    /// its markers stay until the crash path reclaims them on positive
    /// evidence. Nothing here releases a session for another turn.
    pub fn reconcile_panic(&self, why: &str, record: &Recorder<'_>) {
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
        let harness = a.result.as_ref().map(|r| r.harness);
        // The outcome first: what the launch knows of this attempt.
        if a.outcome == State::NotAttempted {
            let mut row = crate::sessions::SessionRow::blank();
            row.run_id = Some(run.as_str().to_owned());
            row.session_id = session.clone().unwrap_or_default();
            row.harness = harness.map(|h| h.as_str().to_owned()).unwrap_or_default();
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
                    harness,
                    row: a.result.as_ref().map(|r| &r.row),
                    why,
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
                    let matches = a.payload.as_ref().is_some_and(|p| {
                        p.final_session == found.final_session
                            && p.interrupted == found.interrupted
                            && p.sidecar_written == found.sidecar_written
                    });
                    if !matches {
                        eprintln!(
                            "warning: run {run}: a handoff was published that this launch did not compute"
                        );
                    }
                    a.handoff = State::Done;
                    self.disposition(&run, Obligation::Handoff, State::Done);
                }
                Ok(None) => a.handoff = State::NotAttempted,
                Err(e) => {
                    eprintln!("warning: run {run}: could not read its handoff: {e}");
                    a.handoff = State::Unknown;
                    self.disposition(&run, Obligation::Handoff, State::Unknown);
                }
            }
        }
        if a.handoff != State::NotAttempted {
            return;
        }
        // Owed. Fence every session the attempt touched, before anything
        // wakes a waiter: release needs positive evidence, not this.
        let mut sessions: Vec<String> = a
            .reservation
            .as_ref()
            .map(|r| r.sessions())
            .unwrap_or_default();
        for s in a
            .requested_session
            .iter()
            .chain(a.result.as_ref().and_then(|r| r.session_id.as_ref()))
        {
            if !sessions.contains(s) {
                sessions.push(s.clone());
            }
        }
        // Every session is tried, whatever an earlier one did.
        let fenced = sessions.iter().fold(true, |all, s| {
            let Ok(id) = crate::harness::SessionId::parse(s) else {
                return all;
            };
            all & match crate::broker::fence::raise(
                &self.0.data,
                &id,
                &run,
                crate::broker::fence::Reason::Panic,
            ) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("warning: session {s}: could not fence it after a panic: {e}");
                    false
                }
            }
        });
        // The markers stay: the reservation is never completed or dropped by
        // this process.
        if let Some(reservation) = a.reservation.take() {
            std::mem::forget(reservation);
        }
        if !fenced {
            // No gate, so no receipt either: waiters keep waiting on the
            // markers, which outlive this process only as long as its keeper.
            a.handoff = State::Failed;
            self.disposition(&run, Obligation::Handoff, State::Failed);
            return;
        }
        let (receipt, state) = match a.payload.take() {
            Some(payload) => (payload, State::Done),
            None => (
                handoff::Handoff {
                    schema: handoff::PROTOCOL,
                    requested: run.clone(),
                    interrupted: false,
                    final_session: None,
                    sidecar_written: false,
                },
                State::FailureReceipt,
            ),
        };
        let state = match handoff::publish(&self.0.data, &receipt) {
            Ok(()) => state,
            Err(e) => {
                eprintln!("warning: run {run}: could not publish its handoff: {e}");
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
    /// Known once the attempt returned; the caller supplies the launch's
    /// otherwise.
    pub harness: Option<crate::harness::Harness>,
    /// The attempt's own row, when it returned before the panic: written as
    /// it is, since the attempt itself ended normally.
    pub row: Option<&'a crate::sessions::SessionRow>,
    pub why: &'a str,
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
    /// Files this query could not read; any entry makes `complete` false.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<String>,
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
    /// The session the attempt asked for (a resume), or ran in.
    pub session: Option<String>,
    pub harness: Option<String>,
    pub kind: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub served_model: Option<String>,
    pub cost_usd: Option<f64>,
    pub digest: Option<crate::harness::DigestSummary>,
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
    Ok(view(data, receipt, 0))
}

/// Nesting is bounded by the broker's depth limit; this only guards the
/// reader against a damaged store that loops.
const MAX_DEPTH: usize = 32;

fn view(data: &DataDir, receipt: Receipt, depth: usize) -> LaunchView {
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
    let mut events = Vec::new();
    let mut found_journal = false;
    for family in [LogFamily::Public, LogFamily::Private] {
        let Some(path) = journal_path(data, family, &id) else {
            continue;
        };
        match crate::fsutil::read_jsonl(&path) {
            Ok(bytes) => {
                found_journal = true;
                for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                    match serde_json::from_slice::<Event>(line) {
                        Ok(event) => events.push(event),
                        Err(e) => unreadable.push(format!("{}: {e}", path.display())),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => unreadable.push(format!("{}: {e}", path.display())),
        }
    }
    let _ = found_journal;
    let owner = match receipt.owner.presence() {
        crate::process::Presence::Alive => Liveness::Alive,
        crate::process::Presence::Gone => Liveness::Gone,
        crate::process::Presence::Unknown => Liveness::Unknown,
    };
    let mut project = None;
    let mut session = None;
    let mut interrupted: Vec<InterruptView> = Vec::new();
    let mut attempts: Vec<AttemptView> = Vec::new();
    for event in events {
        match event {
            Event::Resolved {
                project: p,
                session: s,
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
            Event::Attempt {
                run_id,
                predecessor,
                start,
                session: s,
            } => attempts.push(AttemptView {
                run_id,
                predecessor,
                start,
                session: s,
                harness: None,
                kind: None,
                model: None,
                effort: None,
                served_model: None,
                cost_usd: None,
                digest: None,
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
                    a.kind = (!panicked).then(|| row.kind.to_string());
                    a.model = row.model.clone();
                    a.effort = row.effort.clone();
                    a.served_model = row.served_model.clone();
                    a.cost_usd = row.cost_usd;
                    a.digest = row.digest.clone();
                    a.error = row.error.clone();
                    a.panicked = panicked;
                    a.recorded = true;
                    if !panicked && !row.session_id.is_empty() {
                        a.transcript = crate::harness::session_artifacts(&row, &[&*row]).view();
                    }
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
    // Every attempt must have its outcome: one whose line was never written
    // ended unseen, whatever the session log says.
    let mut complete = end.as_ref().is_some_and(|e| e.settled)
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
                    children.push(view(data, r, depth + 1));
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
        end,
        complete,
        owner,
        project,
        session,
        interrupted,
        attempts,
        unreadable,
    }
}

/// The tree as text, indented by depth.
pub fn print(view: &LaunchView) {
    print_at(view, 0);
}

fn print_at(view: &LaunchView, depth: usize) {
    let pad = "  ".repeat(depth);
    let state = match (&view.end, view.complete) {
        (Some(_), true) => "complete".to_string(),
        (Some(end), false) if !end.settled => "ended, subtree not confirmed settled".into(),
        (Some(_), false) => "ended, subtree open".into(),
        (None, _) => match view.owner {
            Liveness::Alive => "running".into(),
            Liveness::Gone => "owner gone without recording its end".into(),
            Liveness::Unknown => "open, owner state unknown".into(),
        },
    };
    let verb = match view.verb {
        Verb::Run => "run",
        Verb::Message => "message",
    };
    println!("{pad}launch: {} ({verb}, {state})", view.launch);
    if let Some(end) = &view.end {
        println!("{pad}  exit: {}", end.exit_code);
    }
    if let Some(project) = &view.project {
        println!("{pad}  project: {project}");
    }
    if let Some(parent) = &view.parent_run {
        println!("{pad}  parent run: {parent}");
    }
    for i in &view.interrupted {
        let effect = match i.effective {
            Some(true) => "interrupted",
            Some(false) => "had already finished",
            None => "outcome not recorded",
        };
        println!(
            "{pad}  interrupted run {} of session {} ({effect})",
            i.run_id, i.session
        );
    }
    for a in &view.attempts {
        let session = a.session.as_deref().unwrap_or("(none)");
        let harness = a.harness.as_deref().unwrap_or("?");
        let kind = a.kind.as_deref().unwrap_or(&a.start);
        println!(
            "{pad}  run: {} {harness} {kind} session {session}",
            a.run_id
        );
        if a.panicked {
            println!("{pad}    the launch panicked before this attempt ended");
        } else if !a.recorded {
            println!("{pad}    no outcome recorded");
        }
        if let Some(model) = &a.model {
            println!("{pad}    model: {model}");
        }
        if let Some(served) = &a.served_model {
            println!("{pad}    served model: {served}");
        }
        if let Some(d) = &a.digest {
            println!(
                "{pad}    usage: input={} cached={} output={} reasoning={}",
                d.input_tokens, d.cached_input_tokens, d.output_tokens, d.reasoning_output_tokens
            );
        }
        if let Some(e) = &a.error {
            println!("{pad}    error: {e}");
        }
        if let Some(t) = &a.transcript
            && let Some(path) = &t.path
        {
            println!("{pad}    transcript (whole session): {path}");
        }
        for child in &a.children {
            print_at(child, depth + 2);
        }
    }
    for u in &view.unreadable {
        println!("{pad}  unreadable: {u}");
    }
}

#[cfg(test)]
#[path = "launches_tests.rs"]
mod tests;
