//! Unit tests of claude harness behavior.

use super::*;
use crate::harness::claude_token::Redactor;
use std::path::Path;

/// Two refused calls whose ids differ only by the token stay two, and
/// neither description shows it.
#[test]
fn redacting_a_denial_does_not_change_the_count() {
    let token = "sk-ant-oat01-0123456789abcdefghijklmnop";
    let env = std::collections::BTreeMap::from([(
        crate::harness::claude_token::TOKEN_VAR.to_owned(),
        token.to_owned(),
    )]);
    let denied = |id: &str| serde_json::json!({"tool_name":"Bash","tool_use_id":id,"tool_input":{"command":token}});
    let line = serde_json::json!({"type":"result","is_error":false,
        "permission_denials":[denied(token), denied("<redacted claude token>")]})
    .to_string();
    let mut metrics =
        ClaudeMetrics::new(Dialect::Claude).redacting(Redactor::for_child(Some(&env)));
    metrics.record_line(line.as_bytes());
    assert_eq!(metrics.denials.count, 2);
    assert!(
        metrics.denials.shown.iter().all(|d| !d.contains(token)),
        "{:?}",
        metrics.denials.shown
    );
}

#[test]
fn an_inherited_environment_that_hides_claudes_sessions_is_refused() {
    use std::os::unix::ffi::OsStringExt;
    let check = |name: &'static str, value: &[u8]| {
        let value = std::ffi::OsString::from_vec(value.to_vec());
        refuse_config_dir_in(move |asked| (asked == name).then(|| value.clone()))
    };
    check("HOME", b"/home/someone").expect("an ordinary home");
    let err = check("HOME", b"/h/\xff").expect_err("claude cannot represent it");
    assert!(err.to_string().contains("not valid UTF-8"), "{err}");
    let err = check("CLAUDE_CONFIG_DIR", b"").expect_err("set at all");
    assert!(err.to_string().contains("CLAUDE_CONFIG_DIR"), "{err}");
}

#[tokio::test]
async fn a_claude_stream_is_read_whole_without_being_captured() {
    let mut stream = format!("{CLAUDE_INIT}\n");
    let middle = r#"{"type":"result","subtype":"success","is_error":false,"result":"MIDDLE-ANSWER","session_id":"s","num_turns":3,"usage":{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":30,"output_tokens":40,"output_tokens_details":{"thinking_tokens":5}},"total_cost_usd":0.1,"modelUsage":{"claude-sonnet-4":{"costUSD":0.1}}}"#;
    stream.push_str(middle);
    stream.push('\n');
    for i in 0..1000 {
        stream.push_str(&format!("{{\"type\":\"assistant\",\"n\":{i}}}\n"));
    }
    stream.push_str(CLAUDE_OK);
    stream.push('\n');
    let head = new_shared_buf();
    let metrics = std::sync::Arc::new(std::sync::Mutex::new(super::ClaudeMetrics::default()));
    // A lease with no marker: `ready` only records the fact.
    let owner = Lease::learned(
        Harness::Claude,
        Path::new("/nonexistent"),
        &crate::data::DataDir::unavailable(),
        &crate::sessions::handoff::RunId::default(),
        None,
        None,
    );
    let lease = Lease::clone(&owner);
    read_stream(
        stream.as_bytes(),
        Capture::head(std::sync::Arc::clone(&head), 0),
        ClaudeObserver {
            metrics: std::sync::Arc::clone(&metrics),
            lease: lease.clone(),
        },
    )
    .await;
    assert!(lease.is_ready(), "the init event is seen");
    assert!(head.lock().expect("head").is_empty());
    let metrics = metrics.lock().expect("metrics").clone();
    let super::ClaudeOutcome::Answered { text, .. } = metrics.conclude("").expect("a result")
    else {
        panic!("the last result is an answer");
    };
    assert_eq!(text, "LAUNCHED");
    assert_eq!(metrics.turns, 5);
    let usage = metrics.whole_usage().expect("usage");
    assert_eq!(usage.total_input, 10 + 20 + 30 + 4 + 25470 + 22520);
    assert_eq!(usage.cached_input, 30 + 22520);
    assert_eq!(usage.output, 40 + 149);
    assert_eq!(usage.reasoning_output, 5);
    assert_eq!(
        metrics.served().model_label().as_deref(),
        Some("claude-opus-5-5,claude-sonnet-4")
    );
    assert_eq!(
        metrics.served().cost_usd,
        None,
        "claude's cost comes from its usage deltas, which these results lack"
    );
}

#[test]
fn a_missing_claude_result_does_not_dump_the_stream_into_the_error() {
    let big = "x".repeat(100_000);
    let stdout = claude_stream(&[
        CLAUDE_INIT,
        &format!(r#"{{"type":"user","tool_result":"{big}"}}"#),
    ]);
    let err = super::interpret_claude_output(&Redactor::default(), Dialect::Claude, &stdout, "")
        .expect_err("no result");
    assert!(
        err.to_string().len() < 2000 + 200,
        "error is {} chars",
        err.to_string().len()
    );
}

/// claude's first `stream-json` event, trimmed.
const CLAUDE_INIT: &str = r#"{"type":"system","subtype":"init","session_id":"2f8b2c2f-d939-4823-a615-7ebd6637f958","model":"claude-opus-5-5"}"#;

/// A clean claude result event, trimmed from a real Claude Code 2.1.284 run.
const CLAUDE_OK: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"LAUNCHED","session_id":"2f8b2c2f-d939-4823-a615-7ebd6637f958","num_turns":2,"terminal_reason":"completed","api_error_status":null,"total_cost_usd":0.21126,"usage":{"input_tokens":4,"cache_creation_input_tokens":25470,"cache_read_input_tokens":22520,"output_tokens":149,"output_tokens_details":{"thinking_tokens":0}},"modelUsage":{"claude-opus-5-5":{"costUSD":0.21126}}}"#;

/// `events` as claude's stream: one event per line.
fn claude_stream(events: &[&str]) -> String {
    events.join("\n") + "\n"
}

#[test]
fn the_version_claude_states_at_startup_is_kept_when_it_is_plain_text() {
    let init = |version: &str| {
        serde_json::json!({
            "type": "system", "subtype": "init", "session_id": "s",
            "claude_code_version": version,
        })
        .to_string()
    };
    let reported = |lines: &[&str]| claude_served(&lines.join("\n")).reported_version;
    assert_eq!(
        reported(&[&init("2.1.353"), &init("2.1.354")]).as_deref(),
        Some("2.1.353"),
        "the first init's"
    );
    assert_eq!(reported(&[CLAUDE_INIT]), None);
    for unfit in ["", "2.1\u{1b}[2J", &"9".repeat(65)] {
        assert_eq!(reported(&[&init(unfit)]), None, "{unfit:?}");
    }
    // Another event carrying the key says nothing of claude.
    let other = r#"{"type":"system","subtype":"status","claude_code_version":"9.9.9"}"#;
    assert_eq!(reported(&[other]), None);
}

#[test]
fn claude_clean_result_is_an_answer() {
    let stdout = claude_stream(&[CLAUDE_INIT, CLAUDE_OK]);
    let outcome =
        super::interpret_claude_output(&Redactor::default(), Dialect::Claude, &stdout, "")
            .expect("a result object");
    let super::ClaudeOutcome::Answered {
        text, session_id, ..
    } = outcome
    else {
        panic!("is_error false is an answer");
    };
    assert_eq!(text, "LAUNCHED");
    assert_eq!(
        session_id.as_deref(),
        Some("2f8b2c2f-d939-4823-a615-7ebd6637f958")
    );
}

#[test]
fn claude_api_error_is_a_stated_failure_that_keeps_its_session() {
    // Real output for `--model no-such-model-xyz`: exit 1, and a result object
    // that still says `subtype: "success"`; only `is_error` gives it away. The
    // session exists on disk, so the id must survive; text mode discarded it.
    let unknown_model = claude_stream(&[
        CLAUDE_INIT,
        r#"{"type":"result","subtype":"success","is_error":true,"result":"There's an issue with the selected model (no-such-model-xyz). It may not exist or you may not have access to it. Run --model to pick a different model.","session_id":"ff2d6c14-1b45-481f-85a2-24e367d9e6ad","num_turns":1,"terminal_reason":"api_error","api_error_status":404,"total_cost_usd":0}"#,
    ]);
    let outcome = super::interpret_claude_output(
        &Redactor::default(),
        Dialect::Claude,
        &unknown_model,
        r#"[claude-code:unrecognized_model] {"model":"no-such-model-xyz"}"#,
    )
    .expect("an error result is still a result, not a launch failure");
    let super::ClaudeOutcome::NoAnswer {
        stated: Some(reason),
        unverified: None,
        session_id,
        ..
    } = outcome
    else {
        panic!("is_error true is a stated failure, whatever the subtype says");
    };
    assert!(reason.contains("api_error"), "{reason}");
    assert!(reason.contains("404"), "{reason}");
    assert!(
        reason.contains("issue with the selected model"),
        "claude's own explanation is persisted: {reason}"
    );
    assert_eq!(
        session_id.as_deref(),
        Some("ff2d6c14-1b45-481f-85a2-24e367d9e6ad")
    );
}

#[test]
fn claude_result_without_is_error_fails_closed() {
    // A claude that stopped reporting the flag must not pass every run off as
    // answered.
    let unflagged = r#"{"type": "result", "result": "maybe", "session_id": "s"}"#;
    let outcome =
        super::interpret_claude_output(&Redactor::default(), Dialect::Claude, unflagged, "")
            .expect("a result object");
    let super::ClaudeOutcome::NoAnswer {
        stated: None,
        unverified: Some(reason),
        ..
    } = outcome
    else {
        panic!("a result with no is_error is hrafnar's diagnosis, not an answer");
    };
    assert_eq!(
        reason,
        "hrafnar could not classify claude result (no is_error flag): maybe"
    );
}

#[test]
fn claude_output_without_a_result_object_is_a_launch_failure() {
    let err = super::interpret_claude_output(
        &Redactor::default(),
        Dialect::Claude,
        "",
        "Error: not logged in",
    )
    .expect_err("no result object: nothing ran");
    assert!(err.to_string().contains("not logged in"), "{err}");
    // A stream cut off after its first event is not a result either: the
    // shape a claude killed mid-turn leaves. (`run_claude_compat` still keeps that
    // run's session: see `a_claude_compatible_run_that_dies_after_starting_keeps_its_session`.)
    let err = super::interpret_claude_output(
        &Redactor::default(),
        Dialect::Claude,
        &claude_stream(&[CLAUDE_INIT]),
        "",
    )
    .expect_err("a system event is not a result");
    assert!(err.to_string().contains("no result object"), "{err}");
}

#[test]
fn claude_interrupted_turn_is_not_an_answer() {
    // Real shape of a SIGINT mid-command: exit 0, and a result that says
    // `error_during_execution` / `aborted_tools` with no `result` text at all.
    // Only `is_error` stops it reading as an empty answer.
    let stdout = claude_stream(&[
        CLAUDE_INIT,
        r#"{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"4397a6d5-4943-4b52-a0b6-d20c75078bd9","num_turns":3,"terminal_reason":"aborted_tools","stop_reason":"tool_use"}"#,
    ]);
    let outcome =
        super::interpret_claude_output(&Redactor::default(), Dialect::Claude, &stdout, "")
            .expect("a result object");
    let super::ClaudeOutcome::NoAnswer {
        stated: Some(reason),
        session_id,
        ..
    } = outcome
    else {
        panic!("an aborted turn is not an answer");
    };
    assert!(reason.contains("aborted_tools"), "{reason}");
    assert_eq!(
        session_id.as_deref(),
        Some("4397a6d5-4943-4b52-a0b6-d20c75078bd9")
    );
}

/// A main-agent message as claude 2.1.358 prints it: `stop_reason` is null
/// whether or not it is the turn's last.
fn claude_message(id: &str, block: &str) -> String {
    format!(
        r#"{{"type":"assistant","message":{{"model":"claude-opus-5-6","id":"{id}","content":[{block}],"stop_reason":null}},"parent_tool_use_id":null}}"#
    )
}

fn text_block(text: &str) -> String {
    format!(r#"{{"type":"text","text":"{text}"}}"#)
}

/// The result of a turn that ended in its Stop hooks, `text` its raw `result`.
fn stop_hook_result(stop_reason: &str, text: &str) -> String {
    format!(
        r#"{{"type":"result","subtype":"success","is_error":false,"session_id":"s","num_turns":2,"terminal_reason":"stop_hook_prevented","stop_reason":"{stop_reason}"{text}}}"#
    )
}

const INTERRUPT_NOTE: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]},"parent_tool_use_id":null}"#;

/// `(text, cut)` for an answer; `None` for hrafnar's own diagnosis that there
/// is none.
fn stop_hook_outcome(events: &[&str]) -> Option<(String, bool)> {
    let outcome = super::interpret_claude_output(
        &Redactor::default(),
        Dialect::Claude,
        &claude_stream(events),
        "",
    )
    .expect("a result object");
    match outcome {
        super::ClaudeOutcome::Answered { text, cut, .. } => Some((text, cut)),
        super::ClaudeOutcome::NoAnswer { unverified, .. } => {
            assert!(unverified.is_some());
            None
        }
    }
}

// `stop-hook --signal=INT` and `stop-hook-ends` in
// scripts/claude_background_probe.py.
#[test]
fn a_reply_whose_stop_hooks_were_cut_short_is_the_answer() {
    let reply = claude_message("m1", &text_block("HELLO"));
    let empty = stop_hook_result("end_turn", r#","result":"""#);
    let heartbeat =
        r#"{"type":"tool_progress","tool_name":"Stop","parent_tool_use_id":"x","heartbeat":true}"#;
    assert_eq!(
        stop_hook_outcome(&[CLAUDE_INIT, &reply, heartbeat, INTERRUPT_NOTE, &empty]),
        Some(("HELLO".into(), true))
    );
    // A hook that ended the run itself: claude's result holds the reply.
    let ended = stop_hook_result("end_turn", r#","result":"HELLO""#);
    assert_eq!(
        stop_hook_outcome(&[CLAUDE_INIT, &reply, &ended]),
        Some(("HELLO".into(), false))
    );
    // One message of two blocks, in events of their own.
    let more = claude_message("m1", &text_block("AGAIN"));
    assert_eq!(
        stop_hook_outcome(&[CLAUDE_INIT, &reply, &more, INTERRUPT_NOTE, &empty]),
        Some(("HELLO\nAGAIN".into(), true))
    );
}

#[test]
fn text_the_model_went_on_from_is_never_the_answer() {
    let commentary = claude_message("m1", &text_block("let me look"));
    let call = claude_message(
        "m1",
        r#"{"type":"tool_use","id":"t","name":"Bash","input":{}}"#,
    );
    let tool_result = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t"}]},"parent_tool_use_id":null}"#;
    let feedback = r#"{"type":"user","message":{"content":[{"type":"text","text":"Stop hook feedback:"}]},"parent_tool_use_id":null,"isSynthetic":true}"#;
    let textless = claude_message("m2", r#"{"type":"thinking","thinking":""}"#);
    let empty = stop_hook_result("end_turn", r#","result":"""#);
    for (went_on, why) in [
        (vec![call.as_str(), tool_result], "a tool call"),
        (vec![tool_result], "a tool result alone"),
        (vec![feedback], "a Stop hook's feedback"),
        (vec![textless.as_str()], "a later message without text"),
        (vec!["not json"], "a line that could not be read"),
    ] {
        let mut events = vec![CLAUDE_INIT, commentary.as_str()];
        events.extend(went_on);
        events.extend([INTERRUPT_NOTE, empty.as_str()]);
        assert!(stop_hook_outcome(&events).is_none(), "{why}");
    }
    // Neither a result with no text field nor one cut off at a limit is
    // claude's sign of a finished turn.
    for result in [
        stop_hook_result("end_turn", ""),
        stop_hook_result("max_tokens", r#","result":"""#),
        empty.replace(r#""subtype":"success","#, ""),
    ] {
        assert!(stop_hook_outcome(&[CLAUDE_INIT, &commentary, &result]).is_none());
    }
}

#[test]
fn only_a_heartbeat_is_no_output() {
    use crate::harness::claude_stream::is_heartbeat;
    assert!(is_heartbeat(
        br#"{"type":"tool_progress","tool_name":"Bash","heartbeat":true}"#
    ));
    for line in [
        r#"{"type":"tool_progress","tool_name":"Bash"}"#.to_owned(),
        claude_message("m", &text_block(r#"a \"heartbeat\": true"#)),
    ] {
        assert!(!is_heartbeat(line.as_bytes()), "{line}");
    }
}

#[test]
fn claude_last_result_in_the_stream_is_the_answer() {
    // A background subagent's result is handed back in a second turn, and the
    // stream then carries one result per turn: the first is the model's
    // "launched" note, the last its answer.
    let first = CLAUDE_OK;
    let last = r#"{"type":"result","subtype":"success","is_error":false,"result":"PROBE-B-DONE","session_id":"2f8b2c2f-d939-4823-a615-7ebd6637f958","num_turns":1}"#;
    let stdout = claude_stream(&[CLAUDE_INIT, first, CLAUDE_INIT, last]);
    let outcome =
        super::interpret_claude_output(&Redactor::default(), Dialect::Claude, &stdout, "")
            .expect("a result object");
    let super::ClaudeOutcome::Answered { text, .. } = outcome else {
        panic!("the last result is an answer");
    };
    assert_eq!(text, "PROBE-B-DONE");
}

#[test]
fn claude_usage_and_served_are_read_from_the_result() {
    let (turns, usage) = super::claude_usage(CLAUDE_OK);
    assert_eq!(turns, Some(2));
    let usage = usage.expect("usage");
    // Uncached input, cache writes and cache reads together, as codex counts
    // input; the reads are the cached share.
    assert_eq!(usage.total_input, 4 + 25470 + 22520);
    assert_eq!(usage.cached_input, 22520);
    assert_eq!(usage.output, 149);
    assert_eq!(
        super::claude_served(CLAUDE_OK),
        super::Served::new(["claude-opus-5-5".to_string()], None),
        "total_cost_usd is the session's, not this invocation's"
    );
    assert_eq!(super::claude_usage("not json").0, None);
}

/// A result carrying claude's per-result usage delta, as claude 2.1.337
/// prints it (`scripts/claude_result_usage.sh`).
fn delta_result(index: u64, model: &str, cost: f64, write_1h: u64) -> String {
    format!(
        r#"{{"type":"result","result_index":{index},"total_cost_usd":9.99,"modelUsage":{{"{model}":{{}}}},"model_usage_since_last_result":{{"{model}":{{"inputTokens":2,"outputTokens":4,"cacheReadInputTokens":10,"cacheCreationInputTokens":{write_1h},"cacheCreationEphemeral5mInputTokens":0,"cacheCreationEphemeral1hInputTokens":{write_1h},"costUSD":{cost}}}}}}}"#
    )
}

#[test]
fn claude_served_models_and_cost_sum_every_result() {
    let first = delta_result(0, "claude-opus-5-5", 0.25, 100);
    let second = delta_result(1, "claude-sonnet-4", 0.05, 7);
    let stdout = claude_stream(&[CLAUDE_INIT, &first, &second]);
    let served = super::claude_served(&stdout);
    assert_eq!(
        served.model_label().as_deref(),
        Some("claude-opus-5-5,claude-sonnet-4")
    );
    let cost = served.cost_usd.expect("cost");
    assert!(
        (cost - 0.30).abs() < 1e-12,
        "the deltas, never total_cost_usd: {cost}"
    );
    let ledger = served.ledger.expect("ledger");
    assert!(ledger.complete);
    let opus = &ledger.models["claude-opus-5-5"];
    assert_eq!(
        (
            opus.input,
            opus.cache_read,
            opus.cache_write,
            opus.cache_write_1h,
            opus.output
        ),
        (2, 10, 100, 100, 4)
    );
    assert_eq!(ledger.models["claude-sonnet-4"].cache_write_1h, 7);
}

/// The ledger's failed checks, after asserting `complete` agrees with them.
fn partial_reasons(served: super::Served) -> Vec<crate::harness::PartialReason> {
    let ledger = served.ledger.expect("ledger");
    assert_eq!(ledger.complete, ledger.partial_reasons.is_empty());
    ledger.partial_reasons.into_iter().collect()
}

#[test]
fn a_claude_ledger_with_a_gap_or_unstated_work_is_partial() {
    use crate::harness::PartialReason::*;
    let first = delta_result(0, "m", 0.1, 1);
    let skipped = delta_result(2, "m", 0.1, 1);
    let gap = super::claude_served(&claude_stream(&[&first, &skipped]));
    assert_eq!(
        partial_reasons(gap),
        [IndexOutOfSequence],
        "index 1 is missing"
    );
    let tool = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#;
    let after = super::claude_served(&claude_stream(&[&first, tool]));
    assert_eq!(
        partial_reasons(after),
        [EventAfterResult],
        "work after the last result went unstated"
    );
    let without = super::claude_served(&claude_stream(&[&first, CLAUDE_OK]));
    assert_eq!(
        partial_reasons(without),
        [ResultWithoutDelta, IndexOutOfSequence],
        "a result without its delta, or its index"
    );
    let mut cut = super::ClaudeMetrics::new(Dialect::Claude);
    cut.record_line(first.as_bytes());
    assert_eq!(
        partial_reasons(cut.served()),
        [StreamNotEnded],
        "the reader stopped before the end of the stream"
    );
    assert!(
        super::claude_served(CLAUDE_OK).ledger.is_none(),
        "no delta at all: no ledger"
    );
}

/// Claude 2.1.350 reports each refused tool call as a `system` event whose
/// `message` is a string (captured in a live stream). It does not fit the
/// auth reader's shape, and it must not cost the ledger its coverage: it is
/// an identifiable non-result, before the result, and hides no delta.
const CLAUDE_PERMISSION_DENIED: &str = r#"{"type":"system","subtype":"permission_denied","tool_name":"Bash","tool_use_id":"toolu_018wDtEhix2YBSFKYdYm2dnA","decision_reason_type":"subcommandResults","message":"Permission to use Bash with command sleep 70 has been denied.","uuid":"0a4e0aa0-1ebd-4810-be67-74e5eb1d17d0","session_id":"20cab4c2-065a-40a6-aab7-aa31248a01d5","written_at":"2026-12-16T21:19:31.381Z"}"#;

#[test]
fn a_permission_denial_leaves_the_ledger_complete_and_replay_closed() {
    use crate::harness::PartialReason::*;
    let result = delta_result(0, "m", 0.1, 1);
    let stdout = claude_stream(&[CLAUDE_INIT, CLAUDE_PERMISSION_DENIED, "", &result]);
    let metrics = super::summarize_claude_output(&stdout);
    assert!(
        metrics.served().ledger.expect("ledger").complete,
        "a denial and a blank line hide no result"
    );
    // The auth reader keeps its own verdict on the same line: a denial
    // before an auth failure still bars a replay of the prompt.
    assert_eq!(
        auth_of(
            &[AUTH_INIT, CLAUDE_PERMISSION_DENIED, AUTH_ERROR, AUTH_RESULT],
            true
        ),
        Some(AuthFailure::Unknown)
    );
    assert_eq!(
        auth_of(&[AUTH_INIT, AUTH_ERROR, AUTH_RESULT], true),
        Some(AuthFailure::BeforeWork),
        "the same stream without the denial is replayable"
    );
    // Malformed fields on an identifiable non-result after the result still
    // trip the tail rule; a line with no usable type may have been a result.
    let odd_tail = r#"{"type":"system","model_usage_since_last_result":[]}"#;
    let tail = super::claude_served(&claude_stream(&[&result, odd_tail]));
    assert_eq!(partial_reasons(tail), [EventAfterResult]);
    // No usable type, null or absent alike.
    for typeless in [
        r#"{"type":null,"model_usage_since_last_result":{}}"#,
        r#"{"model_usage_since_last_result":{}}"#,
    ] {
        let damaged = super::claude_served(&claude_stream(&[typeless, &result]));
        assert_eq!(partial_reasons(damaged), [UnreadableLine], "{typeless}");
    }
    let garbage = super::claude_served(&claude_stream(&["not json", &result]));
    assert_eq!(partial_reasons(garbage), [UnreadableLine]);
}

#[test]
fn claude_ledger_token_overflow_survives_later_deltas_and_served_merges() {
    let first = delta_result(0, "m", 0.25, u64::MAX - 12);
    let second = delta_result(1, "m", 0.25, 1);
    let third = delta_result(2, "m", 0.25, 1);
    let mut served = super::claude_served(&claude_stream(&[&first, &second, &third]));
    let resumed = delta_result(0, "m", 0.25, 1);
    served.merge(super::claude_served(&resumed));
    let ledger = served.ledger.expect("ledger");
    let usage = &ledger.models["m"];
    assert!(ledger.complete);
    assert!(usage.usage_unreported);
    assert_eq!(usage.total_input(), None);
    assert_eq!(usage.output, 0);
    assert_eq!(usage.cost_usd, 1.0);

    let mut served = super::claude_served(&first);
    served.merge(super::claude_served(&resumed));
    assert!(served.ledger.expect("ledger").models["m"].usage_unreported);
}

#[test]
fn a_repeated_or_unreadable_claude_delta_is_never_counted_twice_or_as_zero() {
    use crate::harness::PartialReason::*;
    let first = delta_result(0, "m", 0.1, 1);
    let repeated = super::claude_served(&claude_stream(&[&first, &first]));
    let ledger = repeated.ledger.expect("ledger");
    assert_eq!(
        ledger.partial_reasons.iter().copied().collect::<Vec<_>>(),
        [IndexRepeated]
    );
    assert!(
        (ledger.cost_usd() - 0.1).abs() < 1e-12,
        "the repeat is counted once: {}",
        ledger.cost_usd()
    );
    // A repeat that also lacks its delta fails both checks.
    let bare_repeat = r#"{"type":"result","result_index":0}"#;
    let both = super::claude_served(&claude_stream(&[&first, bare_repeat]));
    assert_eq!(partial_reasons(both), [ResultWithoutDelta, IndexRepeated]);
    // A model entry without its token counters is unreadable, not zero.
    let broken = r#"{"type":"result","result_index":1,"model_usage_since_last_result":{"m":{}}}"#;
    let unread = super::claude_served(&claude_stream(&[&first, broken]));
    assert_eq!(partial_reasons(unread), [UnreadableResult]);
    // An unreadable occurrence of an index does not use it up: a later
    // readable copy still supplies its delta.
    let second = delta_result(1, "m", 0.2, 1);
    let recovered = super::claude_served(&claude_stream(&[&first, broken, &second]));
    let ledger = recovered.ledger.expect("ledger");
    assert!(
        (ledger.cost_usd() - 0.3).abs() < 1e-12,
        "{}",
        ledger.cost_usd()
    );
    assert!(!ledger.complete);
    let unpriced = first.replace(r#""costUSD":0.1"#, r#""costUSD":0,"costBasis":"unknown""#);
    let unpriced = super::claude_served(&claude_stream(&[&unpriced]));
    assert!(unpriced.ledger.expect("ledger").models["m"].cost_unknown);
}

#[test]
fn claude_usage_counts_every_result_and_ignores_other_events() {
    let last = r#"{"type":"result","num_turns":1,"usage":{"input_tokens":2,"cache_creation_input_tokens":3,"cache_read_input_tokens":5,"output_tokens":7,"output_tokens_details":{"thinking_tokens":4}}}"#;
    let assistant =
        r#"{"type":"assistant","num_turns":99,"usage":{"input_tokens":999,"output_tokens":999}}"#;
    let stdout = claude_stream(&[CLAUDE_INIT, CLAUDE_OK, assistant, last]);
    let (turns, usage) = super::claude_usage(&stdout);
    assert_eq!(turns, Some(3));
    let usage = usage.expect("every result carried usage");
    assert_eq!(usage.total_input, 4 + 25470 + 22520 + 2 + 3 + 5);
    assert_eq!(usage.cached_input, 22520 + 5);
    assert_eq!(usage.output, 149 + 7);
    assert_eq!(usage.reasoning_output, 4);
    assert_eq!(super::claude_usage(r#"{"type":"result"}"#), (None, None));
    // A count without usage is still a count; none at all is unknown.
    let (turns, usage) = super::claude_usage(r#"{"type":"result","num_turns":2}"#);
    assert_eq!((turns, usage), (Some(2), None));
    assert_eq!(super::claude_usage(CLAUDE_INIT), (None, None));
    // One result with an unreadable count makes the count unknown, and its
    // usage still counts toward a whole sum.
    let mistyped = r#"{"type":"result","num_turns":"2","usage":{"input_tokens":6,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":1}}"#;
    let (turns, usage) = super::claude_usage(&claude_stream(&[CLAUDE_INIT, last, mistyped]));
    assert_eq!(
        (turns, usage.map(|u| u.total_input)),
        (None, Some(2 + 3 + 5 + 6))
    );
    // A count stays readable beside usage that does not decode, and the
    // other result's usage is a subtotal: unknown, never the whole.
    for unreadable in [
        r#"{"type":"result","num_turns":1,"usage":"none"}"#,
        r#"{"type":"result","num_turns":1,"usage":{}}"#,
        r#"{"type":"result","num_turns":1,"usage":{"input_tokens":6,"output_tokens":1}}"#,
        r#"{"type":"result","num_turns":1}"#,
    ] {
        let (turns, usage) = super::claude_usage(&claude_stream(&[CLAUDE_INIT, last, unreadable]));
        assert_eq!((turns, usage), (Some(2), None), "{unreadable}");
    }
    // A sibling field of an unexpected shape does not drop readable usage.
    let odd_cost = last.replace(r#""num_turns":1"#, r#""num_turns":1,"total_cost_usd":"x""#);
    assert!(super::claude_usage(&odd_cost).1.is_some());
}

#[test]
fn overflowing_usage_stays_unknown_after_later_results() {
    let result = |input: u64, cached: u64, output: u64| {
        format!(
            r#"{{"type":"result","num_turns":1,"usage":{{"input_tokens":{input},"cache_creation_input_tokens":0,"cache_read_input_tokens":{cached},"output_tokens":{output}}}}}"#
        )
    };
    let small = result(1, 0, 1);
    let input_overflow = result(u64::MAX, 1, 0);
    let output_max = result(0, 0, u64::MAX);
    for dialect in [Dialect::Claude, Dialect::Maki] {
        for lines in [
            [&input_overflow, &small, &small],
            [&small, &output_max, &small],
        ] {
            let mut metrics = ClaudeMetrics::new(dialect);
            for line in lines {
                metrics.record_line(line.as_bytes());
            }
            metrics.eof();
            assert_eq!(metrics.turn_count(), Some(3));
            assert_eq!(metrics.whole_usage(), None);
        }
    }
}

/// Usage is the whole only when every result the stream printed was read:
/// an unreadable line, a stream cut before its end, a gap or repeat in
/// claude's result numbering, or work after the last result leaves it
/// unknown, and the count with it.
#[test]
fn claude_usage_is_unknown_unless_every_result_was_read() {
    let last = r#"{"type":"result","num_turns":1,"usage":{"input_tokens":2,"cache_creation_input_tokens":3,"cache_read_input_tokens":5,"output_tokens":7}}"#;
    let numbered = |i: u64| {
        last.replace(
            r#""num_turns":1"#,
            &format!(r#""num_turns":1,"result_index":{i}"#),
        )
    };
    let whole = claude_stream(&[CLAUDE_INIT, &numbered(0), &numbered(1)]);
    assert_eq!(super::claude_usage(&whole).0, Some(2));
    assert!(super::claude_usage(&whole).1.is_some());
    let tool = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#;
    for (why, stdout) in [
        (
            "an unreadable line",
            claude_stream(&[CLAUDE_INIT, last, "{\"type\":\"res"]),
        ),
        (
            "a gap",
            claude_stream(&[CLAUDE_INIT, &numbered(0), &numbered(2)]),
        ),
        (
            "a repeat",
            claude_stream(&[CLAUDE_INIT, &numbered(0), &numbered(0)]),
        ),
        (
            "the maximum index",
            claude_stream(&[CLAUDE_INIT, &numbered(u64::MAX)]),
        ),
        (
            "work after the last result",
            claude_stream(&[CLAUDE_INIT, last, tool]),
        ),
    ] {
        assert_eq!(super::claude_usage(&stdout), (None, None), "{why}");
    }
    let max_delta = delta_result(u64::MAX, "m", 0.25, 1);
    let served = super::claude_served(&max_delta);
    assert!(!served.ledger.expect("ledger").complete);
    for dialect in [Dialect::Claude, Dialect::Maki] {
        let mut metrics = ClaudeMetrics::new(dialect);
        metrics.record_line(last.as_bytes());
        assert_eq!(metrics.whole_usage(), None, "{dialect:?}: no end of file");
        metrics.eof();
        assert!(metrics.whole_usage().is_some(), "{dialect:?}");
        metrics.skipped();
        assert_eq!(metrics.whole_usage(), None, "{dialect:?}: a skipped line");
        assert_eq!(metrics.turn_count(), None, "{dialect:?}");
    }
}

#[tokio::test]
async fn claude_eof_metrics_and_abort_facts_are_independent_of_capture() {
    use tokio::io::AsyncWriteExt;
    let owner = Lease::learned(
        Harness::Claude,
        Path::new("/nonexistent"),
        &crate::data::DataDir::unavailable(),
        &crate::sessions::handoff::RunId::default(),
        None,
        None,
    );
    let lease = Lease::clone(&owner);
    let metrics: SharedClaudeMetrics = Default::default();
    read_stream(
        CLAUDE_OK.as_bytes(),
        Capture::head(new_shared_buf(), 0),
        ClaudeObserver {
            metrics: std::sync::Arc::clone(&metrics),
            lease: lease.clone(),
        },
    )
    .await;
    assert_eq!(
        metrics.lock().expect("test operation succeeds").turns,
        2,
        "EOF partial result counted"
    );
    let (mut writer, reader) = tokio::io::duplex(4096);
    let task = tokio::spawn(read_stream(
        reader,
        Capture::head(new_shared_buf(), 0),
        ClaudeObserver {
            metrics: std::sync::Arc::clone(&metrics),
            lease: lease.clone(),
        },
    ));
    writer
        .write_all(format!("{CLAUDE_INIT}\n{CLAUDE_OK}\nunfinished").as_bytes())
        .await
        .expect("test operation succeeds");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while metrics.lock().expect("metrics").turns != 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("metrics published before abort");
    task.abort();
    let _ = task.await;
    assert!(lease.is_ready());
    assert_eq!(metrics.lock().expect("test operation succeeds").turns, 4);
}

#[tokio::test]
async fn claude_init_does_not_accept_an_oversized_line_suffix() {
    let owner = Lease::learned(
        Harness::Claude,
        Path::new("/nonexistent"),
        &crate::data::DataDir::unavailable(),
        &crate::sessions::handoff::RunId::default(),
        None,
        None,
    );
    let lease = Lease::clone(&owner);
    let mut bytes = vec![b' '; CLAUDE_INIT_SCAN_MAX + 1];
    bytes.extend_from_slice(CLAUDE_INIT.as_bytes());
    bytes.push(b'\n');
    read_stream(
        bytes.as_slice(),
        Capture::head(new_shared_buf(), 0),
        ClaudeObserver {
            metrics: Default::default(),
            lease: lease.clone(),
        },
    )
    .await;
    assert!(!lease.is_ready());
    read_stream(
        CLAUDE_INIT.as_bytes(),
        Capture::head(new_shared_buf(), 0),
        ClaudeObserver {
            metrics: Default::default(),
            lease: lease.clone(),
        },
    )
    .await;
    assert!(lease.is_ready(), "eligible EOF init accepted");
}

/// maki's `init`, trimmed from a probe of maki's `-p` stream-json output.
const MAKI_INIT: &str = r#"{"type":"system","subtype":"init","cwd":"/p","session_id":"3f17c0b4-5f22-43a4-a5af-1c8573d9ae40","tools":["read","bash"],"model":"m"}"#;

/// A maki result event with the given `is_error`, `stop_reason` (raw JSON, or
/// `None` to omit the key) and result text.
fn maki_result(is_error: &str, stop_reason: Option<&str>, text: &str) -> String {
    let stop = stop_reason.map_or(String::new(), |r| format!(r#","stop_reason":{r}"#));
    format!(
        r#"{{"type":"result","subtype":"x","is_error":{is_error},"num_turns":1,"result":{text}{stop},"session_id":"3f17c0b4-5f22-43a4-a5af-1c8573d9ae40","total_cost_usd":0.0,"usage":{{"input_tokens":1,"output_tokens":2,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}"#,
        text = serde_json::Value::String(text.into())
    )
}

fn maki_verdict(result: &str) -> super::ClaudeOutcome {
    super::interpret_claude_output(
        &Redactor::default(),
        Dialect::Maki,
        &claude_stream(&[MAKI_INIT, result]),
        "",
    )
    .expect("a result object")
}

#[test]
fn maki_answers_only_on_end_turn() {
    let super::ClaudeOutcome::Answered {
        text, session_id, ..
    } = maki_verdict(&maki_result("false", Some(r#""end_turn""#), "DONE"))
    else {
        panic!("is_error false with end_turn is an answer");
    };
    assert_eq!(text, "DONE");
    assert_eq!(
        session_id.as_deref(),
        Some("3f17c0b4-5f22-43a4-a5af-1c8573d9ae40")
    );
}

#[test]
fn maki_unfinished_endings_are_stated_failures_that_keep_their_text() {
    // maki sets is_error for `cancelled` alone, so a truncated answer would
    // otherwise pass as complete.
    for reason in ["max_tokens", "max_turns", "dropped", "compact"] {
        let outcome = maki_verdict(&maki_result(
            "false",
            Some(&format!("\"{reason}\"")),
            "PARTIAL",
        ));
        let super::ClaudeOutcome::NoAnswer {
            stated: Some(stated),
            unverified: None,
            text,
            ..
        } = outcome
        else {
            panic!("{reason} is not an answer");
        };
        assert!(stated.contains(reason), "{stated}");
        assert_eq!(
            text, "PARTIAL",
            "the partial text is kept as the turn's text"
        );
    }
}

#[test]
fn only_a_main_agent_response_is_claude_model_evidence() {
    let evidence = |dialect: Dialect, lines: &[&str]| {
        let mut metrics = super::ClaudeMetrics::new(dialect);
        for line in lines {
            metrics.record_line(line.as_bytes());
        }
        metrics.model_evidence.at()
    };
    let nothing = [
        r#"{"type":"system","subtype":"init","session_id":"s"}"#,
        r#"{"type":"system","subtype":"hook_started"}"#,
        // An auth failure is an assistant event too, and proves nothing.
        r#"{"type":"assistant","error":"authentication_failed","message":{"content":[{"type":"text","text":"Not logged in"}]}}"#,
        // A subagent's response is not the main session's prefix.
        r#"{"type":"assistant","parent_tool_use_id":"t","message":{"content":[{"type":"text","text":"x"}]}}"#,
        r#"{"type":"assistant","message":{"content":[]}}"#,
        r#"{"type":"assistant","message":{"content":[null]}}"#,
        r#"{"type":"result","is_error":true,"terminal_reason":"api_error"}"#,
    ];
    for dialect in [Dialect::Claude, Dialect::Maki] {
        assert_eq!(evidence(dialect, &nothing), None);
        // A tool-call-only response counts: its content is the call.
        let tool_only = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}"#;
        assert!(evidence(dialect, &[tool_only]).is_some());
    }
}

#[test]
fn maki_stops_are_classified_whatever_is_error_says() {
    use super::{Stop, StopKind};
    for (is_error, reason, kind) in [
        ("false", "max_turns", StopKind::TurnLimit),
        ("false", "max_tokens", StopKind::OutputLimit),
        ("false", "compact", StopKind::Other),
        ("true", "dropped", StopKind::Other),
        ("true", "cancelled", StopKind::Cancelled),
    ] {
        let super::ClaudeOutcome::NoAnswer {
            stopped, stated, ..
        } = maki_verdict(&maki_result(is_error, Some(&format!("\"{reason}\"")), "P"))
        else {
            panic!("{reason} is not an answer");
        };
        assert_eq!(stopped, Some(Stop::new(kind, reason)), "{reason}");
        assert!(
            stated.is_some(),
            "{reason}: the stop keeps its stated reason"
        );
    }
}

/// A claude result for the verdict: `is_error`, then optional `subtype` and
/// `terminal_reason`.
fn claude_result(is_error: &str, subtype: Option<&str>, terminal: Option<&str>) -> String {
    let mut fields =
        format!(r#""type":"result","is_error":{is_error},"result":"PARTIAL","session_id":"s""#);
    if let Some(s) = subtype {
        fields.push_str(&format!(r#","subtype":"{s}""#));
    }
    if let Some(t) = terminal {
        fields.push_str(&format!(r#","terminal_reason":"{t}""#));
    }
    format!("{{{fields}}}")
}

#[test]
fn a_claude_turn_limit_is_never_an_answer_whatever_is_error_says() {
    use super::{Stop, StopKind};
    for (is_error, subtype, terminal, raw) in [
        ("false", Some("success"), Some("max_turns"), "max_turns"),
        ("false", Some("error_max_turns"), None, "error_max_turns"),
        (
            "true",
            Some("error_max_turns"),
            Some("max_turns"),
            "max_turns",
        ),
    ] {
        let line = claude_result(is_error, subtype, terminal);
        let outcome =
            super::interpret_claude_output(&Redactor::default(), Dialect::Claude, &line, "")
                .expect("a result object");
        let super::ClaudeOutcome::NoAnswer {
            stated: Some(_),
            unverified: None,
            stopped,
            text,
            ..
        } = outcome
        else {
            panic!("{line}: a turn limit is a stated stop, not an answer");
        };
        assert_eq!(stopped, Some(Stop::new(StopKind::TurnLimit, raw)), "{line}");
        assert_eq!(text, "PARTIAL");
    }
}

#[test]
fn claude_classifies_only_the_stops_it_knows() {
    use super::{Stop, StopKind};
    let verdict = |line: String| {
        super::interpret_claude_output(&Redactor::default(), Dialect::Claude, &line, "")
            .expect("a result object")
    };
    // terminal_reason decides; a disagreeing subtype is not a turn limit.
    let super::ClaudeOutcome::NoAnswer { stopped, .. } = verdict(claude_result(
        "true",
        Some("error_max_turns"),
        Some("api_error"),
    )) else {
        panic!("an error");
    };
    assert_eq!(stopped, None);
    let super::ClaudeOutcome::NoAnswer { stopped, .. } = verdict(claude_result(
        "true",
        Some("error_during_execution"),
        Some("aborted_tools"),
    )) else {
        panic!("an error");
    };
    assert_eq!(
        stopped,
        Some(Stop::new(StopKind::Cancelled, "aborted_tools"))
    );
    // is_error false with an ending nobody classified fails closed.
    let super::ClaudeOutcome::NoAnswer {
        stated: None,
        unverified: Some(reason),
        stopped: None,
        ..
    } = verdict(claude_result("false", None, Some("new_ending")))
    else {
        panic!("an unclassified ending is hrafnar's diagnosis");
    };
    assert!(reason.contains("new_ending"), "{reason}");
    // The ordinary answer still is one.
    assert!(matches!(
        verdict(claude_result("false", Some("success"), Some("completed"))),
        super::ClaudeOutcome::Answered { .. }
    ));
}

#[test]
fn maki_harness_failure_is_stated_with_its_api_error() {
    // Probed: no credits on the configured backend. Exit 0, is_error true,
    // stop_reason null, the API error as the result text.
    let outcome = maki_verdict(&maki_result(
        "true",
        Some("null"),
        "API error (402): You have no credits remaining.",
    ));
    let super::ClaudeOutcome::NoAnswer {
        stated: Some(stated),
        unverified: None,
        session_id,
        ..
    } = outcome
    else {
        panic!("an API failure is maki's stated failure");
    };
    assert!(stated.contains("API error (402)"), "{stated}");
    assert!(session_id.is_some(), "the session survives an API failure");
    // A cancelled run that hrafnar did not interrupt: someone else signalled it.
    let outcome = maki_verdict(&maki_result("true", Some(r#""cancelled""#), ""));
    let super::ClaudeOutcome::NoAnswer {
        stated: Some(stated),
        ..
    } = outcome
    else {
        panic!("cancelled is stated");
    };
    assert!(stated.contains("stop_reason: cancelled"), "{stated}");
}

#[test]
fn maki_results_review_cannot_classify_fail_closed() {
    for (is_error, stop, what) in [
        ("false", Some("null"), "is_error false with no ending"),
        ("false", Some(r#""new_reason""#), "an unfamiliar ending"),
        ("false", Some("7"), "a non-string ending"),
        ("false", None, "a missing stop_reason"),
    ] {
        let outcome = maki_verdict(&maki_result(is_error, stop, "maybe"));
        let super::ClaudeOutcome::NoAnswer {
            stated: None,
            unverified: Some(unverified),
            text,
            ..
        } = outcome
        else {
            panic!("{what} is hrafnar's diagnosis, not an answer");
        };
        assert!(
            unverified.contains("could not classify maki"),
            "{what}: {unverified}"
        );
        assert_eq!(text, "maybe", "{what}: the text survives");
    }
    // A stated error without the key keeps both facts.
    let outcome = maki_verdict(&maki_result("true", None, "boom"));
    let super::ClaudeOutcome::NoAnswer {
        stated: Some(stated),
        unverified: Some(unverified),
        ..
    } = outcome
    else {
        panic!("both facts survive");
    };
    assert!(stated.contains("boom"), "{stated}");
    assert!(unverified.contains("no stop_reason"), "{unverified}");
    let unflagged = r#"{"type":"result","result":"x","stop_reason":"end_turn"}"#;
    assert!(matches!(
        maki_verdict(unflagged),
        super::ClaudeOutcome::NoAnswer {
            stated: None,
            unverified: Some(_),
            ..
        }
    ));
}

#[test]
fn maki_setup_failure_detail_is_free_of_terminal_escapes() {
    // Probed: an unknown --resume id exits 1 with nothing on stdout and a
    // coloured banner on stderr.
    let err = super::interpret_claude_output(
        &Redactor::default(),
        Dialect::Maki,
        "",
        "\n\u{1b}[1;31m\u{2716} not found: 1111114bZ6BZRUqUqZeo\u{1b}[0m\n",
    )
    .expect_err("no result object");
    let message = err.to_string();
    assert!(
        message.starts_with("maki produced no result object"),
        "{message}"
    );
    assert!(
        message.contains("not found: 1111114bZ6BZRUqUqZeo"),
        "{message}"
    );
    assert!(!message.contains('\u{1b}'), "{message:?}");
}

#[test]
fn maki_zero_cost_is_unknown_and_no_served_model_is_invented() {
    let zero = maki_result("false", Some(r#""end_turn""#), "x");
    let metrics = super::summarize_output(Dialect::Maki, &claude_stream(&[MAKI_INIT, &zero]));
    assert_eq!(metrics.turns, 1);
    assert_eq!(metrics.whole_usage().expect("usage").output, 2);
    assert_eq!(
        metrics.served(),
        super::Served::default(),
        "maki's 0.0 is unpriced, not free; its init model is the requested one"
    );
    let priced = zero.replace(r#""total_cost_usd":0.0"#, r#""total_cost_usd":0.25"#);
    let metrics = super::summarize_output(Dialect::Maki, &priced);
    assert_eq!(metrics.served().cost_usd, Some(0.25));
    // claude's cost comes from its usage deltas alone, which this lacks.
    let metrics = super::summarize_output(Dialect::Claude, &zero);
    assert_eq!(metrics.served().cost_usd, None);
}

#[test]
fn maki_argv_never_carries_a_flag_maki_would_drop() {
    let fresh = SessionStart::Fresh {
        id: Some(SessionId::parse("0b6c1f3e-4a2d-4e8b-9c51-7d2f8a6e3b10").expect("id")),
    };
    let resume = SessionStart::Resume(SessionId::parse("1111114bZ6BZRUqUqZeo").expect("id"));
    let selection = ModelSpec::new(Harness::Maki, Some("openrouter/qwen"), None, &[]);
    // Offered the hook overlay, maki still never gets `--settings`.
    let fresh_args = super::launch_args(Dialect::Maki, &fresh, &selection, Some("{}"));
    assert_eq!(
        fresh_args,
        [
            "--session-id",
            "0b6c1f3e-4a2d-4e8b-9c51-7d2f8a6e3b10",
            "-p",
            "--output-format",
            "stream-json",
            "--model",
            "openrouter/qwen"
        ]
    );
    let resume_args = super::launch_args(Dialect::Maki, &resume, &selection, Some("{}"));
    assert_eq!(resume_args[..2], ["--resume", "1111114bZ6BZRUqUqZeo"]);
    for args in [fresh_args, resume_args] {
        for arg in &args {
            assert!(
                !super::MAKI_IGNORED_FLAGS.contains(&arg.as_str()),
                "maki ignores {arg}"
            );
            assert!(
                arg != "--permission-mode" && arg != "--trust" && arg != "--yolo",
                "{arg} must never reach maki"
            );
        }
    }
    assert!(super::forced_env(Dialect::Maki).is_empty());
}

#[test]
fn a_claude_worker_gets_the_hook_overlay_on_fresh_and_resume() {
    let selection = ModelSpec::new(Harness::Claude, None, None, &[]);
    for start in [
        SessionStart::Fresh {
            id: Some(SessionId::parse("0b6c1f3e-4a2d-4e8b-9c51-7d2f8a6e3b10").expect("id")),
        },
        SessionStart::Resume(SessionId::parse("0b6c1f3e-4a2d-4e8b-9c51-7d2f8a6e3b10").expect("id")),
    ] {
        let args = super::launch_args(Dialect::Claude, &start, &selection, Some("{\"hooks\":{}}"));
        let at = args
            .iter()
            .position(|a| a == "--settings")
            .expect("--settings");
        assert_eq!(args[at + 1], "{\"hooks\":{}}");
    }
}

/// The events claude 2.1.330 printed for an expired, unrefreshable login,
/// reduced to the fields the classification reads.
const AUTH_HOOK: &str = r#"{"type":"system","subtype":"hook_started"}"#;
const AUTH_INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s"}"#;
const AUTH_ERROR: &str = r#"{"type":"assistant","error":"authentication_failed","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"Failed to authenticate"}]}}"#;
const AUTH_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":true,"terminal_reason":"api_error","result":"Failed to authenticate: OAuth session expired and could not be refreshed","session_id":"s"}"#;

/// The credential verdict of a stream, as its outcome carries it.
fn auth_of(lines: &[&str], eof: bool) -> Option<AuthFailure> {
    let mut metrics = ClaudeMetrics::new(Dialect::Claude);
    for line in lines {
        metrics.record_line(line.as_bytes());
    }
    if eof {
        metrics.eof();
    }
    auth_in(&metrics)
}

fn auth_in(metrics: &ClaudeMetrics) -> Option<AuthFailure> {
    match metrics.conclude("") {
        Ok(ClaudeOutcome::NoAnswer { auth, .. }) => auth,
        Ok(ClaudeOutcome::Answered { .. }) | Err(_) => None,
    }
}

#[test]
fn an_auth_failure_before_any_work_is_replayable() {
    assert_eq!(
        auth_of(&[AUTH_HOOK, AUTH_INIT, AUTH_ERROR, AUTH_RESULT], true),
        Some(AuthFailure::BeforeWork)
    );
}

/// Model output or tool activity first means a resend could repeat work.
#[test]
fn an_auth_failure_after_work_is_not_replayable() {
    let text = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#;
    let tool = r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#;
    for work in [text, tool] {
        assert_eq!(
            auth_of(&[AUTH_INIT, work, AUTH_ERROR, AUTH_RESULT], true),
            Some(AuthFailure::Unknown),
            "{work}"
        );
        // An early auth error the run got past, then work, is not replayable.
        assert_eq!(
            auth_of(&[AUTH_INIT, AUTH_ERROR, work, AUTH_RESULT], true),
            Some(AuthFailure::Unknown),
            "{work}"
        );
    }
}

/// The auth error must belong to the result that ended the run: one closed by
/// some other ending, or by a turn before a later failure, is not the run's.
#[test]
fn an_auth_error_not_closed_by_the_last_result_is_not_the_runs() {
    let other = r#"{"type":"result","is_error":true,"terminal_reason":"max_turns"}"#;
    let completed = r#"{"type":"result","is_error":false,"terminal_reason":"completed"}"#;
    assert_eq!(auth_of(&[AUTH_INIT, AUTH_ERROR, other], true), None);
    assert_eq!(
        auth_of(&[AUTH_INIT, AUTH_ERROR, completed, AUTH_RESULT], true),
        None
    );
    // One no result closes at all is no result's: with none, or after one
    // that failed for another reason.
    assert_eq!(auth_of(&[AUTH_INIT, AUTH_ERROR], true), None);
    assert_eq!(auth_of(&[AUTH_INIT, AUTH_RESULT, AUTH_ERROR], true), None);
}

/// The outcome and the credential verdict come from one result, the last: one
/// hrafnar cannot read neither lets an earlier failure answer for the run nor
/// certifies a replay beside it.
#[test]
fn an_unreadable_last_result_is_never_replaced_by_an_earlier_one() {
    let unreadable = AUTH_RESULT.replace(
        r#""result":"Failed"#,
        r#""api_error_status":"none","result":"Failed"#,
    );
    let odd_text = r#"{"type":"result","is_error":false,"result":7,"session_id":"late"}"#;
    for (earlier, last, quoted, id) in [
        (
            AUTH_RESULT,
            unreadable.as_str(),
            "Failed to authenticate",
            "s",
        ),
        (CLAUDE_OK, odd_text, "7", "late"),
    ] {
        let stdout = claude_stream(&[AUTH_INIT, earlier, AUTH_ERROR, last]);
        let ClaudeOutcome::NoAnswer {
            stated: None,
            unverified: Some(reason),
            session_id,
            auth: None,
            ..
        } = interpret_claude_output(&Redactor::default(), Dialect::Claude, &stdout, "")
            .expect("a result object")
        else {
            panic!("{last}: hrafnar's diagnosis alone");
        };
        assert!(
            reason.contains("could not read claude's last result"),
            "{reason}"
        );
        assert!(reason.contains(quoted), "{reason}");
        assert_eq!(session_id.as_deref(), Some(id));
    }
    // What it quotes is redacted as JSON, then cut.
    let token = "sk-ant-oat01-0123456789abcdefghijklmnop";
    let env = std::collections::BTreeMap::from([(
        crate::harness::claude_token::TOKEN_VAR.to_owned(),
        token.to_owned(),
    )]);
    let line = format!(
        r#"{{"type":"result","is_error":"{}","result":"{}"}}"#,
        token.replace('a', "\\u0061"),
        "x".repeat(100_000)
    );
    let outcome =
        interpret_claude_output(&Redactor::for_child(Some(&env)), Dialect::Claude, &line, "");
    let shown = format!("{outcome:?}");
    assert!(!shown.contains(token) && shown.len() < 3000, "{shown}");
}

/// A turn the harness began after its last result and never closed is how
/// the run ended, so the earlier result is not its answer. A stray line is
/// no turn.
#[test]
fn work_after_the_last_result_unseats_it() {
    let tool = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#;
    let maki_ok = maki_result("false", Some(r#""end_turn""#), "LAUNCHED");
    for (dialect, ok) in [
        (Dialect::Claude, CLAUDE_OK),
        (Dialect::Maki, maki_ok.as_str()),
    ] {
        let read = |lines: &[&str]| {
            interpret_claude_output(&Redactor::default(), dialect, &claude_stream(lines), "")
                .expect("a result object")
        };
        for after in [tool, AUTH_ERROR] {
            let ClaudeOutcome::NoAnswer {
                stated: None,
                unverified: Some(reason),
                text,
                auth: None,
                ..
            } = read(&[ok, after, "{\"type\":\"res"])
            else {
                panic!("the last turn never ended");
            };
            assert!(reason.contains("went on after its last result"), "{reason}");
            assert_eq!(text, "LAUNCHED", "the text is kept");
        }
        for harmless in ["a hook printed this", r#"{"type":"system","subtype":"x"}"#] {
            assert!(matches!(
                read(&[ok, harmless]),
                ClaudeOutcome::Answered { .. }
            ));
        }
        assert!(matches!(
            read(&[ok, tool, ok]),
            ClaudeOutcome::Answered { .. }
        ));
        // A line too long to read is no notice.
        let mut metrics = ClaudeMetrics::new(dialect);
        metrics.record_line(ok.as_bytes());
        metrics.skipped();
        assert!(matches!(
            metrics.conclude(""),
            Ok(ClaudeOutcome::NoAnswer { .. })
        ));
        // A read that failed on a line boundary skips nothing, but what
        // followed is lost: no answer and no verdict. A stream merely not
        // read to its end (a leftover process holding the pipe) still
        // answers.
        let mut unended = ClaudeMetrics::new(dialect);
        unended.record_line(ok.as_bytes());
        assert!(matches!(
            unended.conclude(""),
            Ok(ClaudeOutcome::Answered { .. })
        ));
        unended.read_error();
        let Ok(ClaudeOutcome::NoAnswer {
            unverified: Some(reason),
            blocked: None,
            auth: None,
            ..
        }) = unended.conclude("")
        else {
            panic!("a failed read leaves the result unverified");
        };
        assert!(reason.contains("could not read"), "{reason}");
    }
}

/// Streams of background work, trimmed from claude 2.1.353's
/// (`scripts/claude_background_probe.py`): `None` where the last result is an
/// answer, else what the reason for refusing it says.
#[test]
fn a_reply_is_an_answer_only_once_background_work_was_read() {
    const LIVE: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"local_bash"}]}"#;
    const NONE: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[]}"#;
    const WAITING: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[],"waiting_task_ids":["a1"]}"#;
    const AMBIENT: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"w1","ambient":true}]}"#;
    const UNREADABLE: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":7}"#;
    const ENDED: &str = r#"{"type":"system","subtype":"task_notification","status":"stopped"}"#;
    const SAYS: &str = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"x"}]}}"#;
    const GIVEN: &str = r#"{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result"}]}}"#;
    const SUB_SAYS: &str = r#"{"type":"assistant","parent_tool_use_id":"toolu_1","message":{"content":[{"type":"text","text":"x"}]}}"#;
    const SUB_GIVEN: &str = r#"{"type":"user","parent_tool_use_id":"toolu_1","message":{"content":[{"type":"tool_result"}]}}"#;
    const INIT: &str = CLAUDE_INIT;
    const OK: &str = CLAUDE_OK;
    let unread = Some("before it had read the outcome of background work");
    let went_on = Some("went on after its last result");
    for (what, events, refused) in [
        (
            "woken with the outcome",
            &[
                INIT, SAYS, LIVE, GIVEN, SAYS, OK, ENDED, NONE, INIT, SAYS, OK,
            ][..],
            None,
        ),
        (
            "interrupted in the wait",
            &[INIT, SAYS, LIVE, GIVEN, SAYS, OK, ENDED, NONE],
            unread,
        ),
        (
            "a result held back for a subagent, printed at the interrupt",
            &[INIT, SAYS, LIVE, GIVEN, SAYS, SUB_SAYS, SUB_GIVEN, OK],
            unread,
        ),
        (
            "a held result printed once the work was over",
            &[INIT, SAYS, LIVE, GIVEN, SAYS, NONE, INIT, OK],
            unread,
        ),
        (
            "a reply written while only a waiting subagent was left",
            &[INIT, WAITING, SAYS, OK],
            unread,
        ),
        (
            "a subagent started again",
            &[
                INIT, SAYS, LIVE, GIVEN, SAYS, OK, WAITING, LIVE, SUB_GIVEN, SUB_SAYS, NONE, INIT,
                SAYS, OK,
            ],
            None,
        ),
        (
            "work that ended while the model was writing its reply",
            &[INIT, SAYS, LIVE, GIVEN, NONE, SAYS, OK],
            unread,
        ),
        (
            "a subagent's input is not the main agent's",
            &[INIT, SAYS, LIVE, GIVEN, NONE, SUB_GIVEN, SAYS, OK],
            unread,
        ),
        (
            "nor is its reply",
            &[INIT, SAYS, LIVE, GIVEN, NONE, INIT, SUB_SAYS, OK],
            unread,
        ),
        (
            "stopped by the model, or over during another command",
            &[INIT, SAYS, LIVE, GIVEN, SAYS, NONE, GIVEN, SAYS, OK],
            None,
        ),
        (
            "cut short as the wake turn began",
            &[INIT, SAYS, LIVE, GIVEN, SAYS, NONE, GIVEN, SAYS, OK, INIT],
            went_on,
        ),
        ("housekeeping", &[INIT, AMBIENT, SAYS, OK], None),
        (
            "a list in no known shape",
            &[INIT, UNREADABLE, SAYS, OK],
            unread,
        ),
    ] {
        let outcome = interpret_claude_output(
            &Redactor::default(),
            Dialect::Claude,
            &claude_stream(events),
            "",
        )
        .expect("a result object");
        match (outcome, refused) {
            (ClaudeOutcome::Answered { .. }, None) => {}
            (
                ClaudeOutcome::NoAnswer {
                    stated: None,
                    unverified: Some(reason),
                    text,
                    ..
                },
                Some(says),
            ) => {
                assert!(reason.contains(says), "{what}: {reason}");
                assert_eq!(text, "LAUNCHED", "{what}: the text is kept");
            }
            (outcome, _) => panic!("{what}: {outcome:?}"),
        }
    }
    // A failure claude states is not replaced by hrafnar's own reason.
    let failed = claude_stream(&[INIT, LIVE, AUTH_RESULT]);
    assert!(matches!(
        interpret_claude_output(&Redactor::default(), Dialect::Claude, &failed, ""),
        Ok(ClaudeOutcome::NoAnswer {
            stated: Some(_),
            unverified: None,
            ..
        })
    ));
}

/// A turn that ended before the refused one may have done work, whatever the
/// stream showed of it.
#[test]
fn an_auth_failure_after_an_earlier_result_is_not_replayable() {
    for earlier in [CLAUDE_OK, AUTH_RESULT] {
        assert_eq!(
            auth_of(&[AUTH_INIT, earlier, AUTH_ERROR, AUTH_RESULT], true),
            Some(AuthFailure::Unknown),
            "{earlier}"
        );
    }
}

/// A partial view of the stream cannot prove nothing ran.
#[test]
fn an_incompletely_observed_auth_failure_is_not_replayable() {
    assert_eq!(
        auth_of(&[AUTH_INIT, AUTH_ERROR, AUTH_RESULT], false),
        Some(AuthFailure::Unknown)
    );
    assert_eq!(
        auth_of(&[AUTH_INIT, "not json", AUTH_ERROR, AUTH_RESULT], true),
        Some(AuthFailure::Unknown)
    );
    let mut metrics = ClaudeMetrics::new(Dialect::Claude);
    metrics.record_line(AUTH_INIT.as_bytes());
    metrics.skipped();
    metrics.record_line(AUTH_ERROR.as_bytes());
    metrics.eof();
    metrics.record_line(AUTH_RESULT.as_bytes());
    assert_eq!(auth_in(&metrics), Some(AuthFailure::Unknown));
}

/// A subagent's system event, or tool use carried on the auth event itself,
/// is work a resend would repeat.
#[test]
fn subagent_and_tool_activity_beside_the_auth_error_are_work() {
    let sub_system =
        r#"{"type":"system","subtype":"task_notification","parent_tool_use_id":"toolu_1"}"#;
    let acting_error = r#"{"type":"assistant","error":"authentication_failed","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#;
    // The documented task events carry no parent_tool_use_id at all.
    let task = r#"{"type":"system","subtype":"task_started","tool_use_id":"toolu_1"}"#;
    for activity in [sub_system, task] {
        assert_eq!(
            auth_of(&[AUTH_INIT, activity, AUTH_ERROR, AUTH_RESULT], true),
            Some(AuthFailure::Unknown),
            "{activity}"
        );
    }
    assert_eq!(
        auth_of(&[AUTH_INIT, acting_error, AUTH_RESULT], true),
        Some(AuthFailure::Unknown)
    );
}

/// A subagent's credential error is not the run's, and is itself work.
#[test]
fn a_subagent_auth_error_is_not_the_runs() {
    let sub =
        r#"{"type":"assistant","error":"authentication_failed","parent_tool_use_id":"toolu_1"}"#;
    assert_eq!(auth_of(&[AUTH_INIT, sub, AUTH_RESULT], true), None);
    assert_eq!(
        auth_of(&[AUTH_INIT, sub, AUTH_ERROR, AUTH_RESULT], true),
        Some(AuthFailure::Unknown)
    );
}

#[test]
fn an_ordinary_api_error_is_not_an_auth_failure() {
    assert_eq!(auth_of(&[AUTH_INIT, AUTH_RESULT], true), None);
}

use crate::harness::claude_stream::{Denial, denials_in};

fn denial(id: &str, description: &str) -> Denial {
    Denial {
        id: Some(id.into()),
        description: description.into(),
    }
}

/// claude's result lists refused calls in `permission_denials`. The entry
/// shape is the Agent SDK's `SDKPermissionDenial`, not yet captured from a
/// real dontAsk run.
const CLAUDE_DENIED_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s","num_turns":2,"permission_denials":[{"tool_name":"Bash","tool_use_id":"toolu_1","tool_input":{"command":"rm -rf\n build","timeout":5000}},{"tool_name":"Write","tool_use_id":"toolu_2","tool_input":{"file_path":"/etc/x","content":"y"}},{"tool_name":"WebSearch","tool_use_id":"toolu_3","tool_input":{"query":"q"}}]}"#;

#[test]
fn claude_permission_denials_are_decoded_from_the_result() {
    assert_eq!(
        denials_in(&Redactor::default(), CLAUDE_DENIED_RESULT.as_bytes()),
        vec![
            denial("toolu_1", "Bash (rm -rf build)"),
            denial("toolu_2", "Write (/etc/x)"),
            denial("toolu_3", "WebSearch"),
        ]
    );
    // An entry in an unknown shape still counts.
    let odd = r#"{"type":"result","permission_denials":["Bash"]}"#;
    assert_eq!(
        denials_in(&Redactor::default(), odd.as_bytes()),
        vec![Denial {
            id: None,
            description: "Bash".into()
        }]
    );
    // Only a result carries the list, and an empty one is no denial.
    let empty = r#"{"type":"result","permission_denials":[]}"#;
    let elsewhere = r#"{"type":"assistant","permission_denials":[{"tool_name":"Bash"}]}"#;
    for line in [empty, elsewhere, CLAUDE_OK] {
        assert!(
            denials_in(&Redactor::default(), line.as_bytes()).is_empty(),
            "{line}"
        );
    }
}

/// Denials are counted once per call across every result, bounded in what
/// is shown, and leave the answer standing.
#[test]
fn denials_are_counted_once_and_bounded_beside_an_answer() {
    let mut metrics = ClaudeMetrics::new(Dialect::Claude);
    metrics.record_line(CLAUDE_DENIED_RESULT.as_bytes());
    // A later result repeating the list adds nothing.
    metrics.record_line(CLAUDE_DENIED_RESULT.as_bytes());
    assert_eq!(metrics.denials.count, 3);
    let many: Vec<String> = (0..9)
        .map(|i| {
            format!(
                r#"{{"tool_name":"Bash","tool_use_id":"m{i}","tool_input":{{"command":"c{i}"}}}}"#
            )
        })
        .collect();
    let line = format!(
        r#"{{"type":"result","permission_denials":[{}]}}"#,
        many.join(",")
    );
    metrics.record_line(line.as_bytes());
    assert_eq!(metrics.denials.count, 12);
    assert_eq!(metrics.denials.shown.len(), Denials::SHOWN);
    let rendered = metrics.denials.line().expect("a denial line");
    assert!(
        rendered.starts_with("permission denied: 12 tool calls: Bash (rm -rf build); "),
        "{rendered}"
    );
    assert!(rendered.ends_with("(+7 more)"), "{rendered}");

    // maki's are read from its tool results, and none is dropped for
    // repeating another.
    let mut maki = ClaudeMetrics::new(Dialect::Maki);
    for line in include_str!("maki_denials_fixtures/batch.jsonl").lines() {
        maki.record_line(line.as_bytes());
    }
    assert_eq!(
        maki.denials.line().as_deref(),
        Some(
            "permission denied: 4 tool calls: bash (rm -f x); bash (touch x); \
             bash (touch x); write (/nonexistent/x)"
        )
    );

    // The outcome is decided by the result alone.
    let outcome = interpret_claude_output(
        &Redactor::default(),
        Dialect::Claude,
        CLAUDE_DENIED_RESULT,
        "",
    )
    .expect("result");
    assert!(
        matches!(outcome, ClaudeOutcome::Answered { .. }),
        "{outcome:?}"
    );
}

#[test]
fn denials_survive_the_persisted_digest() {
    let mut denials = Denials::default();
    denials.push("Bash (ls)");
    let digest = Digest {
        denials: denials.clone(),
        ..Digest::default()
    };
    let summary = digest.summary(&Outcome::answered(Answer::Captured));
    assert_eq!(summary.permission_denials, 1);
    let row = serde_json::to_value(&summary).expect("row");
    let back: DigestSummary = serde_json::from_value(row).expect("read back");
    assert_eq!(back.denials(), denials);
    // A run with none writes neither field, so old rows read unchanged.
    let none = serde_json::to_value(Digest::default().summary(&Outcome::no_answer())).expect("row");
    assert!(none.get("permission_denials").is_none() && none.get("denied").is_none());
}

/// claude 2.1.353 out of usage (bygg, 2026-12-19), in the order it prints
/// them: the rate limit event, the synthetic message that carries the reset,
/// and the result that refuses the turn.
const QUOTA_EVENT: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1797732000,"rateLimitType":"seven_day","overageStatus":"rejected"},"session_id":"s"}"#;
const QUOTA_SYNTHETIC: &str = r#"{"type":"assistant","parent_tool_use_id":null,"error":"rate_limit","message":{"model":"<synthetic>","content":[{"type":"text","text":"You've hit your weekly limit"}]},"api_error_status":429,"api_error":"usage_limit_reached","api_error_type":"rate_limit_error","api_error_params":{"rate_limit_info":{"status":"rejected","resetsAt":1797732000,"rateLimitType":"seven_day"},"limit_kind":"weekly","plan_limit_line":"resets 3am (Europe/Oslo)"},"session_id":"s"}"#;
const QUOTA_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":true,"terminal_reason":"api_error","api_error_status":429,"api_error":"usage_limit_reached","api_error_type":"rate_limit_error","result":"You've hit your weekly limit - resets 3am (Europe/Oslo)","session_id":"s","credential_expires_at":1797800000}"#;

#[test]
fn a_quota_result_keeps_real_interim_text_apart_from_the_refusal() {
    let mut metrics = ClaudeMetrics::new(Dialect::Claude);
    for line in [
        r#"{"type":"assistant","message":{"model":"claude","content":[{"type":"text","text":"I started reviewing the patch."}]}}"#,
        QUOTA_SYNTHETIC,
        QUOTA_RESULT,
    ] {
        metrics.record_line(line.as_bytes());
    }
    let ClaudeOutcome::NoAnswer {
        text,
        blocked: Some(blocked),
        ..
    } = metrics.conclude("").expect("terminal result")
    else {
        panic!("expected the refusal");
    };
    assert_eq!(text, "I started reviewing the patch.");
    assert!(blocked.text.starts_with("You've hit your weekly limit"));
}
/// A reader skip (an over-long line), in place of a line.
const SKIP: &str = "<skipped>";

/// The credential verdict and the refusal a stream concludes in.
fn verdict_of(
    dialect: Dialect,
    lines: &[&str],
    eof: bool,
) -> (Option<AuthFailure>, Option<crate::harness::Blocked>) {
    let mut metrics = ClaudeMetrics::new(dialect);
    for line in lines {
        if *line == SKIP {
            metrics.skipped();
        } else {
            metrics.record_line(line.as_bytes());
        }
    }
    if eof {
        metrics.eof();
    }
    match metrics.conclude("") {
        Ok(ClaudeOutcome::NoAnswer { auth, blocked, .. }) => (auth, blocked),
        Ok(ClaudeOutcome::Answered { .. }) | Err(_) => (None, None),
    }
}

fn quota_reset(lines: &[&str]) -> Option<crate::harness::Reset> {
    let (auth, blocked) = verdict_of(Dialect::Claude, lines, true);
    assert_eq!(auth, None, "{lines:?}");
    let blocked = blocked.unwrap_or_else(|| panic!("quota: {lines:?}"));
    assert_eq!(blocked.kind, crate::harness::BlockKind::Quota);
    blocked.reset
}

const EXACT: Option<crate::harness::Reset> = Some(crate::harness::Reset {
    at: 1_797_732_000,
    basis: crate::harness::Basis::Exact,
});

#[test]
fn a_usage_limit_is_quota_with_the_reset_of_its_one_synthetic_message() {
    let (auth, blocked) = verdict_of(
        Dialect::Claude,
        &[AUTH_INIT, QUOTA_EVENT, QUOTA_SYNTHETIC, QUOTA_RESULT],
        true,
    );
    assert_eq!(auth, None);
    assert_eq!(
        blocked,
        Some(crate::harness::Blocked {
            auth_reason: None,
            kind: crate::harness::BlockKind::Quota,
            text: "You've hit your weekly limit - resets 3am (Europe/Oslo)".into(),
            reset: EXACT,
        })
    );
}

#[test]
fn a_usage_limit_wins_over_a_latched_auth_error_and_clears_it() {
    // No fallback: `auth` is gone entirely, so the token retry never runs
    // and the session row is written.
    assert_eq!(
        quota_reset(&[
            AUTH_HOOK,
            AUTH_INIT,
            AUTH_ERROR,
            QUOTA_SYNTHETIC,
            QUOTA_RESULT
        ]),
        EXACT
    );
}

#[test]
fn a_reset_not_attributable_to_the_refusal_is_unknown_and_quota_stands() {
    let other_main = QUOTA_SYNTHETIC.replace("1797732000", "1797000000");
    let other_main = other_main.as_str();
    let no_reset = QUOTA_SYNTHETIC.replace(r#""resetsAt":1797732000,"#, "");
    let no_reset = no_reset.as_str();
    let earlier = CLAUDE_OK;
    let unreadable_earlier = r#"{"type":"result","is_error":"no"}"#;
    for lines in [
        // None.
        vec![AUTH_INIT, QUOTA_RESULT],
        // Two, even when one states no time.
        vec![AUTH_INIT, QUOTA_SYNTHETIC, other_main, QUOTA_RESULT],
        vec![AUTH_INIT, QUOTA_SYNTHETIC, no_reset, QUOTA_RESULT],
        // One whose time is unreadable.
        vec![AUTH_INIT, no_reset, QUOTA_RESULT],
        // Before an earlier result, read or not: another turn's.
        vec![AUTH_INIT, QUOTA_SYNTHETIC, earlier, QUOTA_RESULT],
        vec![AUTH_INIT, QUOTA_SYNTHETIC, unreadable_earlier, QUOTA_RESULT],
        // A line of the interval unread: it could have been another.
        vec![AUTH_INIT, QUOTA_SYNTHETIC, "{not json", QUOTA_RESULT],
        vec![AUTH_INIT, QUOTA_SYNTHETIC, "{}", QUOTA_RESULT],
        vec![AUTH_INIT, QUOTA_SYNTHETIC, r#"{"type":null}"#, QUOTA_RESULT],
        vec![AUTH_INIT, QUOTA_SYNTHETIC, SKIP, QUOTA_RESULT],
    ] {
        assert_eq!(quota_reset(&lines), None, "{lines:?}");
    }
    // A stream not read to its end.
    let (_, blocked) = verdict_of(
        Dialect::Claude,
        &[AUTH_INIT, QUOTA_SYNTHETIC, QUOTA_RESULT],
        false,
    );
    assert_eq!(
        blocked.map(|b| (b.kind, b.reset)),
        Some((crate::harness::BlockKind::Quota, None))
    );
}

#[test]
fn only_the_main_agents_synthetic_rejection_states_a_reset() {
    let subagent = QUOTA_SYNTHETIC.replace(
        r#""parent_tool_use_id":null"#,
        r#""parent_tool_use_id":"toolu_1""#,
    );
    let real_model = QUOTA_SYNTHETIC.replace("<synthetic>", "claude-opus-5-5");
    let allowed = QUOTA_SYNTHETIC.replace(r#""status":"rejected""#, r#""status":"allowed""#);
    for extra in [&subagent, &real_model, &allowed] {
        // Not a candidate, so the one real message still decides.
        assert_eq!(
            quota_reset(&[AUTH_INIT, extra, QUOTA_SYNTHETIC, QUOTA_RESULT]),
            EXACT,
            "{extra}"
        );
    }
    // Damage before an earlier result does not reach this interval.
    assert_eq!(
        quota_reset(&[
            AUTH_INIT,
            SKIP,
            "{}",
            CLAUDE_OK,
            QUOTA_SYNTHETIC,
            QUOTA_RESULT
        ]),
        EXACT
    );
}

#[test]
fn usage_limit_reached_is_quota_only_on_a_failed_api_error_result_of_claudes() {
    let not_error = QUOTA_RESULT.replace(r#""is_error":true"#, r#""is_error":false"#);
    let other_end = QUOTA_RESULT.replace(
        r#""terminal_reason":"api_error""#,
        r#""terminal_reason":"aborted_tools""#,
    );
    for result in [&not_error, &other_end] {
        assert_eq!(
            verdict_of(Dialect::Claude, &[AUTH_INIT, QUOTA_SYNTHETIC, result], true).1,
            None,
            "{result}"
        );
    }
    // maki shares the stream reader, not this classification.
    assert_eq!(
        verdict_of(Dialect::Maki, &[QUOTA_SYNTHETIC, QUOTA_RESULT], true),
        (None, None)
    );
    // A turn claude went on with after the refusal is not how the run ended.
    let tool = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"t"}]}}"#;
    assert_eq!(
        verdict_of(
            Dialect::Claude,
            &[AUTH_INIT, QUOTA_SYNTHETIC, QUOTA_RESULT, tool],
            true
        ),
        (None, None)
    );
}

#[test]
fn a_credential_refusal_is_blocked_auth_in_claudes_words() {
    let (auth, blocked) = verdict_of(
        Dialect::Claude,
        &[AUTH_HOOK, AUTH_INIT, AUTH_ERROR, AUTH_RESULT],
        true,
    );
    assert_eq!(auth, Some(AuthFailure::BeforeWork));
    assert_eq!(
        blocked,
        Some(crate::harness::Blocked {
            auth_reason: None,
            kind: crate::harness::BlockKind::Auth,
            text: "Failed to authenticate: OAuth session expired and could not be refreshed".into(),
            reset: None,
        })
    );
    // With no text of its own, the stated reason stands in.
    let silent = AUTH_RESULT.replace(
        r#""result":"Failed to authenticate: OAuth session expired and could not be refreshed","#,
        "",
    );
    let (_, blocked) = verdict_of(Dialect::Claude, &[AUTH_INIT, AUTH_ERROR, &silent], true);
    let text = blocked.expect("auth").text;
    assert!(text.starts_with("claude reported an error"), "{text}");
}

#[test]
fn an_auth_error_closed_by_a_non_api_stop_is_neither_auth_nor_blocked() {
    let stopped = AUTH_RESULT.replace(
        r#""terminal_reason":"api_error""#,
        r#""terminal_reason":"max_turns""#,
    );
    assert_eq!(
        verdict_of(Dialect::Claude, &[AUTH_INIT, AUTH_ERROR, &stopped], true),
        (None, None)
    );
}

#[test]
fn an_api_error_of_another_shape_changes_nothing() {
    // An answer stays an answer.
    let answer = CLAUDE_OK.replace(
        r#""api_error_status":null"#,
        r#""api_error_status":null,"api_error":{"x":1}"#,
    );
    assert!(matches!(
        interpret_claude_output(&Redactor::default(), Dialect::Claude, &answer, ""),
        Ok(ClaudeOutcome::Answered { .. })
    ));
    // A credential refusal stays one.
    for odd in ["42", "null", r#"["usage_limit_reached"]"#] {
        let result = AUTH_RESULT.replace(
            r#""terminal_reason":"api_error","#,
            &format!(r#""terminal_reason":"api_error","api_error":{odd},"#),
        );
        let (auth, blocked) = verdict_of(
            Dialect::Claude,
            &[AUTH_HOOK, AUTH_INIT, AUTH_ERROR, &result],
            true,
        );
        assert_eq!(auth, Some(AuthFailure::BeforeWork), "{odd}");
        assert_eq!(
            blocked.map(|b| b.kind),
            Some(crate::harness::BlockKind::Auth),
            "{odd}"
        );
    }
}

#[test]
fn the_refusal_text_leaves_without_the_runs_token() {
    let token = "sk-ant-oat01-0123456789abcdefghijklmnop";
    let env = std::collections::BTreeMap::from([(
        crate::harness::claude_token::TOKEN_VAR.to_owned(),
        token.to_owned(),
    )]);
    let blocked = crate::harness::Blocked {
        auth_reason: None,
        kind: crate::harness::BlockKind::Auth,
        text: format!("bad token {token}"),
        reset: None,
    };
    let redacted =
        super::redacted_blocked(Some(blocked), &Redactor::for_child(Some(&env))).expect("kept");
    assert!(!redacted.text.contains(token), "{}", redacted.text);
    assert_eq!(redacted.kind, crate::harness::BlockKind::Auth);
}
