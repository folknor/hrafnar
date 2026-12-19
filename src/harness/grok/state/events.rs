use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::harness::SessionId;

/// Why grok cancelled a turn. The category is grok's open protocol string;
/// both facts stay typed until they are rendered into the flat `turn_error`
/// text.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::harness::grok) struct CancelCause {
    pub category: String,
    /// The tool whose refused permission ended the turn. Set only with a
    /// permission category: a turn that went on past a refusal and then hit
    /// something else was not ended by the refusal.
    pub refused_tool: Option<String>,
}

impl CancelCause {
    /// Grok's word for a turn stopped by `--max-turns`.
    const TURN_LIMIT: &'static str = "max_turns_reached";

    pub(in crate::harness::grok) fn is_turn_limit(&self) -> bool {
        self.category == Self::TURN_LIMIT
    }

    pub(in crate::harness::grok) fn is_permission(&self) -> bool {
        self.category.starts_with("permission_")
    }
}

impl std::fmt::Display for CancelCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.category)?;
        if let Some(tool) = &self.refused_tool {
            write!(f, ": permission for `{tool}` was refused")?;
        }
        Ok(())
    }
}

/// Where a session's `events.jsonl` ended before a grok process was started,
/// so that what is read afterwards is that process's own. Grok only appends
/// to the file, and a session's every process writes to the same one.
///
/// Byte lengths, not timestamps, for the reason codex's rollout scope gives:
/// they are exact.
#[derive(Debug)]
pub(in crate::harness::grok) struct EventScope {
    session: SessionId,
    /// Each log found for the session, with its length. `None` when that
    /// could not be established, which withholds the log: reading from the
    /// start instead would attribute earlier turns to this process.
    before: Option<BTreeMap<PathBuf, u64>>,
}

impl EventScope {
    pub(in crate::harness::grok) fn open(grok_home: &Path, session: &SessionId) -> Self {
        Self {
            session: session.clone(),
            before: event_logs(grok_home, session).ok(),
        }
    }

    /// The turns logged since `open`. A log that was not there before is
    /// this process's own only if the session had none at all; beside an
    /// existing one it could be a copy that carries earlier turns. A log that
    /// shrank was rewritten, so nothing in it can be placed.
    ///
    /// Every log that cannot be placed or read, and every one that vanished,
    /// leaves the result incomplete (`TurnLog::complete`): it says nothing
    /// of the turns that log may hold.
    pub(in crate::harness::grok) fn turns(&self, grok_home: &Path) -> TurnLog {
        let (Some(before), Ok(now)) = (&self.before, event_logs(grok_home, &self.session)) else {
            return TurnLog::default();
        };
        let mut log = TurnLog {
            turns: Vec::new(),
            complete: before.keys().all(|path| now.contains_key(path)),
        };
        for path in now.keys() {
            let start = match before.get(path) {
                Some(len) => *len,
                None if before.is_empty() => 0,
                None => {
                    log.complete = false;
                    continue;
                }
            };
            let (Ok(start), Ok(bytes)) = (usize::try_from(start), std::fs::read(path)) else {
                log.complete = false;
                continue;
            };
            let Some(appended) = bytes.get(start..) else {
                log.complete = false;
                continue;
            };
            let parsed = TurnLog::parse(appended);
            log.complete &= parsed.complete;
            log.turns.extend(parsed.turns);
        }
        log
    }

    pub(in crate::harness::grok) fn covers(&self, session: &str) -> bool {
        self.session.as_str() == session
    }
}

/// Every `sessions/*/<id>/events.jsonl` with its length. A missing directory
/// or file is an answer (there is none); any other failure is not.
fn event_logs(grok_home: &Path, session: &SessionId) -> std::io::Result<BTreeMap<PathBuf, u64>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let mut found = BTreeMap::new();
    let cwds = match std::fs::read_dir(grok_home.join("sessions")) {
        Ok(cwds) => cwds,
        Err(e) if e.kind() == NotFound => return Ok(found),
        Err(e) => return Err(e),
    };
    for cwd in cwds {
        let path = cwd?.path().join(session.as_str()).join("events.jsonl");
        match std::fs::metadata(&path) {
            Ok(meta) => {
                found.insert(path, meta.len());
            }
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

/// The turns one grok process logged, in order.
///
/// Grok writes `turn_started` before the turn's first model request, so a
/// turn here is the one proof that a process which printed no result got as
/// far as running one. The first is the prompt's: grok also starts turns
/// itself when background work finishes, always after the prompt's own turn,
/// since a new process has no background work yet.
#[derive(Debug, Default)]
pub(in crate::harness::grok) struct TurnLog {
    turns: Vec<LoggedTurn>,
    /// Every line this process appended was read: no log went unplaced or
    /// unread, and no non-blank line failed to parse. `false` by default, so
    /// a log that could not be read at all is never taken as an empty one.
    complete: bool,
}

#[derive(Debug, Default)]
struct LoggedTurn {
    /// The model produced a first token.
    generated: bool,
    /// The last refused permission no later allowed one superseded.
    refused_tool: Option<String>,
    end: Option<TurnEnd>,
}

#[derive(Debug)]
struct TurnEnd {
    cancelled: bool,
    category: Option<String>,
}

impl TurnLog {
    /// Events outside a turn are ignored. One matters: loading a session
    /// whose last process died mid-turn, grok first appends a `turn_ended`
    /// for that turn, which is not this process's.
    fn parse(events: &[u8]) -> Self {
        let mut turns: Vec<LoggedTurn> = Vec::new();
        let mut complete = true;
        for line in events.split(|b| *b == b'\n') {
            let Ok(ev) = serde_json::from_slice::<serde_json::Value>(line) else {
                // A torn line could have been a `turn_started`.
                complete &= line.iter().all(u8::is_ascii_whitespace);
                continue;
            };
            let text = |key: &str| ev[key].as_str().map(str::to_string);
            let kind = ev["type"].as_str();
            if kind == Some("turn_started") {
                turns.push(LoggedTurn::default());
                continue;
            }
            let Some(turn) = turns.last_mut().filter(|turn| turn.end.is_none()) else {
                continue;
            };
            match kind {
                Some("first_token") => turn.generated = true,
                Some("permission_resolved") => match ev["decision"].as_str() {
                    Some("allow") => turn.refused_tool = None,
                    Some(_) => turn.refused_tool = text("tool_name"),
                    None => {}
                },
                Some("turn_ended") => {
                    turn.end = Some(TurnEnd {
                        cancelled: ev["outcome"].as_str() == Some("cancelled"),
                        // A `--max-turns` end is logged with no category,
                        // only a reason in its context.
                        category: text("cancellation_category").or_else(|| {
                            ev["cancellation_context"]["reason"]
                                .as_str()
                                .map(str::to_string)
                        }),
                    });
                }
                _ => {}
            }
        }
        Self { turns, complete }
    }

    pub(in crate::harness::grok) fn ran(&self) -> bool {
        !self.turns.is_empty()
    }

    /// Whether the log is whole, so that no turn in it is a confirmed
    /// absence (`EventScope::turns`).
    pub(in crate::harness::grok) fn complete(&self) -> bool {
        self.complete
    }

    pub(in crate::harness::grok) fn generated(&self) -> bool {
        self.turns.iter().any(|turn| turn.generated)
    }

    /// Why the prompt's turn was cancelled, if it was and grok said.
    pub(in crate::harness::grok) fn cancel_cause(&self) -> Option<CancelCause> {
        let turn = self.turns.first()?;
        let category = turn.end.as_ref().filter(|end| end.cancelled)?;
        let mut cause = CancelCause {
            category: category.category.clone()?,
            refused_tool: None,
        };
        if cause.is_permission() {
            cause.refused_tool = turn.refused_tool.clone();
        }
        Some(cause)
    }
}

/// The `updates.jsonl` body for a session (the ACP update stream: tool calls,
/// background task lifecycle, turn boundaries).
///
/// Located by scanning `sessions/*/<id>/` rather than by re-encoding the cwd,
/// so this does not depend on grok's path-encoding scheme.
pub(in crate::harness::grok) fn session_updates(
    grok_home: &Path,
    session_id: &str,
) -> Option<String> {
    let session = SessionId::parse(session_id).ok()?;
    let sessions = std::fs::read_dir(grok_home.join("sessions")).ok()?;
    sessions.flatten().find_map(|cwd_dir| {
        std::fs::read_to_string(cwd_dir.path().join(session.as_str()).join("updates.jsonl")).ok()
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::scratch;
    use super::*;

    const STARTED: &str = r#"{"type":"turn_started","turn_number":0}"#;

    /// Trimmed from a real grok 1.0.40 session that was cancelled at its
    /// first edit in an untrusted folder.
    const CANCELLED: &str = r#"{"ts":"2026-09-22T08:36:22.174Z","type":"turn_started","turn_number":0}
{"ts":"2026-09-22T08:43:27.728Z","type":"phase_changed","phase":"streaming_text"}
{"ts":"2026-09-22T08:43:52.896Z","type":"tool_started","tool_name":"search_replace"}
{"ts":"2026-09-22T08:43:52.896Z","type":"permission_requested","tool_name":"search_replace"}
{"ts":"2026-09-22T08:43:52.896Z","type":"permission_resolved","tool_name":"search_replace","decision":"cancelled","wait_ms":0}
{"ts":"2026-09-22T08:43:52.946Z","type":"turn_ended","outcome":"cancelled","cancellation_category":"permission_cancelled"}
"#;

    /// The end a real `--max-turns 1` run logged: no category.
    const MAX_TURNS: &str = r#"{"type":"turn_ended","outcome":"cancelled","cancellation_context":{"reason":"max_turns_reached","limit":1}}"#;

    fn cause(events: &str) -> Option<String> {
        TurnLog::parse(events.as_bytes())
            .cancel_cause()
            .map(|c| c.to_string())
    }

    #[test]
    fn a_cancel_cause_names_the_category_and_the_refused_tool() {
        assert_eq!(
            cause(CANCELLED).as_deref(),
            Some("permission_cancelled: permission for `search_replace` was refused")
        );
        let allowed_after = CANCELLED.replace(
            r#"{"ts":"2026-09-22T08:43:52.946Z""#,
            "{\"type\":\"permission_resolved\",\"tool_name\":\"read_file\",\"decision\":\"allow\"}\n{\"ts\":\"x\"",
        );
        assert_eq!(
            cause(&allowed_after).as_deref(),
            Some("permission_cancelled"),
            "the turn went on past the refusal"
        );
        assert_eq!(cause(""), None);
        assert_eq!(
            cause(&format!(
                "{STARTED}\n{{\"type\":\"turn_ended\",\"outcome\":\"error\"}}"
            )),
            None
        );
    }

    #[test]
    fn max_turns_is_read_from_the_context_and_blames_no_tool() {
        let refused =
            r#"{"type":"permission_resolved","tool_name":"search_replace","decision":"deny"}"#;
        let log = TurnLog::parse(format!("{STARTED}\n{refused}\n{MAX_TURNS}").as_bytes());
        let cause = log.cancel_cause().expect("cause");
        assert!(cause.is_turn_limit());
        assert_eq!(cause.refused_tool, None);
    }

    /// The prompt's turn is the first. A turn grok started itself for a
    /// finished background task lends it no cause, and hides none.
    #[test]
    fn only_the_prompts_turn_is_explained() {
        let own_wake = r#"{"type":"turn_ended","outcome":"cancelled","cancellation_category":"mid_turn_abort"}"#;
        assert_eq!(
            cause(&format!("{STARTED}\n{MAX_TURNS}\n{STARTED}\n{own_wake}")).as_deref(),
            Some("max_turns_reached")
        );
        assert_eq!(
            cause(&format!("{STARTED}\n{MAX_TURNS}\n{STARTED}")).as_deref(),
            Some("max_turns_reached")
        );
        let completed = r#"{"type":"turn_ended","outcome":"completed"}"#;
        assert_eq!(
            cause(&format!("{STARTED}\n{completed}\n{STARTED}\n{own_wake}")),
            None
        );
    }

    #[test]
    fn a_turn_closed_for_an_earlier_process_is_no_turn_of_this_one() {
        let closed = TurnLog::parse(
            b"{\"type\":\"turn_ended\",\"outcome\":\"interrupted\"}\n{\"type\":\"first_token\"}\n",
        );
        assert!(!closed.ran() && !closed.generated());
        let log = TurnLog::parse(format!("{STARTED}\n{{\"type\":\"first_token\"}}").as_bytes());
        assert!(log.ran() && log.generated());
    }

    #[test]
    fn a_scope_reads_only_what_was_logged_after_it_opened() {
        let home = scratch();
        let id = SessionId::parse("7ada244b-4d05-4fc4-b2c3-3b7594ff0577").expect("id");
        let fresh = EventScope::open(&home, &id);
        assert!(!fresh.turns(&home).ran(), "no sessions directory is no log");

        let dir = home.join("sessions/%2Fsome%2Fcwd").join(id.as_str());
        std::fs::create_dir_all(&dir).expect("create session dir");
        // Grok keeps plain files beside the per-directory ones.
        std::fs::write(home.join("sessions/session_search.sqlite"), "").expect("stray file");
        let path = dir.join("events.jsonl");
        std::fs::write(&path, CANCELLED).expect("write events");
        assert!(
            fresh.turns(&home).cancel_cause().is_some(),
            "a fresh session's log is all its own"
        );

        // A resume sees nothing of the earlier turn, and then only its own.
        let resumed = EventScope::open(&home, &id);
        assert!(!resumed.turns(&home).ran());
        std::fs::write(&path, format!("{CANCELLED}{STARTED}\n{MAX_TURNS}\n")).expect("append");
        let cause = resumed.turns(&home).cancel_cause().expect("cause");
        assert!(cause.is_turn_limit());

        // A copy that appeared beside the known log may hold earlier turns.
        let copy = home.join("sessions/%2Fother").join(id.as_str());
        std::fs::create_dir_all(&copy).expect("copy dir");
        std::fs::write(copy.join("events.jsonl"), CANCELLED).expect("copy");
        assert_eq!(resumed.turns(&home).turns.len(), 1);

        // A shrunk log was rewritten.
        std::fs::write(&path, STARTED).expect("truncate");
        assert!(!resumed.turns(&home).ran());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// What could not be measured beforehand is withheld, never read whole.
    #[test]
    fn an_unmeasurable_log_gives_no_evidence() {
        let home = scratch();
        let id = SessionId::parse("ses_123").expect("id");
        std::fs::write(home.join("sessions"), "not a directory").expect("fixture");
        let scope = EventScope::open(&home, &id);
        std::fs::remove_file(home.join("sessions")).expect("remove");
        let dir = home.join("sessions/cwd/ses_123");
        std::fs::create_dir_all(&dir).expect("session dir");
        std::fs::write(dir.join("events.jsonl"), CANCELLED).expect("events");
        assert!(!scope.turns(&home).ran());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn session_updates_are_found_under_any_cwd_dir_and_ids_are_validated() {
        let home = scratch();
        let dir = home.join("sessions/%2Fother%2Fcwd/ses_123");
        std::fs::create_dir_all(&dir).expect("session dir");
        std::fs::write(dir.join("updates.jsonl"), "updates").expect("updates");
        assert_eq!(
            session_updates(&home, "ses_123").as_deref(),
            Some("updates")
        );
        assert_eq!(session_updates(&home, "../etc"), None);
        assert_eq!(session_updates(&home, "missing"), None);
        let _ = std::fs::remove_dir_all(&home);
    }
}
