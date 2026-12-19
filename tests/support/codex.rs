//! Shared synthetic Codex wire representations. Literal protocol expectations
//! stay in decoder tests; process stubs and unit tests use these same builders.
#![allow(dead_code)]
use serde_json::{Value, json};

pub fn metadata(id: &str) -> String {
    json!({"type":"session_meta", "payload":{"id":id}}).to_string()
}

pub fn event(top: Option<&str>, kind: &str) -> String {
    let mut value = json!({"payload":{"type":kind}});
    if let Some(top) = top {
        value["type"] = json!(top);
    }
    value.to_string()
}

/// Codex puts the phase on a response_item assistant message.
pub fn assistant_message(text: &str, phase: &str) -> String {
    json!({"type":"response_item", "payload":{"type":"message", "role":"assistant", "phase":phase,
        "content":[{"type":"output_text", "text":text}]}})
    .to_string()
}

/// A `task_started` as codex records it: the turn's ids at the top of the
/// payload (`root_turn_id` equals `turn_id` for a top-level turn).
pub fn turn_started(turn: &str, root: &str) -> String {
    json!({"type":"event_msg", "payload":{"type":"task_started", "turn_id":turn,
        "root_turn_id":root}})
    .to_string()
}

/// A `task_complete`, with the terminal `error` codex records on a failed
/// turn when `error` is `Some((message, codex_error_info))`.
pub fn turn_complete(turn: &str, root: &str, error: Option<(&str, &str)>) -> String {
    let error = error.map_or(
        Value::Null,
        |(message, info)| json!({"message":message, "codex_error_info":info}),
    );
    json!({"type":"event_msg", "payload":{"type":"task_complete", "turn_id":turn,
        "root_turn_id":root, "last_agent_message":null, "error":error}})
    .to_string()
}

/// A `token_count` carrying a rate-limit snapshot; `resets_at` is the
/// primary window's reset, `None` for a snapshot with no primary window.
pub fn rate_limits(limit_id: &str, resets_at: Option<u64>) -> String {
    let primary = resets_at.map_or(
        Value::Null,
        |at| json!({"used_percent":100.0, "window_minutes":10080, "resets_at":at}),
    );
    json!({"type":"event_msg", "payload":{"type":"token_count", "info":null,
        "rate_limits":{"limit_id":limit_id, "primary":primary}}})
    .to_string()
}

pub fn timestamp(record: &str, timestamp: &str) -> String {
    let mut value: Value = serde_json::from_str(record).expect("fixture JSON");
    value["timestamp"] = json!(timestamp);
    value.to_string()
}
