//! Unit tests of the result digests shared by every runner.

use crate::process::Exit;

#[test]
fn usage_arithmetic_rejects_overflow() {
    use super::Usage;

    let max = u64::MAX;
    assert!(Usage::from_parts(max, 1, 0, 0, 0).is_none());
    assert!(Usage::from_parts(max, 0, 1, 0, 0).is_none());
    assert_eq!(
        Usage::from_parts(max - 2, 1, 1, 0, 0)
            .expect("usage")
            .total_input,
        max
    );
    let ones = Usage {
        total_input: 1,
        cached_input: 1,
        output: 1,
        reasoning_output: 1,
    };
    for usage in [
        Usage {
            total_input: max,
            ..Usage::default()
        },
        Usage {
            cached_input: max,
            ..Usage::default()
        },
        Usage {
            output: max,
            ..Usage::default()
        },
        Usage {
            reasoning_output: max,
            ..Usage::default()
        },
    ] {
        assert!(usage.checked_add(&ones).is_none(), "{usage:?}");
    }
}

#[test]
fn post_answer_status_is_recorded_without_inventing_a_turn_failure() {
    assert!(super::answered_status_digest(Exit::Code(0)).is_none());
    for status in [Exit::Unknown, Exit::Code(7)] {
        let digest = super::answered_status_digest(status).expect("status digest");
        assert_eq!(digest.exit, status);
        // The outcome, not the status, decides: an answer with a bad exit is
        // still an answer and does not fail the run.
        let outcome = super::super::Outcome::answered(super::super::Answer::Captured);
        let summary = digest.summary(&outcome);
        assert!(summary.captured);
        assert!(summary.turn_error.is_none() && summary.hrafnar_error.is_none());
        assert!(!outcome.failed());
    }
}

#[test]
fn a_turn_count_is_known_apart_from_usage() {
    use crate::harness::Harness;
    let row = |turns: serde_json::Value| -> super::DigestSummary {
        serde_json::from_value(serde_json::json!({
            "captured": false, "turns": turns, "input_tokens": 0,
            "cached_input_tokens": 0, "output_tokens": 0,
            "reasoning_output_tokens": 0, "usage_unreported": true,
        }))
        .expect("row")
    };
    // agy knows its count beside unknown usage; codex's zero is a count.
    assert_eq!(row(2.into()).turns_known(Some(Harness::Agy)), Some(2));
    assert_eq!(row(0.into()).turns_known(Some(Harness::Codex)), Some(0));
    // An unknown count is written as null.
    let unknown = row(serde_json::Value::Null);
    assert_eq!(unknown.turns_known(Some(Harness::Agy)), None);
    assert_eq!(
        serde_json::to_value(&unknown).expect("row")["turns"],
        serde_json::Value::Null
    );
    // A claude or maki row that wrote unknown as zero.
    assert_eq!(row(0.into()).turns_known(Some(Harness::Claude)), None);
    assert_eq!(row(0.into()).turns_known(Some(Harness::Maki)), None);
    assert_eq!(row(3.into()).turns_known(Some(Harness::Claude)), Some(3));
}

#[test]
fn harness_extension_projects_the_unchanged_flat_digest_schema() {
    use super::super::{Answer, CodexForensics, Digest, HarnessForensics, Outcome};
    let legacy = serde_json::json!({
        "exit_code": null, "signal": "SIGKILL", "captured": false,
        "recovered_from_transcript": true, "turns": 2,
        "task_complete": true, "stream_error": false,
        "input_tokens": 0, "cached_input_tokens": 0,
        "output_tokens": 0, "reasoning_output_tokens": 0,
        "incident_path": "/bundle", "terminated_by_hrafnar": "watchdog: stranded completion",
        "quiet_secs": 30, "last_rollout_event": "event_msg/task_complete"
    });
    let parsed: super::DigestSummary = serde_json::from_value(legacy.clone()).expect("old row");
    assert_eq!(serde_json::to_value(&parsed).expect("round trip"), legacy);
    let digest = Digest {
        exit: Exit::Signal(libc::SIGKILL),
        turns: Some(2),
        usage: Some(crate::harness::Usage::default()),
        incident_path: Some("/bundle".into()),
        harness: Some(HarnessForensics::Codex(CodexForensics {
            transcript: Some(
                crate::harness::codex::rollout::fold("{\"payload\":{\"type\":\"task_complete\"}}")
                    .current_turn,
            ),
            quiet_secs: Some(30),
            last_rollout_event: Some(crate::transcript::EventKind {
                top: Some("event_msg".into()),
                payload: Some("task_complete".into()),
            }),
            ..CodexForensics::default()
        })),
        ..Digest::default()
    };
    let outcome = Outcome::answered(Answer::Recovered).ended(
        false,
        false,
        Some(crate::harness::Termination::Watchdog(
            crate::harness::WatchdogTermination::Stranded,
        )),
    );
    assert_eq!(
        serde_json::to_value(digest.summary(&outcome)).expect("projection"),
        legacy
    );
    let generic = Digest::default().summary(&Outcome::no_answer());
    assert!(generic.task_complete.is_none() && generic.quiet_secs.is_none());
    // A digest built without counts claims no spend.
    assert!(generic.usage_unreported);
}
