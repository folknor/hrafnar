//! What a harness invocation returns. `HarnessResult` carries the turn (or
//! the launch error), the session id, the `Digest` and the permissions, model
//! and effort the run actually launched with. `Digest` holds the facts common
//! to every harness (process exit, turns, usage, incident path) plus optional
//! `HarnessForensics`; `DigestSummary` is its flat, serializable projection,
//! persisted into the audit and session rows so failures stay greppable.

pub use super::codex::forensics::CodexForensics;
use anyhow::Result;

/// Token accounting for a run, in codex's convention: `total_input` counts
/// every input token, the cached ones included, and `cached_input` is the
/// cached part of it. Harnesses that report cache reads (and cache writes)
/// separately go through `from_parts`, the one place that convention is
/// rebuilt, so no mapper can double-count or drop a part.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Usage {
    pub total_input: u64,
    pub cached_input: u64,
    pub output: u64,
    pub reasoning_output: u64,
}

impl Usage {
    /// Build from separately reported parts: input that hit no cache, input
    /// written to the cache, and input read from it. A harness that reports
    /// no cache writes passes zero.
    pub fn from_parts(
        uncached_input: u64,
        cache_creation: u64,
        cache_read: u64,
        output: u64,
        reasoning_output: u64,
    ) -> Option<Self> {
        Some(Self {
            total_input: uncached_input
                .checked_add(cache_creation)?
                .checked_add(cache_read)?,
            cached_input: cache_read,
            output,
            reasoning_output,
        })
    }

    /// A sum is known only if every counter fits.
    pub fn checked_add(&self, other: &Self) -> Option<Self> {
        Some(Self {
            total_input: self.total_input.checked_add(other.total_input)?,
            cached_input: self.cached_input.checked_add(other.cached_input)?,
            output: self.output.checked_add(other.output)?,
            reasoning_output: self.reasoning_output.checked_add(other.reasoning_output)?,
        })
    }
}

/// The forensic record of a run: process status, counts, and what codex left
/// on disk. How the run ended is not here; that is the `Outcome` on the
/// run's `Turn`, which every decision reads. Codex always builds one; grok and
/// claude only when the process status is worth keeping.
#[derive(Default)]
pub struct Digest {
    /// How the harness process ended.
    pub exit: crate::process::Exit,
    /// The harness's own count, in its own unit: codex counts the
    /// `turn.completed` events seen in its captured stdout, claude, maki and
    /// grok report `num_turns` (API round trips), agy counts the `result`
    /// events credited to the invocation (one per process that finished
    /// one). Not comparable across harnesses, and not normalised: no
    /// harness reports the other's unit. `None` when the count is unknown:
    /// claude or maki printed no `result`, or one without a readable
    /// `num_turns`, or their stream was not read whole; a grok process of the
    /// run printed no readable `num_turns`, or a wake-up failed. Known
    /// independently of `usage`.
    pub turns: Option<u32>,
    /// The token usage the harness reported, exact or `None`: never a
    /// partial sum passed off as the whole, and never zeros standing in for
    /// a figure nobody reported. For most harnesses that is the invocation's
    /// own; for codex it is what `codex exec` emitted on its
    /// `turn.completed` events, added up, normally the session's running total
    /// with earlier invocations included
    /// (`Harness::digest_usage_is_session_total`, `codex::rollout::ExecUsage`).
    /// `None` when it could not be established: claude or maki saw a
    /// `result` without readable usage, or did not read every result; codex
    /// exec's stdout was not read whole (a line skipped or unparseable, or
    /// exec saying it lost an event), codex did not exit 0, it completed no
    /// turn, a completion's counters were missing or unreadable, or turn work
    /// followed the last one; a grok process of the run
    /// printed no readable usage, or a wake-up failed; agy had a process
    /// whose own spend it cannot state, such as a resumed turn cut short.
    /// `Default` is unknown, so a digest built without
    /// counts never claims zero spend. A counter sum that overflows also
    /// makes usage unknown.
    pub usage: Option<Usage>,
    /// Directory of the forensic bundle written for a suspicious run (stderr,
    /// raw stream, transcript tail, argv, codex version). `None` on clean runs.
    pub incident_path: Option<std::path::PathBuf>,
    /// Tool calls the harness's permission gate refused during the run.
    /// Evidence beside the outcome: a run with denials that answered is still
    /// an answer. The one exception is agy, which ends the turn at a denial:
    /// its adapter makes a cut turn a stated failure, and continues past it
    /// (`Denials::continued`) so a later turn can answer.
    pub denials: Denials,
    /// Set only for a process that spawned but established no turn: whether
    /// that is confirmed or could not be told. `None` for every turn.
    pub no_turn: Option<NoTurn>,
    /// The process's stderr, bounded to its head and tail and without the
    /// child's credentials (`Spawned::excerpt`): for such a process
    /// (`Spawned::stderr`), and for a turn that died with nothing else saying
    /// why (`death_stderr`), where it is the only account of the death.
    /// `None` for every other turn.
    pub stderr: Option<String>,

    pub harness: Option<HarnessForensics>,
}

/// A process that spawned and established no turn. The third state of turn
/// establishment, a turn, is the adapter's `Ok`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoTurn {
    /// Nothing the process printed could have been a turn: its stream was
    /// read whole and showed none. Its turn count is a known zero.
    Confirmed,
    /// No turn was seen, but the evidence was not whole (a line skipped or
    /// unreadable, a stream not read to its end, output that could have
    /// belonged to a turn), so one may have begun. Its turn count is unknown.
    Unknown,
}

/// Why an adapter established no turn: the error the row records as
/// `error`, and the evidence of the process when one was spawned. Built
/// explicitly at every site, never converted from a bare error, so a path
/// past the spawn cannot drop its process's evidence by accident.
pub(super) struct NotEstablished {
    pub error: anyhow::Error,
    /// `None` when nothing was spawned: a refused selection, a spawn or
    /// launch failure. Boxed: the evidence is large beside the error, and
    /// it rides every adapter's `Result`.
    pub process: Option<Box<Spawned>>,
    /// The adapter asked its keeper to start the harness: the environment
    /// it built was handed over, so the record lists its credential inputs
    /// (`credentials::AuthInputs::Supplied`) even when the launch then
    /// failed. False for a refusal before that, `AuthInputs::NotSpawned`.
    pub spawn_requested: bool,
}

/// The process evidence of a run that spawned and established no turn.
pub(super) struct Spawned {
    pub exit: crate::process::Exit,
    pub no_turn: NoTurn,
    /// The process's stderr excerpt (`Spawned::excerpt`), `None` when it
    /// printed nothing there.
    pub stderr: Option<String>,
    pub leftovers: crate::contained::Leftovers,
    /// The harness's own refusal before any turn (a missing login), already
    /// redacted. `invoke` copies it to `HarnessResult::blocked`.
    pub blocked: Option<super::Blocked>,
}

impl NotEstablished {
    /// Nothing was spawned, or the spawn or its launch failed. A failed
    /// launch's own teardown verdict reaches the record through the ledger
    /// (`HarnessRuntime::evidence`), not through here.
    pub fn before_spawn(error: anyhow::Error) -> Self {
        Self {
            error,
            process: None,
            spawn_requested: false,
        }
    }

    /// The keeper was told to start the harness (`Run::launch`) and that
    /// failed: nothing came back to keep, but the environment was supplied.
    /// A failure before (`Run::spawn`: a refused claim, a stop, a bad
    /// argument) is `before_spawn`, since a keeper forks nothing until told.
    pub fn launch_failed(error: anyhow::Error) -> Self {
        Self {
            spawn_requested: true,
            ..Self::before_spawn(error)
        }
    }

    pub fn spawned(error: anyhow::Error, process: Spawned) -> Self {
        Self {
            error,
            process: Some(Box::new(process)),
            spawn_requested: true,
        }
    }
}

impl Spawned {
    /// How many characters of a process's stderr are kept, the elision mark
    /// included.
    pub const STDERR_MAX: usize = 2000;
    /// Stands between the kept head and tail of a longer stderr.
    const ELIDED: &str = "\n...\n";

    /// `stderr` without the child's credentials, bounded to `STDERR_MAX`
    /// characters: whole when it fits, else its head and its tail around
    /// `ELIDED`, since a long run's warnings come first and the crash trace
    /// that ended it last. `None` when it holds nothing but whitespace.
    /// Redacted before it is cut: a value cut through could not be found
    /// after.
    pub fn excerpt(stderr: &str, redactor: &super::claude_token::Redactor) -> Option<String> {
        let trimmed = stderr.trim();
        if trimmed.is_empty() {
            return None;
        }
        let redacted = redactor.redact_cut(trimmed);
        let redacted = redacted.trim();
        let chars = redacted.chars().count();
        if chars <= Self::STDERR_MAX {
            return Some(redacted.to_owned());
        }
        let keep = Self::STDERR_MAX - Self::ELIDED.len();
        let head: String = redacted.chars().take(keep / 2).collect();
        let tail: String = redacted.chars().skip(chars - (keep - keep / 2)).collect();
        Some(format!(
            "{}{}{}",
            head.trim_end(),
            Self::ELIDED,
            tail.trim_start()
        ))
    }

    /// The digest of the process: usage unreported, and turns a known zero
    /// only when no turn is confirmed.
    pub fn digest(&self) -> Digest {
        Digest {
            turns: (self.no_turn == NoTurn::Confirmed).then_some(0),
            no_turn: Some(self.no_turn),
            stderr: self.stderr.clone(),
            ..status_digest(self.exit)
        }
    }
}

/// The stderr excerpt of a turn that died with nothing else saying why, the
/// one rule every adapter keeps a turn's stderr by: no answer, no stated or
/// diagnosed reason, no stop, no refusal, and not ended by an operator
/// interrupt or a stop of `hrafnar` itself. A watchdog's kill does not
/// explain: it saw only silence. stderr is then the only account of the
/// death, kept here and never in the turn's text or reasons. Anything else
/// already explains the turn; an interrupted harness's own complaint would
/// only restate the interrupt. A clean exit is no explanation either: a
/// harness that exits 0 with no answer and nothing stated is as unexplained
/// as a crash.
pub(super) fn death_stderr(
    outcome: &super::Outcome,
    blocked: Option<&super::Blocked>,
    stderr: &str,
    redactor: &super::claude_token::Redactor,
) -> Option<String> {
    let explained_end = !matches!(
        outcome.termination(),
        None | Some(super::Termination::Watchdog(_))
    );
    let died = !outcome.has_answer()
        && outcome.stated.is_none()
        && outcome.unverified.is_none()
        && outcome.stopped.is_none()
        && blocked.is_none()
        && !explained_end;
    died.then(|| Spawned::excerpt(stderr, redactor)).flatten()
}

/// Refused tool calls, bounded: the total count, and a short description of
/// the first few (`Denials::SHOWN`, each at most `Denials::DESCRIPTION_MAX`
/// characters), so a run that hammers a closed gate cannot grow the digest without
/// bound.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Denials {
    pub count: u32,
    pub shown: Vec<String>,
    /// How many times hrafnar continued the session past a turn the harness
    /// cut short on a denial (agy only), so the run's answer, if any, came
    /// from a later turn the denial did not end.
    pub continued: u32,
}

impl Denials {
    pub const SHOWN: usize = 5;
    pub const DESCRIPTION_MAX: usize = 200;

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Count one refused call, keeping its description while there is room.
    pub fn push(&mut self, description: &str) {
        self.count += 1;
        if self.shown.len() < Self::SHOWN {
            self.shown
                .push(super::truncate(description.trim(), Self::DESCRIPTION_MAX));
        }
    }

    /// Add a later turn's denials to this run's, keeping the bound.
    pub fn absorb(&mut self, other: Denials) {
        self.count += other.count;
        let room = Self::SHOWN.saturating_sub(self.shown.len());
        self.shown.extend(other.shown.into_iter().take(room));
        self.continued += other.continued;
    }

    /// The digest line, `None` when nothing was refused.
    pub fn line(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let noun = if self.count == 1 { "call" } else { "calls" };
        let mut line = format!(
            "permission denied: {} tool {noun}: {}",
            self.count,
            self.shown.join("; ")
        );
        let hidden = (self.count as usize).saturating_sub(self.shown.len());
        if hidden > 0 {
            line.push_str(&format!(" (+{hidden} more)"));
        }
        if self.continued > 0 {
            let times = if self.continued == 1 { "time" } else { "times" };
            line.push_str(&format!(
                "; hrafnar continued the session past them {} {times}",
                self.continued
            ));
        }
        Some(line)
    }
}

/// Harness evidence is optional; harnesses without extra artifacts have no block.
/// This enum is internal. The documented flat DigestSummary remains the wire
/// projection so historical sidecar and audit rows never require a tagged block.
pub enum HarnessForensics {
    Codex(CodexForensics),
}

impl Digest {
    pub fn codex(&self) -> Option<&CodexForensics> {
        match self.harness.as_ref()? {
            HarnessForensics::Codex(evidence) => Some(evidence),
        }
    }
}

/// Flat, serializable projection of a `Digest` for the sidecar and audit logs.
/// Flattened (no nested transcript) so failures are greppable after the fact,
/// e.g. `jq 'select(.digest.captured==false)'`. Without this, a codex run that
/// exits non-zero mid-shutdown is filed as a clean short `response` and the exit
/// status is lost. Absent for harnesses without a machine-readable stream.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct DigestSummary {
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    pub captured: bool,
    #[serde(default)]
    pub recovered_from_transcript: bool,
    /// `null` when the count is unknown (`Digest::turns`). Read it through
    /// `turns_known`, which also reads the rows that wrote unknown as `0`.
    pub turns: Option<u32>,
    /// From the rollout transcript (codex): the turn reached `task_complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_complete: Option<bool>,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    /// The token counts above could not be established, so their zeros mean
    /// unknown; `turns` says for itself whether it is known:
    /// `jq 'select(.digest.usage_unreported)'`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub usage_unreported: bool,
    /// Forensic-bundle directory for a suspicious run (see `incident.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incident_path: Option<String>,
    /// Why `hrafnar` killed codex, when it did. Persisted so the hang class is
    /// greppable after the fact:
    /// `jq 'select(.digest.terminated_by_hrafnar != null)'`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminated_by_hrafnar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rollout_event: Option<String>,
    /// The last retry notice codex printed (`Reconnecting... N/M (...)`), with
    /// how long before the run ended it arrived. Never a turn error:
    /// `jq 'select(.digest.retry_notice != null)'`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_notice: Option<String>,
    /// The watchdog stopped codex without ever reading its rollout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rollout_unobserved: bool,
    /// Codex's own stated reason for the turn ending (stream `error` /
    /// `turn.failed`). Persisted so refusals are greppable and never confused
    /// with the hang class: `jq 'select(.digest.turn_error != null)'`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_error: Option<String>,
    /// Why the turn ended without an answer, as a `StopKind` token
    /// (`turn_limit`, `output_limit`, `context_limit`, `cancelled`, `other`):
    /// `jq 'select(.digest.stopped == "turn_limit")'`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// The harness's own word for that stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_raw: Option<String>,
    /// hrafnar could not verify the run, even if it captured an answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hrafnar_error: Option<String>,
    /// Ended by `hrafnar interrupt`: `jq 'select(.digest.interrupted)'`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    /// Tool calls the permission gate refused (claude, maki and agy):
    /// `jq 'select(.digest.permission_denials > 0)'`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub permission_denials: u32,
    /// The first few refused calls, described (`Denials`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied: Vec<String>,
    /// Times hrafnar continued an agy session past a turn cut short on a
    /// denial (`Denials::continued`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub denial_continuations: u32,
    /// The process spawned and established no turn (`NoTurn`): `confirmed`
    /// or `unknown`. Absent for every turn and on rows written before it
    /// was recorded: `jq 'select(.digest.no_turn)'`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_turn: Option<NoTurn>,
    /// The stderr excerpt of such a process, or of a turn that died with
    /// nothing else saying why (`Digest::stderr`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Digest {
    /// The flat persisted form: these forensics plus the outcome's facts,
    /// under the field names the logs have always used.
    pub fn summary(&self, outcome: &super::Outcome) -> DigestSummary {
        use super::outcome::{Answer, EndedBy};
        // The persisted row keeps its flat shape: unknown usage is zeros
        // beside `usage_unreported`.
        let usage = self.usage.clone().unwrap_or_default();
        DigestSummary {
            exit_code: self.exit.code(),
            signal: self.exit.signal_name(),
            captured: outcome.answer == Answer::Captured,
            recovered_from_transcript: outcome.answer == Answer::Recovered,
            turns: self.turns,
            task_complete: self
                .codex()
                .and_then(|c| c.transcript.as_ref())
                .map(|t| t.task_complete),
            input_tokens: usage.total_input,
            cached_input_tokens: usage.cached_input,
            output_tokens: usage.output,
            reasoning_output_tokens: usage.reasoning_output,
            usage_unreported: self.usage.is_none(),
            incident_path: self
                .incident_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            terminated_by_hrafnar: outcome.termination().map(ToString::to_string),
            quiet_secs: self.codex().and_then(|c| c.quiet_secs),
            last_rollout_event: self
                .codex()
                .and_then(|c| c.last_rollout_event.as_ref())
                .map(ToString::to_string),
            retry_notice: self.codex().and_then(|c| c.retry_notice.clone()),
            rollout_unobserved: self.codex().is_some_and(|c| c.rollout_unobserved),
            turn_error: outcome.stated.clone(),
            stopped: outcome.stopped.as_ref().map(|s| s.kind.token().to_owned()),
            stopped_raw: outcome.stopped.as_ref().map(|s| s.raw.clone()),
            hrafnar_error: outcome.unverified.clone(),
            interrupted: matches!(outcome.ended_by, EndedBy::Interrupted(_)),
            permission_denials: self.denials.count,
            denied: self.denials.shown.clone(),
            denial_continuations: self.denials.continued,
            no_turn: self.no_turn,
            stderr: self.stderr.clone(),
        }
    }

    /// The facts the outcome lines are read against.
    pub fn status_facts(&self) -> super::outcome::StatusFacts<'_> {
        super::outcome::StatusFacts {
            exit_code: self.exit.code(),
            signaled: self.exit.is_signal(),
            quiet_secs: self.codex().and_then(|c| c.quiet_secs),
            last_event: self
                .codex()
                .and_then(|c| c.last_rollout_event.as_ref())
                .map(|event| event as &dyn std::fmt::Display),
            retry_notice: self.codex().and_then(|c| c.retry_notice.as_deref()),
            rollout_unobserved: self.codex().is_some_and(|c| c.rollout_unobserved),
            task_complete: self
                .codex()
                .and_then(|c| c.transcript.as_ref())
                .map(|t| t.task_complete),
            blocked: None,
            no_turn: self.no_turn,
        }
    }
}

impl DigestSummary {
    /// The turn count, `None` when unknown. Rows from before `turns` could
    /// be `null` wrote an unknown claude or maki count as `0` beside
    /// `usage_unreported`, so that pair on those harnesses reads as unknown.
    /// A current row writes that pair only when every result said
    /// `num_turns: 0` and usage was not whole, which claude does not print,
    /// or for a process confirmed to have established no turn, which says
    /// so in `no_turn` (no legacy row does).
    pub fn turns_known(&self, harness: Option<super::Harness>) -> Option<u32> {
        let legacy_unknown = self.no_turn != Some(NoTurn::Confirmed)
            && self.usage_unreported
            && self.turns == Some(0)
            && matches!(harness, Some(super::Harness::Claude | super::Harness::Maki));
        self.turns.filter(|_| !legacy_unknown)
    }

    pub fn denials(&self) -> Denials {
        Denials {
            count: self.permission_denials,
            shown: self.denied.clone(),
            continued: self.denial_continuations,
        }
    }

    pub fn status_facts(&self) -> super::outcome::StatusFacts<'_> {
        super::outcome::StatusFacts {
            exit_code: self.exit_code,
            // A row's recorded signal text, whatever it says, is observed
            // status: rows are evidence, never re-decoded into a live Exit.
            signaled: self.signal.is_some(),
            quiet_secs: self.quiet_secs,
            last_event: self
                .last_rollout_event
                .as_ref()
                .map(|event| event as &dyn std::fmt::Display),
            retry_notice: self.retry_notice.as_deref(),
            rollout_unobserved: self.rollout_unobserved,
            task_complete: self.task_complete,
            // The verdict is on the row, not in its digest.
            blocked: None,
            no_turn: self.no_turn,
        }
    }
}

pub struct HarnessResult {
    /// What the invocation was sent, as its launch admitted it.
    pub sent: super::Sent,
    /// `claude_token::CREDENTIAL_TOKEN_COMMAND` when this run's session is a
    /// token-command session (`RunSettings::credential_policy`). The fact only.
    pub credential: Option<&'static str>,
    /// Claude: the tracked credential variables hrafnar supplied to this
    /// invocation's child, by name and origin (`credentials::AuthInputs`).
    pub auth_inputs: super::credentials::AuthInputs,
    /// Claude: the prompt cache TTL hrafnar set for the run.
    pub prompt_cache_ttl: Option<super::PromptCacheTtl>,
    /// Claude and codex: the context window hrafnar set for the run.
    pub context_window: Option<super::ContextWindow>,
    /// Claude: the resolved instruction files hrafnar gave the run.
    pub claudemd: Option<Vec<String>>,
    /// The check the run's harness was admitted on (`Admission`). `None`
    /// only for a result nobody's harness made, such as a panicked launch's.
    pub harness_version: Option<super::VersionCheck>,
    pub run_id: Option<crate::sessions::handoff::RunId>,
    /// Holds namespace ownership through recovery, durable recording and IPC.
    pub(crate) _reservation: Option<std::sync::Arc<crate::inflight::Reservation>>,
    pub harness: super::Harness,
    /// The turn the run established, or why none was: a spawn failure, an
    /// unknown model, a harness that ended before it showed the session
    /// began. Launch metadata below exists either way.
    pub output: Result<super::Turn>,
    /// Session ID associated with this invocation, when one is known to the
    /// caller. Fresh runs capture the newly-created session; resumes retain
    /// the ID they were given.
    pub session_id: Option<String>,
    /// The provider refused this invocation, by the harness's own
    /// classification, whether or not it established a turn: the one place
    /// launch policy, recording and rendering read the verdict from.
    pub blocked: Option<super::Blocked>,
    /// The harness's own storage the run used, resolved at launch: the codex
    /// home (rollout lookup and resumes) or the claude config directory
    /// (transcript lookup). Persisted under the harness's own row field, so
    /// session forensics find the session even when a profile moved it.
    /// Native, so the row records it exactly (`recorded_path`).
    pub harness_home: Option<std::path::PathBuf>,
    /// The bytes of the session transcript this attempt appended, sealed when
    /// it ended (`span`): codex and claude, when the interval could be
    /// established.
    pub transcript_span: Option<super::TranscriptSpan>,
    /// Forensics: always for codex, for grok and claude only when the process
    /// status is worth keeping, and for a process that spawned but
    /// established no turn (`Spawned::digest`), whatever the harness.
    pub digest: Option<Digest>,
    /// UNIX seconds when this run actually finished. Stamped here rather than at
    /// sidecar-record time so the row's time reflects completion, not the
    /// (possibly much later) moment results are collected in launch order. The
    /// cold-cache clock reads the turn's model evidence instead
    /// (`Turn::model_evidence`).
    pub completed_epoch: u64,
    /// UNIX seconds when this invocation was admitted to its launch
    /// (`launches::Launch::attempt`), the value its journal line holds.
    /// `None` for one refused before admission.
    pub started_epoch: Option<u64>,
    /// The harness-specific permission decision for this invocation. Failed
    /// setup retains the request; successful setup carries its prepared selector. The sidecar normalizes known levels and saves
    /// this native selector separately for exact resume. Recorded because the
    /// guarantee a profile advertises is worth nothing if the permissions a run *received* are only
    /// visible in the launching terminal: `jq 'select(.sandbox=="read-only")'`
    /// has to be able to answer "which runs could not write?" after the fact.
    pub permissions: Option<super::Permissions>,
    /// Effective writable roots for this run beyond the harness's defaults
    /// (`src/writable_roots/`). Empty for every run that widened nothing,
    /// which is every read-only run.
    pub writable_roots: Vec<String>,
    /// The model and reasoning effort this run launched with, recorded for the
    /// same reason `permissions` is: they are properties of the *run*, and a
    /// `hrafnar message` that cannot see them silently falls back to whatever
    /// the harness defaults to. `None` means "we passed nothing and the
    /// harness chose", which since `--ignore-user-config` means codex's
    /// built-in default rather than the operator's configured one.
    ///
    /// ModelSpec supplies the same selection to argv and these projections,
    /// including Codex raw selector precedence. These are launch selections,
    /// never a claim about which model the harness actually served.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// What the harness reports actually served the run. Record-only.
    pub served: Served,
    /// The folder grok was asked to trust permanently (`--trust`) for this run,
    /// when it had no trust decision yet. Recorded because the grant outlives
    /// the run and widens every later grok session there (the repo's `.grok`
    /// MCP/LSP config runs without a prompt): a change to the operator's
    /// config that must be findable after the terminal is gone.
    pub grok_trust: Option<String>,
    /// What the run's processes left behind (see `contained`). Recorded in
    /// the audit and sidecar rows; never printed from here, since the closing
    /// report reads its command's Lifecycle ledger instead.
    pub leftovers: crate::contained::Leftovers,
}

impl HarnessResult {
    /// The persisted summary of this invocation, absent only for a clean
    /// answer with nothing to record and for a run that spawned nothing. A
    /// process that established no turn is summarised from its own digest:
    /// no answer, nothing the harness stated (the pre-turn error is the
    /// row's `error`, never its `turn_error`), and hrafnar's stop as the
    /// termination when a stop is why it ended. A stop kills a run that has
    /// no turn to interrupt, so it is never recorded as interrupted, as its
    /// handoff is not.
    pub fn summary(&self) -> Option<DigestSummary> {
        match &self.output {
            Ok(turn) => turn.summary(self.digest.as_ref()),
            Err(error) => {
                let digest = self.digest.as_ref()?;
                let outcome = match error.downcast_ref::<crate::supervisor::Stopped>() {
                    Some(stopped) => super::Outcome::no_answer().ended(
                        false,
                        false,
                        Some(super::outcome::Termination::Stop(stopped.cause())),
                    ),
                    None => super::Outcome::no_answer(),
                };
                Some(digest.summary(&outcome))
            }
        }
    }
}

/// What a harness reports, after the fact, about what served a run, as
/// opposed to `HarnessResult::model`, which is what we asked for.
///
/// The two are different names, not two spellings of one: grok's `-m grok-4.7`
/// is served as `grok-4.7-build`, and `-m grok-4.7-build` is refused as an
/// unknown model id. So this is recorded but **never** inherited by a
/// `hrafnar message`: feeding it back to `-m` would fail the launch. Grok and
/// claude report it, from their result objects; empty for codex. It and
/// `cost_usd` are record-only: the row stores them and nothing reads them back.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct Served {
    /// Every model that served a call in the run (one in practice; a subagent
    /// on another model would add a second). A set, so order and duplicates
    /// are settled by construction; joined only when recorded (`model_label`).
    models: std::collections::BTreeSet<String>,
    /// For claude, the ledger's reported cost (`UsageLedger::cost_usd`),
    /// never `total_cost_usd`: a resumed claude restores the session's
    /// earlier spend into that, so it is not this invocation's.
    pub cost_usd: Option<f64>,
    /// Claude and codex: what this invocation spent, per model.
    pub ledger: Option<UsageLedger>,
    /// Claude: the version it stated in its `init` event. What ran, beside
    /// `HarnessResult::harness_version`, which is what was checked; the two
    /// are never merged.
    pub reported_version: Option<String>,
}

/// What one invocation spent, per model that incurred it. Claude: summed from
/// each `result` event's `model_usage_since_last_result`, claude's count of
/// this process's usage since its previous result, subagents and auxiliary
/// calls included, restored `--resume` spend excluded; distinct in scope from
/// the digest's usage, which is the main loop's (`result.usage`). Codex:
/// summed from the per-response usage records in the invocation's own span
/// of the rollout (`codex::ledger`).
#[derive(Default, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UsageLedger {
    /// Every coverage check passed: `partial_reasons` is empty. Otherwise
    /// the models below are the spend hrafnar could account for from the
    /// records it had, not a verified total. Stored rather than derived on
    /// read, because rows written before reasons were recorded carry a
    /// `false` with no reasons, and must keep reading as written.
    pub complete: bool,
    /// The coverage checks that failed, each once, in a fixed order. Built
    /// only through `UsageLedger::new` and `mark_partial`, which keep
    /// `complete` equal to its emptiness.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub partial_reasons: std::collections::BTreeSet<PartialReason>,
    pub models: std::collections::BTreeMap<String, ModelUsage>,
}

/// One coverage check a ledger failed, named for what was observed rather
/// than for what it may imply: each says which evidence was missing or
/// contradictory, never that spend was lost. Variants are ordered, so a set
/// of them prints the same way every time.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PartialReason {
    /// Claude: a readable `result` carried no `model_usage_since_last_result`.
    ResultWithoutDelta,
    /// Claude: a `result` line whose index or delta could not be decoded.
    UnreadableResult,
    /// Claude: a `result_index` absent, or not the next one expected.
    IndexOutOfSequence,
    /// Claude: a `result_index` seen before; its delta was counted once.
    IndexRepeated,
    /// Claude: an event of any kind came after the last `result`.
    EventAfterResult,
    /// Claude: a line too long to read, not JSON, or with no string `type`;
    /// it could have been a result.
    UnreadableLine,
    /// Claude: the stream was not read to its end.
    StreamNotEnded,
    /// Claude: an interrupt was requested, hrafnar signalled the run, the
    /// outcome was an interruption, or the exit was not confirmed a success
    /// (an unknown exit included).
    RunNotConfirmedClean,
    /// Codex: the attempt was interrupted or killed.
    NotEndedCleanly,
    /// Codex: a line of the invocation's span was not JSON, or a usage
    /// record had no readable response id or usage.
    UnreadableRecord,
    /// Codex: one response id carried two different usages.
    ConflictingRecord,
    /// Codex: the last turn in the span did not settle without an error.
    UnsettledTurn,
    /// Codex: no running total before the span to reconcile from.
    NoBaseline,
    /// Codex: no running total inside the span to reconcile to.
    NoEndCounter,
    /// Codex: a running-total counter went backwards across the span.
    CounterWentBackwards,
    /// Codex: a token sum, or a model's published usage, overflowed.
    Overflow,
    /// Codex: the records' sum and the running totals' movement differ.
    Unreconciled,
}

impl PartialReason {
    /// The reason in words, for the spend line of `hrafnar sessions ID`.
    pub fn describe(self) -> &'static str {
        match self {
            Self::ResultWithoutDelta => "a result without usage",
            Self::UnreadableResult => "an unreadable result",
            Self::IndexOutOfSequence => "results out of sequence",
            Self::IndexRepeated => "a repeated result",
            Self::EventAfterResult => "events after the last result",
            Self::UnreadableLine => "an unreadable line",
            Self::StreamNotEnded => "stream not read to its end",
            Self::RunNotConfirmedClean => "run not confirmed to end cleanly",
            Self::NotEndedCleanly => "run interrupted or killed",
            Self::UnreadableRecord => "an unreadable record",
            Self::ConflictingRecord => "conflicting records",
            Self::UnsettledTurn => "turn not settled",
            Self::NoBaseline => "no starting total",
            Self::NoEndCounter => "no ending total",
            Self::CounterWentBackwards => "a total went backwards",
            Self::Overflow => "token counts overflowed",
            Self::Unreconciled => "records and totals disagree",
        }
    }
}

/// One model's part of a `UsageLedger`, in claude's units: `input` is the
/// uncached input only, cache reads and writes excluded. Cache writes split
/// by TTL where claude classified them; `cache_write` minus both is
/// unclassified, and codex, whose cache has no TTL, classifies none.
#[derive(Default, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelUsage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub output: u64,
    /// The part of `output` spent reasoning, where the harness says (codex):
    /// a breakdown of `output`, never added to it.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub reasoning_output: u64,
    /// Token arithmetic overflowed. The token fields are zero placeholders;
    /// another contribution cannot recover the lost counts. Cost is separate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub usage_unreported: bool,
    pub cost_usd: f64,
    /// A contribution carried no cost: `cost_usd` is a lower bound. Every
    /// codex model has it, since codex states no cost at all.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_unknown: bool,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

impl ModelUsage {
    /// Input of every kind: uncached, cache reads and cache writes.
    pub fn total_input(&self) -> Option<u64> {
        if self.usage_unreported {
            return None;
        }
        // The two TTL counters also have a derived sum. Check it here so
        // readers of older ledgers reject an unrepresentable breakdown too.
        self.cache_write_5m.checked_add(self.cache_write_1h)?;
        self.input
            .checked_add(self.cache_read)?
            .checked_add(self.cache_write)
    }

    pub fn add(&mut self, other: &ModelUsage) {
        let mut sum = self.checked_token_sum(other).unwrap_or_else(|| Self {
            usage_unreported: true,
            ..Self::default()
        });
        sum.cost_usd = self.cost_usd + other.cost_usd;
        sum.cost_unknown = self.cost_unknown || other.cost_unknown;
        *self = sum;
    }

    fn checked_token_sum(&self, other: &Self) -> Option<Self> {
        if self.usage_unreported || other.usage_unreported {
            return None;
        }
        let sum = Self {
            input: self.input.checked_add(other.input)?,
            cache_read: self.cache_read.checked_add(other.cache_read)?,
            cache_write: self.cache_write.checked_add(other.cache_write)?,
            cache_write_5m: self.cache_write_5m.checked_add(other.cache_write_5m)?,
            cache_write_1h: self.cache_write_1h.checked_add(other.cache_write_1h)?,
            output: self.output.checked_add(other.output)?,
            reasoning_output: self.reasoning_output.checked_add(other.reasoning_output)?,
            ..Self::default()
        };
        sum.total_input()?;
        Some(sum)
    }
}

impl UsageLedger {
    /// A ledger complete exactly when no check failed.
    pub fn new(
        models: std::collections::BTreeMap<String, ModelUsage>,
        partial_reasons: impl IntoIterator<Item = PartialReason>,
    ) -> Self {
        let partial_reasons: std::collections::BTreeSet<_> = partial_reasons.into_iter().collect();
        Self {
            complete: partial_reasons.is_empty(),
            partial_reasons,
            models,
        }
    }

    pub fn mark_partial(&mut self, reason: PartialReason) {
        self.partial_reasons.insert(reason);
        self.complete = false;
    }

    /// The reasons in words, comma-joined; empty for a ledger with none,
    /// which a partial row written before reasons were recorded is.
    pub fn describe_reasons(&self) -> String {
        self.partial_reasons
            .iter()
            .map(|r| r.describe())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The reported cost of the whole invocation.
    pub fn cost_usd(&self) -> f64 {
        self.models.values().map(|m| m.cost_usd).sum()
    }
}

impl Served {
    pub fn new(models: impl IntoIterator<Item = String>, cost_usd: Option<f64>) -> Self {
        Self {
            models: models.into_iter().collect(),
            cost_usd,
            ..Self::default()
        }
    }

    /// A ledger and nothing else: codex reports neither the served model nor
    /// a cost, only per-response usage.
    pub fn ledger_only(ledger: Option<UsageLedger>) -> Self {
        Self {
            ledger,
            ..Self::default()
        }
    }

    /// The same facts with the run's claude token removed from the model
    /// names. Names that then read alike have their usage added, so no spend
    /// is lost.
    pub(super) fn redacted(self, redactor: &super::claude_token::Redactor) -> Self {
        Self {
            models: self
                .models
                .into_iter()
                .map(|m| redactor.redact(m))
                .collect(),
            cost_usd: self.cost_usd,
            ledger: self.ledger.map(|ledger| {
                let mut models = std::collections::BTreeMap::<String, ModelUsage>::new();
                for (model, usage) in ledger.models {
                    match models.entry(redactor.redact(model)) {
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            slot.insert(usage);
                        }
                        std::collections::btree_map::Entry::Occupied(mut slot) => {
                            slot.get_mut().add(&usage);
                        }
                    }
                }
                UsageLedger { models, ..ledger }
            }),
            reported_version: self.reported_version.map(|v| redactor.redact(v)),
        }
    }

    /// The recorded form: sorted and comma-joined, `None` when none reported.
    pub fn model_label(&self) -> Option<String> {
        (!self.models.is_empty()).then(|| {
            self.models
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(",")
        })
    }

    /// Fold in a later invocation of the same run: models are a union; costs
    /// sum where known, and an unknown cost does not erase a known one.
    pub fn merge(&mut self, other: Served) {
        self.models.extend(other.models);
        self.cost_usd = match (self.cost_usd, other.cost_usd) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        };
        self.ledger = match (self.ledger.take(), other.ledger) {
            // Only fresh ledgers of one run meet here, never a stored row, so
            // a partial without reasons (an old row) cannot hide behind the
            // other side's: the union is the whole explanation.
            (Some(mut a), Some(b)) => {
                a.complete &= b.complete;
                a.partial_reasons.extend(b.partial_reasons);
                for (model, usage) in b.models {
                    a.models.entry(model).or_default().add(&usage);
                }
                Some(a)
            }
            (a, b) => a.or(b),
        };
        self.reported_version = other.reported_version.or(self.reported_version.take());
    }
}

pub fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Internal result of one harness run before it's wrapped into a
/// `HarnessResult`. Lets the run helpers return the session ID and digest
/// alongside the text without a widening tuple.
pub(super) struct RunOutput {
    pub text: String,
    pub outcome: super::Outcome,
    /// `Turn::model_evidence`.
    pub model_evidence: Option<u64>,
    /// Session ID associated with this invocation, including a resumed ID.
    pub session_id: Option<String>,
    /// The harness storage the run used (`HarnessResult::harness_home`).
    pub harness_home: Option<std::path::PathBuf>,
    /// `HarnessResult::transcript_span`.
    pub transcript_span: Option<super::TranscriptSpan>,
    pub digest: Option<Digest>,
    pub served: Served,
    /// What the run's processes left behind, across every invocation it made.
    pub leftovers: crate::contained::Leftovers,
    /// The refusal the harness itself classified, raw: `invoke` promotes it
    /// to `HarnessResult::blocked` only when `outcome` holds no accepted
    /// answer, so the adapter reports it whatever its answer rules decided.
    pub blocked: Option<super::Blocked>,
}

/// The latest moment an invocation showed the model answering a request,
/// shared between the stream reader that sees it and the runner that reports
/// it. A model response means the request's prefix was processed, which
/// writes the session's prompt cache, so this is what `hrafnar message`
/// ages a session from. Only output the model itself produced counts:
/// startup, hooks, a harness error or a turn closing say nothing about the
/// model. An invocation with none leaves the time unknown, never "now".
#[derive(Clone, Default, Debug)]
pub struct ModelEvidence(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl ModelEvidence {
    pub fn stamp(&self) {
        self.stamp_at(now_epoch_secs());
    }

    /// Never moves the time back: an earlier stamp arriving late is ignored.
    pub fn stamp_at(&self, epoch: u64) {
        self.0.fetch_max(epoch, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn at(&self) -> Option<u64> {
        Some(self.0.load(std::sync::atomic::Ordering::SeqCst)).filter(|&t| t > 0)
    }
}

/// Record-only served fields from Grok's single result object. Claude-compatible
/// streams sum every result through claude_stream::ClaudeMetrics instead: the
/// coincident field names do not make these protocols interchangeable.
pub(super) fn result_served(stdout: &str) -> Served {
    #[derive(serde::Deserialize)]
    struct Raw {
        #[serde(rename = "modelUsage", default)]
        model_usage: serde_json::Map<String, serde_json::Value>,
        #[serde(default)]
        total_cost_usd: Option<f64>,
    }
    let Ok(raw) = serde_json::from_str::<Raw>(stdout.trim()) else {
        return Served::default();
    };
    Served::new(raw.model_usage.keys().cloned(), raw.total_cost_usd)
}

/// The process status of a grok or claude run, when it is worth keeping: a
/// non-zero or unknown exit after an answer is still an answer (the outcome
/// says so), but the status is the only sign something went wrong after the
/// turn, so it is recorded. `None` for a clean exit.
pub(super) fn answered_status_digest(status: crate::process::Exit) -> Option<Digest> {
    (!status.success()).then(|| status_digest(status))
}

/// A grok or claude run's observed process status as forensics. The *observed*
/// status, never an assumed one: the exit code is what an operator reads to
/// tell "the harness declined" from "the harness was killed", and `Unknown`
/// means the keeper could not report it.
pub(super) fn status_digest(status: crate::process::Exit) -> Digest {
    Digest {
        exit: status,
        ..Digest::default()
    }
}

#[cfg(test)]
#[path = "result_tests.rs"]
mod tests;
