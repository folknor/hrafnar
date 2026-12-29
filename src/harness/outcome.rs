//! How a run that reached a turn ended: one value, built by the runner that
//! observed it, read by every decision and rendering that follows.
//!
//! The facts are a product, not a sum. An answer, a reason the harness
//! stated, a failure `hrafnar` diagnosed itself and `hrafnar` ending the process
//! are independent observations, and every combination of them occurs: codex
//! can record a stated stream error and still capture an answer, a watchdog
//! kill can follow a recovered answer, grok can state a failure that `hrafnar`
//! then also fails to verify. A sum type forced a precedence onto those and
//! lost one fact each time, so the policy questions (did it answer, did it
//! fail, may it be retried, was it interrupted) are methods over the facts
//! instead. Process exit status is not here: it is forensics, on `Digest`.
//!
//! A turn that was never established (spawn failure, unknown model, no result
//! and no sign the session began) has no outcome at all: it is the `Err` of
//! `HarnessResult::output`, never an outcome with nothing set. A turn that
//! ran and produced nothing is the opposite: an `Ok` turn whose outcome says
//! so. Collapsing it into `Err` would drop the session id (the cut-off turn is
//! the one most worth resuming) and its row, which carries the model evidence
//! `hrafnar message`'s cold-cache clock reads.

use super::{Digest, DigestSummary};
use crate::supervisor::StopCause;
use serde::{Deserialize, Serialize};

/// Where the run's answer came from, if it has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    None,
    /// Reported by the harness itself: codex's `-o` file, or a grok or claude
    /// result object that is not an error.
    Captured,
    /// Not reported, but restored from codex's rollout transcript.
    Recovered,
}

/// Whether `hrafnar` ended the harness process rather than letting it exit.
/// Interrupted versus killed is policy (an answer wins over an interrupt);
/// the `Termination` is the cause, and is never used to infer which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndedBy {
    Natural,
    /// Claude stopped after a tool batch at its invocation's request.
    SelfFinished,
    /// An interrupt request (`hrafnar interrupt`, `hrafnar message`, or
    /// `hrafnar` being told to stop) ended a turn that had no answer, or cut
    /// short what claude runs after its answer (`Outcome::cut_short`). The
    /// cause says which request.
    Interrupted(Termination),
    /// `hrafnar` killed the process for its own reason (the codex watchdog),
    /// or was told to stop and did not start the further process the run
    /// still needed (a grok wake, an agy continuation).
    Killed(Termination),
}

/// Why `hrafnar` ended a harness process. Persisted as its `Display` text in
/// `terminated_by_hrafnar` (the row schema is a flat string, and stays one), so
/// the text of each cause is fixed: rows and greps depend on it exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Termination {
    /// `hrafnar` itself was told to stop. An adapter sees only that, and says
    /// `Signal`; the invocation names the cause (`Outcome::stopped_by`).
    Stop(StopCause),
    /// `hrafnar interrupt` or `hrafnar message`.
    OperatorInterrupt,
    Watchdog(WatchdogTermination),
    /// A persisted reason that is not one of the canonical texts, kept
    /// verbatim: re-rendering history must not rewrite what it said.
    Recorded(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogTermination {
    /// The answer was on disk and the process would not exit.
    Stranded,
    /// agy persisted a quota refusal but left the turn open.
    QuotaRefusal,
    /// No answer, and progress stayed unchanged this long. Rows written
    /// before progress replaced rollout length say `silent`, and are kept as
    /// `Termination::Recorded`.
    Stalled { quiet_secs: u64 },
}

const OPERATOR_TEXT: &str = "operator interrupt (`hrafnar interrupt`)";
const QUOTA_REFUSAL_TEXT: &str = "watchdog: agy conversation refused on quota";
const STRANDED_TEXT: &str = "watchdog: stranded completion";

impl std::fmt::Display for Termination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stop(cause) => cause.fmt(f),
            Self::OperatorInterrupt => f.write_str(OPERATOR_TEXT),
            Self::Watchdog(WatchdogTermination::QuotaRefusal) => f.write_str(QUOTA_REFUSAL_TEXT),
            Self::Watchdog(WatchdogTermination::Stranded) => f.write_str(STRANDED_TEXT),
            // Named a stall *timeout* on purpose: it is one, and saying so
            // keeps a future codex cadence change diagnosable.
            Self::Watchdog(WatchdogTermination::Stalled { quiet_secs }) => {
                write!(
                    f,
                    "watchdog: stall timeout ({quiet_secs}s without progress)"
                )
            }
            Self::Recorded(text) => f.write_str(text),
        }
    }
}

impl Termination {
    /// Decode a persisted reason. Only an exact canonical text maps to a
    /// cause; anything else is kept as `Recorded`, so a historical string
    /// that merely resembles a cause is never re-rendered differently.
    pub fn parse(text: &str) -> Self {
        let stalled = text
            .strip_prefix("watchdog: stall timeout (")
            .and_then(|rest| rest.strip_suffix("s without progress)"))
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u64>().ok())
            .map(|quiet_secs| Self::Watchdog(WatchdogTermination::Stalled { quiet_secs }));
        let deadline = text
            .strip_prefix("hrafnar's deadline of ")
            .and_then(|rest| rest.strip_suffix("s passed"))
            .and_then(|digits| digits.parse::<u32>().ok())
            .map(|secs| Self::Stop(StopCause::Deadline { secs }));
        match text {
            StopCause::SIGNAL_TEXT => Self::Stop(StopCause::Signal),
            StopCause::CALLER_LOST_TEXT => Self::Stop(StopCause::CallerLost),
            OPERATOR_TEXT => Self::OperatorInterrupt,
            QUOTA_REFUSAL_TEXT => Self::Watchdog(WatchdogTermination::QuotaRefusal),
            STRANDED_TEXT => Self::Watchdog(WatchdogTermination::Stranded),
            _ => match stalled.or(deadline) {
                // Exactness: the parsed form must render back to the text.
                Some(t) if t.to_string() == text => t,
                _ => Self::Recorded(text.to_string()),
            },
        }
    }
}

/// Why a turn ended without an answer, as a harness field stated it, in one
/// vocabulary for every harness so a caller can branch on it without
/// matching harness wording. Never inferred from text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    pub kind: StopKind,
    /// The harness's own word for it (`max_turns`, `max_output_tokens`).
    pub raw: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    /// The harness's cap on turns or agent steps.
    TurnLimit,
    /// The model's output cap for one response.
    OutputLimit,
    /// The conversation no longer fit the context window.
    ContextLimit,
    Cancelled,
    /// Stated, but none of the above; `raw` says what.
    Other,
}

impl StopKind {
    const ALL: [Self; 5] = [
        Self::TurnLimit,
        Self::OutputLimit,
        Self::ContextLimit,
        Self::Cancelled,
        Self::Other,
    ];

    /// The persisted and printed token. Fixed: rows and callers match on it.
    pub fn token(self) -> &'static str {
        match self {
            Self::TurnLimit => "turn_limit",
            Self::OutputLimit => "output_limit",
            Self::ContextLimit => "context_limit",
            Self::Cancelled => "cancelled",
            Self::Other => "other",
        }
    }

    pub fn parse(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.token() == token)
    }
}

impl Stop {
    pub fn new(kind: StopKind, raw: impl Into<String>) -> Self {
        Self {
            kind,
            raw: raw.into(),
        }
    }

    /// `turn_limit (max_turns)`: the token, and the harness's word.
    pub fn line(&self) -> String {
        format!("stopped: {} ({})", self.kind.token(), self.raw)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub answer: Answer,
    /// Why the turn ended without an answer, when the harness said so in a
    /// field `hrafnar` classifies (`Stop`). Set only with `Answer::None`: a
    /// stop says the text is not an answer. `stated` keeps the harness's
    /// account beside it, which is what vetoes a retry.
    pub stopped: Option<Stop>,
    /// The harness's own account of why the turn ended (a refusal, a rate
    /// limit, an API error). Kept even beside an answer: it is evidence, and
    /// the retry policy filters it (`stated_failure`), not the record.
    pub stated: Option<String>,
    /// A failure `hrafnar` diagnosed itself: a result it could not classify,
    /// background results it could not verify. Fails the run even beside an
    /// answer.
    pub unverified: Option<String>,
    pub ended_by: EndedBy,
    /// The harness rejected the run's credentials. Claude only, read from
    /// its stream; never persisted, so a summary decodes it as `None`.
    pub auth: Option<AuthFailure>,
}

/// A claude run that failed to authenticate, and whether resending its prompt
/// under a new session is known to be safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    /// The whole stream was read, and the main agent's credential error came
    /// before any model output or tool activity: nothing ran but startup.
    BeforeWork,
    /// Work may have happened first, or part of the stream was not observed.
    /// Reported, never replayed.
    Unknown,
}

impl Outcome {
    pub fn answered(answer: Answer) -> Self {
        Self {
            answer,
            stopped: None,
            stated: None,
            unverified: None,
            ended_by: EndedBy::Natural,
            auth: None,
        }
    }

    /// The turn stopped for a classified reason, so whatever text it left is
    /// not an answer, whatever else claimed one.
    pub fn stop(mut self, stop: Stop) -> Self {
        self.answer = Answer::None;
        self.stopped = Some(stop);
        self
    }

    pub fn auth(mut self, auth: Option<AuthFailure>) -> Self {
        self.auth = auth;
        self
    }

    pub fn no_answer() -> Self {
        Self::answered(Answer::None)
    }

    pub fn stated(mut self, reason: String) -> Self {
        self.stated = Some(reason);
        self
    }

    pub fn unverified(mut self, reason: String) -> Self {
        self.unverified = Some(reason);
        self
    }

    /// Settle how `hrafnar` ended the run, once for every runner. An answer
    /// wins over an interrupt request: the harness can finish between the
    /// request and the signal, and calling that interrupted would report a
    /// completed run as cut short. A kill `hrafnar` made for its own reason is
    /// kept as the stated termination either way, so an interrupt landing on a
    /// watchdog kill does not erase what the watchdog saw.
    pub fn ended(
        mut self,
        interrupt_requested: bool,
        stopped_by_signal: bool,
        killed: Option<Termination>,
    ) -> Self {
        self.ended_by = if interrupt_requested && !self.has_answer() {
            // The interrupt is why it stopped; a harness account of the
            // cancellation it caused would only restate it.
            self.stopped = None;
            EndedBy::Interrupted(killed.unwrap_or(if stopped_by_signal {
                Termination::Stop(StopCause::Signal)
            } else {
                Termination::OperatorInterrupt
            }))
        } else {
            match killed {
                Some(why) => EndedBy::Killed(why),
                None => EndedBy::Natural,
            }
        };
        self
    }

    /// The interrupt took effect after the answer: the model had finished,
    /// and `hrafnar`'s SIGINT cut short the Stop hooks claude runs before it
    /// closes a turn. Both are true, so both are kept. The answer stands and
    /// the run succeeds, and whoever interrupted it is told that they did:
    /// a hook allowed to finish could have sent claude back to work. For
    /// evidence of the cut only; a request that merely raced with an answer
    /// is `ended`'s.
    pub fn cut_short(mut self, stopped_by_signal: bool) -> Self {
        self.ended_by = EndedBy::Interrupted(if stopped_by_signal {
            Termination::Stop(StopCause::Signal)
        } else {
            Termination::OperatorInterrupt
        });
        self
    }

    /// `hrafnar` was told to stop for `cause` while the run went on: name that
    /// where the run says a stop ended it, or kept it from going on.
    pub fn stopped_by(mut self, cause: StopCause) -> Self {
        if self.ended_by == EndedBy::Interrupted(Termination::Stop(StopCause::Signal)) {
            self.ended_by = EndedBy::Interrupted(Termination::Stop(cause));
        }
        let named = cause.to_string();
        if let Some(why) = &mut self.unverified
            && (why.contains(StopCause::SIGNAL_TEXT) || why.contains(&named))
        {
            *why = why.replace(StopCause::SIGNAL_TEXT, &named);
            self.ended_by = EndedBy::Killed(Termination::Stop(cause));
        }
        self
    }

    /// The command's deadline ended this run. Whether an accepted result came
    /// first is `failed`'s to say.
    pub fn deadline_passed(&self) -> bool {
        matches!(
            self.termination(),
            Some(Termination::Stop(StopCause::Deadline { .. }))
        )
    }

    pub fn has_answer(&self) -> bool {
        self.answer != Answer::None
    }

    /// The exit-status verdict. Success requires an answer or a verified
    /// self-finish, and any unverified result fails the run.
    pub fn failed(&self) -> bool {
        self.unverified.is_some() || !(self.has_answer() || self.ended_by == EndedBy::SelfFinished)
    }

    /// A stated reason for producing nothing: the one death no retry or wake
    /// may touch, because resending buys the same refusal. A reason stated
    /// beside an answer does not veto anything.
    pub fn stated_failure(&self) -> Option<&str> {
        self.stated.as_deref().filter(|_| !self.has_answer())
    }

    pub fn interrupted(&self) -> bool {
        matches!(self.ended_by, EndedBy::Interrupted(_))
    }

    /// Why `hrafnar` ended the process, if it did.
    pub fn termination(&self) -> Option<&Termination> {
        match &self.ended_by {
            EndedBy::Natural | EndedBy::SelfFinished => None,
            EndedBy::Interrupted(why) | EndedBy::Killed(why) => Some(why),
        }
    }

    /// Nothing about the run is worth a digest: an answer, no diagnosis, no
    /// intervention. Process status is judged separately, by whoever holds it.
    pub fn is_clean(&self) -> bool {
        self.answer == Answer::Captured
            && self.stated.is_none()
            && self.unverified.is_none()
            && self.ended_by == EndedBy::Natural
    }

    /// Read a persisted summary back into facts. Not an exact reconstruction:
    /// rows are decoded field by field, and the policy methods then apply to
    /// what was decoded. Normalization, stated so it is not mistaken for
    /// fidelity:
    /// - rows written before post-answer exit problems left `turn_error`
    ///   record an answer *with* a stated reason; decoded as such, and
    ///   `stated_failure` ignores it beside the answer;
    /// - `recovered_from_transcript` wins over `captured` (the writer never set
    ///   both);
    /// - an interrupted row with no recorded reason is an operator interrupt;
    ///   a reason without the flag is a kill.
    pub fn interpret_summary(d: &DigestSummary) -> Self {
        let answer = if d.recovered_from_transcript {
            Answer::Recovered
        } else if d.captured {
            Answer::Captured
        } else {
            Answer::None
        };
        let ended_by = match (d.interrupted, d.terminated_by_hrafnar.clone()) {
            (true, why) => EndedBy::Interrupted(
                why.as_deref()
                    .map_or(Termination::OperatorInterrupt, Termination::parse),
            ),
            (false, Some(why)) => EndedBy::Killed(Termination::parse(&why)),
            (false, None) if d.self_finished => EndedBy::SelfFinished,
            (false, None) => EndedBy::Natural,
        };
        // A token this build does not know reads as `Other`, its raw word kept.
        let stopped = d.stopped.as_deref().map(|token| Stop {
            kind: StopKind::parse(token).unwrap_or(StopKind::Other),
            raw: d.stopped_raw.clone().unwrap_or_else(|| token.to_owned()),
        });
        Self {
            answer,
            stopped,
            stated: d.turn_error.clone(),
            unverified: d.hrafnar_error.clone(),
            ended_by,
            auth: None,
        }
    }

    /// Text when a turn returned no reportable text. Evidence classification is
    /// already complete; process exit alone does not decide whether a turn died.
    pub fn placeholder(&self, harness: super::Harness) -> String {
        if self.ended_by == EndedBy::SelfFinished {
            "(finished by a tool call)".into()
        } else if let Some(reason) = &self.stated {
            format!("({harness} ended the turn: {reason})")
        } else if self.interrupted() {
            "(interrupted before a final answer)".into()
        } else if self.termination().is_some() {
            format!("({harness} was terminated without a final answer)")
        } else if let Some(reason) = &self.unverified {
            format!("({harness} result could not be verified: {reason})")
        } else {
            format!("({harness} produced no final answer)")
        }
    }

    /// The outcome lines of a digest, live or persisted, in reading order:
    /// whether the harness reported a final answer, what was stated, what
    /// `hrafnar` diagnosed, the status note, who ended the run, and how the
    /// missing answer (if any) should be read. They follow the harness's exit
    /// status in a fixed order: a reason that led the digest would sit above
    /// `captured: true` whenever a stated error, or a watchdog kill after the
    /// answer, comes beside an answer that stands. The one renderer, so
    /// `hrafnar sessions` says what the run printed.
    pub fn lines(&self, f: &StatusFacts<'_>) -> Vec<String> {
        let mut out = vec![format!("captured: {}", self.answer == Answer::Captured)];
        if self.ended_by == EndedBy::SelfFinished {
            out.push("self finished: true".into());
        }
        // Right after `captured`, ahead of every other outcome line: the
        // harness said why the turn ended, which reframes the exit code above,
        // and the next move follows from it.
        // A refusal the harness classified takes the place of the stated
        // failure it was read from: the verdict, its text, and for quota
        // when it resets.
        if let Some(blocked) = f.blocked {
            out.extend(blocked.lines());
            if let Some(advice) = f.advice {
                out.extend(advice.lines().map(str::to_owned));
            }
        } else if let Some(msg) = &self.stated {
            out.push(format!("turn failed: {msg}"));
        }
        if let Some(stop) = &self.stopped {
            out.push(stop.line());
        }
        if let Some(msg) = &self.unverified {
            out.push(format!("hrafnar failed: {msg}"));
        }
        if self.has_answer() && f.exit_code.is_none() && !f.signaled {
            out.push("note: answer captured; process exit status could not be confirmed".into());
        }
        // Before the notes below: it reframes the exit code and signal, which
        // otherwise read as the harness dying on its own.
        if let Some(why) = self.termination() {
            out.push(format!("terminated by hrafnar: {why}"));
            if let Some(secs) = f.quiet_secs {
                // The stranded clock is the rollout's length; the stall clock
                // is progress, stdout included.
                if matches!(why, Termination::Watchdog(WatchdogTermination::Stranded)) {
                    out.push(format!("  rollout quiet for: {secs}s"));
                } else {
                    out.push(format!("  no progress for: {secs}s"));
                }
            }
            if f.rollout_unobserved {
                out.push(
                    "  rollout never read: progress was judged from codex's output alone".into(),
                );
            }
            if let Some(ev) = f.last_event {
                out.push(format!("  last rollout event: {ev}"));
            }
        }
        // Why a run that got nowhere may have been waiting: codex retrying a
        // model at capacity, a rate limit or a dropped connection. Evidence,
        // not a cause: the notice can predate a recovery.
        if !self.has_answer()
            && let Some(notice) = f.retry_notice
        {
            out.push(format!("last retry notice: {notice}"));
        }
        match self.answer {
            Answer::Recovered => out.push(
                "recovered: final answer restored from transcript (stream/-o truncated)".into(),
            ),
            Answer::Captured if self.interrupted() => out.push(
                "note: the answer below was finished, but the interrupt cut short a Stop hook, \
                 which could have asked for more work"
                    .into(),
            ),
            Answer::Captured => {}
            // `task_complete` is not a success signal (it fires on aborted
            // turns too), so the exit status sets the tone, and a kill by us
            // is never called a death.
            Answer::None => out.push(
                // First: with no turn there is no text below to describe, no
                // text produced by then, and no run that died in one. A
                // verdict or a stop that explains it has its own line above.
                if f.no_turn == Some(super::NoTurn::Confirmed) {
                    "note: no turn was established; the error says why"
                } else if f.no_turn == Some(super::NoTurn::Unknown) {
                    "note: hrafnar could not confirm whether a turn began; the error says \
                     what it saw"
                } else if self.stated.is_some()
                    || self.unverified.is_some()
                    || f.blocked.is_some()
                    || self.stopped.is_some()
                {
                    // "Not an answer" rather than "interim": for claude the
                    // text is the error message itself. A stop is a reason
                    // given, so even alone (agy's `print_timeout`, which
                    // exits non-zero with no stated error) it is never
                    // called a death.
                    "note: no conclusion was produced; the text below is not an answer"
                } else if self.interrupted() {
                    "note: interrupted before a final answer; the text below is whatever \
                     it had produced by then"
                } else if self.termination().is_some() {
                    "note: hrafnar terminated the run; the text below is whatever it \
                     had produced by then"
                } else if f.exit_code != Some(0) || f.signaled {
                    "note: run died without a final answer; the text below is the last \
                     interim note, not a conclusion"
                } else if f.task_complete == Some(true) {
                    "note: turn ended without a final answer (text below is interim)"
                } else {
                    "note: no final answer was produced"
                }
                .into(),
            ),
        }
        out
    }
}

/// The forensic facts the outcome lines are read against.
pub struct StatusFacts<'a> {
    pub exit_code: Option<i32>,
    /// A signal was observed (live) or recorded (a row, whatever its text).
    pub signaled: bool,
    pub quiet_secs: Option<u64>,
    pub last_event: Option<&'a dyn std::fmt::Display>,
    /// The last retry notice codex printed, with its age at the end of the run.
    pub retry_notice: Option<&'a str>,
    /// The watchdog stopped the run without ever reading its rollout.
    pub rollout_unobserved: bool,
    pub task_complete: Option<bool>,
    /// The invocation's verdict (`HarnessResult::blocked`), which the digest
    /// reads alongside the forensics. Set only where the caller has it.
    pub blocked: Option<&'a Blocked>,
    pub advice: Option<&'a str>,
    /// The process established no turn (`Digest::no_turn`).
    pub no_turn: Option<super::NoTurn>,
}

/// Why the provider refused an invocation, as the harness itself classified
/// it: a fact of the whole invocation, kept beside its turn or its error
/// rather than inside either, so a refusal that established no turn keeps it
/// too. Absent means not blocked, or recorded before the verdict existed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WireBlocked", into = "WireBlocked")]
pub struct Blocked {
    pub kind: BlockKind,
    pub auth_reason: Option<AuthReason>,
    /// The harness's own words for the refusal.
    pub text: String,
    /// When the refusal lifts; `None` when unknown.
    pub reset: Option<Reset>,
}

/// `auth`: this invocation needs a different or renewed sign-in. `quota`: the
/// provider refused it on usage or plan limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlockKind {
    Auth,
    Quota,
}

impl BlockKind {
    pub fn token(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Quota => "quota",
        }
    }
}

/// Auth evidence established by the adapter's refusal matcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthReason {
    MissingLogin,
    ForcedMethod,
    RefreshRejected,
    #[serde(other)]
    Unknown,
}

/// A reset time and how it was learned. Only ever recorded together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reset {
    /// UTC epoch seconds.
    pub at: u64,
    pub basis: Basis,
}

/// `exact`: the harness stated the instant. `estimated`: a relative duration
/// the harness printed, anchored where hrafnar read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Basis {
    Exact,
    Estimated,
}

/// The flat form `Blocked` is recorded in: `resets_at` and `basis` beside
/// `kind` and `text`, both present or both absent. A lone one, or a `null`,
/// reads as an unknown reset rather than failing the record, and a key a
/// newer build adds is ignored; a flattened `Option<Reset>` would do neither.
#[derive(Serialize, Deserialize)]
struct WireBlocked {
    kind: BlockKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_reason: Option<AuthReason>,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    basis: Option<Basis>,
}

impl From<WireBlocked> for Blocked {
    fn from(w: WireBlocked) -> Self {
        let reset = w
            .resets_at
            .zip(w.basis)
            .map(|(at, basis)| Reset { at, basis });
        Self {
            kind: w.kind,
            auth_reason: w.auth_reason.filter(|_| w.kind == BlockKind::Auth),
            text: w.text,
            reset,
        }
    }
}

impl From<Blocked> for WireBlocked {
    fn from(b: Blocked) -> Self {
        Self {
            kind: b.kind,
            auth_reason: b.auth_reason,
            text: b.text,
            resets_at: b.reset.map(|r| r.at),
            basis: b.reset.map(|r| r.basis),
        }
    }
}

impl Blocked {
    /// The verdict's digest lines: the kind, the harness's text indented
    /// under it, and for quota the reset as a UTC time or `unknown`. An auth
    /// refusal has no reset to wait for, so it prints none.
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!("blocked: {}", self.kind.token())];
        out.extend(self.text.lines().map(|line| format!("  {line}")));
        if self.kind == BlockKind::Quota {
            out.push(match self.reset {
                Some(Reset { at, basis }) => format!(
                    "resets: {} ({})",
                    crate::audit::chrono_utc(at),
                    match basis {
                        Basis::Exact => "exact",
                        Basis::Estimated => "estimated",
                    }
                ),
                None => "resets: unknown".into(),
            });
        }
        out
    }
}

/// What a run that reached a turn returns: its text and how it ended.
#[derive(Debug)]
pub struct Turn {
    pub text: String,
    pub outcome: Outcome,
    /// When the model last answered a request in this invocation
    /// (`ModelEvidence`), as UNIX seconds; `None` when nothing showed it.
    pub model_evidence: Option<u64>,
}

impl Turn {
    /// The persisted summary of this turn. A clean answer with no forensic
    /// digest records none, as it always has; every other outcome is
    /// recorded, with or without forensics, so an adapter that builds no
    /// digest cannot drop its own failure from the logs.
    pub fn summary(&self, digest: Option<&Digest>) -> Option<DigestSummary> {
        match digest {
            Some(d) => Some(d.summary(&self.outcome)),
            None if self.outcome.is_clean() => None,
            None => Some(Digest::default().summary(&self.outcome)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_wins_over_an_interrupt_but_keeps_a_kill() {
        let stranded = Termination::Watchdog(WatchdogTermination::Stranded);
        let o = Outcome::answered(Answer::Recovered).ended(true, false, Some(stranded.clone()));
        assert!(!o.interrupted());
        assert_eq!(o.ended_by, EndedBy::Killed(stranded.clone()));
        let o = Outcome::no_answer().ended(true, false, Some(stranded.clone()));
        assert_eq!(o.ended_by, EndedBy::Interrupted(stranded));
        let o = Outcome::no_answer().ended(true, true, None);
        assert_eq!(o.termination(), Some(&Termination::Stop(StopCause::Signal)));
    }

    /// An answer whose Stop hook a deadline cut short: the deadline is named,
    /// the interrupt is recorded, and the run still succeeds.
    #[test]
    fn a_cut_short_answer_stands_beside_its_interrupt() {
        let o = Outcome::answered(Answer::Captured)
            .cut_short(true)
            .stopped_by(StopCause::Deadline { secs: 60 });
        assert!(o.has_answer() && o.interrupted() && !o.failed());
        let digest = Digest::default();
        let lines = o.lines(&digest.status_facts());
        for expected in [
            "captured: true",
            "terminated by hrafnar: hrafnar's deadline of 60s passed",
        ] {
            assert!(lines.iter().any(|l| l == expected), "{lines:?}");
        }
        assert!(lines.iter().any(|l| l.contains("cut short a Stop hook")));
        assert_eq!(Outcome::interpret_summary(&digest.summary(&o)), o);
    }

    /// The cause is named where a stop ended the run or kept it from going
    /// on, and nowhere else.
    #[test]
    fn a_stop_is_named_by_its_cause() {
        let cause = StopCause::Deadline { secs: 60 };
        let ended = Outcome::no_answer().ended(true, true, None);
        assert!(!ended.deadline_passed());
        let ended = ended.stopped_by(cause);
        assert!(ended.deadline_passed() && ended.interrupted());

        let unwoken = Outcome::answered(Answer::Captured)
            .unverified(format!("not woken: {}", StopCause::SIGNAL_TEXT))
            .stopped_by(cause);
        assert!(unwoken.deadline_passed() && unwoken.failed() && unwoken.has_answer());
        assert_eq!(
            unwoken.unverified.as_deref(),
            Some("not woken: hrafnar's deadline of 60s passed")
        );

        for other in [
            Outcome::answered(Answer::Captured),
            Outcome::no_answer().ended(true, false, None),
            Outcome::no_answer().stated("refused".into()),
            Outcome::no_answer().unverified("cannot read log".into()),
        ] {
            assert_eq!(other.clone().stopped_by(cause), other);
        }
    }

    #[test]
    fn terminations_render_and_parse_their_canonical_texts_exactly() {
        for t in [
            Termination::Stop(StopCause::Signal),
            Termination::Stop(StopCause::Deadline { secs: 3600 }),
            Termination::OperatorInterrupt,
            Termination::Watchdog(WatchdogTermination::Stranded),
            Termination::Watchdog(WatchdogTermination::Stalled { quiet_secs: 181 }),
        ] {
            assert_eq!(Termination::parse(&t.to_string()), t);
        }
        assert_eq!(
            Termination::Watchdog(WatchdogTermination::Stalled { quiet_secs: 5 }).to_string(),
            "watchdog: stall timeout (5s without progress)"
        );
        // Near misses stay verbatim rather than being normalised, and so do
        // rows from before progress replaced rollout length.
        for text in [
            "watchdog: stall timeout (05s without progress)",
            "watchdog: stall timeout (+5s without progress)",
            "watchdog: stall timeout (5s silent)",
            "watchdog",
            "watchdog: stranded completion ",
            "hrafnar's deadline of 05s passed",
        ] {
            assert_eq!(Termination::parse(text), Termination::Recorded(text.into()));
            assert_eq!(Termination::parse(text).to_string(), text);
        }
    }

    // What a caller blocked on a capacity stall reads: the stop, why it may
    // have been waiting, and whether the rollout was ever seen. A notice on
    // an answered run is not shown.
    #[test]
    fn a_stall_names_its_retry_notice_and_observability() {
        let facts = StatusFacts {
            exit_code: None,
            signaled: true,
            quiet_secs: Some(900),
            last_event: None,
            retry_notice: Some("Reconnecting... 1/5 (at capacity) (received 4m before)"),
            rollout_unobserved: true,
            task_complete: None,
            blocked: None,
            advice: None,
            no_turn: None,
        };
        let stalled = Outcome::no_answer().ended(
            false,
            false,
            Some(Termination::Watchdog(WatchdogTermination::Stalled {
                quiet_secs: 900,
            })),
        );
        let lines = stalled.lines(&facts);
        for expected in [
            "terminated by hrafnar: watchdog: stall timeout (900s without progress)",
            "  no progress for: 900s",
            "  rollout never read: progress was judged from codex's output alone",
            "last retry notice: Reconnecting... 1/5 (at capacity) (received 4m before)",
        ] {
            assert!(
                lines.iter().any(|l| l == expected),
                "{expected:?} in {lines:?}"
            );
        }
        assert!(
            stalled.stated_failure().is_none(),
            "a notice is no stated failure"
        );

        let stranded = Outcome::answered(Answer::Recovered).ended(
            false,
            false,
            Some(Termination::Watchdog(WatchdogTermination::Stranded)),
        );
        let lines = stranded.lines(&facts);
        assert!(
            lines.iter().any(|l| l == "  rollout quiet for: 900s"),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.starts_with("last retry notice")));
    }

    #[test]
    fn a_recorded_signal_text_counts_as_observed_status_whatever_it_says() {
        let row: DigestSummary = serde_json::from_value(serde_json::json!({
            "exit_code": null, "signal": "SIGWEIRD", "captured": true, "turns": 1,
            "input_tokens": 0, "cached_input_tokens": 0,
            "output_tokens": 0, "reasoning_output_tokens": 0
        }))
        .expect("row");
        let lines = Outcome::interpret_summary(&row).lines(&row.status_facts());
        assert!(
            !lines.iter().any(|l| l.contains("could not be confirmed")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_stop_unseats_an_answer_and_an_interrupt_unseats_the_stop() {
        let o = Outcome::answered(Answer::Recovered)
            .stop(Stop::new(StopKind::OutputLimit, "max_output_tokens"));
        assert!(!o.has_answer() && o.failed());
        assert_eq!(
            o.lines(&Digest::default().status_facts())[1],
            "stopped: output_limit (max_output_tokens)"
        );
        let o = Outcome::no_answer()
            .stop(Stop::new(StopKind::Cancelled, "aborted_tools"))
            .ended(true, false, None);
        assert!(o.interrupted());
        assert_eq!(o.stopped, None);
    }

    /// A stop is a reason given: alone beside a failed exit, as agy's
    /// `print_timeout` leaves it, the missing answer is not a death.
    #[test]
    fn a_stop_alone_is_never_called_a_death() {
        let o = Outcome::no_answer().stop(Stop::new(StopKind::Other, "print_timeout"));
        let d = Digest {
            exit: crate::process::Exit::Code(3),
            ..Digest::default()
        };
        let lines = o.lines(&d.status_facts());
        assert!(
            lines.contains(&"stopped: other (print_timeout)".to_owned()),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.contains("run died")), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("no conclusion was produced")),
            "{lines:?}"
        );
    }

    #[test]
    fn independent_facts_survive_together() {
        let o = Outcome::no_answer()
            .stated("cancelled".into())
            .unverified("cannot read log".into());
        assert_eq!(o.stated_failure(), Some("cancelled"));
        assert!(o.failed());
        let answered = Outcome::answered(Answer::Captured).stated("stream error".into());
        assert_eq!(answered.stated_failure(), None);
        assert!(!answered.failed());
        assert!(!answered.is_clean());
    }

    #[test]
    fn a_clean_answer_without_forensics_records_nothing() {
        let turn = Turn {
            text: String::new(),
            outcome: Outcome::answered(Answer::Captured),
            model_evidence: None,
        };
        assert!(turn.summary(None).is_none());
        let failed = Turn {
            text: String::new(),
            outcome: Outcome::no_answer().stated("refused".into()),
            model_evidence: None,
        };
        let s = failed.summary(None).expect("a failure is always recorded");
        assert_eq!(s.turn_error.as_deref(), Some("refused"));
        assert!(!s.captured);
    }

    #[test]
    fn summaries_round_trip_their_facts() {
        for o in [
            Outcome::answered(Answer::Recovered).ended(
                false,
                false,
                Some(Termination::Watchdog(WatchdogTermination::Stalled {
                    quiet_secs: 600,
                })),
            ),
            Outcome::no_answer().ended(true, false, Some(Termination::Recorded("watchdog".into()))),
            Outcome::no_answer().ended(true, true, None),
            Outcome::no_answer()
                .stated("x".into())
                .unverified("y".into()),
            Outcome::answered(Answer::Captured).unverified("z".into()),
            Outcome::no_answer()
                .stated("claude stopped".into())
                .stop(Stop::new(StopKind::TurnLimit, "max_turns")),
            Outcome::no_answer().stop(Stop::new(StopKind::Other, "turn_limit")),
        ] {
            let s = Digest::default().summary(&o);
            assert_eq!(Outcome::interpret_summary(&s), o);
        }
    }
}
