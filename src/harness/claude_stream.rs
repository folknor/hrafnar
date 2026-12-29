//! Pure decoding of the Claude-compatible stream-json format, which both
//! Claude Code and maki print under `-p --output-format stream-json`.
//! Adapters own argv, readiness publication and harness-specific termination
//! policy; what differs in *reading* the stream is the `Dialect`.
//!
//! The stream opens with a `system`/`init` event naming the session and ends
//! in a `result` object, whatever the outcome; that last result alone
//! decides the answer (`ClaudeMetrics::conclude`). How the outcome maps onto
//! `HarnessResult`:
//!
//! - **An answer**: `Ok`, session id kept.
//! - **A result that is not an answer**: `Ok` with the session id and a stated
//!   or unverified reason. A reason the harness gave is `stated`; one hrafnar
//!   inferred (a missing flag) is `unverified`, so it is never passed off as
//!   the harness's account.
//! - **No result, after `init`**: the session exists, so the adapter returns
//!   `Ok` with a death digest and the id, as codex's deaths do.
//! - **No result, before `init`**: nothing ran, an `Err`.
//!
//! The result that decides is the last line whose `type` says `result`, kept
//! as the live reader met it. No earlier result stands in for it: not when
//! its fields cannot be read, and not when the harness went on working after
//! it without closing that turn. Either is `unverified`, since an earlier
//! turn's account is not the run's. Nor is a result claude calls a success an
//! answer while background work it started has ended or runs on without the
//! model having read it (`Background`). The credential verdict is read from that
//! same result and returned inside its outcome, so the two cannot describe
//! different turns.
//!
//! An answer followed by a non-zero exit stays an answer with the observed
//! status recorded; that status is not a stated reason. The exit code decides
//! nothing for maki either: a provider failure exits 0 with `is_error: true`,
//! and a setup failure exits 1 with nothing on stdout.
//!
//! Metrics come from every `result` event, not only the last: `modelUsage`
//! keys are unioned into the served model, and cost, usage and turn counts
//! are summed. maki writes no `modelUsage`, and the model in its other events
//! is the one it requested, so nothing is recorded as served for maki.
//!
//! Tool calls the permission gate refused are collected from the same lines
//! (`denials_in` for claude, `maki_denials` for maki) and reported in the
//! digest beside the outcome. They never decide it: a run that hit a closed
//! gate and still answered keeps its answer, since discarding it would throw
//! away real work.
use super::claude_token::Redactor;
use super::*;

const CLAUDE_DETAIL_MAX: usize = 2000;

/// Which program wrote a Claude-compatible stream. The wire shape is shared;
/// the meaning of some fields is not, so every reading that differs is an
/// exhaustive match here rather than a harness-name check at the call site.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Dialect {
    #[default]
    Claude,
    Maki,
}

impl Dialect {
    pub(super) fn harness(self) -> Harness {
        match self {
            Dialect::Claude => Harness::Claude,
            Dialect::Maki => Harness::Maki,
        }
    }

    /// The reported run cost, as `Served::cost_usd` means it: what the
    /// harness reported. maki always writes `total_cost_usd` and writes `0.0`
    /// for a model it has no price for, so its zero cannot be told from a free
    /// run and is recorded as unknown. A positive maki total is kept as
    /// reported; it omits any turn maki could not price, subagents included.
    fn reported_cost(self, cost: Option<f64>) -> Option<f64> {
        match self {
            Dialect::Claude => cost,
            Dialect::Maki => cost.filter(|c| *c != 0.0),
        }
    }
}

#[derive(Default, Clone)]
pub(super) struct ClaudeMetrics {
    dialect: Dialect,
    /// Denials quote tool input, cut short, so the run's token has to leave
    /// them before they are described.
    redactor: Redactor,
    /// The `num_turns` of every `result` seen, summed; `turn_count` says
    /// whether the sum is the whole count.
    pub(super) turns: u32,
    /// A `result` arrived without a readable `num_turns`, so `turns` is a
    /// subtotal for the rest of the invocation.
    turns_missing: bool,
    /// How many `result` events were seen at all, usage or not.
    turn_results: u32,
    /// The sum of the results read so far. Once a result has unreadable
    /// usage or the sum overflows, later results cannot restore it.
    usage: Option<Usage>,
    /// Whether every `result` the stream printed was read. Counting what
    /// was recognised cannot see a result that was not.
    results_read: ResultsRead,
    background: Background,
    models: std::collections::BTreeSet<String>,
    cost_usd: Option<f64>,
    auth: AuthEvidence,
    /// claude's events since the last result, for the reset of a usage limit.
    interval: ResetInterval,
    /// The last line that says it is a `result`: the one the outcome and the
    /// credential verdict are both read from (`conclude`).
    last_result: Option<LastResult>,
    /// Last real main-agent text, separate from a terminal refusal's text.
    interim: String,
    /// The last main-agent message since the last result, while nothing shows
    /// the model went on working after it (`Reply`).
    reply: Option<Reply>,
    /// The last line that was not blank, kept only until a result arrives:
    /// it is what the error for a run without one quotes.
    last_line: Vec<u8>,
    ledger: LedgerEvidence,
    pub(super) denials: Denials,
    /// claude's `tool_use_id`s already counted, so a refusal reported twice
    /// (a later `result` repeating an earlier one's list) is counted once.
    denied_ids: std::collections::BTreeSet<String>,
    maki_denials: super::maki_denials::MakiDenials,
    /// When the last main-agent `assistant` event with content and no error
    /// arrived: the model answered a request, so the session's prompt cache
    /// was written then (`ModelEvidence`). Stamped on receipt, which is as
    /// close to the model's response as the stream gets.
    pub(super) model_evidence: crate::harness::ModelEvidence,
    /// The version claude's first `init` stated (`Served::reported_version`).
    reported_version: Option<String>,
}

/// The longest version claude may state of itself that is recorded.
const REPORTED_VERSION_MAX: usize = 64;

/// The version a claude `init` event states as `claude_code_version`, when
/// it is fit to record: short, printable text.
fn reported_version(line: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Init {
        #[serde(rename = "type")]
        kind: String,
        subtype: String,
        claude_code_version: String,
    }
    let init: Init = serde_json::from_slice(line).ok()?;
    let version = init.claude_code_version;
    let fit = !version.is_empty()
        && version.len() <= REPORTED_VERSION_MAX
        && version.chars().all(|c| c == ' ' || c.is_ascii_graphic());
    (init.kind == "system" && init.subtype == "init" && fit).then_some(version)
}

/// One refused call: its `tool_use_id` when the stream gave one, and a short
/// description (the tool, and the command or path it was refused for).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Denial {
    pub(super) id: Option<String>,
    pub(super) description: String,
}

/// The refused tool calls one line of claude's stream reports: the `result`
/// object's `permission_denials` array, entries
/// `{tool_name, tool_use_id, tool_input}`.
pub(super) fn denials_in(redactor: &Redactor, line: &[u8]) -> Vec<Denial> {
    // Cheap rejection first: almost no line mentions a denial, and every
    // line of the run passes through here.
    let marker = b"permission_denials";
    if !line.windows(marker.len()).any(|w| w == marker) {
        return Vec::new();
    }
    let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else {
        return Vec::new();
    };
    if event.get("type").and_then(|t| t.as_str()) != Some("result") {
        return Vec::new();
    }
    event
        .get("permission_denials")
        .and_then(|d| d.as_array())
        .map(|entries| entries.iter().map(|e| claude_denial(redactor, e)).collect())
        .unwrap_or_default()
}

/// The input field that says what a refused call would have touched, in the
/// order a reader most wants it.
const DENIAL_SUBJECT_KEYS: [&str; 5] = ["command", "file_path", "path", "url", "pattern"];

fn claude_denial(redactor: &Redactor, entry: &serde_json::Value) -> Denial {
    // The id as claude gave it: calls are told apart by it, and it is never
    // shown. Everything after describes the call.
    let id = entry
        .get("tool_use_id")
        .and_then(|i| i.as_str())
        .map(str::to_string);
    let mut entry = entry.clone();
    redactor.redact_json(&mut entry);
    let Some(tool) = entry.get("tool_name").and_then(|t| t.as_str()) else {
        // An entry in a shape this does not know is still a denial: count
        // it, and show what it said.
        let description = match entry.as_str() {
            Some(s) => s.to_string(),
            None => entry.to_string(),
        };
        return Denial { id, description };
    };
    let subject = entry.get("tool_input").and_then(|input| {
        DENIAL_SUBJECT_KEYS
            .iter()
            .find_map(|key| input.get(*key).and_then(|v| v.as_str()))
    });
    let description = match subject {
        Some(subject) => format!("{tool} ({})", one_line(subject)),
        None => tool.to_string(),
    };
    Denial { id, description }
}

/// A multi-line command or reason folded onto the digest's one line.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Claude's per-result usage deltas, and the evidence of how much of the run
/// they cover (`UsageLedger::partial_reasons`).
///
/// The coverage evidence is the ledger's own, read from the same lines but
/// never from another reader's verdict: `AuthEvidence::skipped` fires on any
/// line whose fields do not fit the auth reader's shape, such as claude's
/// `system`/`permission_denied` event with its string `message`, and such a
/// line cannot hide a delta. The question here is only whether a line could
/// have been a `result` this reader did not count.
#[derive(Default, Clone)]
struct LedgerEvidence {
    models: std::collections::BTreeMap<String, crate::harness::ModelUsage>,
    /// Result events seen, readable or not, and how many carried a delta.
    results: u32,
    deltas: u32,
    /// The `result_index` the next result must carry.
    next_index: u64,
    /// Indexes already counted, so a repeated result is counted once.
    seen: std::collections::BTreeSet<u64>,
    /// Failed checks so far, except the tail, which a later result clears.
    reasons: std::collections::BTreeSet<crate::harness::PartialReason>,
    /// An event other than a result came after the last result: work whose
    /// usage no result has stated.
    after_result: bool,
    /// The stream reached end of file.
    ended: bool,
}

impl LedgerEvidence {
    fn fail(&mut self, reason: crate::harness::PartialReason) {
        self.reasons.insert(reason);
    }

    /// A line that is not a result: work, or a notice, either way after the
    /// last result if one came before it.
    fn non_result(&mut self) {
        if self.results > 0 {
            self.after_result = true;
        }
    }

    /// A line `LedgerEvent` could not decode, classified by its envelope: a
    /// `result` whose index or delta is unreadable, an ordinary event whose
    /// other fields do not fit (harmless to coverage, but still a tail after
    /// the last result), or a line with no usable `type`, which may have
    /// been a damaged result.
    fn undecoded(&mut self, line: &[u8]) {
        let kind = serde_json::from_slice::<serde_json::Value>(line)
            .ok()
            .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_owned));
        match kind.as_deref() {
            Some("result") => {
                self.results += 1;
                self.after_result = false;
                self.fail(crate::harness::PartialReason::UnreadableResult);
            }
            Some(_) => self.non_result(),
            None => self.fail(crate::harness::PartialReason::UnreadableLine),
        }
    }
}

/// One model's entry in `model_usage_since_last_result`. The core counters
/// are required: an entry without them is unreadable, not zero.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelDelta {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: u64,
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_creation_ephemeral5m_input_tokens: u64,
    #[serde(default)]
    cache_creation_ephemeral1h_input_tokens: u64,
    #[serde(rename = "costUSD", default)]
    cost_usd: Option<f64>,
    /// `"unknown"` when claude had no price for the model.
    #[serde(default)]
    cost_basis: Option<String>,
}

impl ModelDelta {
    fn usage(&self) -> crate::harness::ModelUsage {
        crate::harness::ModelUsage {
            input: self.input_tokens,
            cache_read: self.cache_read_input_tokens,
            cache_write: self.cache_creation_input_tokens,
            cache_write_5m: self.cache_creation_ephemeral5m_input_tokens,
            cache_write_1h: self.cache_creation_ephemeral1h_input_tokens,
            output: self.output_tokens,
            // Claude reports no reasoning breakdown.
            reasoning_output: 0,
            cost_usd: self.cost_usd.unwrap_or_default(),
            cost_unknown: self.cost_usd.is_none() || self.cost_basis.as_deref() == Some("unknown"),
            ..Default::default()
        }
    }
}

/// The evidence that the `result` events counted are all the stream printed,
/// so their summed turns and usage are the invocation's, not a subtotal.
/// Kept apart from `AuthEvidence::skipped`, which also fires on a readable
/// result whose unrelated fields have an unexpected shape, and from the
/// ledger's `gap`, which also fires on a delta it cannot read.
#[derive(Default, Clone)]
struct ResultsRead {
    /// A non-blank line was skipped by the framer or could not be read as
    /// an event at all: it may have been a result.
    unread: bool,
    /// A non-blank line arrived, of any kind.
    printed: bool,
    /// The stream reached end of file.
    eof: bool,
    /// claude numbers its results (`result_index`, from 0): the indexes
    /// seen, how many results carried one, and whether one repeated. maki
    /// and older claude print none, and stream completeness stands alone.
    indexes: std::collections::BTreeSet<u64>,
    indexed: u32,
    repeated: bool,
    /// Model or tool work arrived after the last result, or claude's `init`
    /// for another turn, or a line too long to be anything else: work no
    /// result has accounted for.
    work_after_result: bool,
    /// A read failed, so whatever followed the last line read is lost.
    read_failed: bool,
}

impl ResultsRead {
    fn whole(&self, results: u32) -> bool {
        let numbered = self.indexed == 0
            || (self.indexed == results
                && !self.repeated
                && self
                    .indexes
                    .last()
                    .is_some_and(|&last| last.checked_add(1) == Some(u64::from(results))));
        results > 0 && self.eof && !self.unread && !self.work_after_result && numbered
    }
}

/// Whether the model has read the outcome of the background work claude ran,
/// which decides whether its last reply is an answer. `claude -p` can print a
/// successful result ("I'll report when it finishes") and wait, and nothing
/// after it has to say that the wait was cut short: a SIGINT then ends claude
/// with exit 0, and claude itself gives up on some work after a few seconds
/// (`reference/claude.md`, "Background work").
///
/// Judged by what the model could have read, not by what was running when the
/// result was printed: claude holds a result back while a background subagent
/// runs, and work can end while the model is still writing a reply that
/// doesn't know of it. So after the work ends, something has to be handed to
/// the main agent, and then the main agent has to speak.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Background {
    /// None was started, or the model has spoken since it was handed the
    /// outcome of the last of it.
    #[default]
    Read,
    /// Work is running, or a subagent waits to be started again.
    Live,
    /// The work ended, and the main agent has been given nothing since.
    Ended,
    /// The main agent was given input after the work ended, and has not
    /// replied. A result doesn't leave this state: the one printed here can
    /// be an earlier turn's, held back.
    Delivered,
}

/// The fields of a claude event that `Background` reads, untyped where an
/// unexpected shape must not hide the event.
#[derive(serde::Deserialize)]
struct BackgroundEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    subtype: serde_json::Value,
    #[serde(default)]
    parent_tool_use_id: serde_json::Value,
    #[serde(default)]
    error: serde_json::Value,
    #[serde(default)]
    tasks: serde_json::Value,
    #[serde(default)]
    waiting_task_ids: serde_json::Value,
}

impl BackgroundEvent {
    /// claude's `init`, printed at the start of every turn.
    fn begins_turn(&self) -> bool {
        self.kind == "system" && self.subtype == "init" && self.parent_tool_use_id.is_null()
    }

    /// Whether a `background_tasks_changed` event, which lists all the work
    /// there is, lists any. claude marks its own housekeeping `ambient`. A
    /// list that cannot be read counts as work, since claude is saying there
    /// was some.
    fn lists_work(&self) -> bool {
        let running = self.tasks.as_array().is_none_or(|tasks| {
            tasks
                .iter()
                .any(|task| task.get("ambient") != Some(&serde_json::Value::Bool(true)))
        });
        let waiting = match &self.waiting_task_ids {
            serde_json::Value::Null => false,
            serde_json::Value::Array(ids) => !ids.is_empty(),
            _ => true,
        };
        running || waiting
    }
}

impl Background {
    fn after(self, event: &BackgroundEvent) -> Self {
        let main_agent = event.parent_tool_use_id.is_null();
        match event.kind.as_str() {
            "system" if event.subtype == "background_tasks_changed" => {
                if event.lists_work() {
                    Self::Live
                } else if self == Self::Live {
                    Self::Ended
                } else {
                    self
                }
            }
            "user" if main_agent && self == Self::Ended => Self::Delivered,
            "system" if event.begins_turn() && self == Self::Ended => Self::Delivered,
            "assistant" if main_agent && event.error.is_null() && self == Self::Delivered => {
                Self::Read
            }
            _ => self,
        }
    }
}

/// What the stream showed about a credential failure, for deciding whether the
/// prompt may be resent. Observed on claude 2.1.330 for an expired, unrefreshable
/// login: `system` hook and `init` events, then one main-agent `assistant`
/// event with top-level `error: "authentication_failed"`, then a `result`
/// with `is_error: true`, `terminal_reason: "api_error"`.
#[derive(Default, Clone)]
struct AuthEvidence {
    /// A main-agent assistant event carried `error: "authentication_failed"`
    /// since the last result. The result that closes the turn takes it
    /// (`LastResult::Read::auth_error`).
    pending: bool,
    /// Anywhere in the attempt: model output, tool activity, anything from a
    /// subagent, or a turn that ended before the last one. An auth error that
    /// came before work and was followed by it is still an attempt that did
    /// work.
    work: bool,
    /// A line was discarded or unreadable.
    skipped: bool,
    /// The stream reached end of file.
    eof: bool,
}

impl AuthEvidence {
    /// The failure of a run its last result says ended on a credential error.
    /// Replay is offered only for one seen in a fully observed stream before
    /// any work.
    fn failure(&self) -> AuthFailure {
        if self.work || self.skipped || !self.eof {
            AuthFailure::Unknown
        } else {
            AuthFailure::BeforeWork
        }
    }
}

/// The text of one main-agent message, held as the answer a result may turn
/// out to lack. claude prints a finished turn's last message, runs its Stop
/// hooks, and only then prints the result. A SIGINT during a hook prints that
/// result with no text (`ENDED_AT_STOP_HOOK`), so the message is the answer.
///
/// The message itself never says it is the last: its `stop_reason` is null in
/// the stream. So anything showing that the model went on (a tool call or
/// its result, feedback from a Stop hook), or that a line was missed, drops
/// it, and commentary from before a tool call is never taken for an answer.
#[derive(Clone)]
struct Reply {
    /// claude prints a message's content blocks as events of their own, which
    /// share its id.
    message: String,
    text: String,
}

/// The `terminal_reason` of a turn the model had finished (`stop_reason:
/// "end_turn"`) that ended in its Stop hooks: a hook answered `continue:
/// false`, and the result holds the reply as usual, or a SIGINT cut the hooks
/// short, and its text is `""` (`reference/claude.md`, "Stop hooks").
const ENDED_AT_STOP_HOOK: &str = "stop_hook_prevented";

/// The last `result` line of the stream.
#[derive(Clone)]
enum LastResult {
    Read {
        result: ClaudeResult,
        /// The turn's last message (`Reply`), when it had text.
        reply: Option<String>,
        /// A main-agent auth error came since the result before this one.
        auth_error: bool,
        /// Its `api_error` is the string `usage_limit_reached` (`quota_named`).
        quota: bool,
        /// The events since the result before this one, which the reset is
        /// read from.
        interval: ResetInterval,
    },
    /// Its `type` says `result`, and a field the outcome needs has a shape
    /// hrafnar does not know.
    Unreadable {
        /// The line, redacted and cut, to show what the harness said.
        excerpt: String,
        session_id: Option<String>,
    },
}

/// What one turn's events say about when a usage limit lifts. claude 2.1.353
/// out of usage prints a synthetic `assistant` message (`model:
/// "<synthetic>"`, `api_error: "usage_limit_reached"`) whose
/// `api_error_params.rate_limit_info` carries `status: "rejected"` and
/// `resetsAt` in epoch seconds, then the `result` that refuses the turn. The
/// reset is read from that message only when it is the one such message
/// between the previous result and the refusing one, and every line between
/// them was read: a message that cannot be tied to this refusal states
/// nothing about it.
#[derive(Default, Clone, Debug)]
struct ResetInterval {
    /// Synthetic refusal messages seen in the interval.
    candidates: u32,
    /// The last candidate's `resetsAt`, when it was a whole number.
    resets_at: Option<u64>,
    /// A line in the interval was skipped, did not decode as an event, or
    /// named no type: it could have been another candidate.
    damaged: bool,
}

impl ResetInterval {
    /// Count `line` if it is a synthetic refusal message of the main agent.
    /// Read through untyped pointers, so an unfamiliar sibling field never
    /// hides one.
    fn observe(&mut self, line: &[u8]) {
        let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else {
            return;
        };
        let main_agent = event
            .get("parent_tool_use_id")
            .is_none_or(serde_json::Value::is_null);
        let candidate = event.get("type").and_then(|t| t.as_str()) == Some("assistant")
            && main_agent
            && event.pointer("/message/model").and_then(|m| m.as_str()) == Some("<synthetic>")
            && quota_named(event.get("api_error"))
            && event
                .pointer("/api_error_params/rate_limit_info/status")
                .and_then(|s| s.as_str())
                == Some("rejected");
        if candidate {
            self.candidates += 1;
            self.resets_at = event
                .pointer("/api_error_params/rate_limit_info/resetsAt")
                .and_then(serde_json::Value::as_u64);
        }
    }

    /// The reset, when exactly one candidate stated one in an interval read
    /// whole, in a stream read to its end.
    fn reset(&self, eof: bool) -> Option<Reset> {
        if !eof || self.damaged || self.candidates != 1 {
            return None;
        }
        self.resets_at.map(|at| Reset {
            at,
            basis: Basis::Exact,
        })
    }
}

/// Whether claude named a usage limit: `api_error` is the string
/// `usage_limit_reached`. Any other value, a non-string included, is not one.
fn quota_named(api_error: Option<&serde_json::Value>) -> bool {
    api_error.and_then(serde_json::Value::as_str) == Some("usage_limit_reached")
}

/// A `result`'s `api_error`, read apart from `ClaudeResult`, so a value of an
/// unexpected shape changes nothing about how the result is read.
#[derive(serde::Deserialize)]
struct ResultApiError {
    #[serde(default)]
    api_error: Option<serde_json::Value>,
}

/// The fields of an event that is not a result which say whether work
/// happened.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct ActivityEvent {
    #[serde(rename = "type")]
    kind: String,
    subtype: Option<String>,
    error: Option<String>,
    parent_tool_use_id: Option<serde_json::Value>,
    message: Option<ActivityMessage>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct ActivityMessage {
    model: Option<String>,
    content: Vec<serde_json::Value>,
}

impl ActivityEvent {
    /// Content beyond plain text: a tool call or anything else that acts.
    fn acts(&self) -> bool {
        self.message.as_ref().is_some_and(|m| {
            m.content
                .iter()
                .any(|c| c.get("type").and_then(|t| t.as_str()) != Some("text"))
        })
    }
}

/// A `result`'s usage, decoded apart from every other field, so a sibling
/// field of an unexpected shape cannot drop readable usage.
#[derive(serde::Deserialize)]
struct UsageEvent {
    /// `None` when the result carried no usage: its totals are unknown.
    #[serde(default)]
    usage: Option<ClaudeMetricUsage>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct ClaudeMetricEvent {
    #[serde(rename = "modelUsage")]
    model_usage: Option<serde_json::Map<String, serde_json::Value>>,
    total_cost_usd: Option<f64>,
}

/// An event's type and a `result`'s turn count, decoded apart from the
/// metric fields (`ClaudeMetricEvent`, read only for a `result`).
#[derive(serde::Deserialize)]
struct ResultEnvelope {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    /// Untyped, so a count claude omits or mistypes marks the turn count
    /// unknown without dropping the event's usage with it.
    #[serde(default)]
    num_turns: Option<serde_json::Value>,
    /// Untyped for the same reason; one that is not a number counts as a
    /// result whose place in the sequence is unknown.
    #[serde(default)]
    result_index: Option<serde_json::Value>,
}

/// The ledger's own reading of a claude `result`, decoded apart from every
/// other field, so an unrelated field claude changes cannot drop a delta
/// silently, and a delta it cannot read marks the ledger partial.
#[derive(serde::Deserialize)]
struct LedgerEvent {
    /// `None` when absent: a line with no type could be a damaged result.
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    result_index: Option<u64>,
    /// This process's usage since its previous result, per model.
    #[serde(default)]
    model_usage_since_last_result: Option<std::collections::BTreeMap<String, ModelDelta>>,
}

/// The core counters are required, as both claude and maki always print
/// them: a usage object without one is unreadable, not zero. The thinking
/// breakdown is claude's alone and absent from maki's.
#[derive(serde::Deserialize)]
struct ClaudeMetricUsage {
    input_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    output_tokens_details: Option<ClaudeMetricUsageDetails>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct ClaudeMetricUsageDetails {
    thinking_tokens: u64,
}

impl ClaudeMetrics {
    pub(super) fn new(dialect: Dialect) -> Self {
        Self {
            dialect,
            ..Self::default()
        }
    }

    pub(super) fn redacting(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }

    pub(super) fn skipped(&mut self) {
        self.auth.skipped = true;
        self.interval.damaged = true;
        self.reply = None;
        self.results_read.unread = true;
        // A line discarded after a result, oversized (no notice is that
        // long) or cut by a read error, could be an event of a turn under way.
        if self.last_result.is_some() {
            self.results_read.work_after_result = true;
        }
        self.ledger
            .fail(crate::harness::PartialReason::UnreadableLine);
    }

    pub(super) fn eof(&mut self) {
        self.auth.eof = true;
        self.results_read.eof = true;
        self.ledger.ended = true;
    }

    /// A read of the stream failed: lines after it, a later turn's work or a
    /// later result, are lost (`Observer::read_error`).
    pub(super) fn read_error(&mut self) {
        self.results_read.read_failed = true;
    }

    /// Whether a line that is not a result shows work, or a credential
    /// error. Results never come here: an unrelated field of one that does
    /// not fit `ActivityEvent` must not hide that it closed the turn.
    fn record_activity(&mut self, line: &[u8]) {
        let Ok(event) = serde_json::from_slice::<ActivityEvent>(line) else {
            // An event that could not be read might have been work.
            if !line.iter().all(u8::is_ascii_whitespace) {
                self.auth.skipped = true;
            }
            return;
        };
        let main_agent = event
            .parent_tool_use_id
            .as_ref()
            .is_none_or(serde_json::Value::is_null);
        match event.kind.as_str() {
            // Startup, named: the main agent's init and hook events run before
            // the model is reached. Any other system event (task events
            // (`task_started`, `task_progress`, `task_notification`, which carry
            // `tool_use_id` rather than `parent_tool_use_id`), a subagent's, or
            // one this list does not know) is treated as work.
            "system"
                if main_agent
                    && matches!(
                        event.subtype.as_deref(),
                        Some("init" | "hook_started" | "hook_response")
                    ) => {}
            "assistant"
                if main_agent && event.error.as_deref() == Some("authentication_failed") =>
            {
                self.auth.pending = true;
                if event.acts() {
                    self.auth.work = true;
                }
            }
            // Model output, a tool result, a subagent: anything else is work.
            // That includes a `rate_limit_event` and a `<synthetic>` assistant
            // message: neither is model output, but no probe has shown either
            // to be a startup event that can only come before the model is
            // reached. The list stays closed to observed startup events, as a
            // false `BeforeWork` replays work while a false `Unknown` only
            // forgoes the retry. A quota-named synthetic refusal is closed by
            // a quota-named result, which clears the auth verdict anyway.
            _ => self.auth.work = true,
        }
    }

    /// Follow claude's background work, and the turns it wakes the model for.
    fn record_background(&mut self, line: &[u8]) {
        let Ok(event) = serde_json::from_slice::<BackgroundEvent>(line) else {
            return;
        };
        self.background = self.background.after(&event);
        // A turn cut short before its first reply shows nothing else.
        if self.turn_results > 0 && event.begins_turn() {
            self.results_read.work_after_result = true;
        }
    }

    /// A main-agent `assistant` event with content and no error. Both
    /// dialects print one per model response, a tool-call-only response
    /// included (its content is the `tool_use` blocks); maki prints it when
    /// the turn's response completes. An auth failure is an `assistant`
    /// event too, with `error` set, and proves nothing reached the model.
    /// Content counts only as typed blocks. Partial-message deltas would be
    /// earlier evidence, but hrafnar does not ask for them
    /// (`--include-partial-messages`), so none arrive.
    fn record_evidence(&mut self, line: &[u8]) {
        let Ok(event) = serde_json::from_slice::<ActivityEvent>(line) else {
            return;
        };
        let main_agent = event
            .parent_tool_use_id
            .as_ref()
            .is_none_or(serde_json::Value::is_null);
        let typed_content = event.message.as_ref().is_some_and(|m| {
            m.content
                .iter()
                .any(|block| block.get("type").and_then(|t| t.as_str()).is_some())
        });
        if event.kind == "assistant" && main_agent && event.error.is_none() && typed_content {
            self.model_evidence.stamp();
            if self.dialect == Dialect::Claude
                && let Some(message) = &event.message
                && message.model.as_deref() != Some("<synthetic>")
            {
                let text = message
                    .content
                    .iter()
                    .filter_map(|block| {
                        (block.get("type")?.as_str()? == "text")
                            .then(|| block.get("text")?.as_str())
                            .flatten()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    self.interim = text;
                }
            }
        }
    }

    /// Follow the main agent's last message (`Reply`). Read through untyped
    /// fields, so an unfamiliar one never hides an event that drops it.
    fn record_reply(&mut self, line: &[u8]) {
        let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else {
            self.reply = None;
            return;
        };
        if event
            .get("parent_tool_use_id")
            .is_some_and(|p| !p.is_null())
        {
            return;
        }
        let blocks = event
            .pointer("/message/content")
            .and_then(|c| c.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let has = |kind: &str| {
            blocks
                .iter()
                .any(|b| b.get("type").and_then(|t| t.as_str()) == Some(kind))
        };
        match event.get("type").and_then(|t| t.as_str()) {
            Some("user") => {
                // Not every user event: the interrupt that cuts the hooks
                // short prints one too, after the reply it leaves standing.
                let feedback = event.get("isSynthetic") == Some(&serde_json::Value::Bool(true));
                if feedback || has("tool_result") {
                    self.reply = None;
                }
            }
            Some("assistant") => {
                let field = |path: &str| event.pointer(path).and_then(|v| v.as_str());
                let id = field("/message/id").filter(|_| {
                    event.get("error").is_none_or(serde_json::Value::is_null)
                        && field("/message/model") != Some("<synthetic>")
                        && !has("tool_use")
                });
                let Some(id) = id else {
                    self.reply = None;
                    return;
                };
                if self.reply.as_ref().is_none_or(|r| r.message != id) {
                    self.reply = Some(Reply {
                        message: id.to_owned(),
                        text: String::new(),
                    });
                }
                if let Some(reply) = &mut self.reply {
                    for text in blocks.iter().filter_map(|b| b.get("text")?.as_str()) {
                        if !reply.text.is_empty() {
                            reply.text.push('\n');
                        }
                        reply.text.push_str(text);
                    }
                }
            }
            _ => {}
        }
    }

    /// The turn this result closes is the run's, until another follows it.
    fn record_result(&mut self, line: &[u8]) {
        // An earlier turn ended in this run, which a resend would repeat.
        self.auth.work |= self.last_result.is_some();
        let auth_error = std::mem::take(&mut self.auth.pending);
        // Closed by this result whether or not it reads: a candidate before
        // it is never a later refusal's.
        let interval = std::mem::take(&mut self.interval);
        let reply = self.reply.take().map(|r| r.text);
        self.last_line = Vec::new();
        self.last_result = Some(match serde_json::from_slice::<ClaudeResult>(line) {
            Ok(result) => LastResult::Read {
                result,
                reply: reply.filter(|text| !text.trim().is_empty()),
                auth_error,
                quota: serde_json::from_slice::<ResultApiError>(line)
                    .is_ok_and(|r| quota_named(r.api_error.as_ref())),
                interval,
            },
            Err(_) => LastResult::Unreadable {
                excerpt: self.excerpt(line),
                session_id: serde_json::from_slice::<serde_json::Value>(line)
                    .ok()
                    .and_then(|v| v.get("session_id")?.as_str().map(str::to_owned)),
            },
        });
    }

    /// A stream line for an error message, which is printed and persisted,
    /// so it is bounded. The run's token leaves it last of all but the cut:
    /// a JSON escape inside the token would otherwise hide it from the
    /// search.
    fn excerpt(&self, line: &[u8]) -> String {
        let source = match serde_json::from_slice::<serde_json::Value>(line) {
            Ok(mut event) => {
                self.redactor.redact_json(&mut event);
                event.to_string()
            }
            Err(_) => String::from_utf8_lossy(line).into_owned(),
        };
        truncate(&self.redactor.redact_cut(&source), CLAUDE_DETAIL_MAX)
    }

    pub(super) fn record_line(&mut self, line: &[u8]) {
        // One reading of bytes that are not UTF-8, for every reader below.
        let text = String::from_utf8_lossy(line);
        let line = text.as_bytes();
        let blank = line.iter().all(u8::is_ascii_whitespace);
        self.results_read.printed |= !blank;
        if self.last_result.is_none() && !blank {
            self.last_line.clear();
            self.last_line.extend_from_slice(line);
        }
        self.record_evidence(line);
        self.record_denials(line);
        if self.dialect == Dialect::Claude {
            self.record_ledger(line);
            self.record_background(line);
            if !blank {
                self.record_reply(line);
            }
            // Read from the first line that carries one: every turn has an
            // init, and those after a result are not parsed for it.
            if self.reported_version.is_none() && self.turn_results == 0 {
                self.reported_version = reported_version(line);
            }
        }
        // The count is read apart from the metric fields, so a `result`
        // whose usage does not decode still states its turns, and one whose
        // count does not keeps its usage.
        let Ok(envelope) = serde_json::from_slice::<ResultEnvelope>(line) else {
            if !blank {
                self.results_read.unread = true;
                // It might have been work.
                self.auth.skipped = true;
                self.interval.damaged = true;
            }
            return;
        };
        if envelope.kind.as_deref() == Some("result") {
            self.record_result(line);
        } else if self.dialect == Dialect::Claude {
            self.record_activity(line);
            // An object with no type could be a damaged refusal message.
            if envelope.kind.is_none() {
                self.interval.damaged = true;
            } else {
                self.interval.observe(line);
            }
        }
        let read = &mut self.results_read;
        if envelope.kind.as_deref() != Some("result") {
            // Both dialects print the model's responses as `assistant`
            // events and tool results as `user` events.
            if self.turn_results > 0
                && matches!(envelope.kind.as_deref(), Some("assistant" | "user"))
            {
                read.work_after_result = true;
            }
            return;
        }
        self.turn_results += 1;
        read.work_after_result = false;
        if let Some(index) = envelope.result_index {
            read.indexed += 1;
            match index.as_u64() {
                Some(index) if read.indexes.insert(index) => {}
                _ => read.repeated = true,
            }
        }
        match envelope
            .num_turns
            .as_ref()
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .and_then(|n| self.turns.checked_add(n))
        {
            Some(sum) => self.turns = sum,
            None => self.turns_missing = true,
        }
        let result_usage = (|| {
            let usage = serde_json::from_slice::<UsageEvent>(line).ok()?.usage?;
            Usage::from_parts(
                usage.input_tokens,
                usage.cache_creation_input_tokens,
                usage.cache_read_input_tokens,
                usage.output_tokens,
                usage
                    .output_tokens_details
                    .map_or(0, |details| details.thinking_tokens),
            )
        })();
        self.usage = if self.turn_results == 1 {
            result_usage
        } else {
            self.usage
                .take()
                .zip(result_usage)
                .and_then(|(sum, usage)| sum.checked_add(&usage))
        };
        let Ok(event) = serde_json::from_slice::<ClaudeMetricEvent>(line) else {
            return;
        };
        // maki writes no `modelUsage`; the model ID in its other events is the
        // one it requested, not one the backend reported, so nothing else is
        // read as the served model.
        if let Some(model_usage) = event.model_usage {
            self.models
                .extend(model_usage.into_iter().map(|(name, _)| name));
        }
        // claude's own total is the session's, restored spend included on a
        // resume, so claude's cost comes from the ledger alone.
        if self.dialect == Dialect::Maki
            && let Some(cost) = self.dialect.reported_cost(event.total_cost_usd)
        {
            self.cost_usd = Some(self.cost_usd.unwrap_or_default() + cost);
        }
    }

    fn record_ledger(&mut self, line: &[u8]) {
        use crate::harness::PartialReason;
        let ledger = &mut self.ledger;
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(event) = serde_json::from_slice::<LedgerEvent>(line) else {
            ledger.undecoded(line);
            return;
        };
        match event.kind.as_deref() {
            Some("result") => {}
            Some(_) => {
                ledger.non_result();
                return;
            }
            None => {
                ledger.fail(PartialReason::UnreadableLine);
                return;
            }
        }
        ledger.results += 1;
        ledger.after_result = false;
        if event.model_usage_since_last_result.is_none() {
            ledger.fail(PartialReason::ResultWithoutDelta);
        }
        // A repeated result is counted at most once: summing it twice would
        // inflate the figure. An index is marked seen only once its result
        // decoded, so a later readable copy of an unreadable one still counts.
        match event.result_index {
            Some(index) if ledger.seen.contains(&index) => {
                ledger.fail(PartialReason::IndexRepeated);
                return;
            }
            Some(index) if index == ledger.next_index => {}
            _ => ledger.fail(PartialReason::IndexOutOfSequence),
        }
        if let Some(index) = event.result_index {
            ledger.seen.insert(index);
            if let Some(next) = index.checked_add(1) {
                ledger.next_index = next;
            }
        }
        let Some(delta) = &event.model_usage_since_last_result else {
            return;
        };
        ledger.deltas += 1;
        for (model, usage) in delta {
            ledger
                .models
                .entry(model.clone())
                .or_default()
                .add(&usage.usage());
        }
    }

    /// The invocation's ledger: `None` when no result carried a delta.
    /// How the run ended is the adapter's to add (`RunNotConfirmedClean`).
    fn ledger(&self) -> Option<crate::harness::UsageLedger> {
        use crate::harness::PartialReason;
        let l = &self.ledger;
        (l.deltas > 0).then(|| {
            let mut reasons = l.reasons.clone();
            if l.after_result {
                reasons.insert(PartialReason::EventAfterResult);
            }
            if !l.ended {
                reasons.insert(PartialReason::StreamNotEnded);
            }
            crate::harness::UsageLedger::new(l.models.clone(), reasons)
        })
    }

    /// Count each refused call once. claude lists them on every result, so
    /// they are told apart by `tool_use_id`. maki prints each result event
    /// once, and its ids are the provider's, which can be empty or start over
    /// each turn, so nothing is dropped by id there. Denials never touch the
    /// outcome: they are reported beside it.
    fn record_denials(&mut self, line: &[u8]) {
        if self.dialect == Dialect::Maki {
            for description in self.maki_denials.refused_in(line) {
                self.denials.push(&description);
            }
            return;
        }
        for denial in denials_in(&self.redactor, line) {
            if let Some(id) = denial.id
                && !self.denied_ids.insert(id)
            {
                continue;
            }
            self.denials.push(&denial.description);
        }
    }

    /// For a process that showed no first event: whether it certainly
    /// established no turn. Only when stdout was read to its end, no line
    /// was skipped, and nothing at all was printed: any line, even one that
    /// is no event, could have been part of a turn.
    pub(super) fn no_turn(&self) -> crate::harness::NoTurn {
        let r = &self.results_read;
        if r.eof && !r.unread && !r.printed {
            crate::harness::NoTurn::Confirmed
        } else {
            crate::harness::NoTurn::Unknown
        }
    }

    /// The invocation's `num_turns`, when every `result` it printed was read
    /// and stated one. `None` with no `result` at all: the turns ran
    /// unreported.
    pub(super) fn turn_count(&self) -> Option<u32> {
        (!self.turns_missing && self.results_read.whole(self.turn_results)).then_some(self.turns)
    }

    /// The invocation's usage, when every `result` it printed was read and
    /// carried readable usage; otherwise the sum is a subtotal, and unknown.
    pub(super) fn whole_usage(&self) -> Option<Usage> {
        if self.results_read.whole(self.turn_results) {
            self.usage.clone()
        } else {
            None
        }
    }

    pub(super) fn served(&self) -> Served {
        let ledger = self.ledger();
        let cost = match self.dialect {
            Dialect::Claude => ledger.as_ref().map(crate::harness::UsageLedger::cost_usd),
            Dialect::Maki => self.cost_usd,
        };
        let mut served = Served::new(self.models.iter().cloned(), cost);
        served.ledger = ledger;
        served.reported_version = self.reported_version.clone();
        served
    }
}

/// Whether `line` is the stream's `init` event: `{"type":"system","subtype":"init",...}`.
pub(super) fn is_claude_init(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line).is_ok_and(|v| {
        v.get("type").and_then(|t| t.as_str()) == Some("system")
            && v.get("subtype").and_then(|s| s.as_str()) == Some("init")
    })
}

/// Whether `line` only says that a tool or hook is still running: claude
/// prints a `tool_progress` with `heartbeat: true` every 30 seconds for one,
/// however stuck it is, so it is no sign of the session getting anywhere.
pub(super) fn is_heartbeat(line: &[u8]) -> bool {
    // Every line passes through here, and almost none is one.
    let marker = b"\"heartbeat\"";
    line.windows(marker.len()).any(|w| w == marker)
        && serde_json::from_slice::<serde_json::Value>(line).is_ok_and(|v| {
            v.get("type").and_then(|t| t.as_str()) == Some("tool_progress")
                && v.get("heartbeat") == Some(&serde_json::Value::Bool(true))
        })
}

/// The result object that ends the stream: one per run, whatever the outcome.
/// Only the fields that decide the outcome are modelled here; `ClaudeMetrics`
/// accumulates usage and served details while the full stream is read.
#[derive(Clone, serde::Deserialize)]
struct ClaudeResult {
    /// `"success"` even for an API error (a model claude could not find
    /// reported `subtype: "success"`, `is_error: true`), so `is_error`, not
    /// this, decides. Named in the reason when it says something else.
    #[serde(default)]
    subtype: Option<String>,
    #[serde(default)]
    is_error: Option<bool>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    /// claude: `"completed"` on a normal turn, `"api_error"` on the unknown model.
    #[serde(default)]
    terminal_reason: Option<String>,
    #[serde(default)]
    api_error_status: Option<u32>,
    /// maki's turn ending, and claude's last model response's, kept as raw
    /// JSON so that a missing key, `null` and an unfamiliar value stay
    /// distinguishable: decoding into a closed type would fail the whole
    /// result on a new value and lose its text.
    #[serde(default, deserialize_with = "present")]
    stop_reason: Option<serde_json::Value>,
}

/// `Some` for a key that is present, `null` included; `None` only when absent.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<serde_json::Value>, D::Error> {
    serde::Deserialize::deserialize(d).map(Some)
}

/// What a finished run amounts to. An `Err` alongside these means no result
/// object came back at all.
#[derive(Debug)]
pub(super) enum ClaudeOutcome {
    Answered {
        text: String,
        session_id: Option<String>,
        /// claude's Stop hooks were cut short: the answer is the model's
        /// last message (`Reply`), and a hook that had finished could have
        /// sent claude back to work. Who cut them the stream does not say.
        cut: bool,
    },
    /// A result object that is not an answer. The session exists, so this is
    /// `Ok` with its ID kept. `stated` is the harness's own account; a field
    /// hrafnar needed and did not get is `unverified`. Either or both are set.
    NoAnswer {
        stated: Option<String>,
        unverified: Option<String>,
        stopped: Option<Stop>,
        text: String,
        session_id: Option<String>,
        /// The stated failure was claude's credentials being refused. Set
        /// only beside `stated`, from the same result.
        auth: Option<AuthFailure>,
        /// The refusal claude classified, read before an interrupt can clear
        /// `stated`. Raw: `invoke` vetoes it beside an accepted answer.
        blocked: Option<Blocked>,
    },
}

/// A result's reading. All `None` is an answer.
#[derive(Debug, Default, PartialEq)]
struct Verdict {
    stated: Option<String>,
    unverified: Option<String>,
    stopped: Option<Stop>,
}

impl Verdict {
    fn unverified(reason: String) -> Self {
        Self {
            unverified: Some(reason),
            ..Self::default()
        }
    }
}

/// maki's `stop_reason` values for a turn that ended without finishing its
/// answer (`DoneReason` in maki-agent, `snake_case`). `end_turn` is the only
/// answer; maki sets `is_error` for `cancelled` alone, so the rest would pass
/// as answers if `is_error` decided.
const MAKI_UNFINISHED: [&str; 5] = ["max_tokens", "max_turns", "cancelled", "compact", "dropped"];

impl ClaudeMetrics {
    /// Decide whether a finished run produced an answer, from its streams
    /// alone: the result the stream ended on, and `stderr` for a run without
    /// one.
    ///
    /// Only `is_error: false` can be an answer. A result missing the flag is
    /// treated as a failure rather than a success: a harness that stopped
    /// reporting it should fail loudly, not pass every run off as answered.
    /// maki additionally needs `stop_reason: "end_turn"`, for the same reason.
    pub(super) fn hook_stopped(&self) -> bool {
        !self.results_read.work_after_result
            && !self.results_read.read_failed
            && matches!(&self.last_result, Some(LastResult::Read { result, .. })
                if result.terminal_reason.as_deref() == Some("hook_stopped"))
    }

    pub(super) fn conclude(&self, stderr: &str) -> Result<ClaudeOutcome> {
        let harness = self.dialect.harness();
        let Some(last) = &self.last_result else {
            anyhow::bail!(
                "{harness} produced no result object: {}",
                self.detail(stderr)
            );
        };
        let (text, session_id) = match last {
            LastResult::Read { result, .. } => (
                result.result.clone().unwrap_or_default(),
                result.session_id.clone(),
            ),
            LastResult::Unreadable { session_id, .. } => (String::new(), session_id.clone()),
        };
        // A turn that began after the last result and was never closed by one
        // is how the run ended. Its events are the sign; a stray line that is
        // no event is not, and only bars a replay (`AuthEvidence::skipped`).
        // A failed read is the same doubt seen from the reader: whatever
        // followed the last line read is lost. The stream's end alone is not
        // required: a reader stopped short because a leftover process held
        // the pipe had already read all the harness wrote before it exited,
        // and requiring the end would fail every answered run that left one.
        let unfinished = if self.results_read.work_after_result {
            Some(format!(
                "{harness} went on after its last result and never said how that turn ended"
            ))
        } else if self.results_read.read_failed {
            Some(format!(
                "hrafnar could not read {harness}'s stream to its end, so its last result may \
                 not be how the run ended"
            ))
        } else {
            None
        };
        // Neither a turn that went on after the result nor a result that
        // cannot be read says why the run was refused: no verdict for either.
        let mut cut = None;
        let (verdict, auth, blocked) = match (unfinished, last) {
            (Some(reason), _) => (Verdict::unverified(reason), None, None),
            (None, LastResult::Unreadable { excerpt, .. }) => (
                Verdict::unverified(format!(
                    "hrafnar could not read {harness}'s last result: {excerpt}"
                )),
                None,
                None,
            ),
            (
                None,
                LastResult::Read {
                    result,
                    reply,
                    auth_error,
                    quota,
                    interval,
                },
            ) => {
                let verdict = match self.dialect {
                    Dialect::Claude => claude_verdict(result, &text),
                    Dialect::Maki => maki_verdict(result, &text),
                };
                let api_error = result.is_error == Some(true)
                    && result.terminal_reason.as_deref() == Some("api_error");
                // A usage limit is decided by the refusing result alone. It
                // wins over an auth error latched in the same turn and clears
                // the credential verdict entirely, so the token fallback,
                // which a credential failure before work offers, never runs
                // for it: a fresh token cannot lift a usage limit.
                let quota = self.dialect == Dialect::Claude && api_error && *quota;
                let refused = !quota
                    && *auth_error
                    && verdict.stated.is_some()
                    && result.terminal_reason.as_deref() == Some("api_error");
                // claude's own words: the result's text, which carries the
                // whole refusal, or the stated reason when it printed none.
                let blocked_text = || {
                    let own = text.trim();
                    if own.is_empty() {
                        verdict.stated.clone().unwrap_or_default()
                    } else {
                        own.to_owned()
                    }
                };
                let blocked = if quota {
                    Some(Blocked {
                        auth_reason: None,
                        kind: BlockKind::Quota,
                        text: blocked_text(),
                        reset: interval.reset(self.results_read.eof),
                    })
                } else if refused {
                    Some(Blocked {
                        auth_reason: None,
                        kind: BlockKind::Auth,
                        text: blocked_text(),
                        reset: None,
                    })
                } else {
                    None
                };
                // Only an answer is unseated: a failure claude states is how
                // the run ended, whatever was left running.
                let verdict =
                    if verdict == Verdict::default() && self.background != Background::Read {
                        Verdict::unverified(format!(
                            "{harness}'s last reply came before it had read the outcome of \
                             background work it started"
                        ))
                    } else if verdict == Verdict::default()
                        && self.dialect == Dialect::Claude
                        && result.terminal_reason.as_deref() == Some(ENDED_AT_STOP_HOOK)
                        && text.is_empty()
                    {
                        // Only the text claude is known to print for a cut:
                        // a missing one is no sign of it.
                        cut = reply.clone().filter(|_| result.result.is_some());
                        if cut.is_some() {
                            verdict
                        } else {
                            Verdict::unverified(format!(
                                "{harness}'s turn ended in its Stop hooks and its result holds \
                                 no reply"
                            ))
                        }
                    } else {
                        verdict
                    };
                (verdict, refused.then(|| self.auth.failure()), blocked)
            }
        };
        if verdict == Verdict::default() {
            return Ok(ClaudeOutcome::Answered {
                cut: cut.is_some(),
                text: cut.unwrap_or(text),
                session_id,
            });
        }
        Ok(ClaudeOutcome::NoAnswer {
            stated: verdict.stated,
            unverified: verdict.unverified,
            stopped: verdict.stopped,
            text: if blocked.is_some() {
                self.interim.clone()
            } else {
                text
            },
            session_id,
            auth,
            blocked,
        })
    }

    /// Why there is no result: stderr, the harness's own account when it
    /// gives one, without terminal escapes (maki colours its error banner
    /// unconditionally). Otherwise only the last line of the stream: the
    /// whole stream is every event of the run, tool output included.
    fn detail(&self, stderr: &str) -> String {
        let stderr = strip_ansi(stderr);
        let stderr = stderr.trim();
        if !stderr.is_empty() {
            truncate(&self.redactor.redact_cut(stderr), CLAUDE_DETAIL_MAX)
        } else if self.last_line.is_empty() {
            "(no output)".to_owned()
        } else {
            self.excerpt(&self.last_line)
        }
    }
}

/// The first non-blank line of the result text: on an error it is the
/// harness's own explanation (claude's unknown model: "There's an issue with
/// the selected model ..."; maki's "API error (402): ...").
fn explanation(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|l| !l.is_empty())
}

fn with_facts(mut reason: String, facts: &[String], text: &str) -> String {
    if !facts.is_empty() {
        reason.push_str(&format!(" ({})", facts.join(", ")));
    }
    if let Some(line) = explanation(text) {
        reason.push_str(&format!(": {line}"));
    }
    reason
}

/// claude: an answer is `is_error: false` with a `subtype` of `success` and a
/// `terminal_reason` of `completed`, each where present. Nothing guarantees
/// claude flags a turn cut off at a limit as an error, and the flag alone
/// would pass such a turn as an answer; a result whose own fields say it did
/// not complete fails rather than passes.
///
/// | is_error | subtype / terminal_reason | verdict                              |
/// |----------|---------------------------|--------------------------------------|
/// | false    | success / completed       | answer                               |
/// | false    | success / ended in a Stop hook, the model's turn finished | answer |
/// | false    | a classified stop         | stated: claude stopped, and the stop |
/// | false    | anything else             | unverified                           |
/// | true     | anything                  | stated: claude reported an error     |
/// | missing  | anything                  | unverified                           |
///
/// A classified stop is also kept beside a reported error.
fn claude_verdict(result: &ClaudeResult, text: &str) -> Verdict {
    let subtype = result.subtype.as_deref().filter(|s| *s != "success");
    // `stop_reason` tells a finished turn from one cut off at a limit, which
    // a Stop hook can end as well. Every field claude prints for it is
    // required: this ending is not `completed`, so nothing is taken as read.
    let finished = result.subtype.as_deref() == Some("success")
        && result.stop_reason.as_ref().and_then(|r| r.as_str()) == Some("end_turn");
    let terminal = result
        .terminal_reason
        .as_deref()
        .filter(|t| *t != "completed" && !(*t == ENDED_AT_STOP_HOOK && finished));
    if result.is_error == Some(false) && subtype.is_none() && terminal.is_none() {
        return Verdict::default();
    }
    let mut facts: Vec<String> = Vec::new();
    if result.is_error.is_none() {
        facts.push("no is_error flag".to_string());
    }
    if let Some(s) = subtype {
        facts.push(format!("subtype: {s}"));
    }
    if let Some(t) = terminal {
        facts.push(format!("terminal_reason: {t}"));
    }
    if let Some(status) = result.api_error_status {
        facts.push(format!("API status {status}"));
    }
    let stopped = claude_stop(result);
    match result.is_error {
        None => Verdict {
            unverified: Some(with_facts(
                "hrafnar could not classify claude result".into(),
                &facts,
                text,
            )),
            ..Verdict::default()
        },
        Some(true) => Verdict {
            stated: Some(with_facts("claude reported an error".into(), &facts, text)),
            stopped,
            ..Verdict::default()
        },
        Some(false) if stopped.is_some() => Verdict {
            stated: Some(with_facts(
                "claude stopped before finishing".into(),
                &facts,
                "",
            )),
            stopped,
            ..Verdict::default()
        },
        Some(false) => Verdict {
            unverified: Some(with_facts(
                "hrafnar could not classify claude result (is_error false, unrecognised ending)"
                    .into(),
                &facts,
                "",
            )),
            ..Verdict::default()
        },
    }
}

/// The stop a claude result states. `terminal_reason` decides when present;
/// `subtype` only stands in for it when absent, so a disagreement between the
/// two never becomes a turn limit. Values whose meaning is not established
/// (`api_error`, `error_during_execution`, other `aborted_*`) stay
/// unclassified.
fn claude_stop(result: &ClaudeResult) -> Option<Stop> {
    let classify = |raw: &str| {
        let kind = match raw {
            "max_turns" | "error_max_turns" => StopKind::TurnLimit,
            "prompt_too_long" => StopKind::ContextLimit,
            "aborted_tools" => StopKind::Cancelled,
            _ => return None,
        };
        Some(Stop::new(kind, raw))
    };
    match result.terminal_reason.as_deref() {
        Some(terminal) => classify(terminal),
        None => result.subtype.as_deref().and_then(classify),
    }
}

/// The stop a maki `stop_reason` states, whatever `is_error` says: maki
/// marks some of these as errors and not others. `compact` (a manual
/// `/compact` ended the run) and `dropped` (nothing new reached the model)
/// are stops without a shared meaning.
fn maki_stop(reason: &str) -> Option<Stop> {
    let kind = match reason {
        "max_turns" => StopKind::TurnLimit,
        "max_tokens" => StopKind::OutputLimit,
        "cancelled" => StopKind::Cancelled,
        "compact" | "dropped" => StopKind::Other,
        _ => return None,
    };
    Some(Stop::new(kind, reason))
}

/// maki: an answer is `is_error: false` with `stop_reason: "end_turn"`.
///
/// | is_error | stop_reason             | verdict                                 |
/// |----------|-------------------------|-----------------------------------------|
/// | false    | end_turn                | answer                                  |
/// | false    | a known unfinished one  | stated: maki stopped (reason)           |
/// | true     | anything present        | stated: maki reported an error          |
/// | any      | key missing             | unverified, beside any stated error     |
/// | false    | null or unknown         | unverified                              |
/// | missing  | any                     | unverified                              |
///
/// `is_error: true` with `stop_reason: null` is maki's harness failure (the
/// API refused the request before any turn ended), so it is stated.
fn maki_verdict(result: &ClaudeResult, text: &str) -> Verdict {
    let reason_str = match &result.stop_reason {
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        _ => None,
    };
    let stopped = reason_str.and_then(maki_stop);
    let (stated, unverified) = maki_reasons(result, reason_str, text);
    // An unverified result is not classified: maki did not say enough.
    let stopped = stopped.filter(|_| unverified.is_none() || stated.is_some());
    Verdict {
        stated,
        unverified,
        stopped,
    }
}

fn maki_reasons(
    result: &ClaudeResult,
    reason_str: Option<&str>,
    text: &str,
) -> (Option<String>, Option<String>) {
    let reason_fact = match &result.stop_reason {
        None => None,
        Some(serde_json::Value::Null) => Some("stop_reason: null".to_string()),
        Some(serde_json::Value::String(s)) => Some(format!("stop_reason: {s}")),
        Some(other) => Some(format!("stop_reason: {other}")),
    };
    let missing_reason = result.stop_reason.is_none().then(|| {
        with_facts(
            "hrafnar could not classify maki result".into(),
            &["no stop_reason".to_string()],
            text,
        )
    });
    match result.is_error {
        None => {
            let mut facts = vec!["no is_error flag".to_string()];
            facts.extend(reason_fact);
            let reason = with_facts(
                "hrafnar could not classify maki result".into(),
                &facts,
                text,
            );
            (None, Some(reason))
        }
        Some(true) => {
            let facts: Vec<String> = reason_fact.into_iter().collect();
            let stated = with_facts("maki reported an error".into(), &facts, text);
            (Some(stated), missing_reason)
        }
        Some(false) => match reason_str {
            Some("end_turn") => (None, None),
            Some(s) if MAKI_UNFINISHED.contains(&s) => {
                let stated = with_facts(format!("maki stopped before finishing ({s})"), &[], "");
                (Some(stated), None)
            }
            _ => match missing_reason {
                Some(missing) => (None, Some(missing)),
                None => {
                    let facts: Vec<String> = reason_fact.into_iter().collect();
                    let reason = with_facts(
                        "hrafnar could not classify maki result (is_error false, unrecognised ending)"
                            .into(),
                        &facts,
                        "",
                    );
                    (None, Some(reason))
                }
            },
        },
    }
}

/// `s` without ANSI CSI escape sequences (`ESC [ ... final-byte`), which a
/// harness's terminal-coloured stderr would otherwise carry into the audit log.
pub(super) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}
