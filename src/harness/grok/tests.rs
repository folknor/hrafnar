//! Unit tests of grok harness behavior.

use crate::process::Exit;

// ---------------------------------------------------------------------------
// grok output classification
//
// These need no child process: grok reports the outcome of a turn in its own
// result object, so the whole decision is a pure function of the two streams.
// That is the substantive difference from codex, where the equivalent question
// ("is this text an answer?") can only be settled by reading the rollout, and
// where the tests consequently have to drive a real process.
// ---------------------------------------------------------------------------

/// The shape of a healthy run, trimmed to the fields we read.
const GROK_OK: &str = r#"{
  "text": "OK",
  "stopReason": "end_turn",
  "sessionId": "3f1c9a2e-7b40-4d51-9c68-2a5e10d3b7f4",
  "usage": { "total_tokens": 22628 },
  "num_turns": 1
}"#;

#[test]
fn grok_end_turn_is_an_answer() {
    let super::GrokOutcome::Answered { text, session_id } =
        super::interpret_grok_output(GROK_OK, "")
    else {
        panic!("end_turn must classify as an answer");
    };
    assert_eq!(text, "OK");
    assert_eq!(
        session_id.as_deref(),
        Some("3f1c9a2e-7b40-4d51-9c68-2a5e10d3b7f4"),
        "the echoed session id is what we record, not the one we asked for"
    );
}

#[test]
fn grok_served_model_and_cost_are_read_from_model_usage() {
    // Trimmed from a real grok 1.0.40 run under the default `-m grok-4.7`: the
    // served name differs from anything `grok models` lists, which is why it is
    // recorded separately from `model` rather than replacing it.
    let out = r#"{
      "text": "ok",
      "stopReason": "end_turn",
      "sessionId": "3b8f1c22-9d4e-4a51-b7c6-2e0f9a8d7c11",
      "num_turns": 1,
      "total_cost_usd": 0.02397,
      "modelUsage": { "grok-4.7-build": { "modelCalls": 1, "costUSD": 0.02397 } }
    }"#;
    assert_eq!(
        super::result_served(out),
        super::Served::new(["grok-4.7-build".to_string()], Some(0.02397))
    );
    // Absent fields and non-JSON record nothing rather than failing the run.
    assert_eq!(super::result_served(GROK_OK), super::Served::default());
    assert_eq!(super::result_served("not json"), super::Served::default());
}

#[test]
fn grok_cancelled_turn_is_not_an_answer() {
    // Observed by running a tool-using prompt under `--max-turns 1`: a full
    // result object, exit 1, and `text` holding the model's opening remark.
    // Persisting that as the response is the exact failure this gate prevents.
    let cut_off = r#"{
      "text": "I'll list everything in `src/` first, then read each file.",
      "stopReason": "cancelled",
      "sessionId": "019ffbc5-2b48-7611-a7f2-48db1fa2b0ed",
      "num_turns": 1
    }"#;
    let super::GrokOutcome::NoAnswer {
        stop_reason,
        text,
        session_id,
    } = super::interpret_grok_output(cut_off, "Error: max turns reached")
    else {
        panic!("a cancelled turn is not an answer");
    };
    // Without the event log, a cancellation: the stderr line is text, and a
    // stop is never inferred from text.
    let outcome = super::no_answer(stop_reason.as_deref(), None, || None);
    assert_eq!(
        outcome.stopped,
        Some(super::Stop::new(super::StopKind::Cancelled, "cancelled"))
    );
    assert!(
        text.contains("list everything"),
        "the interim commentary is kept as a clue: {text}"
    );
    // The session id is the point of returning this rather than an error: the
    // turn that was cut off is the one most worth resuming, and `invoke` drops
    // the id on every error path.
    assert_eq!(
        session_id.as_deref(),
        Some("019ffbc5-2b48-7611-a7f2-48db1fa2b0ed"),
        "a cut-off turn keeps its session id"
    );

    // It must still read as a failure everywhere that matters: exit code,
    // greppable digest, and no auto-resume (a stated reason is not a wedge).
    let digest = super::status_digest(Exit::Code(1));
    assert_eq!(
        digest.exit.code(),
        Some(1),
        "the digest reports the status we observed"
    );
    assert!(outcome.failed() && outcome.stated_failure().is_some());
    let summary = digest.summary(&outcome);
    assert!(!summary.captured, "nothing was captured");
    assert!(
        !summary.recovered_from_transcript,
        "grok has no rollout to recover from"
    );
    assert!(
        summary.turn_error.is_some(),
        "the reason persists flat, so these stay greppable"
    );
}

#[test]
fn grok_turns_and_usage_are_read_from_the_result() {
    // Trimmed from a real grok 1.0.40 run, with the cache-write counter grok's
    // result projection always prints set to a made-up nonzero value so its
    // place in the sum is pinned. Before this was read, every grok
    // digest said 0 turns and 0 tokens, which reads as "nothing ran" on a run
    // that spent real money.
    let out = r#"{
      "text": "",
      "stopReason": "cancelled",
      "sessionId": "01a0c86b-18a3-7c70-9851-66dd509787b0",
      "usage": {
        "input_tokens": 6716,
        "cache_creation_input_tokens": 40,
        "cache_read_input_tokens": 30592,
        "output_tokens": 154,
        "reasoning_tokens": 82
      },
      "num_turns": 2
    }"#;
    let counts = super::grok_counts(out);
    assert_eq!(counts.turns, Some(2));
    assert!(counts.generated);
    let usage = counts.usage.expect("all five counters");
    assert_eq!(
        usage.total_input,
        6716 + 40 + 30592,
        "codex-shaped: input includes cache writes and reads"
    );
    assert_eq!(usage.cached_input, 30592);
    assert_eq!(usage.output, 154);
    assert_eq!(usage.reasoning_output, 82);
    assert_eq!(super::grok_counts("not json"), super::GrokCounts::default());
}

/// A count or usage grok did not print, or printed in a shape this cannot
/// read, is unknown, never zero; each is read apart from the other, and
/// model work stays evident from a readable output count alone.
#[test]
fn grok_counts_it_cannot_read_are_unknown_not_zero() {
    let counts = super::grok_counts(r#"{"stopReason":"end_turn","numTurns":1}"#);
    assert_eq!((counts.turns, counts.usage), (Some(1), None));
    let counts = super::grok_counts(GROK_OK);
    assert_eq!(counts.usage, None, "total_tokens alone is no breakdown");
    let partial =
        r#"{"stopReason":"end_turn","numTurns":"1","usage":{"input_tokens":5,"output_tokens":3}}"#;
    let counts = super::grok_counts(partial);
    assert_eq!((counts.turns, counts.usage), (None, None));
    assert!(counts.generated, "positive output is model work");
    // A mistyped count does not reject the result itself.
    let outcome = super::interpret_grok_output(partial, "");
    assert!(matches!(outcome, super::GrokOutcome::Answered { .. }));
    // Four of five counters: the cache writes are unknown, so the usage is.
    let no_writes = r#"{"numTurns":1,"usage":{"input_tokens":5,"cache_read_input_tokens":0,"output_tokens":3,"reasoning_tokens":0}}"#;
    assert_eq!(super::grok_counts(no_writes).usage, None);
    // A bill grok marks incomplete is a lower bound: usage unknown, the
    // recorded turn count kept.
    let short = r#"{"numTurns":2,"usage_is_incomplete":true,"usage":{"input_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":3,"reasoning_tokens":0}}"#;
    let counts = super::grok_counts(short);
    assert_eq!((counts.turns, counts.usage), (Some(2), None));
    assert!(counts.generated);
}

/// Only a permission, or a cancellation nobody explained, can be the work of
/// folder trust; every other stop leaves the hint out.
#[test]
fn a_stop_is_classified_and_explained_by_its_cause() {
    use super::StopKind::{Cancelled, Other, OutputLimit, TurnLimit};
    let cause = |category: &str, tool: Option<&str>| super::state::CancelCause {
        category: category.into(),
        refused_tool: tool.map(Into::into),
    };
    let refused = cause("permission_cancelled", Some("search_replace"));
    let max_turns = cause("max_turns_reached", None);
    let abort = cause("mid_turn_abort", None);
    for (raw, cause, kind, word, hinted) in [
        ("cancelled", None, Cancelled, "cancelled", true),
        ("cancelled", Some(&refused), Cancelled, "cancelled", true),
        (
            "cancelled",
            Some(&max_turns),
            TurnLimit,
            "max_turns_reached",
            false,
        ),
        ("cancelled", Some(&abort), Cancelled, "cancelled", false),
        ("max_tokens", None, OutputLimit, "max_tokens", false),
        (
            "max_turn_requests",
            None,
            TurnLimit,
            "max_turn_requests",
            false,
        ),
        ("refusal", None, Other, "refusal", false),
        // A cause belongs to a cancellation alone.
        ("refusal", Some(&max_turns), Other, "refusal", false),
    ] {
        let outcome = super::no_answer(Some(raw), cause, || Some("HINT".into()));
        assert_eq!(
            outcome.stopped,
            Some(super::Stop::new(kind, word)),
            "{raw} {cause:?}"
        );
        assert!(outcome.failed() && outcome.unverified.is_none());
        let reason = outcome.stated.expect("grok stated it");
        assert!(reason.contains(&format!("stopReason: {raw}")), "{reason}");
        assert_eq!(reason.contains("HINT"), hinted, "{reason}");
        if raw == "cancelled"
            && let Some(cause) = cause
        {
            assert!(reason.contains(&cause.to_string()), "{reason}");
        }
    }
}

#[test]
fn grok_missing_stop_reason_is_not_an_answer() {
    // A future grok that drops or renames the field must not be read as
    // success: the whole gate rests on that field being present and known.
    // This object still identifies itself as a result (it carries a session
    // id), so the turn demonstrably ran; it just did not say how it ended.
    let super::GrokOutcome::NoAnswer { stop_reason, .. } = super::interpret_grok_output(
        r#"{"text": "half a thought", "sessionId": "019ffbc5-2b48-7611-a7f2-48db1fa2b0ed"}"#,
        "",
    ) else {
        panic!("an unlabelled turn is not a proven answer");
    };
    let outcome = super::no_answer(stop_reason.as_deref(), None, || Some("HINT".into()));
    assert!(outcome.failed() && outcome.stated.is_none() && outcome.stopped.is_none());
    assert_eq!(
        outcome.unverified.as_deref(),
        Some("grok ended the turn without an answer (stopReason: missing)"),
        "the missing stop reason is hrafnar's diagnosis"
    );
}

/// Every field of a result object is optional, so any JSON object parses as
/// one. None of these is a turn's result, and each keeps what grok said.
#[test]
fn what_is_not_a_result_says_what_grok_printed() {
    let no_result = |stdout: &str, stderr: &str| {
        let super::GrokOutcome::NoResult(why) = super::interpret_grok_output(stdout, stderr) else {
            panic!("no turn's result: {stdout}");
        };
        why
    };
    let why = no_result(r#"{"unexpected": "shape"}"#, "Error: something else");
    assert!(matches!(why, super::NoResult::Unrecognised { .. }));
    let error = why.into_error().to_string();
    assert!(error.contains("no recognisable result"), "{error}");
    assert!(error.contains("something else"), "{error}");

    let why = no_result("", "Error: Couldn't set model 'nope-9000'");
    assert!(matches!(why, super::NoResult::Silent(_)));
    let error = why.into_error().to_string();
    assert!(error.contains("no result object"), "{error}");
    assert!(error.contains("nope-9000"), "{error}");

    let why = no_result(r#"{"type":"error","message":"boom"}"#, "noise");
    assert!(matches!(&why, super::NoResult::Stated(m) if m == "grok reported an error: boom"));

    // A field of an unexpected shape is not silence, and loses nothing said.
    for line in [
        r#"{"type":"error","message":{"code":500}}"#,
        r#"{"type":"error","message":" "}"#,
    ] {
        let why = no_result(line, "");
        assert!(matches!(&why, super::NoResult::Stated(m) if m.contains(line)));
    }
    for line in [
        r#"{"type":1}"#,
        r#"{"text":null,"stopReason":"end_turn","sessionId":"s"}"#,
    ] {
        assert!(matches!(
            no_result(line, ""),
            super::NoResult::Unrecognised { .. }
        ));
    }
}

/// A bill proves a turn only with a model call on it.
#[test]
fn a_bill_shows_a_turn_only_with_a_model_call() {
    let shows = |line: &str| super::grok_counts(line).show_a_turn();
    assert!(shows(r#"{"type":"error","num_turns":49}"#));
    assert!(shows(r#"{"type":"error","usage":{"output_tokens":3}}"#));
    assert!(!shows(
        r#"{"type":"error","num_turns":0,"usage":{"input_tokens":0,"output_tokens":0}}"#
    ));
    assert!(!shows(r#"{"type":"error","message":"Not signed in."}"#));
}

/// A grok run as `run_grok_turn` returns it, for the wake-failure tests.
fn grok_run(outcome: super::Outcome, digest: Option<super::Digest>) -> super::RunOutput {
    super::RunOutput {
        text: String::new(),
        outcome,
        model_evidence: None,
        session_id: None,
        harness_home: None,
        transcript_span: None,
        digest,
        served: super::Served::default(),
        leftovers: crate::contained::Leftovers::default(),
        blocked: None,
    }
}

/// Only grok's fixed missing-login texts, alone in a typed error, are auth;
/// a bare "Not signed in." prefix or any other message is not.
#[test]
fn only_groks_fixed_missing_login_refusal_is_auth() {
    for message in super::GROK_MISSING_LOGIN {
        let line = serde_json::json!({ "type": "error", "message": message }).to_string();
        let blocked = super::missing_login(&format!("{line}\n")).expect("auth");
        assert_eq!(blocked.kind, super::BlockKind::Auth);
        assert_eq!(blocked.text, message);
        assert_eq!(blocked.reset, None);
    }
    let nonint = super::GROK_MISSING_LOGIN[1];
    assert!(nonint.starts_with("Not signed in. To authenticate without a browser, run:\n  grok"));
    let others = [
        serde_json::json!({ "type": "error", "message": "Not signed in." }),
        serde_json::json!({ "type": "error", "message": format!("{nonint} (retry)") }),
        serde_json::json!({ "type": "error", "message": "Rate limited" }),
        serde_json::json!({ "type": "error", "message": nonint, "usage": { "input_tokens": 1 } }),
        serde_json::json!({ "type": "result", "message": nonint }),
    ];
    for other in others {
        assert_eq!(super::missing_login(&other.to_string()), None, "{other}");
    }
    assert_eq!(super::missing_login("Not signed in."), None);
}

#[test]
fn wake_turns_fold_into_one_run_and_a_final_wake_failure_carries_the_totals() {
    let usage = |n| super::Usage::from_parts(n, 0, 1, n, 0);
    let mut first = grok_run(super::Outcome::answered(super::Answer::Captured), None);
    first.session_id = Some("first".into());
    first.text = "interim".into();
    first.served = super::Served::new(["grok-a".to_string()], Some(0.5));
    first.model_evidence = Some(100);
    let mut run = super::GrokTurn {
        out: first,
        turns: Some(2),
        usage: usage(10),
    };
    let mut wake = grok_run(super::Outcome::answered(super::Answer::Captured), None);
    wake.session_id = Some("echoed".into());
    wake.text = "final".into();
    wake.served = super::Served::new(["grok-b".to_string()], None);
    run.absorb(super::GrokTurn {
        out: wake,
        turns: Some(3),
        usage: usage(5),
    });
    run.out.digest = Some(super::wake_failure(&mut run.out, "unverifiable".into()));
    let out = run.finish();
    assert_eq!(out.text, "final", "the wake's answer is the run's");
    assert_eq!(out.session_id.as_deref(), Some("first"));
    assert_eq!(out.served.model_label().as_deref(), Some("grok-a,grok-b"));
    assert_eq!(out.served.cost_usd, Some(0.5));
    assert_eq!(
        out.model_evidence,
        Some(100),
        "a wake with no model evidence keeps the earlier turn's"
    );
    assert!(out.outcome.failed(), "the wake failure fails the run");
    let digest = out.digest.expect("the wake failure made a digest");
    assert_eq!(digest.turns, Some(5));
    let usage = digest.usage.expect("both turns' usage known");
    assert_eq!(usage.total_input, 10 + 1 + 5 + 1);
    assert_eq!(usage.cached_input, 2);
}

/// A wake that ran and failed is the run's outcome, whole. What was written
/// before it is kept, marked, since the outcome calls none of it an answer.
#[test]
fn a_failed_wake_replaces_the_outcome_and_keeps_the_earlier_text() {
    let known = super::Usage::from_parts(1, 0, 0, 1, 0);
    let mut first = grok_run(super::Outcome::answered(super::Answer::Captured), None);
    first.text = "the report so far".into();
    let mut run = super::GrokTurn {
        out: first,
        turns: Some(2),
        usage: known.clone(),
    };
    run.absorb(super::GrokTurn {
        out: grok_run(
            super::Outcome::no_answer().stated("balance exhausted".into()),
            Some(super::status_digest(Exit::Code(1))),
        ),
        turns: Some(3),
        usage: known,
    });
    let out = run.finish();
    assert!(!out.outcome.has_answer());
    assert_eq!(out.outcome.stated.as_deref(), Some("balance exhausted"));
    let digest = out.digest.expect("digest");
    assert_eq!((digest.exit.code(), digest.turns), (Some(1), Some(5)));
    let (wake, before) = out
        .text
        .split_once("(written before that wake-up)")
        .expect("marked");
    assert!(wake.contains("balance exhausted"), "{wake}");
    assert_eq!(before.trim(), "the report so far");
}

/// One wake whose count or usage is unknown makes the run's unknown, not
/// the other turns' subtotal.
#[test]
fn a_wake_with_unknown_counts_makes_the_run_counts_unknown() {
    let known = super::Usage::from_parts(1, 0, 0, 1, 0);
    let mut run = super::GrokTurn {
        out: grok_run(super::Outcome::answered(super::Answer::Captured), None),
        turns: Some(2),
        usage: known.clone(),
    };
    run.absorb(super::GrokTurn {
        out: grok_run(
            super::Outcome::answered(super::Answer::Captured),
            Some(super::status_digest(Exit::Code(1))),
        ),
        turns: Some(1),
        usage: None,
    });
    assert_eq!((run.turns, run.usage.clone()), (Some(3), None));
    run.absorb(super::GrokTurn {
        out: grok_run(
            super::Outcome::answered(super::Answer::Captured),
            Some(super::status_digest(Exit::Code(1))),
        ),
        turns: Some(u32::MAX),
        usage: known,
    });
    assert_eq!(run.turns, None, "an overflowing count is unknown");
    let digest = run.finish().digest.expect("digest");
    assert_eq!((digest.turns, digest.usage), (None, None));
}

#[test]
fn review_verification_failure_preserves_a_real_answer_and_observed_status() {
    let mut run = grok_run(super::Outcome::answered(super::Answer::Captured), None);
    let digest = super::wake_failure(&mut run, "unread background results".to_string());
    assert!(
        run.outcome.has_answer(),
        "verification cannot retract an answer"
    );
    assert_eq!(
        digest.exit.code(),
        Some(0),
        "the completed turn exited cleanly"
    );
    assert!(
        run.outcome.stated.is_none(),
        "grok did not state this diagnosis"
    );
    assert!(run.outcome.failed(), "unverified work still fails the run");
    let summary = digest.summary(&run.outcome);
    assert_eq!(
        summary.hrafnar_error.as_deref(),
        Some("unread background results")
    );
    assert!(summary.captured);
}

#[test]
fn review_verification_failure_preserves_harness_failure_and_usage() {
    let mut last = super::status_digest(Exit::Code(7));
    last.turns = Some(3);
    last.usage = Some(super::Usage {
        output: 42,
        ..super::Usage::default()
    });
    let mut run = grok_run(
        super::Outcome::no_answer().stated("cancelled".to_string()),
        Some(last),
    );
    let digest = super::wake_failure(&mut run, "cannot read update log".to_string());
    assert!(!run.outcome.has_answer());
    assert_eq!(digest.exit.code(), Some(7));
    assert_eq!(run.outcome.stated.as_deref(), Some("cancelled"));
    assert_eq!(
        run.outcome.unverified.as_deref(),
        Some("cannot read update log")
    );
    assert_eq!(digest.turns, Some(3));
    assert_eq!(digest.usage.map(|u| u.output), Some(42));
    assert!(run.outcome.failed());
}

#[test]
fn review_verification_failure_preserves_a_signal_after_an_answer() {
    let status = Exit::Signal(libc::SIGTERM);
    let answered = super::Outcome::answered(super::Answer::Captured);
    assert!(
        !answered.failed(),
        "post-answer process status alone is not a failed turn"
    );
    let mut run = grok_run(answered, Some(super::status_digest(status)));
    let digest = super::wake_failure(&mut run, "cannot verify results".to_string());
    assert!(run.outcome.has_answer());
    assert_eq!(digest.exit.code(), None);
    assert_eq!(digest.exit.signal_name().as_deref(), Some("SIGTERM"));
    assert!(run.outcome.stated.is_none());
    assert!(run.outcome.failed());
}

/// Preparation commits only successful native setup and keeps the provenance of
/// derived roots; an intervening explicit distrust must still refuse spawning.
#[tokio::test]
async fn grok_preparation_retains_request_and_rechecks_distrust_before_spawn() {
    use super::*;
    let scratch = || {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        std::fs::create_dir_all(&dir).expect("scratch");
        std::fs::canonicalize(dir).expect("canonical scratch")
    };
    let home = scratch();
    let project = scratch();
    let env = std::collections::BTreeMap::from([
        ("GROK_HOME".into(), home.to_string_lossy().into_owned()),
        ("HOME".into(), "/home/nobody-here".into()),
    ]);
    let mut launch = LaunchSpec {
        harness: Harness::Grok,
        start: SessionStart::Fresh { id: None },
        settings: RunSettings::from_profile(Harness::Grok, None),
        prompt: "test".into(),
        root: project.clone(),
    };
    launch.start.prepare(Harness::Grok).expect("identity");
    launch.settings.env = Some(env);
    launch.settings.permissions = Permissions::profile(
        Harness::Grok,
        Some(&crate::config::SandboxLevel::WorkspaceWrite),
    );
    let mut plan = super::super::permissions::PermissionPlan::new(
        launch.settings.permissions.clone(),
        &project,
        &[],
        &[],
    );
    let original_paths = plan.paths.clone();
    let mut prepared = prepare(&launch, &mut plan).await.expect("setup");
    assert_eq!(launch.settings.permissions.selector(), Some("workspace"));
    assert_eq!(plan.paths, original_paths);
    assert!(plan.derives());
    assert!(
        plan.permissions
            .selector()
            .expect("native profile")
            .starts_with("hrafnar-ws-")
    );
    assert!(prepared.trust_grant.is_some());
    assert!(prepared.verified_grant.is_none());
    let key = prepared.grok.workspace_key(&project);
    let store = home.join("trusted_folders.toml");
    std::fs::write(
        &store,
        format!("[folders.\"{}\"]\ntrusted = false\n", key.display()),
    )
    .expect("decline after setup");
    let runtime = HarnessRuntime {
        data: crate::data::DataDir::at(home.join("data")),
        ..Default::default()
    };
    let admission = Admission::unchecked(
        Harness::Grok,
        HarnessCommands::default().get(Harness::Grok).clone(),
    );
    let error = match prepared
        .run(
            &launch,
            plan.permissions.selector(),
            None,
            &runtime,
            &admission,
        )
        .await
    {
        Err(e) => {
            assert!(e.process.is_none(), "refused before anything spawned");
            e.error
        }
        Ok(_) => panic!("intervening distrust must refuse launch"),
    };
    assert!(
        error.to_string().contains("explicitly untrusted"),
        "{error:#}"
    );
    assert!(prepared.verified_grant.is_none());
    // A setup failure must not replace the request with a generated selector.
    let mut failed = super::super::permissions::PermissionPlan::new(
        launch.settings.permissions.clone(),
        &project,
        &[],
        &[],
    );
    assert!(prepare(&launch, &mut failed).await.is_err());
    assert_eq!(failed.permissions, launch.settings.permissions);
    assert_eq!(failed.paths, original_paths);
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(project);
}

/// A trusted replacement workspace does not prove the originally announced key
/// was granted. Check admission and post-run verification independently.
#[tokio::test]
async fn grok_trust_key_drift_is_not_a_verified_grant() {
    use super::*;
    let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-scratch")
        .join(crate::ids::generate_uuid());
    std::fs::create_dir_all(base.join("project/.git")).expect("fixture project");
    std::fs::create_dir_all(base.join("main/.git/worktrees/linked"))
        .expect("fixture main checkout");
    let base = std::fs::canonicalize(base).expect("canonical fixture");
    let project = base.join("project");
    let home = base.join("grok-home");
    let mut launch = LaunchSpec {
        harness: Harness::Grok,
        start: SessionStart::Fresh { id: None },
        settings: RunSettings::from_profile(Harness::Grok, None),
        prompt: "test".into(),
        root: project.clone(),
    };
    launch.start.prepare(Harness::Grok).expect("identity");
    launch.settings.env = Some(std::collections::BTreeMap::from([
        ("GROK_HOME".into(), home.to_string_lossy().into_owned()),
        ("HOME".into(), "/home/nobody-here".into()),
    ]));
    launch.settings.permissions = Permissions::profile(
        Harness::Grok,
        Some(&crate::config::SandboxLevel::WorkspaceWrite),
    );
    let mut plan = super::super::permissions::PermissionPlan::new(
        launch.settings.permissions.clone(),
        &project,
        &[],
        &[],
    );
    let mut prepared = prepare(&launch, &mut plan).await.expect("setup A");
    assert_eq!(prepared.trust_grant.as_deref(), Some(project.as_path()));
    prepared
        .check_grant_target(&project)
        .expect("original target allowed");
    // Model the workspace identity changing after the launch-time check.
    std::fs::remove_dir(project.join(".git")).expect("remove git directory");
    std::fs::write(
        project.join(".git"),
        format!(
            "gitdir: {}\n",
            base.join("main/.git/worktrees/linked").display()
        ),
    )
    .expect("new worktree identity");
    let replacement = base.join("main");
    std::fs::write(
        home.join("trusted_folders.toml"),
        format!("[folders.\"{}\"]\ntrusted = true\n", replacement.display()),
    )
    .expect("B already trusted");
    prepared.verify_trust(&project);
    assert!(
        prepared.verified_grant.is_none(),
        "B being trusted says nothing about A"
    );
    // Independently model the same drift before launch-time admission.
    let error = prepared
        .check_grant_target(&project)
        .expect_err("changed grant target");
    assert!(error.to_string().contains("trust key changed"), "{error:#}");
    std::fs::remove_dir_all(base).expect("cleanup");
}

/// A recorded generated profile is recreated from its recorded set, never
/// from the current host's derived grants. No harness is needed for setup.
#[tokio::test]
async fn generated_profile_resume_recreates_recorded_roots_and_refuses_a_mismatch() {
    use super::*;
    let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-scratch")
        .join(crate::ids::generate_uuid());
    std::fs::create_dir_all(base.join("project/.git")).expect("project");
    std::fs::create_dir_all(base.join("grok-home")).expect("grok home");
    let base = std::fs::canonicalize(base).expect("canonical scratch");
    let project = base.join("project");
    let home = base.join("grok-home");
    std::fs::write(
        home.join("trusted_folders.toml"),
        format!("[folders.\"{}\"]\ntrusted = true\n", project.display()),
    )
    .expect("trusted");
    let launch = |name: &str, roots: &[String]| {
        // Exercise the same sidecar row decoder and inheritance path as message.
        let row: crate::sessions::SessionRow = serde_json::from_value(serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z", "project": project,
            "hostname": "host", "audit_id": "audit", "provider": "grok",
            "archetype": "bare", "session_id": "historical-grok",
            "sandbox": "workspace-write", "provider_sandbox": name,
            "writable_roots": roots, "operator_prompt": "p",
            "assembled_prompt": "p", "hrafnar_version": "0.0.0"
        }))
        .expect("historical row");
        let mut settings = RunSettings::from_inherited(
            Harness::Grok,
            InheritedSettings::from_record(Some(&row), Harness::Grok),
            std::path::Path::new("/p"),
        )
        .expect("settings");
        // Inject child locations; this does not change production inheritance.
        settings.env = Some(std::collections::BTreeMap::from([
            ("GROK_HOME".into(), home.to_string_lossy().into_owned()),
            ("HOME".into(), "/home/nobody-here".into()),
        ]));
        LaunchSpec {
            harness: Harness::Grok,
            start: SessionStart::Resume(SessionId::parse("historical-grok").expect("id")),
            settings,
            prompt: "continue".into(),
            root: project.clone(),
        }
    };
    for (name, recorded) in [
        ("hrafnar-ws-cbf29ce484222325", vec![]),
        (
            "hrafnar-ws-a4924c479efe6e4c",
            vec![
                "/home/u/.cargo".into(),
                "/home/u/.brokkr".into(),
                "/home/u/.cargo".into(),
            ],
        ),
    ] {
        let expected = RootSet::new(&recorded);
        for _ in 0..2 {
            let launch = launch(name, &recorded);
            let mut plan = super::super::permissions::PermissionPlan::new(
                launch.settings.permissions.clone(),
                &project,
                &launch.settings.writable_roots,
                &[],
            );
            prepare(&launch, &mut plan).await.expect("resume prepared");
            assert_eq!(plan.permissions.native_to_record(), Some(name));
            assert_eq!(
                plan.paths,
                expected.paths(),
                "only the recorded set, no host grants"
            );
            assert!(plan.uses_recorded_roots());
            assert!(!plan.derives());
            let config: toml::Table = std::fs::read_to_string(home.join("sandbox.toml"))
                .expect("recreated profile")
                .parse()
                .expect("toml");
            let stored: Vec<_> = config["profiles"][name]["read_write"]
                .as_array()
                .expect("roots")
                .iter()
                .map(|v| v.as_str().expect("root"))
                .collect();
            assert_eq!(stored, expected.paths());
            std::fs::remove_file(home.join("sandbox.toml")).expect("delete generated file");
        }
    }
    std::fs::remove_file(home.join("trusted_folders.toml")).expect("undecided project");
    let launch = launch("hrafnar-ws-cbf29ce484222325", &["/different".into()]);
    let mut plan = super::super::permissions::PermissionPlan::new(
        launch.settings.permissions.clone(),
        &project,
        &launch.settings.writable_roots,
        &[],
    );
    let err = match prepare(&launch, &mut plan).await {
        Err(e) => e,
        Ok(_) => panic!("mismatch must refuse"),
    };
    assert!(err.to_string().contains("do not match"), "{err}");
    assert!(
        !home.join("sandbox.toml").exists(),
        "no mismatched profile written"
    );
    assert!(
        !home.join("trusted_folders.toml").exists(),
        "no trust write"
    );
    let _ = std::fs::remove_dir_all(base);
}
