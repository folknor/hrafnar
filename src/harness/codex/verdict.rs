//! Codex's own classification of a refused invocation, by positive match
//! only: a missing or mismatched login before any turn, read from stderr, and
//! a usage or auth refusal codex recorded on the turn's terminal rollout
//! record. Anything else (transient 429s, retry notices, backoff 401s,
//! workspace denials, `other`) stays unclassified and is reported as today.
//! Codex's reset time is never read: no rollout field ties one to the
//! failure, and the time in its text is in the codex process's local zone,
//! sometimes without a date, so the text is shown verbatim instead.

use crate::harness::{AuthReason, BlockKind, Blocked};

/// Codex's pre-session missing-login error, as `codex exec` prints it
/// (`anyhow` debug form, so prefixed `Error: `). With a managed worktree it
/// can continue on the same line with [`CHECKOUT_CONTINUATION`].
const NOT_LOGGED_IN: &str = "Error: Not logged in. Run `codex login` or set CODEX_API_KEY.";
const CHECKOUT_CONTINUATION: &str = " Could not remove unused checkout at ";

/// `enforce_login_restrictions`'s two forced-login-method mismatches, printed
/// bare (no `Error: `, no backtrace). They are fixed strings with no ids;
/// codex logs the user out as it prints them, and appends
/// [`LOGOUT_FAILURE`] when that logout failed. Its workspace cases embed ids
/// and stay unclassified.
const LOGIN_METHOD_MISMATCH: [&str; 2] = [
    "API key login is required, but ChatGPT is currently being used. Logging out.",
    "ChatGPT login is required, but an API key is currently being used. Logging out.",
];
const LOGOUT_FAILURE: &str = ". Failed to remove stored credentials: ";

/// The `codex_error_info` values codex's own `is_usage_limit` holds true for.
/// A provider `usage_not_included` arrives as `usage_limit_exceeded`; the
/// literal `usage_not_included` is not one of them.
const QUOTA_INFO: [&str; 5] = [
    "usage_limit_exceeded",
    "gateway_spend_limit_exceeded",
    "api_key_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_spend_limit_exceeded",
];
/// A login whose refresh was permanently rejected.
const AUTH_INFO: &str = "unauthorized";

/// The pre-turn refusal in `stderr`, for a process that exited 1 having
/// established no turn on a stdout read whole and empty; the caller owns
/// those conditions. Only stderr's first line counts, and only a line codex
/// finished (newline-terminated), so a reader cut off mid-line matches
/// nothing. A backtrace after it changes nothing.
pub(crate) fn login_refusal(stderr: &str) -> Option<Blocked> {
    let (first, _) = stderr.split_once('\n')?;
    let first = first.strip_suffix('\r').unwrap_or(first);
    let missing = first == NOT_LOGGED_IN
        || first
            .strip_prefix(NOT_LOGGED_IN)
            .is_some_and(|rest| rest.starts_with(CHECKOUT_CONTINUATION));
    let mismatch = LOGIN_METHOD_MISMATCH.iter().any(|text| {
        first == *text
            || first
                .strip_prefix(text)
                .is_some_and(|rest| rest.starts_with(LOGOUT_FAILURE))
    });
    (missing || mismatch).then(|| Blocked {
        auth_reason: Some(if missing {
            AuthReason::MissingLogin
        } else {
            AuthReason::ForcedMethod
        }),
        kind: BlockKind::Auth,
        text: first.strip_prefix("Error: ").unwrap_or(first).to_owned(),
        reset: None,
    })
}

/// The refusal on this invocation's terminal rollout record, read from its
/// own sealed span `own`. `whole` is false when the rollout held bytes past
/// the span's end (a record still unfinished), which leaves the suffix after
/// any match incomplete.
///
/// The record is the last `task_complete` of the invocation's final
/// top-level turn: the last top-level `task_started` names the turn, by its
/// `turn_id` (top-level: `root_turn_id` absent, null or equal to it). A
/// later top-level `task_started`, completed or not, means no
/// classification, as does any line from that turn's start on that is not
/// JSON (it could have been one), or a `root_turn_id` that is not a string.
/// Completions or aborts of other turns and later bookkeeping such as
/// `token_count` may coexist.
pub(crate) fn terminal_refusal(own: &[u8], whole: bool) -> Option<Blocked> {
    if !whole {
        return None;
    }
    let mut turn: Option<String> = None;
    let mut matched: Option<Blocked> = None;
    for line in own.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(rec) = serde_json::from_slice::<serde_json::Value>(line) else {
            if turn.is_some() {
                return None;
            }
            continue;
        };
        if rec.get("type").and_then(|t| t.as_str()) != Some("event_msg") {
            continue;
        }
        let Some(payload) = rec.get("payload") else {
            continue;
        };
        match payload.get("type").and_then(|t| t.as_str()) {
            Some("task_started") => {
                // A turn with no id cannot be bound to its completion, and
                // may be top-level: it unbinds any turn before it.
                match (turn_id(payload), top_level(payload)?) {
                    (None, _) => {
                        turn = None;
                        matched = None;
                    }
                    (Some(id), true) => {
                        turn = Some(id.to_owned());
                        matched = None;
                    }
                    (Some(_), false) => {}
                }
            }
            Some("task_complete") => {
                let ours = turn.as_deref().is_some_and(|t| {
                    turn_id(payload) == Some(t) && top_level(payload) == Some(true)
                });
                if ours {
                    matched = refusal(payload.get("error"));
                }
            }
            _ => {}
        }
    }
    matched
}

/// Whether a turn record is top-level; `None` when its `root_turn_id` is
/// neither absent, null nor a string.
fn top_level(payload: &serde_json::Value) -> Option<bool> {
    match payload.get("root_turn_id") {
        None | Some(serde_json::Value::Null) => Some(true),
        Some(serde_json::Value::String(root)) => Some(turn_id(payload) == Some(root.as_str())),
        Some(_) => None,
    }
}

fn turn_id(payload: &serde_json::Value) -> Option<&str> {
    payload
        .get("turn_id")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
}

fn refusal(error: Option<&serde_json::Value>) -> Option<Blocked> {
    let error = error?;
    let text = error
        .get("message")
        .and_then(|m| m.as_str())
        .filter(|m| !m.trim().is_empty())?;
    let info = error.get("codex_error_info").and_then(|i| i.as_str())?;
    let kind = if QUOTA_INFO.contains(&info) {
        BlockKind::Quota
    } else if info == AUTH_INFO {
        BlockKind::Auth
    } else {
        return None;
    };
    Some(Blocked {
        auth_reason: (kind == BlockKind::Auth).then_some(AuthReason::RefreshRejected),
        kind,
        text: text.to_owned(),
        reset: None,
    })
}

#[cfg(test)]
#[path = "verdict_tests.rs"]
mod tests;
