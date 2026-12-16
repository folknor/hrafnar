//! Codex evidence decoding. Callers scope bytes to the invocation before folding.
//! Current-turn state and any answer in that scope are deliberately distinct:
//! a later real turn clears the former, while the watchdog may use the latter.
use crate::transcript::{EventKind, InFlightTool, TranscriptSummary};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PhaseAnswer(pub(crate) String);

pub(crate) struct Rollout {
    pub current_turn: TranscriptSummary,
    pub latest_phase_answer: Option<PhaseAnswer>,
    pub rate_limits: Option<serde_json::Value>,
}

/// The text of a rollout event's payload if it is the turn's real report, i.e.
/// a `phase: "final_answer"` agent message. codex tags interim progress notes
/// `phase: "commentary"`, which never count. Shared with `watchdog` so the two
/// readers cannot disagree about what an answer looks like.
///
/// Two shapes, because codex versions differ in which one carries the phase:
/// - an `event_msg` payload of type `agent_message`, text in `message` (codex
///   0.147.0 and earlier);
/// - a `response_item` payload of type `message` with `role: "assistant"`,
///   text in the `output_text` items of `content` (codex 0.157.0, which
///   writes no `agent_message` event at all).
///
/// Both count, or a clean turn on one version reads as a death and the stall
/// watchdog is blind to its answer. Empty text is not a report for either.
/// `task_complete.last_agent_message` often echoes the answer but never counts
/// alone: `task_complete` fires on aborted turns too.
fn final_answer_text(payload: &serde_json::Value) -> Option<String> {
    if payload.get("phase").and_then(|p| p.as_str()) != Some("final_answer") {
        return None;
    }
    match payload.get("type").and_then(|t| t.as_str()) {
        Some("agent_message") => payload
            .get("message")
            .and_then(|m| m.as_str())
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        Some("message") if payload.get("role").and_then(|r| r.as_str()) == Some("assistant") => {
            let text: String = payload
                .get("content")
                .and_then(|c| c.as_array())?
                .iter()
                .filter(|item| item.get("type").and_then(|t| t.as_str()) == Some("output_text"))
                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                .collect();
            // A final-phase message with no text is not an answer: counting it
            // would let the watchdog call a run that said nothing Stranded
            // and kill it as finished.
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// Parse transcript NDJSON content into a summary. Split from file IO so the
/// event handling can be unit-tested directly. Scoping to a single run's events
/// is the caller's job, via `Scope::bytes`.
pub(crate) fn fold(content: &str) -> Rollout {
    // Per-turn state. A resumed session appends to the same rollout, so this is
    // snapshotted and reset at each turn boundary (see the `task_started` arm).
    #[derive(Default, Clone)]
    struct TurnState {
        task_complete: bool,
        stream_error: bool,
        final_answer: Option<String>,
        /// Raw optional call IDs (including empty strings), preserving insertion order
        /// and distinct id-less calls via a Vec.
        in_flight: Vec<InFlightTool>,
    }

    let mut latest_phase_answer = None;
    let mut rate_limits = None;
    let mut cur = TurnState::default();
    let mut last_event = None;
    // The turn we were in before the most recent `task_started`. Kept so an
    // empty turn that immediately aborts can be rolled back (see below).
    let mut prev: Option<TurnState> = None;
    // Did the current turn emit anything at all? Distinguishes a real turn from
    // codex's shutdown-time phantom turn.
    let mut turn_produced_content = false;

    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let event: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let top = event.get("type").and_then(|t| t.as_str());
        let payload = event.get("payload");
        let ptype = payload.and_then(|p| p.get("type")).and_then(|t| t.as_str());

        if let Some(answer) = payload.and_then(final_answer_text) {
            latest_phase_answer = Some(PhaseAnswer(answer));
        }
        if ptype == Some("token_count")
            && let Some(limits) = payload.and_then(|p| p.get("rate_limits"))
            && !limits.is_null()
        {
            rate_limits = Some(limits.clone());
        }

        last_event = Some(EventKind {
            top: top.map(str::to_string),
            payload: ptype.map(str::to_string),
        });

        match ptype {
            // A resumed session appends new turns to the same rollout file. Reset
            // per-turn state on each turn boundary so the summary reflects the
            // current (last) turn, not a completed earlier one. The outgoing turn
            // is stashed in `prev` in case this new turn turns out to be a
            // phantom (see the `turn_aborted` arm).
            Some("task_started") => {
                prev = Some(std::mem::take(&mut cur));
                turn_produced_content = false;
            }
            // A turn that aborts without ever carrying a user request or model
            // output is codex's shutdown-time phantom, not a real turn: on
            // codex-cli 0.147.0, `codex exec` opens a turn during teardown and
            // aborts it within milliseconds. Observed shape, in order:
            // `task_started`, a `turn_context`, a synthetic `role: "developer"`
            // message whose text is `<turn_aborted>`, then `turn_aborted` with
            // `reason: "interrupted"`, 46 ms end to end.
            //
            // Note it is *not* an empty event sequence, so "zero items" cannot
            // be the test. What distinguishes it is the absence of both a
            // `user_message` (every real turn is opened by one) and any model
            // output. `turn_produced_content` is therefore keyed on a positive
            // list of real-content events rather than on "any event at all";
            // see the arms below for what counts.
            //
            // Attributing this phantom as the session's final state would make
            // clean, fully-completed sessions report `task_complete=false`, a
            // truncated turn that never happened. Roll back to the real turn
            // instead. A turn that *did* carry content and then aborted is a
            // genuine interruption and is kept as-is.
            Some("turn_aborted") if !turn_produced_content => {
                if let Some(p) = prev.take() {
                    cur = p;
                }
            }
            // The operator's request. Its presence alone proves a real turn:
            // the phantom is synthesised at teardown and never carries one.
            Some("user_message") => turn_produced_content = true,
            // Model output short of an agent message. A turn cancelled after
            // only reasoning is a genuine early cancellation, not a phantom,
            // and must not be rolled back.
            Some("reasoning") => turn_produced_content = true,
            // A conversation message. Excluding `role: "developer"` is the
            // point: that is the synthetic `<turn_aborted>` note codex injects
            // into the phantom itself, so counting it would defeat the check.
            Some("message") => {
                let role = payload.and_then(|p| p.get("role")).and_then(|r| r.as_str());
                if role != Some("developer") {
                    turn_produced_content = true;
                }
                if let Some(text) = payload.and_then(final_answer_text) {
                    cur.final_answer = Some(text);
                }
            }
            Some("task_complete") => {
                turn_produced_content = true;
                cur.task_complete = true;
            }
            Some("stream_error") => {
                turn_produced_content = true;
                cur.stream_error = true;
            }
            // The older shape of the turn's report; see `final_answer_text`.
            Some("agent_message") => {
                turn_produced_content = true;
                if let Some(text) = payload.and_then(final_answer_text) {
                    cur.final_answer = Some(text);
                }
            }
            Some(pt) if pt.ends_with("_call") => {
                turn_produced_content = true;
                if let Some(p) = payload {
                    let call_id = p
                        .get("call_id")
                        .and_then(|c| c.as_str())
                        .map(str::to_string);
                    // A missing ID is not the same as an empty ID. Keep it
                    // unmatched rather than letting an explicit empty ID
                    // retire every call whose ID was absent.
                    let name = p
                        .get("name")
                        .and_then(|n| n.as_str())
                        // `pt` is the event kind (for example,
                        // `function_call`), not the tool's name.
                        .unwrap_or("(unknown tool)")
                        .to_string();
                    let args = p
                        .get("arguments")
                        .or_else(|| p.get("input"))
                        .map(ToString::to_string)
                        .unwrap_or_default();
                    cur.in_flight.push(InFlightTool {
                        call_id,
                        name,
                        arguments: args,
                    });
                }
            }
            Some(pt) if pt.ends_with("_call_output") => {
                turn_produced_content = true;
                let output_call_id = payload
                    .and_then(|p| p.get("call_id"))
                    .and_then(|c| c.as_str());
                // An output without a call_id cannot be safely paired to one
                // of several pending calls, so leave them unchanged.
                if let Some(call_id) = output_call_id {
                    cur.in_flight
                        .retain(|tool| tool.call_id.as_deref() != Some(call_id));
                }
            }
            _ => {}
        }
    }

    let last_in_flight_tool = cur.in_flight.pop();

    let current_turn = TranscriptSummary {
        path: std::path::PathBuf::new(),
        task_complete: cur.task_complete,
        stream_error: cur.stream_error,
        last_event,
        last_in_flight_tool,
        final_answer: cur.final_answer,
    };
    Rollout {
        current_turn,
        latest_phase_answer,
        rate_limits,
    }
}

/// Whether one rollout line is progress, for the stall watchdog: every line
/// counts except a `token_count` event that adds no tokens. Codex writes a
/// `token_count` per model request, a failed one included, carrying the
/// thread's cumulative usage and refreshed rate limits, so a request retried
/// against a model at capacity writes one every few minutes for as long as it
/// retries (observed on 0.175.0: 26 and 28 minutes of nothing else). Its
/// total is null on a request that never got usage, or equal to the last one
/// seen. Only those two are excluded; a total that changed, compaction resetting
/// it included, is a response the model produced. A line that does not parse
/// counts, since nothing says what it was.
///
/// `last_total` is the latest non-null total seen, seeded from before the
/// run's own bytes on a resume, so the first refresh of a resumed turn is not
/// taken for new usage.
pub(crate) fn is_progress(line: &str, last_total: &mut Option<serde_json::Value>) -> bool {
    let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
        return true;
    };
    let Some(payload) = event.get("payload") else {
        return true;
    };
    if payload.get("type").and_then(|t| t.as_str()) != Some("token_count") {
        return true;
    }
    let total = payload
        .get("info")
        .and_then(|info| info.get("total_token_usage"))
        .filter(|total| !total.is_null());
    match total {
        None => false,
        Some(total) if last_total.as_ref() == Some(total) => false,
        Some(total) => {
            *last_total = Some(total.clone());
            true
        }
    }
}

/// The latest non-null cumulative usage total in `content`, to seed
/// `is_progress` with what came before a run's own bytes.
pub(crate) fn last_usage_total(content: &str) -> Option<serde_json::Value> {
    let mut last = None;
    for line in content.lines() {
        is_progress(line, &mut last);
    }
    last
}

/// What every codex retry notice starts with: `codex exec` prints a retried
/// request as an `error` event reading `Reconnecting... N/M (detail)`, for a
/// model at capacity, a rate limit or a dropped connection alike. Exec drops
/// the `will_retry` flag the notification carries, so this text is the only
/// sign the error was not the turn ending (codex-rs `core/src/responses_retry.rs`,
/// `exec/src/event_processor_with_jsonl_output.rs`).
pub(crate) fn is_retry_notice(message: &str) -> bool {
    message.starts_with("Reconnecting... ")
}

/// Exec JSON is a different protocol from rollout JSON. Unphased stream text
/// is diagnostic fallback only, never PhaseAnswer and never proof of success.
pub(crate) struct Stream {
    pub session_id: Option<String>,
    pub interim_message: Option<String>,
    pub turns: u32,
    pub log_lines: Vec<String>,
    pub turn_error: Option<String>,
    /// The last retry notice codex printed (`is_retry_notice`). Never a turn
    /// error: codex said it would try again, not that the turn ended.
    pub retry_notice: Option<String>,
    /// The classified stop a `turn.failed` stated (`incomplete_stop`).
    pub stop: Option<super::super::Stop>,
}

/// The stop in a `turn.failed` message, when it is codex's
/// `ResponseIncompleteError` (codex-rs/protocol/src/error.rs): exactly
/// `Incomplete response returned, reason: TOKEN`, which exec may follow with
/// ` (details)`. Matched as a whole, since codex's content-filter error embeds
/// the same words after a `stream disconnected` prefix and means something
/// else. exec gives no structured field for this, so its fixed text is what
/// there is.
pub(crate) fn incomplete_stop(message: &str) -> Option<super::super::Stop> {
    use super::super::{Stop, StopKind};
    let rest = message.strip_prefix("Incomplete response returned, reason: ")?;
    let end = rest
        .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
        .unwrap_or(rest.len());
    let (token, tail) = rest.split_at(end);
    let tail_ok = tail.is_empty() || (tail.starts_with(" (") && tail.ends_with(')'));
    if token.is_empty() || !tail_ok {
        return None;
    }
    let kind = match token {
        "max_output_tokens" => StopKind::OutputLimit,
        _ => StopKind::Other,
    };
    Some(Stop::new(kind, token))
}

/// An invocation's token usage, read from every line of exec's stdout as it
/// arrives, never from the capped capture, which can end before the stream:
/// past the capture cap, or where the reader was cut off after the drain
/// grace. Exact or unknown: it is `Some` only when nothing could hide a
/// figure the reported one leaves out.
///
/// Exactly one `turn.completed` is required. Codex exec has reported its
/// usage two ways: before 0.178.0 each completion carried the thread's
/// running total (`usage_from_last_total`); from 0.178.0 each carries what
/// the turn added to an accumulator that starts at zero per exec, so the
/// first completion of an exec still carries the whole running total. One
/// completion reads the same under both. Several (exec continuing across
/// goal turns) would be summed under one scheme and replaced under the
/// other, and the payload does not say which, so their usage is unknown.
/// Probing the codex version to pick the scheme was weighed and refused: a
/// sum is still only the accumulator, which a counter reset before the exec
/// or a response without usage leaves short of the session's spend, no
/// recorded invocation has completed more than one turn, and the ledger is
/// the per-invocation figure for goal runs as for any other.
#[derive(Default)]
pub(crate) struct ExecUsage {
    completions: u32,
    usage: Option<super::super::Usage>,
    /// Turn work after the completion: a later turn that started or failed
    /// spent tokens no completion reported.
    after_completion: bool,
    /// A line that was skipped, did not parse as an exec event, or was
    /// codex stating that events were dropped or replaced: any of them
    /// could have been, or hidden, a later completion.
    gap: bool,
    eof: bool,
}

/// exec's own words for an event it lost: the app-server lag warning, and
/// the stand-in for an event it could not serialize (codex-rs
/// `exec/src/lib.rs` `lagged_event_warning_message`,
/// `event_processor_with_jsonl_output.rs` `emit`).
const LOST_EVENT_MARKERS: [&str; 2] = [
    "in-process app-server event stream lagged; dropped ",
    "failed to serialize exec json event: ",
];

impl ExecUsage {
    pub(crate) fn line(&mut self, line: &[u8]) {
        if line.trim_ascii().is_empty() {
            return;
        }
        // exec's stdout is JSONL only (tracing goes to stderr), so a line
        // that is not a typed event is a damaged one, whatever it held.
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(line) else {
            self.gap = true;
            return;
        };
        let Some(kind) = val.get("type").and_then(|t| t.as_str()) else {
            self.gap = true;
            return;
        };
        if LOST_EVENT_MARKERS
            .iter()
            .any(|m| line.windows(m.len()).any(|w| w == m.as_bytes()))
        {
            self.gap = true;
        }
        match kind {
            // Exec's `Usage` always carries these four counters; a
            // completion missing one, or its usage, leaves usage unknown.
            "turn.completed" => {
                self.completions = self.completions.saturating_add(1);
                self.after_completion = false;
                self.usage = val.get("usage").and_then(|u| {
                    let get = |k: &str| u.get(k).and_then(serde_json::Value::as_u64);
                    Some(super::super::Usage {
                        total_input: get("input_tokens")?,
                        cached_input: get("cached_input_tokens")?,
                        output: get("output_tokens")?,
                        reasoning_output: get("reasoning_output_tokens")?,
                    })
                });
            }
            "turn.started" | "turn.failed" | "item.started" | "item.updated" | "item.completed"
                if self.completions > 0 =>
            {
                self.after_completion = true;
            }
            _ => {}
        }
    }

    pub(crate) fn skipped(&mut self) {
        self.gap = true;
    }

    pub(crate) fn eof(&mut self) {
        self.eof = true;
    }

    /// The usage, given whether codex exited 0. A nonzero or unknown exit
    /// counts against it: exec's writer can abandon output on the way out,
    /// and a record it never wrote leaves no gap the reader can see.
    pub(crate) fn usage(&self, exited_zero: bool) -> Option<super::super::Usage> {
        let whole =
            exited_zero && self.eof && !self.gap && self.completions == 1 && !self.after_completion;
        if whole { self.usage.clone() } else { None }
    }
}

pub(crate) fn stream(content: &str) -> Stream {
    let mut session_id: Option<String> = None;
    let mut interim_message: Option<String> = None;
    let mut turns: u32 = 0;
    let mut log_lines: Vec<String> = Vec::new();
    let mut turn_error: Option<String> = None;
    let mut retry_notice: Option<String> = None;
    let mut stop = None;
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let val: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                // Plain-text log line (codex ERROR/WARN, apply_patch dump). The
                // harness can halt NDJSON emission here, so keep it visible.
                log_lines.push(line.to_string());
                continue;
            }
        };
        match val.get("type").and_then(|t| t.as_str()) {
            Some("thread.started") => {
                session_id = val
                    .get("thread_id")
                    .and_then(|t| t.as_str())
                    .map(String::from);
            }
            Some("item.completed") => {
                let item = val.get("item");
                // Only agent_message items carry the reportable final text;
                // reasoning / command items also arrive as item.completed.
                if item.and_then(|i| i.get("type")).and_then(|t| t.as_str())
                    == Some("agent_message")
                {
                    interim_message = item
                        .and_then(|i| i.get("text"))
                        .and_then(|t| t.as_str())
                        .map(String::from);
                }
            }
            // Codex stating why the turn ended: an upstream refusal (content
            // flagged, rate limit, auth) or a harness error. Kept, because
            // without it a fully explained refusal reads as an unexplained
            // death with a bare interim note, and auto-resume replays it into
            // the identical refusal (observed on 0.146.0; the process exited
            // promptly on its own). `turn.failed` nests the message; the bare `error` event carries it
            // at the top level. They arrive as a pair saying the same thing, so
            // last-writer-wins is fine; a genuine second failure is more
            // informative than the first anyway. A retry notice is also an
            // `error` event, but says the turn goes on: taking it for the
            // turn's end made a turn that later died, or answered, read as
            // failed with "Reconnecting... 1/5". A `turn.failed` whose text is
            // a stale notice (exec falls back to its last error) still ends
            // the turn, and is kept as codex gave it.
            Some("error") => {
                if let Some(m) = val.get("message").and_then(|m| m.as_str()) {
                    if is_retry_notice(m) {
                        retry_notice = Some(m.to_string());
                    } else {
                        turn_error = Some(m.to_string());
                    }
                }
            }
            Some("turn.failed") => {
                if let Some(m) = val
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                {
                    stop = incomplete_stop(m);
                    turn_error = Some(m.to_string());
                }
            }
            // Usage is not read here: this is the captured head, which can
            // end before the stream does. `ExecUsage` reads it live.
            Some("turn.completed") => turns += 1,
            _ => {}
        }
    }

    Stream {
        session_id,
        interim_message,
        turns,
        log_lines,
        turn_error,
        retry_notice,
        stop,
    }
}

#[cfg(test)]
mod exec_usage_tests {
    use super::*;

    const DONE: &str = r#"{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":4,"output_tokens":3,"reasoning_output_tokens":1}}"#;

    fn fold(lines: &[&str], eof: bool) -> ExecUsage {
        let mut u = ExecUsage::default();
        for line in lines {
            u.line(line.as_bytes());
        }
        if eof {
            u.eof();
        }
        u
    }

    #[test]
    fn one_completion_read_whole_after_a_clean_exit_is_the_usage() {
        let u = fold(&[r#"{"type":"turn.started"}"#, DONE, ""], true);
        let usage = u.usage(true).expect("whole stream, one completion");
        assert_eq!(
            (
                usage.total_input,
                usage.cached_input,
                usage.output,
                usage.reasoning_output
            ),
            (10, 4, 3, 1)
        );
        assert!(
            u.usage(false).is_none(),
            "a nonzero exit may have dropped a record"
        );
    }

    #[test]
    fn anything_that_could_hide_a_later_figure_leaves_usage_unknown() {
        assert!(
            fold(&[DONE], false).usage(true).is_none(),
            "no eof: reader cut off"
        );
        let mut skipped = fold(&[DONE], false);
        skipped.skipped();
        skipped.eof();
        assert!(
            skipped.usage(true).is_none(),
            "an oversized line went unread"
        );
        for later in [
            "not json",
            "null",
            r#"{"no":"type"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"turn.failed","error":{"message":"x"}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message"}}"#,
            DONE,
        ] {
            assert!(fold(&[DONE, later], true).usage(true).is_none(), "{later}");
        }
        let lag = r#"{"type":"item.completed","item":{"type":"error","message":"in-process app-server event stream lagged; dropped 3 events"}}"#;
        assert!(
            fold(&[lag, DONE], true).usage(true).is_none(),
            "codex said it lost events"
        );
        let partial = r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#;
        assert!(
            fold(&[partial], true).usage(true).is_none(),
            "missing counters"
        );
        assert!(fold(&[], true).usage(true).is_none(), "no completion");
    }

    #[test]
    fn non_turn_events_after_the_completion_do_not_count_against_it() {
        let notice = r#"{"type":"error","message":"Reconnecting... 1/5"}"#;
        assert!(fold(&[DONE, notice], true).usage(true).is_some());
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;

    fn refresh(total: &str) -> String {
        format!(
            r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{total},"rate_limits":{{}}}}}}"#
        )
    }

    #[test]
    fn only_usage_that_did_not_change_is_not_progress() {
        let mut last = None;
        let first = refresh(r#"{"total_token_usage":{"input_tokens":7}}"#);
        assert!(is_progress(&first, &mut last), "new usage is a response");
        assert!(!is_progress(&first, &mut last), "the same total again");
        assert!(!is_progress(&refresh("null"), &mut last), "no usage at all");
        assert!(
            is_progress(
                &refresh(r#"{"total_token_usage":{"input_tokens":2}}"#),
                &mut last
            ),
            "a reset total, as compaction leaves, is a response"
        );
        assert!(is_progress(
            r#"{"type":"response_item","payload":{"type":"custom_tool_call"}}"#,
            &mut last
        ));
        assert!(is_progress(
            r#"{"type":"world_state","payload":{}}"#,
            &mut last
        ));
        assert!(is_progress("not json", &mut last), "unknown counts");
    }

    // A resumed turn's first refresh repeats the earlier turns' total.
    #[test]
    fn the_seed_keeps_a_resumed_refresh_from_counting() {
        let before = refresh(r#"{"total_token_usage":{"input_tokens":7}}"#);
        let mut last = last_usage_total(&format!("{before}\n{}\n", refresh("null")));
        assert!(!is_progress(&before, &mut last));
    }

    #[test]
    fn a_retry_notice_is_not_a_turn_error_but_a_failure_still_is() {
        let notice = r#"{"type":"error","message":"Reconnecting... 1/5 (Selected model is at capacity. Please try a different model.)"}"#;
        let s = stream(&format!("{notice}\n"));
        assert_eq!(s.turn_error, None);
        assert!(s.retry_notice.is_some_and(|n| n.contains("at capacity")));

        let failed = r#"{"type":"turn.failed","error":{"message":"Reconnecting... 5/5 (exceeded retry limit, last status: 429 Too Many Requests)"}}"#;
        let s = stream(&format!("{notice}\n{failed}\n"));
        assert_eq!(
            s.turn_error.as_deref(),
            Some("Reconnecting... 5/5 (exceeded retry limit, last status: 429 Too Many Requests)"),
            "a turn.failed ends the turn whatever its text"
        );
        let s = stream("{\"type\":\"error\",\"message\":\"boom\"}\n");
        assert_eq!(s.turn_error.as_deref(), Some("boom"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_fixtures as fixtures;

    #[test]
    fn answer_projections_distinguish_real_turns_and_shutdown_phantoms() {
        let answer = format!(
            "{}\n{}\n{}\n",
            fixtures::event(None, "task_started"),
            r#"{"payload":{"type":"agent_message","phase":"final_answer","message":"A"}}"#,
            fixtures::event(None, "task_complete")
        );
        let phantom = format!(
            "{}\n{}\n{}\n",
            fixtures::event(None, "task_started"),
            r#"{"payload":{"type":"message","role":"developer"}}"#,
            r#"{"payload":{"type":"turn_aborted"}}"#
        );
        let rolled_back = fold(&format!("{answer}{phantom}"));
        assert_eq!(rolled_back.current_turn.final_answer.as_deref(), Some("A"));
        assert_eq!(
            rolled_back.latest_phase_answer,
            Some(PhaseAnswer("A".into()))
        );
        assert_eq!(
            rolled_back
                .current_turn
                .last_event
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("?/turn_aborted")
        );
        let real = format!(
            "{}\n{}\n{}\n{}\n",
            fixtures::event(None, "task_started"),
            r#"{"payload":{"type":"user_message","message":"next"}}"#,
            r#"{"payload":{"type":"reasoning"}}"#,
            r#"{"payload":{"type":"turn_aborted"}}"#
        );
        let later = fold(&format!("{answer}{real}"));
        assert!(later.current_turn.final_answer.is_none());
        assert!(!later.current_turn.task_complete);
        assert_eq!(later.latest_phase_answer, Some(PhaseAnswer("A".into())));
        let scoped = fold(&real);
        assert!(scoped.latest_phase_answer.is_none());
    }

    #[test]
    fn stream_interim_and_task_completion_never_become_phase_answers() {
        let raw = format!(
            "{}{}",
            "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"Working\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"last_agent_message\":\"Working\"}}\n"
        );
        assert_eq!(stream(&raw).interim_message.as_deref(), Some("Working"));
        let rollout = fold(&raw);
        assert!(rollout.current_turn.task_complete);
        assert!(rollout.current_turn.final_answer.is_none());
        assert!(rollout.latest_phase_answer.is_none());
    }

    #[test]
    fn only_codex_incomplete_response_is_a_classified_stop() {
        use crate::harness::{Stop, StopKind};
        let output = Some(Stop::new(StopKind::OutputLimit, "max_output_tokens"));
        assert_eq!(
            incomplete_stop("Incomplete response returned, reason: max_output_tokens"),
            output
        );
        assert_eq!(
            incomplete_stop(
                "Incomplete response returned, reason: max_output_tokens (request id abc)"
            ),
            output
        );
        assert_eq!(
            incomplete_stop("Incomplete response returned, reason: something_new"),
            Some(Stop::new(StopKind::Other, "something_new"))
        );
        for not_a_stop in [
            // The content filter: a different error that embeds the words.
            "stream disconnected before completion: Incomplete response returned, reason: content_filter",
            "Incomplete response returned, reason: ",
            "Incomplete response returned, reason: max_output_tokens trailing",
            "turn failed",
        ] {
            assert_eq!(incomplete_stop(not_a_stop), None, "{not_a_stop}");
        }
        let raw = "{\"type\":\"turn.failed\",\"error\":{\"message\":\"Incomplete response returned, reason: max_output_tokens\"}}\n";
        let parsed = stream(raw);
        assert_eq!(parsed.stop, output);
        assert!(
            parsed.turn_error.is_some(),
            "the stated reason is kept beside it"
        );
    }
}

#[cfg(test)]
mod forensic_value_tests {
    use super::*;
    #[test]
    fn unknown_event_kinds_and_raw_tool_ids_remain_evidence() {
        let event = fold(r#"{"type":"future/top","payload":{"type":"future/payload"}}"#)
            .current_turn
            .last_event
            .expect("event");
        assert_eq!(event.top.as_deref(), Some("future/top"));
        assert_eq!(event.payload.as_deref(), Some("future/payload"));
        assert_eq!(event.to_string(), "future/top/future/payload");
        assert_eq!(
            fold("{}")
                .current_turn
                .last_event
                .expect("unknown")
                .to_string(),
            "?/?"
        );
        let tools = concat!(
            "{\"payload\":{\"type\":\"function_call\",\"call_id\":\"\",\"name\":\"empty\"}}\n",
            "{\"payload\":{\"type\":\"function_call\",\"name\":\"unidentified\"}}\n",
            "{\"payload\":{\"type\":\"function_call_output\"}}\n"
        );
        let tool = fold(tools)
            .current_turn
            .last_in_flight_tool
            .expect("missing output ID matches nothing");
        assert_eq!(tool.name, "unidentified");
        assert!(tool.call_id.is_none());
        let tool = fold(&format!("{tools}{{\"payload\":{{\"type\":\"function_call\",\"call_id\":\"x\",\"name\":\"named\"}}}}\n{{\"payload\":{{\"type\":\"function_call_output\",\"call_id\":\"x\"}}}}\n")).current_turn.last_in_flight_tool.expect("unidentified stays pending");
        assert!(tool.call_id.is_none());
        let empty = fold(
            "{\"payload\":{\"type\":\"function_call\",\"call_id\":\"\",\"name\":\"empty\"}}\n",
        )
        .current_turn
        .last_in_flight_tool
        .expect("empty ID is raw evidence");
        assert_eq!(empty.call_id.as_deref(), Some(""));
    }
}
