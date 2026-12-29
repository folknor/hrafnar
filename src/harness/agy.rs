//! The agy adapter: Google's Antigravity CLI, `agy`, run headless with
//! stream-json in both directions. agy is a closed binary, so everything here
//! rests on its help, its release notes and probes; the facts, the version
//! each was seen on and the probes that re-test them are in
//! `reference/agy.md`.
//!
//! The rules this adapter runs under:
//!
//! - agy chooses conversation ids itself and has no flag to set one, so a
//!   fresh run learns its id from the `init` event, as codex does from
//!   `thread.started`: the in-flight marker goes up then
//!   (`Lease::set_session`), and the invocation binds the id before it is
//!   reused or recorded. A resume names its id with `--conversation`, and its
//!   `init` must echo exactly that id before anything the stream says is
//!   credited to the session.
//! - The prompt goes on stdin as one `{"event":"user",...}` line under
//!   `--input-format stream-json`, then stdin closes. `-p <prompt>` would
//!   bound the prompt by the kernel's per-argument limit (128 KiB); a 162 KB
//!   line was probed on a resume and answered from the conversation's
//!   history. Each line agy reads is one turn of the same process; a
//!   continuation after a permission denial still goes to a new process
//!   (`run_agy` says why).
//! - The `result` event and an `AGY_ERROR:` stderr line decide the turn.
//!   A live quota watchdog can end an open turn using its database. The
//!   exit status is forensics, kept on the digest once `init` was seen (a
//!   usage error exits before it, so it is an error with no digest).
//!   `reference/agy.md` holds what each status means. `docs/` deliberately
//!   carries no agy exit table: the user acts on the `turn failed:` or
//!   `stopped:` line those statuses come with, the meanings are agy's
//!   changelog rather than a probe, and hrafnar passes no `--print-timeout`,
//!   so an exit from that comes only from the operator's own agy setup.
//! - agy cuts a turn short the moment a tool call needs a permission headless
//!   mode cannot ask for, and still reports `status: SUCCESS` with an empty
//!   `response` and exit 0. The only sign is the result's `denied_actions`,
//!   so a result naming any denial is never an answer, and `run_agy`
//!   continues the session past it. `denied_actions` is per process: a
//!   second line on the same process repeats the first turn's denials, a
//!   resumed process starts with none.
//! - `result.usage` and `num_turns` are the conversation's running totals,
//!   not the turn's, and results are never differenced: hrafnar does not
//!   know a resumed conversation's earlier total. A process's own spend is
//!   exact in two cases only (`AgyStream::own_usage`): a process that
//!   opened the conversation, whose single result's running total started
//!   at zero, and a turn that ran to its result, whose finished
//!   `agent_response` steps each carry their usage. A response cut short
//!   by an interrupt or a death prints no finished step, and its spend
//!   shows only in the result's running total, so anything else is unknown.
//! - Interruptible (`Harness::interruptible`): agy ends a turn on `SIGINT`
//!   (or `SIGTERM`) within half a second with a `result` carrying
//!   `finished_reason: interrupted`, and the conversation resumes. A line
//!   on stdin cannot steer a turn (agy queues it behind the running one), so
//!   steering is a signal and then a resume, as for codex. Readiness is
//!   `init`, per process: a `SIGINT` in agy's first moments kills it
//!   silently, and each continuation process is a new agy. An interrupter
//!   caught between processes waits for the next one's `init`; a request
//!   it wrote for a process that ended without it stops the run before the
//!   next one starts.
//!   agy has no conversation lock of its own (two resumes at once corrupt
//!   its history); the session's claim (`crate::claims`), held for the whole
//!   run and taken by every continuation's spawn, is what keeps one run per
//!   conversation.
//! - Permissions come from the run's `PermissionPlan` as flags before `-p=`
//!   (`Permissions::agy_args`): none when the profile omits `sandbox`, so
//!   agy's own settings and saved mode apply; `--mode accept-edits
//!   --sandbox`, `toolPermission` `proceed-in-sandbox` as `--settings`, and
//!   one `--add-dir` per effective root, plus the broker's socket
//!   directory so nested `hrafnar` calls reach it, for `workspace-write`;
//!   `--mode auto --dangerously-skip-permissions` for `danger-full-access`.
//!   hrafnar writes no `--settings` allow rules: `--add-dir` opens a root to
//!   the shell and the file tools alike. Two gates apply. agy's
//!   permission gate denies a file-tool write outside the roots, and any
//!   request to bypass the shell sandbox, unless an operator allow rule
//!   matches, and hrafnar continues it like any other denial. agy's sandbox mounts only chosen
//!   host paths for the shell, the host's `/tmp` and some tool caches
//!   writable among them; a sandboxed shell write outside its writable
//!   mounts is no denial, just a filesystem error the model sees.

mod quota_watch;

use super::stream::{Capture, Observer, read_stream};
use super::*;

/// How much of an `AGY_ERROR` payload or stderr is quoted in a reason.
const AGY_DETAIL_MAX: usize = 2000;

/// The marker agy prints before a structured model or API failure. Its
/// payload's field names are not documented: the first payload is quoted as
/// the stated reason whatever it holds, and every payload is parsed only to
/// recognise the one refusal shape agy is known to print (`AgyStderr::quota`).
const AGY_ERROR_MARKER: &str = "AGY_ERROR:";

/// How long a stderr line may be before it is skipped unread. A skipped
/// line could have been a payload, so it leaves the run unclassified.
const AGY_STDERR_LINE_CAP: usize = 1024 * 1024;

/// agy's missing-login refusal, printed on stderr before `init` (agy 1.6.1,
/// seen twice on a host never logged in), and the line it may follow with.
const AGY_AUTH_LINE: &str = "Error: authentication required. Run 'agy' to log in, then retry.";
const AGY_AUTH_TRAILER: &str = "error: authentication failed or timed out";

/// What every quota payload agy printed carries, as recorded from agy 1.6.1:
/// the status, the HTTP code, and `short_error` opening with the status and
/// code and then this literal.
const AGY_QUOTA_STATUS: &str = "RESOURCE_EXHAUSTED";
const AGY_QUOTA_PREFIX: &str = "RESOURCE_EXHAUSTED (code 429): ";
const AGY_QUOTA_LITERAL: &str = "Individual quota reached.";

/// One `AGY_ERROR:` line, as the reader saw it.
#[derive(Debug, Clone)]
struct AgyPayload {
    /// The text after the marker, trimmed and bounded, quoted as a reason.
    /// Lossily decoded: the quote never fails.
    quoted: String,
    /// The payload as JSON; `None` when it is not valid UTF-8 JSON.
    parsed: Option<serde_json::Value>,
    /// When hrafnar read the line, the anchor of a relative reset in it.
    read_at: std::time::SystemTime,
}

/// Everything agy's stderr said that classification reads, framed into
/// complete lines by the reader as they arrive, so it covers the whole
/// stream rather than the bounded head kept for excerpts.
#[derive(Debug, Clone, Default)]
pub(super) struct AgyStderr {
    /// Every `AGY_ERROR:` line, in order.
    payloads: Vec<AgyPayload>,
    /// The first two non-blank lines, trimmed and lossily decoded, and
    /// whether any other non-blank line followed: the missing-login shape.
    opening: Vec<String>,
    more: bool,
    /// Lines discarded unread, over the cap or cut off by a failed read.
    skipped: u32,
    /// stderr reached its end. A read that failed or was cut off before it
    /// never sets this, and the reader reports such a read's unfinished last
    /// line as skipped, never as a line, so nothing is classified from it.
    eof: bool,
    /// A read of stderr failed, so lines past it are lost (`Observer::read_error`).
    read_failed: bool,
    /// The child's credentials, taken out of a quoted payload before it is
    /// cut.
    redactor: super::claude_token::Redactor,
}

impl AgyStderr {
    fn record(&mut self, line: &[u8], read_at: std::time::SystemTime) {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            return;
        }
        if self.opening.len() < 2 {
            self.opening
                .push(String::from_utf8_lossy(trimmed).into_owned());
        } else {
            self.more = true;
        }
        if let Some(payload) = trimmed.strip_prefix(AGY_ERROR_MARKER.as_bytes()) {
            let payload = payload.trim_ascii();
            let parsed: Option<serde_json::Value> = serde_json::from_slice(payload).ok();
            self.payloads.push(AgyPayload {
                quoted: truncate(&self.quote(payload, parsed.as_ref()), AGY_DETAIL_MAX),
                parsed,
                read_at,
            });
        }
    }

    /// A payload as quoted, without the child's credentials, whole so the
    /// caller can cut it after. A payload whose decoded form held one (it
    /// may be JSON-escaped in the raw text) is quoted decoded and redacted.
    fn quote(&self, payload: &[u8], parsed: Option<&serde_json::Value>) -> String {
        if let Some(value) = parsed {
            let mut redacted = value.clone();
            self.redactor.redact_json(&mut redacted);
            if &redacted != value {
                return redacted.to_string();
            }
        }
        self.redactor
            .redact(String::from_utf8_lossy(payload).into_owned())
    }

    /// The whole stream was read and no line of it was dropped.
    fn whole(&self) -> bool {
        self.eof && self.skipped == 0
    }

    /// A line agy wrote was lost: skipped unread, or past a failed read.
    /// Unlike `!whole()`, a reader stopped short of the end because a
    /// leftover process still held the pipe is not a loss.
    fn lost(&self) -> bool {
        self.skipped > 0 || self.read_failed
    }

    /// The first payload, quoted: the stated reason it has always been.
    fn first_payload(&self) -> Option<&str> {
        self.payloads.first().map(|p| p.quoted.as_str())
    }

    /// agy's missing-login refusal: the exact line, alone or followed only
    /// by its trailer, on a stream read whole with no payload.
    fn auth(&self) -> Option<Blocked> {
        let shape = match self.opening.as_slice() {
            [first] => first == AGY_AUTH_LINE,
            [first, second] => first == AGY_AUTH_LINE && second == AGY_AUTH_TRAILER,
            _ => false,
        };
        (shape && !self.more && self.payloads.is_empty() && self.whole()).then(|| Blocked {
            auth_reason: Some(crate::harness::AuthReason::MissingLogin),
            kind: BlockKind::Auth,
            text: AGY_AUTH_LINE.to_owned(),
            reset: None,
        })
    }

    /// agy's quota refusal: at least one payload, every one of them the
    /// quota shape, on a stream read whole. A malformed payload or any other
    /// payload beside them leaves the run unclassified. The text and reset
    /// are the last payload's.
    fn quota(&self) -> Option<Blocked> {
        if !self.whole() {
            return None;
        }
        let mut last = None;
        for payload in &self.payloads {
            let short_error = quota_short_error(payload.parsed.as_ref()?)?;
            last = Some((payload, short_error));
        }
        let (payload, short_error) = last?;
        let reset = resets_in(short_error)
            .and_then(|secs| {
                let read = payload.read_at.duration_since(std::time::UNIX_EPOCH).ok()?;
                read.as_secs().checked_add(secs)
            })
            .map(|at| Reset {
                at,
                basis: Basis::Estimated,
            });
        Some(Blocked {
            auth_reason: None,
            kind: BlockKind::Quota,
            text: short_error.to_owned(),
            reset,
        })
    }
}

/// A payload's `short_error` when the payload is the quota shape.
fn quota_short_error(payload: &serde_json::Value) -> Option<&str> {
    let status = payload.get("status").and_then(serde_json::Value::as_str);
    let code = payload
        .get("error_code")
        .and_then(serde_json::Value::as_u64);
    let short_error = payload
        .get("short_error")
        .and_then(serde_json::Value::as_str)?;
    let quota = status == Some(AGY_QUOTA_STATUS) && code == Some(429) && quota_text(short_error);
    quota.then_some(short_error)
}

fn quota_text(text: &str) -> bool {
    text.strip_prefix(AGY_QUOTA_PREFIX)
        .is_some_and(|rest| rest.starts_with(AGY_QUOTA_LITERAL))
}

/// The seconds in `Resets in <N>h<N>m<N>s.`: at least one component, in
/// that order, then a full stop, with checked arithmetic. Anything else is
/// no duration: the reset is then unknown, never guessed.
fn resets_in(text: &str) -> Option<u64> {
    const MARK: &str = "Resets in ";
    let (_, rest) = text.rsplit_once(MARK)?;
    let mut rest = rest;
    let mut total: u64 = 0;
    let mut any = false;
    for (unit, scale) in [('h', 3600u64), ('m', 60), ('s', 1)] {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || !rest[digits..].starts_with(unit) {
            continue;
        }
        let n: u64 = rest[..digits].parse().ok()?;
        total = total.checked_add(n.checked_mul(scale)?)?;
        any = true;
        rest = &rest[digits + 1..];
    }
    (any && rest.starts_with('.')).then_some(total)
}

/// The reader's side of `AgyStderr`: each complete line is recorded with
/// the instant it was read.
struct AgyStderrObserver {
    stderr: std::sync::Arc<std::sync::Mutex<AgyStderr>>,
}

impl Observer for AgyStderrObserver {
    fn line_cap(&self) -> Option<usize> {
        Some(AGY_STDERR_LINE_CAP)
    }

    fn line(&mut self, line: &[u8]) {
        let read_at = std::time::SystemTime::now();
        if let Ok(mut stderr) = self.stderr.lock() {
            stderr.record(line, read_at);
        }
    }

    fn skipped(&mut self) {
        if let Ok(mut stderr) = self.stderr.lock() {
            stderr.skipped += 1;
        }
    }

    fn eof(&mut self) {
        if let Ok(mut stderr) = self.stderr.lock() {
            stderr.eof = true;
        }
    }

    fn read_error(&mut self) {
        if let Ok(mut stderr) = self.stderr.lock() {
            stderr.read_failed = true;
        }
    }
}

/// One `result` event, as decoded. Every field is optional on the wire: a
/// missing `status` or `response` is a fact the classification reports,
/// never a default that reads as success.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
pub(super) struct AgyResult {
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    response: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    finished_reason: Option<String>,
    /// The conversation's running total, kept raw: a malformed one leaves
    /// the spend unknown, never fails the result.
    #[serde(default)]
    usage: Option<serde_json::Value>,
    /// Absent when nothing was denied. Present but malformed fails the
    /// decode of the whole result, so it can never pass as an empty list.
    #[serde(default)]
    denied_actions: Option<Vec<DeniedAction>>,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
struct DeniedAction {
    action: String,
    #[serde(default)]
    display_name: Option<String>,
}

impl DeniedAction {
    fn describe(&self) -> String {
        match &self.display_name {
            Some(name) => format!("{} ({name})", self.action),
            None => self.action.clone(),
        }
    }
}

/// agy's `usage` object on a finished response step. `input_tokens` is the
/// uncached input only; `thinking_tokens` is part of `output_tokens` (a step
/// with 8 visible characters reported 108 output and 100 thinking), so it is
/// recorded as `Usage::reasoning_output`, a breakdown. agy reports no cache
/// writes.
#[derive(serde::Deserialize)]
struct RawUsage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    thinking_tokens: u64,
    #[serde(default)]
    cache_read_tokens: u64,
}

/// Everything the stream established, built line by line by the reader and
/// read by the runner once the process is gone. Pure, so the classification
/// is tested on captured lines.
#[derive(Default, Clone)]
pub(super) struct AgyStream {
    /// The id a resume asked for: `init` must echo it.
    requested: Option<String>,
    /// The conversation `init` established and every later line must name.
    session: Option<String>,
    /// Lines that broke the stream's contract: a foreign conversation id, an
    /// unusable or conflicting `init`, a result that did not decode.
    protocol: Vec<String>,
    /// Usage per finished `agent_response` step, keyed by `step_index` so a
    /// repeated update cannot bill twice.
    steps: std::collections::BTreeMap<u64, Usage>,
    /// Every `agent_response` step index seen, in any state: one missing
    /// from `steps` is a response the step sum does not cover.
    responses: std::collections::BTreeSet<u64>,
    /// A response step carried no step index, so it cannot be matched to a
    /// finished one.
    unpriced: bool,
    results: Vec<AgyResult>,
    evidence: ModelEvidence,
    /// The last tool step of the conversation seen before the latest result:
    /// its tool name and parameters, the candidate for a refused call.
    last_tool: Option<(String, serde_json::Value)>,
    /// The tool step as it stood when each result arrived, one per result.
    tool_before_result: Vec<Option<(String, serde_json::Value)>>,
    /// Lines discarded unread, over the observer's cap or cut off by a
    /// failed read: any of them could have been a tool step or a result.
    skipped: u32,
    /// stdout reached its end, so no line is missing after the last one.
    eof: bool,
    /// A read of stdout failed, so lines past it are lost (`Observer::read_error`).
    read_failed: bool,
    /// stdout carried a non-blank line, of any kind: one that is not an
    /// accepted `init` could still have belonged to a turn.
    printed: bool,
    /// A step, or a result naming a conversation, arrived while no
    /// conversation was established: before `init`, or after one that was
    /// refused. Not a protocol fault (a refused `init` already is one, and
    /// agy prints a result with an empty `conversation_id` when it fails
    /// before `init`), but it vetoes attributing a refusal to this run.
    unattributed: bool,
    watch_updates: u64,
    watch_index: Option<u64>,
    active_tools: std::collections::BTreeSet<u64>,
    last_progress: Option<tokio::time::Instant>,
    last_completed_response: Option<u64>,
    unknown_active_tool: bool,
    skipped_at_result: u32,
}

/// What a line told the reader to do beyond recording it.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Nothing,
    /// `init` established this conversation.
    Session(String),
}

impl AgyStream {
    pub(super) fn new(requested: Option<&SessionId>) -> Self {
        Self {
            requested: requested.map(|id| id.as_str().to_owned()),
            ..Self::default()
        }
    }

    fn started(&self) -> bool {
        self.session.is_some()
    }

    /// A line agy wrote was lost (`AgyStderr::lost`).
    fn lost(&self) -> bool {
        self.skipped > 0 || self.read_failed
    }

    /// Whether this process certainly established no turn: stdout was read
    /// to its end, nothing was skipped, and it printed nothing at all, so no
    /// line that could have been a turn's went unseen or unread. agy prints
    /// its missing-login refusal on stderr, so that case qualifies.
    fn no_turn(&self) -> NoTurn {
        if self.eof && self.skipped == 0 && !self.printed {
            NoTurn::Confirmed
        } else {
            NoTurn::Unknown
        }
    }

    fn record(&mut self, line: &[u8]) -> Seen {
        if !line.iter().all(u8::is_ascii_whitespace) {
            self.printed = true;
        }
        let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else {
            return Seen::Nothing;
        };
        match event.get("event").and_then(|e| e.as_str()) {
            Some("init") => self.init(&event),
            Some("step_update") => {
                if let Some(step) = event.get("step_update")
                    && self.ours(step, "step_update")
                {
                    self.step(step);
                }
                Seen::Nothing
            }
            Some("result") => {
                let Some(body) = event.get("result") else {
                    // A result with no body still ended a turn: it must not
                    // vanish and leave another looking like the only one.
                    self.protocol
                        .push("agy printed a result event with no result".to_owned());
                    return Seen::Nothing;
                };
                if self.ours(body, "result") {
                    match serde_json::from_value::<AgyResult>(body.clone()) {
                        Ok(result) => {
                            self.last_progress = Some(tokio::time::Instant::now());
                            self.active_tools.clear();
                            self.unknown_active_tool = false;
                            self.skipped_at_result = self.skipped;
                            self.results.push(result);
                            self.tool_before_result.push(self.last_tool.clone());
                        }
                        Err(e) => self
                            .protocol
                            .push(format!("agy printed a malformed result: {e}")),
                    }
                }
                Seen::Nothing
            }
            _ => Seen::Nothing,
        }
    }

    /// `init` names the conversation at the top level of the event, not
    /// inside its `init` body.
    fn init(&mut self, event: &serde_json::Value) -> Seen {
        let id = event.get("conversation_id").and_then(|c| c.as_str());
        let Some(id) = id.filter(|id| SessionId::is_safe(id)) else {
            self.protocol
                .push("agy's init named no usable conversation id".to_owned());
            return Seen::Nothing;
        };
        if let Some(current) = &self.session {
            if current != id {
                self.protocol.push(format!(
                    "agy printed a second init for conversation {id} after {current}"
                ));
            }
            return Seen::Nothing;
        }
        if let Some(requested) = &self.requested
            && requested != id
        {
            self.protocol.push(format!(
                "agy opened conversation {id}, not the requested {requested}"
            ));
            return Seen::Nothing;
        }
        self.last_progress = Some(tokio::time::Instant::now());
        self.session = Some(id.to_owned());
        Seen::Session(id.to_owned())
    }

    /// Whether a step or result belongs to the established conversation.
    /// Nothing before `init`, and nothing naming another conversation, is
    /// credited to the session.
    fn ours(&mut self, body: &serde_json::Value, what: &str) -> bool {
        let id = body.get("conversation_id").and_then(|c| c.as_str());
        match (&self.session, id) {
            (Some(session), Some(id)) if session == id => true,
            (Some(session), id) => {
                self.protocol.push(format!(
                    "agy printed a {what} for conversation {}, not {session}",
                    id.unwrap_or("(none)")
                ));
                false
            }
            (None, id) => {
                if what == "step_update" || id.is_some_and(|id| !id.is_empty()) {
                    self.unattributed = true;
                }
                false
            }
        }
    }

    fn quota_progress(&self) -> Option<(String, u64)> {
        let session = self.session.as_ref()?;
        (self.quota_attributable() && self.results.is_empty() && self.active_tools.is_empty())
            .then(|| (session.clone(), self.watch_updates))
    }

    fn quota_attributable(&self) -> bool {
        self.protocol.is_empty() && !self.unattributed && self.results.len() <= 1 && !self.lost()
    }

    fn step(&mut self, step: &serde_json::Value) {
        self.watch_updates = self.watch_updates.saturating_add(1);
        let index = step.get("step_index").and_then(serde_json::Value::as_u64);
        let new_step = index > self.watch_index;
        self.watch_index = self.watch_index.max(index);
        let state = step.get("state").and_then(|s| s.as_str());
        match step.get("step_type").and_then(|t| t.as_str()) {
            Some("agent_response") => {}
            Some("tool") => {
                let changed = match (index, state) {
                    (Some(index), Some("ACTIVE")) => self.active_tools.insert(index),
                    (Some(index), Some("DONE" | "ERROR")) => self.active_tools.remove(&index),
                    (None, Some("ACTIVE")) => {
                        self.unknown_active_tool = true;
                        false
                    }
                    _ => false,
                };
                if changed || new_step {
                    self.last_progress = Some(tokio::time::Instant::now());
                }
                // A tool step that names no tool still replaces the last
                // one: an older call must never be blamed for its refusal.
                self.last_tool = step.get("tool_name").and_then(|t| t.as_str()).map(|name| {
                    let parameters = step
                        .get("tool_info")
                        .and_then(|i| i.get("parameters"))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    (name.to_owned(), parameters)
                });
                return;
            }
            _ => return,
        }
        // The model is producing this response, so its request's prefix was
        // processed: evidence for the cold-cache clock.
        if step
            .get("text_delta")
            .and_then(|t| t.as_str())
            .is_some_and(|t| !t.is_empty())
        {
            self.evidence.stamp();
            self.last_progress = Some(tokio::time::Instant::now());
        }
        let Some(index) = index else {
            self.unpriced = true;
            return;
        };
        self.responses.insert(index);
        if step.get("state").and_then(|s| s.as_str()) != Some("DONE") {
            return;
        }
        if Some(index) > self.last_completed_response {
            self.last_completed_response = Some(index);
            self.last_progress = Some(tokio::time::Instant::now());
        }
        let Some(usage) = step.get("usage").and_then(raw_usage) else {
            return;
        };
        // A response that only called tools has no text, but its output
        // tokens are the model's work all the same.
        if usage.output_tokens > 0 {
            self.evidence.stamp();
        }
        if let Some(usage) = usage.into_usage() {
            self.steps.insert(index, usage);
        } else {
            self.steps.remove(&index);
        }
    }

    /// The process's own spend, or `None` when it cannot be established
    /// exactly: a partial sum would read as the whole. It needs the stream
    /// read whole with exactly one result (hrafnar sends one prompt line).
    ///
    /// - A process that opened the conversation, with a usable total on its
    ///   result: that running total, which started at zero. Exact even for
    ///   a turn cut short by an interrupt, whose cut response prints no
    ///   finished step but is in the total.
    /// - Otherwise: the sum of its finished response steps, only when every
    ///   response step seen finished with usage, the turn ran to a `SUCCESS`
    ///   result with no finish reason (an answer, or a denial cut, whose
    ///   result follows the last finished response) and hrafnar did not end
    ///   it. An interrupted, timed-out or failed turn may have a response
    ///   cut short, whose spend is only in the running total.
    ///
    /// A resumed process's total is never differenced against a baseline,
    /// not one hrafnar stores and not the previous process's result within
    /// the same invocation (a denial continuation): agy can resume the
    /// conversation outside hrafnar between the two, so the difference
    /// could hold another process's spend. Closing the resumed case needs
    /// agy to state a turn's own spend or the total it started from; no agy
    /// surface does.
    ///
    /// `ended_by_hrafnar` is the runner's: an interrupt or stop signal.
    fn own_usage(&self, ended_by_hrafnar: bool) -> Option<Usage> {
        let whole = self.started() && self.protocol.is_empty() && self.skipped == 0 && self.eof;
        let [result] = self.results.as_slice() else {
            return None;
        };
        if !whole {
            return None;
        }
        if self.requested.is_none()
            && let Some(total) = result.usage.as_ref().and_then(raw_usage)
        {
            // An overflowing whole-session total cannot be replaced by steps.
            return total.into_usage();
        }
        let ran_to_result = result.status.as_deref() == Some("SUCCESS")
            && result.finished_reason.as_deref().is_none_or(str::is_empty);
        let priced = !self.unpriced
            && !self.steps.is_empty()
            && self.responses.iter().all(|i| self.steps.contains_key(i));
        if ended_by_hrafnar || !ran_to_result || !priced {
            return None;
        }
        self.steps
            .values()
            .try_fold(Usage::default(), |sum, usage| sum.checked_add(usage))
    }
}

fn raw_usage(value: &serde_json::Value) -> Option<RawUsage> {
    serde_json::from_value(value.clone()).ok()
}

impl RawUsage {
    fn into_usage(self) -> Option<Usage> {
        Usage::from_parts(
            self.input_tokens,
            0,
            self.cache_read_tokens,
            self.output_tokens,
            self.thinking_tokens,
        )
    }
}

/// What a finished agy process amounts to: a turn, or nothing established.
#[derive(Debug)]
enum AgyTurn {
    Turn {
        text: String,
        outcome: Outcome,
        denials: Denials,
        /// The stream shows a turn agy cut short on a denial and nothing
        /// else wrong: the shape a continuation may follow.
        cut: Option<Cut>,
    },
    /// No `init` was accepted: nothing of the session can be vouched for.
    NotStarted(String),
}

/// A turn agy ended at a permission denial, as the model will be told it.
#[derive(Debug, Clone, PartialEq)]
struct Cut {
    /// agy's categories for the refused calls (`write_file (Edit)`).
    refused: Vec<String>,
    /// The refused call itself, named only when the last tool step before
    /// the result is of the one refused category: a `DONE` tool step is not
    /// by itself a refusal (agy ends a refused step `DONE` with no output,
    /// and a call that ran ends the same way), and one step cannot account
    /// for several denials.
    call: Option<String>,
}

/// How much of a refused call's parameters the continuation quotes.
const AGY_CALL_MAX: usize = 400;

/// Whether a tool agy ran falls under the permission category it reports in
/// `denied_actions`. Probed pairs only (`run_command` refused as `command`,
/// `edit_file` and `write_file` as `write_file`), plus agy's other writing
/// file tools; an unknown pairing names no call rather than a wrong one.
fn tool_in_category(action: &str, tool: &str) -> bool {
    match action {
        "command" => tool == "run_command",
        "write_file" => matches!(
            tool,
            "edit_file"
                | "write_file"
                | "write_to_file"
                | "replace_file_content"
                | "multi_replace_file_content"
                | "sed_file"
        ),
        _ => false,
    }
}

impl Cut {
    fn new(denied: &[DeniedAction], tool: Option<&(String, serde_json::Value)>) -> Self {
        let call = match (denied, tool) {
            ([only], Some((name, parameters))) if tool_in_category(&only.action, name) => {
                // The argument that identifies the call first, so a long
                // edit body cannot crowd it out of the bound.
                let target = ["Path", "CommandLine"]
                    .iter()
                    .find_map(|key| parameters.get(key).and_then(|v| v.as_str()));
                Some(match target {
                    Some(target) => format!("{name} {}", truncate(target, AGY_CALL_MAX)),
                    None => format!("{name} {}", truncate(&parameters.to_string(), AGY_CALL_MAX)),
                })
            }
            _ => None,
        };
        Self {
            refused: denied.iter().map(DeniedAction::describe).collect(),
            call,
        }
    }
}

/// The message that continues a cut turn. The model never saw the refusal,
/// so it is told what was refused, not to retry it by any route, and to
/// carry on; `earlier` repeats what earlier continuations in this run named,
/// so a later cut does not drop them.
fn continuation_prompt(cut: &Cut, earlier: &[String]) -> String {
    let what = match (&cut.call, cut.refused.len()) {
        (Some(call), _) => format!("Your last tool call ({call}) was"),
        (None, 1) => "Your last tool call was".to_owned(),
        (None, _) => "Tool calls you made were".to_owned(),
    };
    let mut prompt = format!(
        "{what} refused by the permission system (refused: {}), and your turn \
         was cut off before you could see the refusal. Do not retry what was refused, \
         and do not attempt the same action through another tool or command. Carry on \
         with the rest of the task without it, and say in your final answer what you \
         could not do because of the refusal.",
        cut.refused.join(", ")
    );
    if !earlier.is_empty() {
        prompt.push_str(&format!(
            " Calls refused earlier in this task, also not to be retried: {}.",
            earlier.join("; ")
        ));
    }
    prompt
}

/// The refusal one agy process showed, if its own output says it was
/// refused: the missing-login shape on a process that confirmed no turn,
/// else the quota shape, vetoed when stdout breaks its contract or shows
/// output of a conversation other than this run's, whatever the result's
/// nominal status says (stderr's payload is trusted over it, as for the
/// answer). Read whatever the process's outcome became later: an interrupt
/// that clears the stated reason does not clear the refusal.
fn refusal(stream: &AgyStream, stderr: &AgyStderr) -> Option<Blocked> {
    if !stream.started()
        && stream.no_turn() == NoTurn::Confirmed
        && let Some(auth) = stderr.auth()
    {
        return Some(auth);
    }
    // A lost stdout line could have been a second result or another
    // conversation's output, either of which vetoes. stdout's end is not
    // required: a leftover process holding the pipe hides nothing agy wrote.
    stderr.quota().filter(|_| stream.quota_attributable())
}

/// Classify a finished process from its decoded stream and stderr: `stderr`
/// as framed by the reader, `head` the bounded raw head kept for quoting a
/// process that never started. `clean_exit` is the exit status's only role:
/// telling a process that died before its result from one that exited
/// cleanly without printing it.
fn interpret(stream: &AgyStream, stderr: &AgyStderr, head: &str, clean_exit: bool) -> AgyTurn {
    let error_line = stderr.first_payload().map(str::to_owned);
    if !stream.started() {
        let mut detail: Vec<String> = stream.protocol.clone();
        if let Some(payload) = &error_line {
            detail.push(format!("{AGY_ERROR_MARKER} {payload}"));
        } else if !head.trim().is_empty() {
            detail.push(truncate(head.trim(), AGY_DETAIL_MAX));
        }
        if detail.is_empty() {
            detail.push("agy printed no init event".to_owned());
        }
        return AgyTurn::NotStarted(detail.join("; "));
    }
    let mut stated: Vec<String> = Vec::new();
    let mut unverified: Vec<String> = stream.protocol.clone();
    let mut stop = None;
    let mut denials = Denials::default();
    let mut text = String::new();
    let mut answer = false;
    let cut = cut_turn(stream, error_line.is_some());
    match stream.results.as_slice() {
        [] => {
            if clean_exit && error_line.is_none() {
                unverified.push("agy exited cleanly without a result".to_owned());
            }
        }
        [result, rest @ ..] => {
            if !rest.is_empty() {
                unverified.push(format!(
                    "agy printed {} results for one prompt",
                    stream.results.len()
                ));
            }
            text = result.response.clone().unwrap_or_default();
            let denied: Vec<String> = result
                .denied_actions
                .iter()
                .flatten()
                .map(DeniedAction::describe)
                .collect();
            for d in &denied {
                denials.push(d);
            }
            // The unread results' denials are still evidence. One process
            // repeats its earlier denials on each later result, so only
            // descriptions not yet counted are added.
            let mut seen: std::collections::BTreeSet<String> = denied.iter().cloned().collect();
            for later in rest {
                for d in later.denied_actions.iter().flatten() {
                    let d = d.describe();
                    if seen.insert(d.clone()) {
                        denials.push(&d);
                    }
                }
            }
            if !denied.is_empty() {
                stated.push(format!(
                    "agy cut the turn short on a permission denial: {}",
                    denied.join(", ")
                ));
            }
            let error = result.error.as_deref().filter(|e| !e.trim().is_empty());
            match result.finished_reason.as_deref().filter(|r| !r.is_empty()) {
                None => {}
                Some("interrupted") => stop = Some(Stop::new(StopKind::Cancelled, "interrupted")),
                Some("print_timeout") => stop = Some(Stop::new(StopKind::Other, "print_timeout")),
                Some("error") => {
                    if error.is_none() {
                        stated.push("agy ended the turn on an error".to_owned());
                    }
                }
                Some(other) => {
                    stop = Some(Stop::new(StopKind::Other, other));
                    unverified.push(format!(
                        "agy ended the turn for an unknown reason '{other}'"
                    ));
                }
            }
            if let Some(error) = error {
                stated.push(error.to_owned());
            }
            match result.status.as_deref() {
                Some("SUCCESS") => {
                    let failed = !stated.is_empty()
                        || !unverified.is_empty()
                        || stop.is_some()
                        || error_line.is_some();
                    if !failed {
                        // An answer needs every line agy wrote: a lost one
                        // could have been the `AGY_ERROR` line or second
                        // result that vetoes it. The end of either stream is
                        // not needed: a reader stopped short because a
                        // leftover process held the pipe had already read
                        // all agy wrote before it exited, and requiring the
                        // end would fail every answered run that left one.
                        if stream.lost() || stderr.lost() {
                            unverified.push(
                                "agy's output was not read whole, so an AGY_ERROR line or a \
                                 second result may have gone unseen"
                                    .to_owned(),
                            );
                        } else if text.trim().is_empty() {
                            unverified
                                .push("agy reported success with no response text".to_owned());
                        } else {
                            answer = true;
                        }
                    }
                }
                Some("ERROR") => {
                    if stated.is_empty() && stop.is_none() {
                        stated.push("agy reported status ERROR".to_owned());
                    }
                }
                Some(other) => unverified.push(format!("agy reported an unknown status '{other}'")),
                None => unverified.push("agy's result carries no status".to_owned()),
            }
        }
    }
    if let Some(payload) = error_line {
        stated.push(format!("{AGY_ERROR_MARKER} {payload}"));
        answer = false;
    }
    let mut outcome = if answer {
        Outcome::answered(Answer::Captured)
    } else {
        Outcome::no_answer()
    };
    if let Some(stop) = stop {
        outcome = outcome.stop(stop);
    }
    if !stated.is_empty() {
        outcome = outcome.stated(stated.join("; "));
    }
    if !unverified.is_empty() {
        outcome = outcome.unverified(unverified.join("; "));
    }
    AgyTurn::Turn {
        text,
        outcome,
        denials,
        cut,
    }
}

/// The denial cut, read strictly from the stream: exactly the probed shape
/// (one `SUCCESS` result, an empty `response`, denials, no error or finish
/// reason, no `AGY_ERROR`) on a stream read whole, with no protocol fault
/// and no line skipped unread. Anything else is some other failure, and
/// continuing would paper over it. The process facts (its exit, the prompt
/// write, stderr read whole) are the runner's to add.
fn cut_turn(stream: &AgyStream, agy_error: bool) -> Option<Cut> {
    let [result] = stream.results.as_slice() else {
        return None;
    };
    let denied = result.denied_actions.as_deref().unwrap_or_default();
    let shape = result.status.as_deref() == Some("SUCCESS")
        && result
            .response
            .as_deref()
            .is_some_and(|r| r.trim().is_empty())
        && !denied.is_empty()
        && result.error.as_deref().is_none_or(|e| e.trim().is_empty())
        && result.finished_reason.as_deref().is_none_or(str::is_empty);
    let whole = stream.started() && stream.protocol.is_empty() && stream.skipped == 0 && stream.eof;
    (shape && whole && !agy_error).then(|| {
        Cut::new(
            denied,
            stream.tool_before_result.first().and_then(Option::as_ref),
        )
    })
}

/// Environment the adapter sets before the profile's, so a profile can
/// restate it. A headless agy spawns its self-updater beside the turn, as a
/// process in a session of its own. The run's teardown kills one that is
/// still working, and one that finishes replaces the binary that a
/// continuation or the next message starts, past the version checked. Only
/// `true` is read: agy ignores `1`.
fn default_env() -> [(&'static str, String); 1] {
    [("AGY_CLI_DISABLE_AUTO_UPDATE", "true".to_owned())]
}

/// The argv after the harness command's own leading args. `-p=` comes last:
/// `-p` takes the next argument as its prompt, and the empty prompt sends
/// agy to stdin for its turns.
///
/// `--no-server` is passed on every launch, one without `sandbox` included:
/// agy can run conversations in a shared server, a daemon whose shells are
/// no descendants of this process, so the keeper could not end them. It is a
/// saved setting of the operator's that the stream does not report.
fn launch_args(
    session: &SessionStart,
    selection: &ModelSpec,
    permissions: Vec<String>,
) -> Vec<String> {
    let mut args = permissions;
    if let SessionStart::Resume(id) = session {
        args.push("--conversation".to_owned());
        args.push(id.as_str().to_owned());
    }
    for flag in [
        "--no-server",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
    ] {
        args.push(flag.to_owned());
    }
    args.extend_from_slice(selection.args());
    args.push("-p=".to_owned());
    args
}

/// The prompt as agy's one accepted input line. A plain string is refused:
/// `message` decodes into a struct, and a line that fails to decode ends the
/// run.
fn prompt_line(prompt: &str) -> Vec<u8> {
    let mut line = serde_json::json!({
        "event": "user",
        "message": { "role": "user", "content": prompt },
    })
    .to_string()
    .into_bytes();
    line.push(b'\n');
    line
}

struct AgyObserver {
    stream: std::sync::Arc<std::sync::Mutex<AgyStream>>,
    lease: Lease,
}

impl Observer for AgyObserver {
    fn line_cap(&self) -> Option<usize> {
        Some(STDOUT_CAPTURE_CAP)
    }

    fn line(&mut self, line: &[u8]) {
        self.lease.output();
        let seen = match self.stream.lock() {
            Ok(mut stream) => stream.record(line),
            Err(_) => return,
        };
        if let Seen::Session(id) = seen {
            // A resume's lease already holds the id; this only raises a fresh
            // run's marker.
            self.lease.set_session(&id);
            self.lease.ready();
        }
    }

    fn skipped(&mut self) {
        if let Ok(mut stream) = self.stream.lock() {
            stream.skipped += 1;
        }
    }

    fn eof(&mut self) {
        if let Ok(mut stream) = self.stream.lock() {
            stream.eof = true;
        }
    }

    fn read_error(&mut self) {
        if let Ok(mut stream) = self.stream.lock() {
            stream.read_failed = true;
        }
    }
}

/// How many times one run continues a session past a turn agy cut short on
/// a permission denial. Each continuation names what was refused and tells
/// the model not to retry it, so a model that keeps reaching for refused
/// calls is the only thing the cap stops; reaching it fails the run with the
/// last denial as its stated reason.
const AGY_MAX_CONTINUATIONS: u32 = 5;

/// Run agy, and continue the session past every turn agy cuts short on a
/// permission denial, up to `AGY_MAX_CONTINUATIONS`.
///
/// Headless agy ends the turn the moment a tool call needs a permission it
/// cannot ask for: no further inference, an empty `response`, `status:
/// SUCCESS`, exit 0, the call in `denied_actions`. The model never sees the
/// refusal. So a cut turn (`cut_turn`, read strictly, on a process that also
/// exited 0, took its prompt and left stderr whole) is followed by a resume,
/// `--conversation` and a message naming the refused call and telling the
/// model not to retry it (`continuation_prompt`). A resume rather than a
/// second stdin line on the same process: each process is its own denial
/// baseline (a resumed result carries no earlier `denied_actions`, while a
/// second line on one process repeats them), and the process boundary is
/// where teardown and nested runs are confirmed settled before the session
/// is touched again.
///
/// One lease and one claim for the whole run, as grok's wakes: the marker
/// stays up between processes, so `hrafnar message` keeps refusing the
/// turn in flight, and a fresh id is bound to the launch before its first
/// continuation. Before each continuation: no stop requested, everything
/// started so far settled (`settled_so_far`), the cap not reached. A
/// continuation that cannot launch or never reaches `init` keeps the earlier
/// output and fails the run as unverified; one that started is the run's
/// outcome. Denials, usage and result counts cover every process, and an
/// answered run keeps its answer with the denials and the continuation count
/// on its digest and a prefix on its text: it is an answer, never a clean one.
/// Recovery runs here, not after the run: a cut turn is a stated failure,
/// which vetoes every outer retry, and a turn `hrafnar message` starts on an
/// idle session never passes through the launch's recovery at all.
pub(super) async fn run_agy(
    launch: &super::LaunchSpec,
    plan: &permissions::PermissionPlan,
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
    admission: &Admission,
) -> Result<RunOutput, NotEstablished> {
    let harness = Harness::Agy;
    let session = &launch.start;
    launch
        .settings
        .selection
        .validate(harness)
        .map_err(NotEstablished::before_spawn)?;
    session
        .validate(harness)
        .map_err(NotEstablished::before_spawn)?;
    // The effective paths, the same list the launch announces and records,
    // and the same flags on every continuation, which share this
    // invocation's broker.
    let broker_dir = runtime
        .broker
        .as_ref()
        .and_then(|broker| broker.path().parent());
    let permission_args = plan
        .permissions
        .agy_args(&plan.paths, broker_dir)
        .map_err(NotEstablished::before_spawn)?;
    let project_root = launch.root.as_path();
    // Where this child keeps its conversations, resolved once: the marker,
    // the span and the row all name the same directory. One span covers the
    // whole invocation, continuations included, since they are one run under
    // one claim: it says the bytes appeared while this run ran (`span`). A
    // fresh conversation's id is agy's to choose, so its file is taken
    // to be new, as a fresh codex rollout is; a resume whose file is not found has no known start, and a file
    // that then appears is attributed to nobody.
    let home = crate::transcript::agy_dir(launch.settings.env.as_ref(), project_root);
    let opening = match session {
        SessionStart::Fresh { .. } => Some(super::span::Opening::fresh()),
        SessionStart::Resume(id) => {
            match crate::transcript::find_agy_transcript(home.as_deref(), id.as_str()) {
                crate::transcript::Located::Found(path) => {
                    super::span::Opening::existing(&path).ok()
                }
                _ => None,
            }
        }
    };
    // A resume's marker goes up before the spawn, so `hrafnar message` finds
    // the turn in flight once the launch signal releases its lock; a fresh
    // run's goes up when `init` names the conversation. Closed when this
    // function returns, however it does.
    let owner = match session {
        SessionStart::Resume(id) => Lease::known_as(
            id,
            harness,
            project_root,
            &runtime.data,
            &runtime.run_id,
            runtime.reservation.clone(),
            runtime.predecessor.as_ref(),
            None,
            home.as_deref(),
        ),
        SessionStart::Fresh { .. } => Lease::learned_in(
            harness,
            project_root,
            &runtime.data,
            &runtime.run_id,
            runtime.reservation.clone(),
            runtime.predecessor.as_ref(),
            home.as_deref(),
        ),
    };
    let lease = Lease::clone(&owner);
    let first = run_agy_process(
        launch,
        session,
        &launch.prompt,
        permission_args.clone(),
        &lease,
        launched,
        runtime,
        admission,
    )
    .await?;
    let sid = first.session.clone();
    let mut run = first;
    let mut continued = 0;
    // What each continuation named, repeated to the next so a later cut does
    // not drop an earlier instruction.
    let mut refused: Vec<String> = Vec::new();
    let mut bound = false;
    while let Some(cut) = run.cut.clone() {
        let Some(sid) = sid.as_deref() else {
            break;
        };
        if continued == AGY_MAX_CONTINUATIONS {
            let stated = format!(
                "{}; hrafnar had already continued the session past {AGY_MAX_CONTINUATIONS} \
                 denials and stops there",
                run.outcome.stated.take().unwrap_or_default()
            );
            run.outcome.stated = Some(stated);
            errln!("agy: session {sid} was cut short on a permission denial again; giving up");
            break;
        }
        // A fresh id is bound to the launch before it is resumed
        // (`crate::claims`); one that cannot be is never continued.
        if !bound && matches!(session, SessionStart::Fresh { .. }) {
            if let Some(owner) = &runtime.launch
                && let Err(why) = owner.bind_fresh(sid)
            {
                run.fail(format!("agy continuation not launched: {why}"));
                break;
            }
            bound = true;
        }
        // A signal can arrive between turns: do not start one only to have
        // it torn down. Run::spawn's admission gate closes the rest of the
        // race.
        if runtime.lifecycle.stop_requested() {
            run.fail("agy continuation not launched: hrafnar was signalled to stop".to_owned());
            break;
        }
        // Never resume beside processes or nested runs the turns so far
        // left unconfirmed.
        if let Err(why) = super::settled_so_far(runtime).await {
            run.fail(format!("agy continuation not launched: {why}"));
            break;
        }
        // An interrupt that landed after the cut process settled was meant
        // for this run: it ends here, interrupted, rather than starting a
        // continuation the request would then mark interrupted unsignalled.
        // Checked last, as close to the spawn as it can be; a request later
        // still is caught by its interrupter, which signals the continuation
        // once it is ready (`interrupt_cmd`).
        if lease.take_interrupt_request() {
            errln!("agy: session {sid} was interrupted; not continuing it past the denial");
            let outcome = std::mem::replace(&mut run.outcome, Outcome::no_answer());
            run.outcome = Outcome {
                stated: None,
                unverified: None,
                ..outcome.ended(true, false, None)
            };
            run.cut = None;
            break;
        }
        errln!(
            "agy: session {sid} was cut short on a permission denial ({}); continuing it \
             (continuation {}/{AGY_MAX_CONTINUATIONS})",
            cut.refused.join(", "),
            continued + 1
        );
        let prompt = continuation_prompt(&cut, &refused);
        refused.push(cut.call.clone().unwrap_or_else(|| cut.refused.join(", ")));
        let resume = match SessionId::parse(sid) {
            Ok(id) => SessionStart::Resume(id),
            Err(e) => {
                run.fail(format!("invalid agy continuation session id: {e}"));
                break;
            }
        };
        match run_agy_process(
            launch,
            &resume,
            &prompt,
            permission_args.clone(),
            &lease,
            None,
            runtime,
            admission,
        )
        .await
        {
            // Counted once agy accepted the resume (`init` echoed the id):
            // only then did the session actually go on.
            Ok(next) => {
                continued += 1;
                run.absorb(next);
            }
            Err(NotEstablished { error, process, .. }) => {
                // Keep what the run already has: `invoke` drops the session
                // id on `Err`, which would cost its row and any later message.
                run.fail(format!(
                    "agy continuation of session {sid} failed: {error:#}"
                ));
                // The continuation may have run a turn before it failed
                // (an `init` naming another conversation, say), and nothing
                // it printed is credited: its spend is unknown, and so is
                // the run's result count unless no turn is confirmed.
                run.usage = None;
                match process {
                    Some(spawned) => {
                        if spawned.no_turn != NoTurn::Confirmed {
                            run.results = None;
                        }
                        run.leftovers.merge(spawned.leftovers);
                        // The continuation is the run's last process, so its
                        // refusal (a login that lapsed between processes) is
                        // the run's verdict, on the run that keeps the session.
                        run.blocked = spawned.blocked;
                    }
                    None => run.results = None,
                }
                break;
            }
        }
    }
    run.denials.continued = continued;
    // Sealed after the last process's teardown, with the claim still held.
    let transcript_span = match (&opening, sid.as_deref()) {
        (Some(opening), Some(sid)) => {
            match crate::transcript::find_agy_transcript(home.as_deref(), sid) {
                crate::transcript::Located::Found(path) => super::span::seal(opening, &path)
                    .ok()
                    .map(|sealed| sealed.span),
                _ => None,
            }
        }
        _ => None,
    };
    Ok(RunOutput {
        harness_home: home,
        transcript_span,
        ..run.finish(harness)
    })
}

/// One agy process, and once continued, the run so far: the last process's
/// text, outcome, exit and cut; every process's denials, usage, result
/// count, model evidence and leftovers.
struct AgyProcess {
    text: String,
    outcome: Outcome,
    denials: Denials,
    cut: Option<Cut>,
    /// `None` once any process's own spend is unknown (`AgyStream::own_usage`)
    /// or a continuation failed after it may have run: a partial sum would
    /// read as the whole.
    usage: Option<Usage>,
    /// The `result` events credited to the run; `None` once a continuation
    /// failed in a way that could hide one (one not confirmed to have
    /// established no turn).
    results: Option<u32>,
    status: crate::process::Exit,
    model_evidence: Option<u64>,
    session: Option<String>,
    leftovers: crate::contained::Leftovers,
    /// The last process's refusal (`refusal`), the run's verdict: a later
    /// process replaces it, including a continuation refused before its
    /// turn, whose verdict the run keeps beside the session it preserves.
    blocked: Option<Blocked>,
    /// The last process's stderr head, kept only when that process died
    /// with nothing else saying why (`death_stderr`).
    stderr: Option<String>,
}

impl AgyProcess {
    fn absorb(&mut self, next: AgyProcess) {
        let mut denials = std::mem::take(&mut self.denials);
        denials.absorb(next.denials);
        let mut leftovers = std::mem::take(&mut self.leftovers);
        leftovers.merge(next.leftovers);
        let usage = self
            .usage
            .take()
            .zip(next.usage)
            .and_then(|(sum, more)| sum.checked_add(&more));
        *self = AgyProcess {
            denials,
            leftovers,
            usage,
            results: self
                .results
                .zip(next.results)
                .and_then(|(a, b)| a.checked_add(b)),
            model_evidence: self.model_evidence.max(next.model_evidence),
            session: self.session.take(),
            ..next
        };
    }

    /// The run cannot be continued past its cut: it fails as unverified,
    /// its earlier output kept.
    fn fail(&mut self, reason: String) {
        errln!("agy: {reason}");
        self.cut = None;
        self.outcome.unverified = Some(reason);
    }

    fn finish(self, harness: Harness) -> RunOutput {
        let text = if !self.outcome.has_answer() && self.text.trim().is_empty() {
            self.outcome.placeholder(harness)
        } else if self.denials.continued > 0 {
            let calls = if self.denials.count == 1 {
                "call"
            } else {
                "calls"
            };
            let times = if self.denials.continued == 1 {
                "time"
            } else {
                "times"
            };
            format!(
                "(agy refused {} tool {calls}; hrafnar continued the session past the refusal \
                 {} {times}, and the refused calls did not run)\n{}",
                self.denials.count, self.denials.continued, self.text
            )
        } else {
            self.text
        };
        let digest = Digest {
            // Known even when `usage` is not, unless a failed continuation
            // may have printed a result nobody counted.
            turns: self.results,
            usage: self.usage,
            denials: self.denials,
            stderr: self.stderr,
            ..status_digest(self.status)
        };
        RunOutput {
            text,
            outcome: self.outcome,
            model_evidence: self.model_evidence,
            session_id: self.session,
            harness_home: None,
            transcript_span: None,
            digest: Some(digest),
            // agy names the requested model in `init`, which is the request
            // echoed, not evidence of what served it.
            served: Served::default(),
            leftovers: self.leftovers,
            blocked: self.blocked,
        }
    }
}

/// One agy process: one prompt line on stdin, the stream read to its end.
/// Every process shares the run's lease, so the marker outlives each one.
#[allow(clippy::too_many_arguments)]
async fn run_agy_process(
    launch: &super::LaunchSpec,
    start: &SessionStart,
    prompt: &str,
    permission_args: Vec<String>,
    lease: &Lease,
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
    admission: &Admission,
) -> Result<AgyProcess, NotEstablished> {
    let harness = Harness::Agy;
    let spec = ProcessSpec::new(
        admission,
        launch_args(start, &launch.settings.selection, permission_args),
        launch.root.as_path(),
        &default_env(),
        launch.settings.env.as_ref(),
        &[],
        Stdin::Pipe(prompt_line(prompt)),
    );
    let watch = if admission.check().version.as_deref() == Some("1.6.1")
        && let Some(dir) =
            crate::transcript::agy_dir(launch.settings.env.as_ref(), launch.root.as_path())
    {
        quota_watch::Watch::new(dir, start).await
    } else {
        None
    };
    let spawned = tokio::time::Instant::now();
    let (mut run, pipes) = Run::spawn(
        harness,
        &spec,
        start,
        LeaseUse::Shared(lease.clone()),
        runtime,
    )
    .map_err(NotEstablished::before_spawn)?;
    let decoded = std::sync::Arc::new(std::sync::Mutex::new(AgyStream::new(start.id())));
    // Every line is decoded as it arrives; nothing is read back from the
    // captured bytes, so the capture keeps none.
    let stdout_task = tokio::spawn(read_stream(
        pipes.stdout,
        Capture::head(new_shared_buf(), 0),
        AgyObserver {
            stream: std::sync::Arc::clone(&decoded),
            lease: lease.clone(),
        },
    ));
    let stdout_shared = new_shared_buf();
    let stderr_shared = new_shared_buf();
    let redactor = super::claude_token::Redactor::for_child(launch.settings.env.as_ref());
    let framed = std::sync::Arc::new(std::sync::Mutex::new(AgyStderr {
        redactor: redactor.clone(),
        ..AgyStderr::default()
    }));
    let stderr_task = tokio::spawn(read_stream(
        pipes.stderr,
        Capture::head(std::sync::Arc::clone(&stderr_shared), STDERR_CAPTURE_CAP),
        AgyStderrObserver {
            stderr: std::sync::Arc::clone(&framed),
        },
    ));
    run.track(&stdout_task);
    run.track(&stderr_task);
    run.launch(launched).await?;
    // Executor log lines carry no conversation id. Timing and silence
    // cannot distinguish the main conversation's refusal from a child's.
    let reaped = run
        .wait(async {
            tokio::select! {
                biased;
                quota = async {
                    match watch {
                        Some(watch) => watch.wait(&decoded, &framed).await,
                        None => std::future::pending().await,
                    }
                } => Reap::Quota(quota),
                quiet_secs = stall(&decoded, spawned, runtime.agy_stall_grace) => {
                    Reap::Stall(quiet_secs)
                }
            }
        })
        .await;
    let watchdog = match &reaped {
        Some(Reap::Quota(_)) => Some(WatchdogTermination::QuotaRefusal),
        Some(Reap::Stall(quiet_secs)) => Some(WatchdogTermination::Stalled {
            quiet_secs: *quiet_secs,
        }),
        None => None,
    }
    .map(Termination::Watchdog);
    let ended = run.finish().await;
    let status = ended.status;
    let leftovers = ended.leftovers;
    let interrupt_requested = ended.interrupt_requested;
    let stopped_by_signal = ended.stopped_by_signal;
    let _ = collect_reader(
        stdout_task,
        &stdout_shared,
        runtime.drain_grace,
        "agy stdout",
    )
    .await;
    let stderr_buf = collect_reader(
        stderr_task,
        &stderr_shared,
        runtime.drain_grace,
        "agy stderr",
    )
    .await;
    // Without the child's credentials before anything cuts it: the head
    // `interpret` quotes for a process that never started is cut there, and
    // a continuation's failure carries that quote past `invoke`'s redaction.
    let stderr = redactor.redact_cut(&String::from_utf8_lossy(&stderr_buf));
    let stream = decoded
        .lock()
        .map(|stream| stream.clone())
        .unwrap_or_default();
    let framed = framed
        .lock()
        .map(|framed| framed.clone())
        .unwrap_or_default();
    // Read before the outcome is settled, so nothing that later clears the
    // stated reason (an interrupt) can clear the refusal with it.
    let quota = match reaped {
        Some(Reap::Quota(quota)) => Some(quota),
        _ => None,
    };
    let blocked = refusal(&stream, &framed).or_else(|| {
        // A result produced by the signal can confirm the interruption.
        // A genuine result or conflicting stderr gets the normal verdict.
        let only_interrupted = stream
            .results
            .iter()
            .all(|result| result.finished_reason.as_deref() == Some("interrupted"));
        quota.filter(|_| {
            stream.quota_attributable()
                && only_interrupted
                && framed.whole()
                && framed.payloads.is_empty()
        })
    });
    let stdin_ok = ended.stdin.is_ok();
    let (text, outcome, denials, cut) = match interpret(
        &stream,
        &framed,
        &stderr,
        status.success() && watchdog.is_none(),
    ) {
        AgyTurn::Turn {
            text,
            outcome,
            denials,
            cut,
        } => (text, outcome, denials, cut),
        AgyTurn::NotStarted(detail) => {
            let error = if stopped_by_signal {
                anyhow::anyhow!(
                    "not started: hrafnar was signalled to stop before agy's init event"
                )
            } else {
                let error = match &watchdog {
                    Some(reason) => anyhow::anyhow!("agy did not start a turn: {reason}: {detail}"),
                    None => anyhow::anyhow!("agy did not start a turn: {detail}"),
                };
                match ended.stdin {
                    Err(write) => write.context(error.to_string()),
                    Ok(()) => error,
                }
            };
            return Err(NotEstablished::spawned(
                error,
                Spawned {
                    exit: status,
                    no_turn: stream.no_turn(),
                    stderr: Spawned::excerpt(&stderr, &redactor),
                    leftovers,
                    blocked,
                },
            ));
        }
    };
    let outcome = {
        let outcome = outcome.ended(interrupt_requested, stopped_by_signal, watchdog.clone());
        if outcome.interrupted() {
            Outcome {
                stated: None,
                unverified: None,
                ..outcome
            }
        } else {
            outcome
        }
    };
    // The process facts the stream cannot give: it exited 0 as a cut turn
    // does, took its whole prompt, was not ended by hrafnar, and its stderr
    // was read whole with no line dropped, so no `AGY_ERROR` line can have
    // gone unseen.
    let cut = cut.filter(|_| {
        status.success()
            && stdin_ok
            && watchdog.is_none()
            && !interrupt_requested
            && !stopped_by_signal
            && framed.whole()
    });
    let stderr = death_stderr(&outcome, blocked.as_ref(), &stderr, &redactor);
    Ok(AgyProcess {
        text,
        outcome,
        denials,
        cut,
        stderr,
        usage: stream.own_usage(interrupt_requested || stopped_by_signal || watchdog.is_some()),
        results: Some(u32::try_from(stream.results.len()).unwrap_or(u32::MAX)),
        status,
        model_evidence: stream.evidence.at(),
        session: start.result_id(stream.session.clone()),
        leftovers,
        blocked,
    })
}

enum Reap {
    Quota(Blocked),
    Stall(u64),
}

async fn stall(
    stdout: &std::sync::Mutex<AgyStream>,
    spawned: tokio::time::Instant,
    grace: std::time::Duration,
) -> u64 {
    let poll = (grace / 4).min(std::time::Duration::from_secs(1));
    loop {
        tokio::time::sleep(poll).await;
        let Ok(stream) = stdout.lock() else {
            continue;
        };
        // A silent active tool can still be doing legitimate work. A lost
        // line can be its start, until a result closes the turn.
        if !stream.active_tools.is_empty()
            || stream.unknown_active_tool
            || stream.skipped != stream.skipped_at_result
            || stream.read_failed
        {
            continue;
        }
        let quiet = stream.last_progress.unwrap_or(spawned).elapsed();
        if quiet >= grace {
            return quiet.as_secs();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "0bb64ad1-d49f-4ca4-92c4-03636a38478e";

    fn decode(requested: Option<&str>, lines: &[String]) -> AgyStream {
        let requested = requested.map(|id| SessionId::parse(id).expect("id"));
        let mut stream = AgyStream::new(requested.as_ref());
        for line in lines {
            stream.record(line.as_bytes());
        }
        stream.eof = true;
        stream
    }

    fn init(id: &str) -> String {
        format!(
            r#"{{"event":"init","conversation_id":"{id}","init":{{"model":"gemini-4-neon-low"}}}}"#
        )
    }

    fn step(index: u64, input: u64, cached: u64, output: u64, thinking: u64) -> String {
        format!(
            r#"{{"event":"step_update","step_update":{{"conversation_id":"{SID}","step_index":{index},"state":"DONE","step_type":"agent_response","usage":{{"input_tokens":{input},"output_tokens":{output},"thinking_tokens":{thinking},"cache_read_tokens":{cached},"total_tokens":{}}}}}}}"#,
            input + output
        )
    }

    fn result(body: &str) -> String {
        format!(r#"{{"event":"result","result":{{"conversation_id":"{SID}",{body}}}}}"#)
    }

    /// `text` as the reader frames it, read whole at `at`.
    fn framed_at(text: &str, at: std::time::SystemTime) -> AgyStderr {
        let mut stderr = AgyStderr::default();
        for line in text.split('\n') {
            stderr.record(line.as_bytes(), at);
        }
        stderr.eof = true;
        stderr
    }

    fn framed(text: &str) -> AgyStderr {
        framed_at(text, std::time::SystemTime::now())
    }

    fn interpret_text(stream: &AgyStream, stderr: &str, clean: bool) -> AgyTurn {
        interpret(stream, &framed(stderr), stderr, clean)
    }

    fn turn(stream: &AgyStream, stderr: &str, clean: bool) -> (String, Outcome, Denials) {
        match interpret_text(stream, stderr, clean) {
            AgyTurn::Turn {
                text,
                outcome,
                denials,
                ..
            } => (text, outcome, denials),
            AgyTurn::NotStarted(why) => panic!("not started: {why}"),
        }
    }

    fn cut_of(stream: &AgyStream, stderr: &str) -> Option<Cut> {
        match interpret_text(stream, stderr, true) {
            AgyTurn::Turn { cut, .. } => cut,
            AgyTurn::NotStarted(why) => panic!("not started: {why}"),
        }
    }

    fn tool(index: u64, name: &str, parameters: &str) -> String {
        format!(
            r#"{{"event":"step_update","step_update":{{"conversation_id":"{SID}","step_index":{index},"state":"DONE","step_type":"tool","tool_name":"{name}","tool_info":{{"name":"{name}","parameters":{parameters}}}}}}}"#
        )
    }

    const CUT: &str = r#""status":"SUCCESS","response":"","num_turns":1,"denied_actions":[{"action":"write_file","display_name":"Edit"}]"#;

    #[test]
    fn a_denial_cut_names_the_refused_call_only_when_its_category_matches() {
        // The captured shape: the edit step ends DONE with no output, and the
        // result names its category.
        let stream = decode(
            None,
            &[
                init(SID),
                tool(2, "run_command", r#"{"CommandLine":"git log -1"}"#),
                step(3, 10, 0, 5, 0),
                tool(4, "edit_file", r#"{"Path":"/x/deny.txt"}"#),
                result(CUT),
            ],
        );
        let cut = cut_of(&stream, "").expect("a cut turn");
        assert_eq!(cut.refused, ["write_file (Edit)"]);
        let call = cut.call.clone().expect("matching category");
        assert!(
            call.contains("edit_file") && call.contains("/x/deny.txt"),
            "{call}"
        );
        let prompt = continuation_prompt(&cut, &["run_command x".to_owned()]);
        for needle in [
            "edit_file",
            "write_file (Edit)",
            "Do not retry",
            "another tool",
            "run_command x",
        ] {
            assert!(prompt.contains(needle), "{needle}: {prompt}");
        }

        // A new file outside the roots is refused through `write_file` itself.
        let stream = decode(
            None,
            &[
                init(SID),
                tool(2, "write_file", r#"{"Path":"/out/new.txt"}"#),
                result(CUT),
            ],
        );
        let call = cut_of(&stream, "")
            .and_then(|cut| cut.call)
            .expect("write_file is in the write_file category");
        assert!(call.contains("/out/new.txt"), "{call}");

        // A last tool step of another category names no call.
        let stream = decode(
            None,
            &[
                init(SID),
                tool(2, "run_command", r#"{"CommandLine":"ls"}"#),
                result(CUT),
            ],
        );
        let cut = cut_of(&stream, "").expect("still a cut turn");
        assert_eq!(cut.call, None);
        assert!(continuation_prompt(&cut, &[]).starts_with("Your last tool call was refused"));
    }

    #[test]
    fn only_the_exact_denial_shape_on_a_whole_stream_is_continued() {
        let cut_shape = [init(SID), result(CUT)];
        assert!(cut_of(&decode(None, &cut_shape), "").is_some());
        // An AGY_ERROR beside it, a line skipped unread, a stream not read to
        // its end, a second result, text, an error or a finish reason: some
        // other failure, never continued.
        assert!(cut_of(&decode(None, &cut_shape), "AGY_ERROR: {}\n").is_none());
        let mut skipped = decode(None, &cut_shape);
        skipped.skipped = 1;
        assert!(cut_of(&skipped, "").is_none());
        let mut partial = decode(None, &cut_shape);
        partial.eof = false;
        assert!(cut_of(&partial, "").is_none());
        let twice = decode(None, &[init(SID), result(CUT), result(CUT)]);
        assert!(cut_of(&twice, "").is_none());
        // A bodiless result is a fault, not an absence.
        let bodiless = decode(
            None,
            &[init(SID), r#"{"event":"result"}"#.into(), result(CUT)],
        );
        assert!(cut_of(&bodiless, "").is_none());
        // A later result's new denials stay on the digest; a repeat does not
        // count twice.
        let later = decode(
            None,
            &[
                init(SID),
                result(CUT),
                result(
                    r#""status":"SUCCESS","response":"","denied_actions":[{"action":"write_file","display_name":"Edit"},{"action":"command"}]"#,
                ),
            ],
        );
        let (_, _, denials) = turn(&later, "", true);
        assert_eq!(denials.count, 2);
        // An unnamed tool step leaves no older call to blame.
        let unnamed = decode(
            None,
            &[
                init(SID),
                tool(2, "edit_file", r#"{"Path":"/old"}"#),
                r#"{"event":"step_update","step_update":{"conversation_id":"0bb64ad1-d49f-4ca4-92c4-03636a38478e","step_index":3,"state":"DONE","step_type":"tool"}}"#.into(),
                result(CUT),
            ],
        );
        assert_eq!(cut_of(&unnamed, "").expect("cut").call, None);
        for body in [
            r#""status":"SUCCESS","response":"done","denied_actions":[{"action":"command"}]"#,
            r#""status":"SUCCESS","denied_actions":[{"action":"command"}]"#,
            r#""status":"ERROR","response":"","denied_actions":[{"action":"command"}]"#,
            r#""status":"SUCCESS","response":"","error":"x","denied_actions":[{"action":"command"}]"#,
            r#""status":"SUCCESS","response":"","finished_reason":"error","denied_actions":[{"action":"command"}]"#,
            r#""status":"SUCCESS","response":""#,
        ] {
            assert!(
                cut_of(&decode(None, &[init(SID), result(body)]), "").is_none(),
                "{body}"
            );
        }
    }

    #[test]
    fn continued_turns_fold_denials_usage_and_counts_and_keep_the_first_id() {
        let process = |denied: u32, usage: Option<Usage>, answer: bool| AgyProcess {
            text: if answer {
                "report".into()
            } else {
                String::new()
            },
            outcome: if answer {
                Outcome::answered(Answer::Captured)
            } else {
                Outcome::no_answer().stated("cut".into())
            },
            denials: {
                let mut d = Denials::default();
                for _ in 0..denied {
                    d.push("write_file (Edit)");
                }
                d
            },
            cut: None,
            usage,
            results: Some(1),
            status: crate::process::Exit::Code(0),
            stderr: None,
            model_evidence: Some(u64::from(denied)),
            session: Some(SID.into()),
            leftovers: crate::contained::Leftovers::default(),
            blocked: (!answer).then(|| Blocked {
                auth_reason: None,
                kind: BlockKind::Quota,
                text: "cut".into(),
                reset: None,
            }),
        };
        let mut run = process(1, Usage::from_parts(10, 0, 0, 5, 0), false);
        run.absorb(process(0, Usage::from_parts(20, 0, 7, 5, 0), true));
        run.denials.continued = 1;
        let out = run.finish(Harness::Agy);
        assert!(out.outcome.has_answer() && !out.outcome.failed());
        // The verdict is the last process's: an earlier refusal is not kept.
        assert_eq!(out.blocked, None);
        assert!(
            out.text.starts_with("(agy refused 1 tool call;"),
            "{}",
            out.text
        );
        assert!(out.text.ends_with("report"));
        let digest = out.digest.expect("digest");
        assert_eq!(digest.turns, Some(2));
        assert_eq!(digest.usage, Usage::from_parts(30, 0, 7, 10, 0));
        assert_eq!(digest.denials.count, 1);
        let line = digest.denials.line().expect("denials line");
        assert!(
            line.contains("continued the session past them 1 time"),
            "{line}"
        );
        let summary = digest.summary(&out.outcome);
        assert_eq!(summary.denial_continuations, 1);
        assert_eq!(summary.denials(), digest.denials);
        assert_eq!(out.session_id.as_deref(), Some(SID));

        // One process with no step usage makes the total unknown, not partial.
        let mut run = process(1, Some(Usage::default()), false);
        run.absorb(process(0, None, true));
        let digest = run.finish(Harness::Agy).digest.expect("digest");
        assert_eq!(digest.usage, None);
        // The result count stays known beside it.
        assert_eq!(digest.turns, Some(2));
    }

    #[test]
    fn a_clean_result_is_an_answer_and_usage_is_the_invocations_steps() {
        let stream = decode(
            Some(SID),
            &[
                init(SID),
                step(1, 12487, 0, 162, 116),
                step(3, 2488, 10228, 128, 82),
                // A repeated update of a finished step bills once.
                step(3, 2488, 10228, 128, 82),
                result(
                    r#""status":"SUCCESS","response":"hi","num_turns":3,"usage":{"input_tokens":99999,"output_tokens":9999,"cache_read_tokens":99999}"#,
                ),
            ],
        );
        let (text, outcome, denials) = turn(&stream, "", true);
        assert_eq!(text, "hi");
        assert!(outcome.is_clean(), "{outcome:?}");
        assert!(denials.is_empty());
        assert_eq!(
            stream.own_usage(false),
            Usage::from_parts(12487 + 2488, 0, 10228, 290, 198),
            "a resume's steps, never the conversation's cumulative result usage"
        );
        assert_eq!(stream.session.as_deref(), Some(SID));
        assert!(stream.evidence.at().is_some());
    }

    /// The probed interrupt (agy 1.5.32): the cut response printed only
    /// text deltas, and its spend was on the interrupted result alone.
    #[test]
    fn own_usage_is_exact_or_unknown() {
        let interrupted = result(
            r#""status":"ERROR","error":"interrupted","finished_reason":"interrupted","response":"1","usage":{"input_tokens":12462,"output_tokens":1348,"thinking_tokens":40,"cache_read_tokens":0}"#,
        );
        let cut_spend = Usage::from_parts(12462, 0, 0, 1348, 40);
        // A fresh conversation's running total started at zero: exact, even
        // interrupted and even when hrafnar sent the signal.
        let fresh = decode(None, &[init(SID), interrupted.clone()]);
        assert_eq!(fresh.own_usage(true), cut_spend);
        // A resume cannot subtract the total it started from, and its steps
        // miss the cut response.
        let resumed = decode(
            Some(SID),
            &[init(SID), step(1, 10, 0, 5, 0), interrupted.clone()],
        );
        assert_eq!(
            resumed.own_usage(false),
            None,
            "a partial sum is not the whole"
        );
        let answered = [
            init(SID),
            step(1, 10, 0, 5, 0),
            result(r#""status":"SUCCESS","response":"x""#),
        ];
        assert!(decode(Some(SID), &answered).own_usage(false).is_some());
        assert_eq!(decode(Some(SID), &answered).own_usage(true), None);
        for finished in [
            r#""finished_reason":"print_timeout""#,
            r#""finished_reason":"error""#,
        ] {
            let stream = decode(
                Some(SID),
                &[
                    init(SID),
                    step(1, 10, 0, 5, 0),
                    result(&format!(r#""status":"SUCCESS","response":"x",{finished}"#)),
                ],
            );
            assert_eq!(stream.own_usage(false), None, "{finished}");
        }
        // A finished response with no readable usage breaks the sum.
        let unpriced = step(2, 1, 0, 1, 0).replace("input_tokens", "in_tokens");
        let stream = decode(
            Some(SID),
            &[
                init(SID),
                step(1, 10, 0, 5, 0),
                unpriced,
                result(r#""status":"SUCCESS","response":"x""#),
            ],
        );
        assert_eq!(stream.own_usage(false), None);
        // So does a response that never finished, and a later finished
        // update of a response repairs it.
        let active = step(2, 1, 0, 1, 0).replace("DONE", "ACTIVE");
        let lines = [
            init(SID),
            step(1, 10, 0, 5, 0),
            active,
            result(r#""status":"SUCCESS","response":"x""#),
        ];
        assert_eq!(decode(Some(SID), &lines).own_usage(false), None);
        let mut repaired = lines.to_vec();
        repaired.insert(3, step(2, 1, 0, 1, 0));
        assert_eq!(
            decode(Some(SID), &repaired).own_usage(false),
            Usage::from_parts(11, 0, 0, 6, 0)
        );
        // A fresh result with no total falls back to its steps.
        assert_eq!(
            decode(None, &repaired).own_usage(false),
            Usage::from_parts(11, 0, 0, 6, 0)
        );
        // No result, two results, or a stream not read to its end: unknown.
        let died = decode(None, &[init(SID), step(1, 10, 0, 5, 0)]);
        assert_eq!(died.own_usage(false), None);
        let twice = decode(None, &[init(SID), interrupted.clone(), interrupted.clone()]);
        assert_eq!(twice.own_usage(false), None);
        let mut cut_off = decode(None, &[init(SID), interrupted]);
        cut_off.eof = false;
        assert_eq!(cut_off.own_usage(false), None);
    }

    #[test]
    fn overflowing_agy_usage_is_unknown() {
        let fresh = decode(
            None,
            &[
                init(SID),
                step(1, 10, 0, 5, 0),
                result(&format!(
                    r#""status":"SUCCESS","response":"x","usage":{{"input_tokens":{},"cache_read_tokens":1,"output_tokens":5}}"#,
                    u64::MAX
                )),
            ],
        );
        assert_eq!(fresh.own_usage(false), None);

        let resumed = decode(
            Some(SID),
            &[
                init(SID),
                step(1, 0, 0, u64::MAX, 0),
                step(2, 10, 0, 1, 0),
                result(r#""status":"SUCCESS","response":"x""#),
            ],
        );
        assert_eq!(resumed.own_usage(false), None);
    }

    #[test]
    fn a_denial_cut_turn_reported_as_success_is_a_stated_failure() {
        let stream = decode(
            None,
            &[
                init(SID),
                step(1, 12487, 0, 162, 116),
                result(
                    r#""status":"SUCCESS","response":"","num_turns":1,"denied_actions":[{"action":"write_file","display_name":"Edit"}]"#,
                ),
            ],
        );
        let (_, outcome, denials) = turn(&stream, "", true);
        assert!(!outcome.has_answer());
        assert!(outcome.failed());
        let stated = outcome.stated_failure().expect("agy's own account");
        assert!(
            stated.contains("permission denial: write_file (Edit)"),
            "{stated}"
        );
        assert_eq!(denials.count, 1);
    }

    #[test]
    fn a_malformed_denial_list_cannot_pass_as_none() {
        let stream = decode(
            None,
            &[
                init(SID),
                result(r#""status":"SUCCESS","response":"done","denied_actions":"write_file""#),
            ],
        );
        let (_, outcome, _) = turn(&stream, "", true);
        assert!(!outcome.has_answer());
        assert!(
            outcome
                .unverified
                .expect("protocol")
                .contains("malformed result")
        );
    }

    #[test]
    fn empty_success_unknown_status_and_missing_status_are_unverified() {
        for (body, needle) in [
            (r#""status":"SUCCESS","response":"  ""#, "no response text"),
            (r#""status":"SUCCESS""#, "no response text"),
            (r#""status":"MAYBE","response":"x""#, "unknown status"),
            (r#""response":"x""#, "no status"),
            (
                r#""status":"SUCCESS","response":"x","finished_reason":"novel""#,
                "unknown reason",
            ),
        ] {
            let stream = decode(None, &[init(SID), result(body)]);
            let (_, outcome, _) = turn(&stream, "", true);
            assert!(!outcome.has_answer(), "{body}");
            let why = outcome.unverified.expect("diagnosed");
            assert!(why.contains(needle), "{body}: {why}");
        }
    }

    #[test]
    fn stated_endings_keep_every_fact() {
        let stream = decode(
            None,
            &[
                init(SID),
                result(
                    r#""status":"ERROR","error":"interrupted","finished_reason":"interrupted","response":"partial""#,
                ),
            ],
        );
        let (text, outcome, _) = turn(&stream, "error: interrupted\n", false);
        assert_eq!(text, "partial");
        assert_eq!(outcome.stopped.expect("stop").kind, StopKind::Cancelled);
        assert_eq!(outcome.stated.as_deref(), Some("interrupted"));

        let stream = decode(
            None,
            &[
                init(SID),
                result(
                    r#""status":"ERROR","finished_reason":"error","denied_actions":[{"action":"command"}]"#,
                ),
            ],
        );
        let (_, outcome, denials) = turn(&stream, "", false);
        let stated = outcome.stated.expect("stated");
        assert!(stated.contains("permission denial: command"), "{stated}");
        assert!(stated.contains("on an error"), "{stated}");
        assert_eq!(denials.count, 1);

        let stream = decode(None, &[init(SID)]);
        let (_, outcome, _) = turn(
            &stream,
            "noise\nAGY_ERROR: {\"status\":\"UNAVAILABLE\",\"retryable\":true}\n",
            false,
        );
        assert!(
            outcome
                .stated
                .expect("payload kept verbatim")
                .contains("{\"status\":\"UNAVAILABLE\",\"retryable\":true}")
        );
    }

    #[test]
    fn a_missing_result_is_a_death_or_a_broken_contract() {
        let stream = decode(None, &[init(SID), step(1, 10, 0, 5, 0)]);
        let (_, died, _) = turn(&stream, "", false);
        assert!(!died.has_answer());
        assert!(
            died.stated.is_none() && died.unverified.is_none(),
            "{died:?}"
        );
        let (_, clean, _) = turn(&stream, "", true);
        assert!(
            clean
                .unverified
                .expect("contract")
                .contains("without a result")
        );
    }

    /// A death's stderr is its only account, so the digest keeps its head;
    /// any other account of the turn, or a clean exit, keeps none.
    #[test]
    fn only_a_death_keeps_its_stderr() {
        let none = super::super::claude_token::Redactor::default();
        let death_stderr = |outcome: &Outcome, blocked: Option<&Blocked>, stderr: &str| {
            death_stderr(outcome, blocked, stderr, &none)
        };
        let trace = "panic: boom\n  at main\n";
        let dead = Outcome::no_answer();
        assert_eq!(
            death_stderr(&dead, None, trace).as_deref(),
            Some("panic: boom\n  at main")
        );
        assert_eq!(death_stderr(&dead, None, "  \n"), None);
        // A watchdog's kill saw only silence: it explains nothing.
        let stalled = Outcome::no_answer().ended(
            false,
            false,
            Some(Termination::Watchdog(WatchdogTermination::Stalled {
                quiet_secs: 9,
            })),
        );
        assert!(death_stderr(&stalled, None, trace).is_some());
        let explained = [
            Outcome::answered(Answer::Captured),
            Outcome::no_answer().stated("quota".into()),
            Outcome::no_answer().unverified("two results".into()),
            Outcome::no_answer().stop(Stop::new(StopKind::Other, "print_timeout")),
            Outcome::no_answer().ended(true, false, None),
            Outcome::no_answer().ended(
                false,
                true,
                Some(Termination::Stop(crate::supervisor::StopCause::Signal)),
            ),
        ];
        for outcome in &explained {
            assert_eq!(death_stderr(outcome, None, trace), None, "{outcome:?}");
        }
        let refused = Blocked {
            auth_reason: Some(crate::harness::AuthReason::MissingLogin),
            kind: BlockKind::Auth,
            text: "x".into(),
            reset: None,
        };
        assert_eq!(death_stderr(&dead, Some(&refused), trace), None);
    }

    /// A lost line on either stream could have vetoed the answer, so a
    /// `SUCCESS` beside one is unverified; a stream merely not read to its
    /// end (a leftover process holding the pipe) loses nothing agy wrote.
    #[test]
    fn a_lost_line_unseats_an_answer_but_a_missing_end_does_not() {
        let answered = decode(
            None,
            &[init(SID), result(r#""status":"SUCCESS","response":"done""#)],
        );
        let interpret_with =
            |stream: &AgyStream, stderr: &AgyStderr| match interpret(stream, stderr, "", true) {
                AgyTurn::Turn { outcome, .. } => outcome,
                AgyTurn::NotStarted(why) => panic!("not started: {why}"),
            };
        let whole = framed("");
        assert!(interpret_with(&answered, &whole).has_answer());
        let mut open = answered.clone();
        open.eof = false;
        let mut unended = whole.clone();
        unended.eof = false;
        assert!(interpret_with(&open, &unended).has_answer());

        let mut skipped = answered.clone();
        skipped.skipped = 1;
        let mut failed = answered.clone();
        failed.read_failed = true;
        let mut stderr_skipped = whole.clone();
        stderr_skipped.skipped = 1;
        let mut stderr_failed = whole.clone();
        stderr_failed.read_failed = true;
        for (stream, stderr) in [
            (&skipped, &whole),
            (&failed, &whole),
            (&answered, &stderr_skipped),
            (&answered, &stderr_failed),
        ] {
            let outcome = interpret_with(stream, stderr);
            assert!(!outcome.has_answer());
            assert!(
                outcome
                    .unverified
                    .as_deref()
                    .is_some_and(|u| u.contains("not read whole")),
                "{outcome:?}"
            );
        }
    }

    /// A pre-`init` stderr quote is cut from text already without the
    /// child's credentials, so a value straddling the cut leaves no head.
    #[test]
    fn a_pre_init_quote_is_redacted_before_it_is_cut() {
        let secret = "sk-ant-api03-0123456789abcdefghijklmnopqrstuvwxyz";
        let env = std::collections::BTreeMap::from([(
            super::super::credentials::API_KEY_VAR.to_owned(),
            secret.to_owned(),
        )]);
        let redactor = super::super::claude_token::Redactor::for_child(Some(&env));
        let raw = format!("{}{secret}", "x".repeat(AGY_DETAIL_MAX - 10));
        let head = redactor.redact_cut(&raw);
        let stream = decode(None, &[]);
        let AgyTurn::NotStarted(detail) = interpret(&stream, &framed(""), &head, false) else {
            panic!("expected no turn");
        };
        assert!(!detail.contains(&secret[..10]), "{detail}");
    }

    #[test]
    fn identity_must_match_before_anything_is_credited() {
        let other = "11111111-2222-4333-8444-555555555555";
        // A resume whose init names another conversation establishes nothing.
        let stream = decode(Some(SID), &[init(other), step(1, 10, 0, 5, 0)]);
        assert!(stream.session.is_none());
        assert!(stream.own_usage(false).is_none());
        match interpret_text(&stream, "", true) {
            AgyTurn::NotStarted(why) => assert!(why.contains("not the requested"), "{why}"),
            AgyTurn::Turn { .. } => panic!("a foreign conversation is not this session"),
        }
        // Lines naming another conversation after init are not counted and
        // fail verification.
        let stream = decode(
            None,
            &[
                init(SID),
                step(1, 10, 0, 5, 0).replace(SID, other),
                init(other),
                result(r#""status":"SUCCESS","response":"x""#),
            ],
        );
        assert!(stream.own_usage(false).is_none());
        let (_, outcome, _) = turn(&stream, "", true);
        assert!(!outcome.has_answer());
        let why = outcome.unverified.expect("protocol");
        assert!(why.contains("second init"), "{why}");
        assert!(why.contains(other), "{why}");
        // No init at all: nothing started, stderr is the reason.
        match interpret_text(&decode(None, &[]), "error: unknown flag\n", false) {
            AgyTurn::NotStarted(why) => assert!(why.contains("unknown flag"), "{why}"),
            AgyTurn::Turn { .. } => panic!("no init"),
        }
    }

    #[test]
    fn two_results_for_one_prompt_never_answer() {
        let stream = decode(
            None,
            &[
                init(SID),
                result(
                    r#""status":"SUCCESS","response":"","denied_actions":[{"action":"write_file"}]"#,
                ),
                result(
                    r#""status":"SUCCESS","response":"later","denied_actions":[{"action":"write_file"}]"#,
                ),
            ],
        );
        let (_, outcome, _) = turn(&stream, "", true);
        assert!(!outcome.has_answer());
        assert!(outcome.unverified.expect("protocol").contains("2 results"));
    }

    #[test]
    fn argv_and_prompt_line() {
        let model = ModelSpec::new(Harness::Agy, None, None, &[]);
        assert_eq!(
            launch_args(&SessionStart::Fresh { id: None }, &model, Vec::new()),
            [
                "--no-server",
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
                "--model",
                AGY_DEFAULT_MODEL,
                "-p="
            ]
        );
        let resume = SessionStart::Resume(SessionId::parse(SID).expect("id"));
        assert_eq!(
            launch_args(&resume, &model, Vec::new())[..2],
            ["--conversation", SID]
        );
        let line = prompt_line("a \"quoted\"\nprompt");
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
        let value: serde_json::Value = serde_json::from_slice(&line).expect("json");
        assert_eq!(value["event"], "user");
        assert_eq!(value["message"]["content"], "a \"quoted\"\nprompt");
    }

    /// agy 1.6.1's quota payload as recorded, with its duration swapped.
    fn quota_payload(resets: &str) -> String {
        format!(
            r#"AGY_ERROR: {{"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in {resets}.","status":"RESOURCE_EXHAUSTED","error_code":429,"code_kind":"http","retryable":true,"error_id":"c91a9221"}}"#
        )
    }

    fn quota_turn() -> AgyStream {
        decode(
            None,
            &[
                init(SID),
                result(
                    r#""status":"ERROR","error":"Individual quota reached.","finished_reason":"error""#,
                ),
            ],
        )
    }

    const AT: u64 = 1_797_501_143;

    fn at() -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(AT)
    }

    #[test]
    fn a_quota_payload_is_quota_with_a_reset_anchored_where_it_was_read() {
        let stream = quota_turn();
        // One payload, the recorded shape.
        let one = framed_at(&quota_payload("2h50m40s"), at());
        let blocked = refusal(&stream, &one).expect("quota");
        assert_eq!(blocked.kind, BlockKind::Quota);
        assert!(
            blocked
                .text
                .starts_with("RESOURCE_EXHAUSTED (code 429): Individual quota reached.")
        );
        assert_eq!(
            blocked.reset,
            Some(Reset {
                at: AT + 2 * 3600 + 50 * 60 + 40,
                basis: Basis::Estimated
            })
        );
        // Two agreeing: the last one's text and reset.
        let two = framed_at(
            &format!("{}\n{}\n", quota_payload("3h"), quota_payload("47m47s")),
            at(),
        );
        let blocked = refusal(&stream, &two).expect("quota");
        assert!(
            blocked.text.ends_with("Resets in 47m47s."),
            "{}",
            blocked.text
        );
        assert_eq!(blocked.reset.map(|r| r.at), Some(AT + 47 * 60 + 47));
        // Other stderr lines around them change nothing.
        let noisy = framed_at(&format!("warming up\n{}\nbye\n", quota_payload("5s")), at());
        assert_eq!(
            refusal(&stream, &noisy).and_then(|b| b.reset).map(|r| r.at),
            Some(AT + 5)
        );
    }

    #[test]
    fn a_quota_reset_needs_the_exact_duration_shape_and_never_costs_the_verdict() {
        for resets in [
            "",
            "soon",
            "40s3m",
            "2h 3m",
            "1.5s",
            "3d",
            "18446744073709551615h",
        ] {
            let stderr = framed_at(&quota_payload(resets), at());
            let blocked = refusal(&quota_turn(), &stderr).expect("still quota");
            assert_eq!(blocked.reset, None, "{resets:?}");
        }
        // A reset past the end of time is unknown, not wrapped.
        let stderr = framed_at(&quota_payload("18446744073709551615s"), at());
        assert_eq!(refusal(&quota_turn(), &stderr).expect("quota").reset, None);
        assert_eq!(resets_in("Resets in 1h2m3s."), Some(3723));
        assert_eq!(resets_in("Resets in 7m."), Some(420));
    }

    #[test]
    fn any_payload_off_the_quota_shape_or_any_doubt_about_the_read_leaves_it_unclassified() {
        let stream = quota_turn();
        let quota = quota_payload("1h");
        let other = r#"AGY_ERROR: {"short_error":"UNAVAILABLE (code 503): overloaded","status":"UNAVAILABLE","error_code":503}"#;
        let not_quota = [
            // Two disagreeing.
            format!("{quota}\n{other}"),
            format!("{other}\n{quota}"),
            // A truncated payload line, or one that is not JSON.
            quota[..quota.len() - 20].to_owned(),
            "AGY_ERROR: not json".to_owned(),
            // The right status with the wrong code, or a different literal.
            quota.replace("\"error_code\":429", "\"error_code\":503"),
            quota.replace(
                "429): Individual quota reached.",
                "429): Project quota reached.",
            ),
            // No payload at all.
            "Individual quota reached.".to_owned(),
        ];
        for text in &not_quota {
            assert_eq!(refusal(&stream, &framed(text)), None, "{text}");
        }
        // A read that did not reach EOF, or a line dropped over the cap.
        let mut cut_off = framed(&quota);
        cut_off.eof = false;
        assert_eq!(refusal(&stream, &cut_off), None);
        let mut dropped = framed(&quota);
        dropped.skipped = 1;
        assert_eq!(refusal(&stream, &dropped), None);
        // Invalid UTF-8 after the marker is a malformed payload, not a
        // line to pass over.
        let mut bytes = framed(&quota);
        bytes.record(b"AGY_ERROR: {\"status\":\"\xff\"}", at());
        assert_eq!(refusal(&stream, &bytes), None);
    }

    #[test]
    fn stdout_vetoes_a_quota_only_on_a_broken_contract_or_another_conversation() {
        let stderr = framed(&quota_payload("1h"));
        // A nominal success beside a valid payload is still quota.
        let success = decode(
            None,
            &[init(SID), result(r#""status":"SUCCESS","response":"done""#)],
        );
        assert!(refusal(&success, &stderr).is_some());
        let other = "11111111-2222-4333-8444-555555555555";
        let vetoed = [
            // A result of another conversation.
            decode(
                None,
                &[init(SID), result(r#""status":"ERROR""#).replace(SID, other)],
            ),
            // A second init.
            decode(
                None,
                &[init(SID), init(other), result(r#""status":"ERROR""#)],
            ),
            // Two results for one prompt.
            decode(
                None,
                &[
                    init(SID),
                    result(r#""status":"ERROR""#),
                    result(r#""status":"ERROR""#),
                ],
            ),
            // Output of a conversation before any was established.
            decode(None, &[result(r#""status":"ERROR""#), init(SID)]),
        ];
        for stream in &vetoed {
            assert_eq!(refusal(stream, &stderr), None);
        }
        // agy's own pre-init result with an empty id is not another
        // conversation.
        let empty = decode(
            None,
            &[r#"{"event":"result","result":{"conversation_id":"","status":"ERROR"}}"#.to_owned()],
        );
        assert!(refusal(&empty, &stderr).is_some());
    }

    #[test]
    fn the_missing_login_is_auth_only_in_agys_exact_shape_before_any_turn() {
        let nothing = decode(None, &[]);
        let two_lines = format!("{AGY_AUTH_LINE}\n{AGY_AUTH_TRAILER}\n");
        for text in [format!("{AGY_AUTH_LINE}\n"), two_lines.clone()] {
            let blocked = refusal(&nothing, &framed(&text)).expect("auth");
            assert_eq!(
                blocked,
                Blocked {
                    auth_reason: Some(crate::harness::AuthReason::MissingLogin),
                    kind: BlockKind::Auth,
                    text: AGY_AUTH_LINE.to_owned(),
                    reset: None
                }
            );
        }
        let not_auth = [
            "Error: authentication required. Run agy to sign in.\n".to_owned(),
            format!("{AGY_AUTH_TRAILER}\n{AGY_AUTH_LINE}\n"),
            format!("{two_lines}something else\n"),
            format!("{AGY_AUTH_LINE}\n{}\n", quota_payload("1h")),
            format!("note: {AGY_AUTH_LINE}\n"),
        ];
        for text in &not_auth {
            // The quota shape is classified on its own terms: a payload
            // beside the login line is a quota refusal, never an auth one.
            let verdict = refusal(&nothing, &framed(text));
            assert!(
                verdict.as_ref().is_none_or(|b| b.kind == BlockKind::Quota),
                "{text}"
            );
        }
        let beside_quota = format!("{AGY_AUTH_LINE}\n{}\n", quota_payload("1h"));
        assert_eq!(
            refusal(&nothing, &framed(&beside_quota)).map(|b| b.kind),
            Some(BlockKind::Quota)
        );
        // Anything on stdout, or stdout not read whole, could have been a
        // turn: no confirmed no-turn, no verdict.
        let printed = decode(None, &["banner".to_owned()]);
        assert_eq!(refusal(&printed, &framed(&two_lines)), None);
        let mut unread = decode(None, &[]);
        unread.eof = false;
        assert_eq!(refusal(&unread, &framed(&two_lines)), None);
        let mut short = framed(&two_lines);
        short.eof = false;
        assert_eq!(refusal(&nothing, &short), None);
        // After init it is not the startup refusal.
        let started = decode(None, &[init(SID)]);
        assert_eq!(refusal(&started, &framed(&two_lines)), None);
    }

    #[test]
    fn a_quota_turns_stated_reason_still_quotes_the_first_payload() {
        let stderr = format!("{}\n", quota_payload("1h"));
        let (_, outcome, _) = turn(&quota_turn(), &stderr, false);
        let stated = outcome.stated.expect("stated");
        assert!(stated.contains("AGY_ERROR: {\"short_error\""), "{stated}");
    }
}
