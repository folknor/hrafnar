//! The agy adapter: Google's Antigravity CLI, `agy`, run headless with
//! stream-json in both directions. agy is a closed binary, so everything here
//! rests on its help, its release notes and probes of agy 1.5.32.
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
//!   history. Each line agy reads is one turn of the same process, which is
//!   also the channel a continuation after a permission denial needs.
//! - The `result` event decides the turn; the exit status is forensics, kept
//!   on the digest (exit 2 is a usage error with no stream, exit 3 a model or
//!   API failure with an `AGY_ERROR: {...}` line on stderr, exit 1 a signal
//!   or a malformed input line).
//! - agy cuts a turn short the moment a tool call needs a permission headless
//!   mode cannot ask for, and still reports `status: SUCCESS` with an empty
//!   `response` and exit 0. The only sign is the result's `denied_actions`,
//!   so a result naming any denial is never an answer.
//! - `result.usage` and `num_turns` are the conversation's running totals,
//!   not the turn's. Each finished `agent_response` step carries its own
//!   usage, so an invocation's spend is the sum of its own steps, never a
//!   difference of results: a resumed process has no earlier result to
//!   subtract, and one that dies before its result still spent its steps.
//! - Not interruptible (`Harness::interruptible`): no stop arm, so a signalled
//!   `hrafnar` ends the run through keeper teardown.
//! - Permissions come from the run's `PermissionPlan` as flags before `-p=`
//!   (`Permissions::agy_args`): none when the profile omits `sandbox`, so
//!   agy's own settings and saved mode apply; `--mode auto --sandbox` plus
//!   one `--add-dir` per effective root for `workspace-write`;
//!   `--mode auto --dangerously-skip-permissions` for `danger-full-access`.
//!   hrafnar writes no `--settings` allow rules: `--add-dir` opens a root to
//!   the shell and the file tools alike.

use super::stream::{Capture, Observer, read_stream};
use super::*;

/// How much of an `AGY_ERROR` payload or stderr is quoted in a reason.
const AGY_DETAIL_MAX: usize = 2000;

/// The marker agy prints before a structured model or API failure. Its
/// payload's field names are not documented, so it is quoted, never parsed.
const AGY_ERROR_MARKER: &str = "AGY_ERROR:";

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
    results: Vec<AgyResult>,
    evidence: ModelEvidence,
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

    fn record(&mut self, line: &[u8]) -> Seen {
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
                if let Some(body) = event.get("result")
                    && self.ours(body, "result")
                {
                    match serde_json::from_value::<AgyResult>(body.clone()) {
                        Ok(result) => self.results.push(result),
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
            (None, _) => false,
        }
    }

    fn step(&mut self, step: &serde_json::Value) {
        if step.get("step_type").and_then(|t| t.as_str()) != Some("agent_response") {
            return;
        }
        // The model is producing this response, so its request's prefix was
        // processed: evidence for the cold-cache clock.
        if step
            .get("text_delta")
            .and_then(|t| t.as_str())
            .is_some_and(|t| !t.is_empty())
        {
            self.evidence.stamp();
        }
        if step.get("state").and_then(|s| s.as_str()) != Some("DONE") {
            return;
        }
        let Some(index) = step.get("step_index").and_then(serde_json::Value::as_u64) else {
            return;
        };
        let Some(usage) = step
            .get("usage")
            .and_then(|u| serde_json::from_value::<RawUsage>(u.clone()).ok())
        else {
            return;
        };
        // A response that only called tools has no text, but its output
        // tokens are the model's work all the same.
        if usage.output_tokens > 0 {
            self.evidence.stamp();
        }
        self.steps.insert(
            index,
            Usage::from_parts(
                usage.input_tokens,
                0,
                usage.cache_read_tokens,
                usage.output_tokens,
                usage.thinking_tokens,
            ),
        );
    }

    /// The invocation's own spend: its finished response steps, summed.
    /// `None` when no step reported usage, which is unknown, not zero.
    fn usage(&self) -> Option<Usage> {
        (!self.steps.is_empty()).then(|| {
            self.steps.values().fold(Usage::default(), |mut sum, u| {
                sum += u;
                sum
            })
        })
    }
}

/// What a finished agy process amounts to: a turn, or nothing established.
#[derive(Debug)]
enum AgyTurn {
    Turn {
        text: String,
        outcome: Outcome,
        denials: Denials,
    },
    /// No `init` was accepted: nothing of the session can be vouched for.
    NotStarted(String),
}

/// The `AGY_ERROR` payload agy printed on stderr, quoted and bounded.
fn agy_error(stderr: &str) -> Option<String> {
    stderr.lines().find_map(|line| {
        line.trim()
            .strip_prefix(AGY_ERROR_MARKER)
            .map(|payload| truncate(payload.trim(), AGY_DETAIL_MAX))
    })
}

/// Classify a finished process from its decoded stream and stderr. `clean_exit`
/// is the exit status's only role: telling a process that died before its
/// result from one that exited cleanly without printing it.
fn interpret(stream: &AgyStream, stderr: &str, clean_exit: bool) -> AgyTurn {
    let error_line = agy_error(stderr);
    if !stream.started() {
        let mut detail: Vec<String> = stream.protocol.clone();
        if let Some(payload) = &error_line {
            detail.push(format!("{AGY_ERROR_MARKER} {payload}"));
        } else if !stderr.trim().is_empty() {
            detail.push(truncate(stderr.trim(), AGY_DETAIL_MAX));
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
                    let failed = !stated.is_empty() || !unverified.is_empty() || stop.is_some();
                    if !failed {
                        if text.trim().is_empty() {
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
    }
}

/// The argv after the harness command's own leading args. `-p=` comes last:
/// `-p` takes the next argument as its prompt, and the empty prompt sends
/// agy to stdin for its turns.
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
}

pub(super) async fn run_agy(
    launch: &super::LaunchSpec,
    plan: &permissions::PermissionPlan,
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
) -> Result<RunOutput> {
    let harness = Harness::Agy;
    let session = &launch.start;
    let selection = &launch.settings.selection;
    selection.validate(harness)?;
    session.validate(harness)?;
    // The effective paths, the same list the launch announces and records.
    let permission_args = plan.permissions.agy_args(&plan.paths)?;
    let project_root = launch.root.as_path();
    let spec = ProcessSpec::new(
        runtime.commands.get(harness),
        launch_args(session, selection, permission_args),
        project_root,
        &[],
        launch.settings.env.as_ref(),
        &[],
        Stdin::Pipe(prompt_line(&launch.prompt)),
    );
    // A resume's marker goes up before the spawn, so `hrafnar message` finds
    // the turn in flight once the launch signal releases its lock; a fresh
    // run's goes up when `init` names the conversation.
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
            None,
        ),
        SessionStart::Fresh { .. } => Lease::learned_in(
            harness,
            project_root,
            &runtime.data,
            &runtime.run_id,
            runtime.reservation.clone(),
            runtime.predecessor.as_ref(),
            None,
        ),
    };
    let lease = Lease::clone(&owner);
    let (mut run, pipes) = Run::spawn(harness, &spec, session, LeaseUse::Owned(owner), runtime)?;
    let decoded = std::sync::Arc::new(std::sync::Mutex::new(AgyStream::new(session.id())));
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
    let stderr_task = tokio::spawn(read_capped(
        pipes.stderr,
        STDERR_CAPTURE_CAP,
        std::sync::Arc::clone(&stderr_shared),
    ));
    run.track(&stdout_task);
    run.track(&stderr_task);
    run.launch(launched).await?;
    run.wait(std::future::pending::<()>()).await;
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
    let stderr = String::from_utf8_lossy(&stderr_buf).into_owned();
    let stream = decoded
        .lock()
        .map(|stream| stream.clone())
        .unwrap_or_default();
    let (text, outcome, denials) = match interpret(&stream, &stderr, status.success()) {
        AgyTurn::Turn {
            text,
            outcome,
            denials,
        } => (text, outcome, denials),
        AgyTurn::NotStarted(_) if stopped_by_signal => {
            anyhow::bail!("not started: hrafnar was signalled to stop before agy's init event");
        }
        AgyTurn::NotStarted(detail) => {
            let error = anyhow::anyhow!("agy did not start a turn: {detail}");
            return Err(match ended.stdin {
                Err(write) => write.context(error.to_string()),
                Ok(()) => error,
            });
        }
    };
    let outcome = {
        let outcome = outcome.ended(interrupt_requested, stopped_by_signal, None);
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
    let text = if !outcome.has_answer() && text.trim().is_empty() {
        outcome.placeholder(harness)
    } else {
        text
    };
    let usage = stream.usage();
    let digest = Digest {
        turns: u32::try_from(stream.results.len()).unwrap_or(u32::MAX),
        usage_unreported: usage.is_none(),
        usage: usage.unwrap_or_default(),
        denials,
        ..status_digest(status)
    };
    Ok(RunOutput {
        text,
        outcome,
        model_evidence: stream.evidence.at(),
        session_id: session.result_id(stream.session.clone()),
        harness_home: None,
        transcript_span: None,
        digest: Some(digest),
        // agy names the requested model in `init`, which is the request
        // echoed, not evidence of what served it.
        served: Served::default(),
        leftovers,
    })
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

    fn turn(stream: &AgyStream, stderr: &str, clean: bool) -> (String, Outcome, Denials) {
        match interpret(stream, stderr, clean) {
            AgyTurn::Turn {
                text,
                outcome,
                denials,
            } => (text, outcome, denials),
            AgyTurn::NotStarted(why) => panic!("not started: {why}"),
        }
    }

    #[test]
    fn a_clean_result_is_an_answer_and_usage_is_the_invocations_steps() {
        let stream = decode(
            None,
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
            stream.usage(),
            Some(Usage::from_parts(12487 + 2488, 0, 10228, 290, 198)),
            "the steps, never the conversation's cumulative result usage"
        );
        assert_eq!(stream.session.as_deref(), Some(SID));
        assert!(stream.evidence.at().is_some());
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

    #[test]
    fn identity_must_match_before_anything_is_credited() {
        let other = "11111111-2222-4333-8444-555555555555";
        // A resume whose init names another conversation establishes nothing.
        let stream = decode(Some(SID), &[init(other), step(1, 10, 0, 5, 0)]);
        assert!(stream.session.is_none());
        assert!(stream.usage().is_none());
        match interpret(&stream, "", true) {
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
        assert!(stream.usage().is_none());
        let (_, outcome, _) = turn(&stream, "", true);
        assert!(!outcome.has_answer());
        let why = outcome.unverified.expect("protocol");
        assert!(why.contains("second init"), "{why}");
        assert!(why.contains(other), "{why}");
        // No init at all: nothing started, stderr is the reason.
        match interpret(&decode(None, &[]), "error: unknown flag\n", false) {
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
}
