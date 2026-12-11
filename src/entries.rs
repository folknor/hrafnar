//! Decoding a harness session file into ordered logical entries.
//!
//! Owns the translation of a codex rollout or a claude session file (both
//! JSONL) into one flat, harness-neutral list of `Entry` values, so nothing
//! downstream of `hrafnar transcript` ever parses a harness format itself.
//!
//! Rules that hold for both formats:
//!
//! - Entries come out in physical order and every entry carries the byte
//!   range (`offset`..`end`) of the record it came from. One record may yield
//!   several entries (a claude message with several content blocks); they
//!   share that range.
//! - A last line with no trailing newline is still being written, so it is
//!   not decoded at all. A complete line that is not a JSON object counts in
//!   `malformed`.
//! - A record shape the decoder knows to be a duplicate or bookkeeping is
//!   ignored silently. A shape it does not recognise is counted in `skipped`
//!   under a short shape name, never dropped silently: a format the decoder
//!   has fallen behind on must read as partial coverage, not as an empty
//!   success.
//!
//! Codex. The canonical conversation is the `response_item` records; the
//! `event_msg` records are copies of them for the UI or bookkeeping, and are
//! never entries. Developer-role (and system-role) messages are `Context`.
//! A user-role message is ambiguous: codex records both what the operator
//! typed and what it injects itself (instruction files, environment blocks)
//! as user-role messages. The only reliable signal is the UI mirror codex
//! writes for real user input: an `event_msg` `item_completed` whose item is
//! a `UserMessage` (current rollouts), or a legacy `event_msg`
//! `user_message`. So the rollout is cut into segments at each
//! `task_started` (records before the first one form their own segment) and
//! within a segment each user-role message is matched one-to-one, by equal
//! text, to a mirror. Matched is `User`; unmatched in a segment that has
//! mirrors is `Context`; in a segment with no mirror at all it is
//! `Unconfirmed`, because nothing says either way. Matching is one-to-one
//! so an injected message whose text happens to equal the real one in the
//! same segment cannot also claim it. When a segment holds both mirror
//! kinds only the `item_completed` ones are used, since codex writes one
//! kind or the other per history mode and counting both would let one
//! typed message confirm two records. Text patterns (AGENTS.md, environment
//! tags) are never used: they are codex's private wording and change.
//!
//! Claude. The session file is decoded at content-block level: a user
//! record's string content or `text` blocks are `User`, its `tool_result`
//! blocks `ToolResult`; an assistant record's `text`, `thinking` and
//! `tool_use` blocks are `Assistant`, `Reasoning` and `ToolCall`. Claude
//! writes one API message across several records sharing `message.id`; each
//! record's blocks are emitted where they appear and never merged, so the
//! byte ranges stay true. A user record flagged `isMeta` (text claude code
//! injects, not typed) or `isCompactSummary`, and a `system` record of
//! subtype `compact_boundary`, are `Context`. Every other record type
//! (attachments, snapshots, titles, cost and mode state, ...) is bookkeeping
//! when it carries no `message`; claude code adds such types freely, so
//! listing them would only turn each new one into noise. A record of an
//! unknown type that does carry a `message` is counted as skipped, as is an
//! unknown content block.

use std::collections::BTreeMap;

use serde_json::Value;

/// Which harness wrote the session file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Codex,
    Claude,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    User,
    Context,
    Unconfirmed,
    Assistant,
    Reasoning,
    ToolCall,
    ToolResult,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Entry {
    /// Ordinal over the decoded view, 0-based, in physical order.
    pub n: usize,
    pub kind: Kind,
    /// Byte offset of the JSONL record the entry came from.
    pub offset: u64,
    /// Byte offset just past that record's newline.
    pub end: u64,
    pub timestamp: Option<String>,
    /// User, context, assistant or reasoning text as recorded.
    pub text: Option<String>,
    /// Tool name, for a tool call.
    pub name: Option<String>,
    /// Pairs a tool call with its result.
    pub call_id: Option<String>,
    /// Tool call arguments as recorded; a string holding JSON is parsed.
    pub arguments: Option<Value>,
    /// Tool result content as recorded.
    pub content: Option<Value>,
    /// Codex assistant phase: `commentary` or `final_answer`.
    pub phase: Option<String>,
    /// Claude `isSidechain`.
    pub sidechain: bool,
    pub agent_id: Option<String>,
}

#[derive(Debug, Default)]
pub struct Decoded {
    pub entries: Vec<Entry>,
    /// Record shapes not recognised, by short shape name.
    pub skipped: BTreeMap<String, u64>,
    /// Complete lines that are not a JSON object.
    pub malformed: u64,
}

pub fn decode(format: Format, bytes: &[u8]) -> Decoded {
    let mut out = Decoded::default();
    let mut codex = CodexState::default();
    for (start, stop, line) in complete_lines(bytes) {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let record = match serde_json::from_slice::<Value>(line) {
            Ok(record @ Value::Object(_)) => record,
            _ => {
                out.malformed += 1;
                continue;
            }
        };
        let at = Span {
            offset: to_u64(start),
            end: to_u64(stop),
            timestamp: str_field(&record, "timestamp"),
        };
        match format {
            Format::Codex => codex.record(&record, &at, &mut out),
            Format::Claude => claude_record(&record, &at, &mut out),
        }
    }
    if format == Format::Codex {
        codex.classify(&mut out.entries);
    }
    for (n, entry) in out.entries.iter_mut().enumerate() {
        entry.n = n;
    }
    out
}

/// Each newline-terminated line as (start offset, offset past the newline,
/// line bytes without the newline). A trailing partial line is not yielded.
fn complete_lines(bytes: &[u8]) -> impl Iterator<Item = (usize, usize, &[u8])> {
    let mut start = 0;
    std::iter::from_fn(move || {
        let rest = bytes.get(start..)?;
        let len = rest.iter().position(|b| *b == b'\n')?;
        let line = rest.get(..len)?;
        let at = start;
        start += len + 1;
        Some((at, start, line))
    })
}

fn to_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// Where a record sits and when it was written; shared by its entries.
struct Span {
    offset: u64,
    end: u64,
    timestamp: Option<String>,
}

impl Span {
    fn entry(&self, kind: Kind) -> Entry {
        Entry {
            n: 0,
            kind,
            offset: self.offset,
            end: self.end,
            timestamp: self.timestamp.clone(),
            text: None,
            name: None,
            call_id: None,
            arguments: None,
            content: None,
            phase: None,
            sidechain: false,
            agent_id: None,
        }
    }
}

fn str_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn skip(out: &mut Decoded, shape: String) {
    *out.skipped.entry(shape).or_insert(0) += 1;
}

/// Joins the `text` of every part in a content array that has one, in
/// order, with newlines. `None` when no part has text.
fn joined_text(parts: Option<&Value>) -> Option<String> {
    let texts: Vec<&str> = parts
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// Tool arguments as recorded, parsing a string that holds JSON.
fn arguments(value: Option<&Value>) -> Option<Value> {
    match value? {
        Value::String(s) => {
            Some(serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone())))
        }
        other => Some(other.clone()),
    }
}

// ---------------------------------------------------------------- codex

/// Collected while walking a rollout; the user-role classification needs
/// the whole segment, mirrors included, before it can be decided.
#[derive(Default)]
struct CodexState {
    segment: usize,
    /// Index into `entries` of each user-role message, with its segment.
    users: Vec<(usize, usize)>,
    /// Per segment: texts of `item_completed` UserMessage mirrors.
    completed: BTreeMap<usize, Vec<String>>,
    /// Per segment: texts of legacy `user_message` mirrors.
    legacy: BTreeMap<usize, Vec<String>>,
}

impl CodexState {
    fn record(&mut self, record: &Value, at: &Span, out: &mut Decoded) {
        let payload = record.get("payload");
        let Some(top) = record.get("type").and_then(Value::as_str) else {
            skip(out, "untyped".to_owned());
            return;
        };
        match top {
            "response_item" => self.response_item(payload, at, out),
            "event_msg" => self.event_msg(payload, out),
            "compacted" => {
                // The summary that replaced the history before it.
                let text = payload.and_then(|p| str_field(p, "message"));
                if text.as_deref().is_some_and(|t| !t.is_empty()) {
                    let mut entry = at.entry(Kind::Context);
                    entry.text = text;
                    out.entries.push(entry);
                }
            }
            "inter_agent_communication" => {
                let mut entry = at.entry(Kind::Context);
                entry.text = payload.and_then(|p| str_field(p, "content"));
                out.entries.push(entry);
            }
            "session_meta"
            | "turn_context"
            | "token_count"
            | "token_usage_record"
            | "world_state"
            | "retained_context"
            | "security_risk_score"
            | "dynamic_tools_updated"
            | "inter_agent_communication_metadata"
            | "realtime_item" => {}
            other => skip(out, other.to_owned()),
        }
    }

    fn event_msg(&mut self, payload: Option<&Value>, out: &mut Decoded) {
        let Some(payload) = payload else { return };
        match payload.get("type").and_then(Value::as_str) {
            Some("task_started" | "turn_started") => self.segment += 1,
            Some("item_completed") => {
                let item = payload.get("item");
                match item.and_then(|i| i.get("type")).and_then(Value::as_str) {
                    Some("UserMessage") => {
                        let text =
                            joined_text(item.and_then(|i| i.get("content"))).unwrap_or_default();
                        self.completed.entry(self.segment).or_default().push(text);
                    }
                    // codex's `TurnItem` variants: the UI's projection of
                    // conversation items the `response_item` records hold.
                    // One it adds later may carry something no response item
                    // does, so it is counted, never dropped.
                    Some(
                        "FunctionCallOutput"
                        | "HookPrompt"
                        | "AgentMessage"
                        | "Plan"
                        | "Reasoning"
                        | "CommandExecution"
                        | "DynamicToolCall"
                        | "CollabAgentToolCall"
                        | "SubAgentActivity"
                        | "WebSearch"
                        | "ImageView"
                        | "Extension"
                        | "ImageGeneration"
                        | "EnteredReviewMode"
                        | "ExitedReviewMode"
                        | "FileChange"
                        | "McpToolCall"
                        | "ContextCompaction",
                    ) => {}
                    other => skip(
                        out,
                        format!("event_msg/item_completed/{}", other.unwrap_or("untyped")),
                    ),
                }
            }
            Some("user_message") => {
                let text = str_field(payload, "message").unwrap_or_default();
                self.legacy.entry(self.segment).or_default().push(text);
            }
            _ => {}
        }
    }

    fn response_item(&mut self, payload: Option<&Value>, at: &Span, out: &mut Decoded) {
        let Some(payload) = payload else {
            skip(out, "response_item/untyped".to_owned());
            return;
        };
        let Some(ty) = payload.get("type").and_then(Value::as_str) else {
            skip(out, "response_item/untyped".to_owned());
            return;
        };
        let field = |k: &str| payload.get(k);
        match ty {
            "message" => {
                let role = field("role").and_then(Value::as_str).unwrap_or("");
                let kind = match role {
                    "user" => Kind::Unconfirmed,
                    "assistant" => Kind::Assistant,
                    "developer" | "system" => Kind::Context,
                    other => {
                        skip(out, format!("response_item/message/{other}"));
                        return;
                    }
                };
                let mut entry = at.entry(kind);
                entry.text = joined_text(field("content"));
                if kind == Kind::Assistant {
                    entry.phase = str_field(payload, "phase");
                }
                if role == "user" {
                    self.users.push((out.entries.len(), self.segment));
                }
                out.entries.push(entry);
            }
            "agent_message" => {
                // A message between agents, delivered into this history.
                let mut entry = at.entry(Kind::Context);
                entry.text = joined_text(field("content"));
                out.entries.push(entry);
            }
            "reasoning" => {
                let mut entry = at.entry(Kind::Reasoning);
                entry.text =
                    joined_text(field("summary")).or_else(|| joined_text(field("content")));
                out.entries.push(entry);
            }
            "function_call" | "custom_tool_call" => {
                let mut entry = at.entry(Kind::ToolCall);
                entry.name = str_field(payload, "name");
                entry.call_id = str_field(payload, "call_id");
                entry.arguments = arguments(field("arguments").or_else(|| field("input")));
                out.entries.push(entry);
            }
            "tool_search_output" => {
                let mut entry = at.entry(Kind::ToolResult);
                entry.call_id = str_field(payload, "call_id");
                entry.content = field("tools").cloned();
                out.entries.push(entry);
            }
            "compaction"
            | "compaction_summary"
            | "compaction_trigger"
            | "context_compaction"
            | "configuration_update"
            | "additional_tools" => {}
            other if other.ends_with("_call_output") => {
                let mut entry = at.entry(Kind::ToolResult);
                entry.call_id = str_field(payload, "call_id");
                entry.content = field("output").cloned();
                out.entries.push(entry);
            }
            other if other.ends_with("_call") => {
                // local_shell_call, tool_search_call, web_search_call,
                // image_generation_call and any later hosted tool: the tool
                // is named by the record type, the id is `call_id` where the
                // shape has one, else the item `id`.
                let mut entry = at.entry(Kind::ToolCall);
                entry.name = Some(other.trim_end_matches("_call").to_owned());
                entry.call_id = str_field(payload, "call_id").or_else(|| str_field(payload, "id"));
                entry.arguments = arguments(
                    field("arguments")
                        .or_else(|| field("action"))
                        .or_else(|| field("input"))
                        .or_else(|| field("revised_prompt")),
                );
                out.entries.push(entry);
            }
            other => skip(out, format!("response_item/{other}")),
        }
    }

    /// Settles each user-role message as User, Context or Unconfirmed
    /// against the mirrors of its segment; see the module comment.
    fn classify(&self, entries: &mut [Entry]) {
        let mut used: BTreeMap<usize, Vec<bool>> = BTreeMap::new();
        for &(index, segment) in &self.users {
            let mirrors = match self.completed.get(&segment) {
                Some(m) if !m.is_empty() => m,
                _ => match self.legacy.get(&segment) {
                    Some(m) if !m.is_empty() => m,
                    _ => continue, // stays Unconfirmed
                },
            };
            let taken = used
                .entry(segment)
                .or_insert_with(|| vec![false; mirrors.len()]);
            let Some(entry) = entries.get_mut(index) else {
                continue;
            };
            let text = entry.text.as_deref().unwrap_or("");
            let hit = mirrors
                .iter()
                .zip(taken.iter_mut())
                .find(|(m, t)| !**t && m.as_str() == text);
            entry.kind = match hit {
                Some((_, t)) => {
                    *t = true;
                    Kind::User
                }
                None => Kind::Context,
            };
        }
    }
}

// --------------------------------------------------------------- claude

fn claude_record(record: &Value, at: &Span, out: &mut Decoded) {
    let ty = record.get("type").and_then(Value::as_str).unwrap_or("");
    let sidechain = record
        .get("isSidechain")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let agent_id = str_field(record, "agentId");
    let base = |kind: Kind| {
        let mut entry = at.entry(kind);
        entry.sidechain = sidechain;
        entry.agent_id.clone_from(&agent_id);
        entry
    };
    let flag = |k: &str| record.get(k).and_then(Value::as_bool).unwrap_or(false);
    match ty {
        "user" | "assistant" => {
            let Some(content) = record.get("message").and_then(|m| m.get("content")) else {
                skip(out, format!("{ty}/no_content"));
                return;
            };
            let text_kind = if ty == "assistant" {
                Kind::Assistant
            } else if flag("isMeta") || flag("isCompactSummary") {
                Kind::Context
            } else {
                Kind::User
            };
            let blocks = match content {
                Value::String(s) => {
                    let mut entry = base(text_kind);
                    entry.text = Some(s.clone());
                    out.entries.push(entry);
                    return;
                }
                Value::Array(blocks) => blocks,
                _ => {
                    skip(out, format!("{ty}/content"));
                    return;
                }
            };
            for block in blocks {
                let bt = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("untyped");
                let entry = match (ty, bt) {
                    (_, "text") => {
                        let mut e = base(text_kind);
                        e.text = str_field(block, "text");
                        e
                    }
                    ("user", "tool_result") => {
                        let mut e = base(Kind::ToolResult);
                        e.call_id = str_field(block, "tool_use_id");
                        e.content = block.get("content").cloned();
                        e
                    }
                    ("assistant", "thinking") => {
                        let mut e = base(Kind::Reasoning);
                        e.text = str_field(block, "thinking");
                        e
                    }
                    // Reasoning whose text the API withheld; it still
                    // happened at this position.
                    ("assistant", "redacted_thinking") => base(Kind::Reasoning),
                    ("assistant", "tool_use" | "server_tool_use") => {
                        let mut e = base(Kind::ToolCall);
                        e.name = str_field(block, "name");
                        e.call_id = str_field(block, "id");
                        e.arguments = block.get("input").cloned();
                        e
                    }
                    // Results of server-side tools (web search, web fetch,
                    // code execution) arrive inside the assistant message.
                    ("assistant", other) if other.ends_with("_tool_result") => {
                        let mut e = base(Kind::ToolResult);
                        e.call_id = str_field(block, "tool_use_id");
                        e.content = block.get("content").cloned();
                        e
                    }
                    _ => {
                        skip(out, format!("{ty}/{bt}"));
                        continue;
                    }
                };
                out.entries.push(entry);
            }
        }
        "system" => {
            if record.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
                let mut entry = base(Kind::Context);
                entry.text = str_field(record, "content");
                out.entries.push(entry);
            }
        }
        // A piece of an API request body, keyed by `hash` and referenced from
        // `api-request` records: content a request sent, which the user and
        // assistant records already hold as the conversation.
        "api-request-blob" => {}
        _ if record.get("message").is_some() => {
            let shape = if ty.is_empty() { "untyped" } else { ty };
            skip(out, shape.to_owned());
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn jsonl(lines: &[&str]) -> Vec<u8> {
        let mut out = String::new();
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
        out.into_bytes()
    }

    fn kinds(d: &Decoded) -> Vec<Kind> {
        d.entries.iter().map(|e| e.kind).collect()
    }

    const TASK: &str = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;

    fn codex_user(text: &str) -> String {
        json!({"type":"response_item","timestamp":"t1","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}}).to_string()
    }

    fn mirror(text: &str) -> String {
        json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","id":"u","content":[{"type":"text","text":text}]}}}).to_string()
    }

    #[test]
    fn codex_mirror_matching_is_one_to_one_per_segment() {
        let bytes = jsonl(&[
            TASK,
            &codex_user("hello"),
            &codex_user("hello"),
            &mirror("hello"),
            TASK,
            &codex_user("hello"),
            &codex_user("injected"),
            &mirror("hello"),
        ]);
        let d = decode(Format::Codex, &bytes);
        assert_eq!(
            kinds(&d),
            vec![Kind::User, Kind::Context, Kind::User, Kind::Context]
        );
        assert_eq!(
            d.entries.iter().map(|e| e.n).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert_eq!(d.entries[0].timestamp.as_deref(), Some("t1"));
        assert_eq!(d.entries[3].text.as_deref(), Some("injected"));
    }

    #[test]
    fn codex_legacy_mirror_and_unconfirmed_segments() {
        let bytes = jsonl(&[
            &codex_user("before any turn"),
            TASK,
            &codex_user("typed"),
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"typed"}}"#,
            TASK,
            &codex_user("no mirror here"),
        ]);
        let d = decode(Format::Codex, &bytes);
        assert_eq!(
            kinds(&d),
            vec![Kind::Unconfirmed, Kind::User, Kind::Unconfirmed]
        );
    }

    #[test]
    fn codex_prefers_item_completed_mirrors_over_legacy_in_one_segment() {
        let bytes = jsonl(&[
            TASK,
            &codex_user("x"),
            &codex_user("x"),
            &mirror("x"),
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"x"}}"#,
        ]);
        let d = decode(Format::Codex, &bytes);
        assert_eq!(kinds(&d), vec![Kind::User, Kind::Context]);
    }

    #[test]
    fn codex_developer_assistant_reasoning_and_tools() {
        let bytes = jsonl(&[
            r#"{"type":"session_meta","payload":{"id":"s"}}"#,
            TASK,
            r#"{"type":"turn_context","payload":{}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"rules"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"think"}],"encrypted_content":"x"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"ls\"}","call_id":"c1"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch","call_id":"c2"}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c2","output":"done"}}"#,
            r#"{"type":"response_item","payload":{"type":"web_search_call","id":"ws1","action":{"type":"search","query":"q"}}}"#,
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"copy"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"answer"}]}}"#,
            r#"{"type":"event_msg","payload":{"type":"token_count"}}"#,
        ]);
        let d = decode(Format::Codex, &bytes);
        assert_eq!(
            kinds(&d),
            vec![
                Kind::Context,
                Kind::Reasoning,
                Kind::ToolCall,
                Kind::ToolResult,
                Kind::ToolCall,
                Kind::ToolResult,
                Kind::ToolCall,
                Kind::Assistant
            ]
        );
        assert_eq!(d.entries[1].text.as_deref(), Some("think"));
        assert_eq!(d.entries[2].name.as_deref(), Some("exec_command"));
        assert_eq!(d.entries[2].arguments, Some(json!({"cmd":"ls"})));
        assert_eq!(d.entries[2].call_id, d.entries[3].call_id);
        assert_eq!(d.entries[3].content, Some(json!("ok")));
        assert_eq!(d.entries[4].arguments, Some(json!("*** Begin Patch")));
        assert_eq!(d.entries[5].call_id.as_deref(), Some("c2"));
        assert_eq!(d.entries[6].name.as_deref(), Some("web_search"));
        assert_eq!(d.entries[6].call_id.as_deref(), Some("ws1"));
        assert_eq!(d.entries[7].phase.as_deref(), Some("final_answer"));
        assert!(d.skipped.is_empty());
        assert_eq!(d.malformed, 0);
    }

    #[test]
    fn codex_unknown_shapes_are_counted() {
        let bytes = jsonl(&[
            r#"{"type":"response_item","payload":{"type":"hologram","x":1}}"#,
            r#"{"type":"response_item","payload":{"type":"hologram"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"oracle","content":[]}}"#,
            r#"{"type":"future_top","payload":{}}"#,
        ]);
        let d = decode(Format::Codex, &bytes);
        assert!(d.entries.is_empty());
        assert_eq!(d.skipped.get("response_item/hologram"), Some(&2));
        assert_eq!(d.skipped.get("response_item/message/oracle"), Some(&1));
        assert_eq!(d.skipped.get("future_top"), Some(&1));
    }

    #[test]
    fn malformed_and_partial_last_line() {
        let mut bytes = jsonl(&["not json", "[1,2]", "", &codex_user("a")]);
        let first_end = bytes.len();
        bytes.extend_from_slice(codex_user("partial").as_bytes());
        let d = decode(Format::Codex, &bytes);
        assert_eq!(d.malformed, 2);
        assert_eq!(d.entries.len(), 1);
        let e = &d.entries[0];
        assert_eq!(e.end, to_u64(first_end));
        assert_eq!(e.offset, to_u64(first_end - codex_user("a").len() - 1));
    }

    #[test]
    fn claude_user_string_and_blocks() {
        let bytes = jsonl(&[
            r#"{"type":"file-history-snapshot","snapshot":{}}"#,
            r#"{"type":"user","timestamp":"t0","isSidechain":false,"message":{"role":"user","content":"hi"}}"#,
            r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}}"#,
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"injected"}}"#,
            r#"{"type":"attachment","attachment":{"type":"date"}}"#,
        ]);
        let d = decode(Format::Claude, &bytes);
        assert_eq!(
            kinds(&d),
            vec![Kind::User, Kind::User, Kind::User, Kind::Context]
        );
        assert_eq!(d.entries[0].timestamp.as_deref(), Some("t0"));
        assert_eq!(d.entries[1].offset, d.entries[2].offset);
        assert_eq!(d.entries[1].end, d.entries[2].end);
        assert_eq!(d.entries[2].text.as_deref(), Some("b"));
        assert!(d.skipped.is_empty());
    }

    #[test]
    fn claude_assistant_blocks_tool_result_and_sidechain() {
        let bytes = jsonl(&[
            r#"{"type":"assistant","isSidechain":true,"agentId":"ag1","message":{"id":"m1","role":"assistant","content":[{"type":"thinking","thinking":"hmm","signature":"s"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"agentId":"ag1","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"ok"},{"type":"tool_use","id":"tu1","name":"Read","input":{"file_path":"/x"}}]}}"#,
            r#"{"type":"user","isSidechain":true,"agentId":"ag1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":[{"type":"text","text":"data"}]}]},"toolUseResult":{}}"#,
        ]);
        let d = decode(Format::Claude, &bytes);
        assert_eq!(
            kinds(&d),
            vec![
                Kind::Reasoning,
                Kind::Assistant,
                Kind::ToolCall,
                Kind::ToolResult
            ]
        );
        assert!(
            d.entries
                .iter()
                .all(|e| e.sidechain && e.agent_id.as_deref() == Some("ag1"))
        );
        assert_eq!(d.entries[0].text.as_deref(), Some("hmm"));
        assert_eq!(d.entries[2].name.as_deref(), Some("Read"));
        assert_eq!(d.entries[2].arguments, Some(json!({"file_path":"/x"})));
        assert_eq!(d.entries[3].call_id.as_deref(), Some("tu1"));
        assert_eq!(
            d.entries[3].content,
            Some(json!([{"type":"text","text":"data"}]))
        );
    }

    #[test]
    fn claude_compaction_is_context_and_unknowns_are_counted() {
        let bytes = jsonl(&[
            r#"{"type":"system","subtype":"compact_boundary","content":"Conversation compacted"}"#,
            r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"summary of before"}}"#,
            r#"{"type":"system","subtype":"turn_duration"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"hologram"}]}}"#,
            r#"{"type":"oracle","message":{"content":"?"}}"#,
        ]);
        let d = decode(Format::Claude, &bytes);
        assert_eq!(kinds(&d), vec![Kind::Context, Kind::Context]);
        assert_eq!(d.entries[1].text.as_deref(), Some("summary of before"));
        assert_eq!(d.skipped.get("assistant/hologram"), Some(&1));
        assert_eq!(d.skipped.get("oracle"), Some(&1));
    }

    #[test]
    fn serializes_kind_snake_case() {
        let v = serde_json::to_value(Kind::ToolResult).ok();
        assert_eq!(v, Some(json!("tool_result")));
    }
}
