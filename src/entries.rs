//! Decoding a harness session file into ordered logical entries.
//!
//! Owns the translation of a codex rollout, a claude session file or an agy
//! transcript (all JSONL) into one flat, harness-neutral list of `Entry`
//! values, so nothing downstream of `hrafnar transcript` ever parses a
//! harness format itself.
//!
//! Rules that hold for every format:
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
//!
//! Agy. One record is one step, numbered by `step_index`. A `USER_INPUT` of
//! source `USER_EXPLICIT` is `User`, of any other source `Unconfirmed`; its
//! text keeps the tags agy wraps the input in, since telling them from typed
//! text would go by its look. A `SYSTEM_MESSAGE` is `Context`. A
//! `PLANNER_RESPONSE` yields its `thinking`, its `content` and one
//! `ToolCall` per call. A `GENERIC` record is a `ToolResult`. A step that
//! did not end `DONE` (canceled, failed) carries its `status` on every entry
//! it yields, and a response that would yield none still yields an empty
//! `Assistant` entry, so the cut shows.
//!
//! agy records no call ids. Wherever it was checked, each result stood in
//! the order of its response's calls (`reference/agy.md`, "Transcript"), so
//! calls and results are paired by position, but only for a whole batch: the
//! lines straight after a response with n calls are n results numbered
//! without a hole, and neither a further result nor an unreadable line
//! follows. Anything else (a step the transcript lacks, a cut batch) stays
//! unpaired, because one missing step would shift every later pair. The pairing is an inference, so it says so on both ends
//! (`Entry::call_id_inferred`).

use std::collections::BTreeMap;

use serde_json::Value;

/// Which harness wrote the session file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Codex,
    Claude,
    Agy,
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

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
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
    /// The harness recorded no call id: `call_id` was inferred from where the
    /// call and the result stand, and can be wrong.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub call_id_inferred: bool,
    /// Tool call arguments as recorded; a string holding JSON is parsed.
    pub arguments: Option<Value>,
    /// Tool result content as recorded.
    pub content: Option<Value>,
    /// Agy: how the step ended, as recorded, when not `DONE`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Agy: the error the step recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Agy: the exit code a tool result recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// Agy: references to the media a tool result returned, as recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<Value>,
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
    let mut agy = AgyState::default();
    for (start, stop, line) in complete_lines(bytes) {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let record = match serde_json::from_slice::<Value>(line) {
            Ok(record @ Value::Object(_)) => record,
            _ => {
                out.malformed += 1;
                agy.unreadable();
                continue;
            }
        };
        let at = Span {
            offset: to_u64(start),
            end: to_u64(stop),
            timestamp: str_field(
                &record,
                match format {
                    Format::Codex | Format::Claude => "timestamp",
                    Format::Agy => "created_at",
                },
            ),
        };
        match format {
            Format::Codex => codex.record(&record, &at, &mut out),
            Format::Claude => claude_record(&record, &at, &mut out),
            Format::Agy => agy.record(&record, &at, &mut out),
        }
    }
    match format {
        Format::Codex => codex.classify(&mut out.entries),
        Format::Agy => agy.pair(&mut out.entries),
        Format::Claude => {}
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
            call_id_inferred: false,
            arguments: None,
            content: None,
            status: None,
            error: None,
            exit_code: None,
            media: None,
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

// ------------------------------------------------------------------ agy

/// Every record in order, for pairing calls with results once the whole view
/// has been read.
#[derive(Default)]
struct AgyState {
    steps: Vec<AgyStep>,
}

#[derive(Default)]
struct AgyStep {
    index: Option<u64>,
    /// A line that could not be read: it may have been a result.
    unreadable: bool,
    /// Indices into `entries` of the calls a response made.
    calls: Vec<usize>,
    /// Index into `entries` of a tool result.
    result: Option<usize>,
}

impl AgyState {
    fn unreadable(&mut self) {
        self.steps.push(AgyStep {
            unreadable: true,
            ..AgyStep::default()
        });
    }

    fn record(&mut self, record: &Value, at: &Span, out: &mut Decoded) {
        let mut step = AgyStep {
            index: record.get("step_index").and_then(Value::as_u64),
            ..AgyStep::default()
        };
        let status = str_field(record, "status").filter(|s| s != "DONE");
        let error = match record.get("error") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(other.to_string()),
        };
        let base = |kind: Kind| {
            let mut entry = at.entry(kind);
            entry.status.clone_from(&status);
            entry.error.clone_from(&error);
            entry
        };
        let said = |key: &str| str_field(record, key).filter(|text| !text.is_empty());
        match record.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") => {
                let typed = record.get("source").and_then(Value::as_str) == Some("USER_EXPLICIT");
                let mut entry = base(if typed { Kind::User } else { Kind::Unconfirmed });
                entry.text = str_field(record, "content");
                out.entries.push(entry);
            }
            Some("SYSTEM_MESSAGE") => {
                let mut entry = base(Kind::Context);
                entry.text = str_field(record, "content");
                out.entries.push(entry);
            }
            Some("PLANNER_RESPONSE") => {
                let before = out.entries.len();
                for (key, kind) in [("thinking", Kind::Reasoning), ("content", Kind::Assistant)] {
                    if let Some(text) = said(key) {
                        let mut entry = base(kind);
                        entry.text = Some(text);
                        out.entries.push(entry);
                    }
                }
                let calls = record.get("tool_calls").and_then(Value::as_array);
                for call in calls.into_iter().flatten() {
                    let mut entry = base(Kind::ToolCall);
                    entry.name = str_field(call, "name");
                    entry.arguments = arguments(call.get("args"));
                    step.calls.push(out.entries.len());
                    out.entries.push(entry);
                }
                if out.entries.len() == before {
                    if status.is_some() || error.is_some() {
                        out.entries.push(base(Kind::Assistant));
                    } else {
                        skip(out, "PLANNER_RESPONSE/empty".to_owned());
                    }
                }
            }
            Some("GENERIC") => {
                let mut entry = base(Kind::ToolResult);
                entry.content = record.get("content").cloned();
                entry.exit_code = record.get("exit_code").and_then(Value::as_i64);
                entry.media = record.get("media").cloned();
                step.result = Some(out.entries.len());
                out.entries.push(entry);
            }
            other => skip(out, other.unwrap_or("untyped").to_owned()),
        }
        self.steps.push(step);
    }

    /// Give each whole batch of calls and results its inferred ids; see the
    /// module comment.
    fn pair(&self, entries: &mut [Entry]) {
        for (at, response) in self.steps.iter().enumerate() {
            let (Some(first), false) = (response.index, response.calls.is_empty()) else {
                continue;
            };
            let after = self.steps.get(at + 1..).unwrap_or_default();
            let batch: Vec<usize> = after
                .iter()
                .zip(1u64..)
                .map_while(|(step, nth)| {
                    let expected = first.checked_add(nth)?;
                    step.result.filter(|_| step.index == Some(expected))
                })
                .take(response.calls.len())
                .collect();
            let more = after
                .get(response.calls.len())
                .is_some_and(|step| step.result.is_some() || step.unreadable);
            if batch.len() != response.calls.len() || more {
                continue;
            }
            for (nth, (call, result)) in response.calls.iter().zip(batch).enumerate() {
                // Named by where the response stands in the file: two agy
                // processes racing on one conversation reuse step numbers.
                let Some(offset) = entries.get(*call).map(|entry| entry.offset) else {
                    continue;
                };
                for end in [*call, result] {
                    if let Some(entry) = entries.get_mut(end) {
                        entry.call_id = Some(format!("call-{offset}-{nth}"));
                        entry.call_id_inferred = true;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agy(index: u64, ty: &str, rest: Value) -> String {
        let mut record =
            json!({"step_index":index,"source":"MODEL","type":ty,"status":"DONE","created_at":"t"});
        if let (Some(record), Value::Object(rest)) = (record.as_object_mut(), rest) {
            record.extend(rest);
        }
        record.to_string()
    }

    fn agy_calls(index: u64, args: &[&str]) -> String {
        let calls: Vec<Value> = args
            .iter()
            .map(|path| json!({"name":"read_file","args":{"Path":path}}))
            .collect();
        agy(index, "PLANNER_RESPONSE", json!({"tool_calls":calls}))
    }

    fn agy_ids(lines: &[String]) -> Vec<Option<String>> {
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        decode(Format::Agy, &jsonl(&lines))
            .entries
            .into_iter()
            .map(|e| {
                assert_eq!(e.call_id.is_some(), e.call_id_inferred);
                e.call_id
            })
            .collect()
    }

    #[test]
    fn agy_steps_decode_and_a_whole_batch_is_paired() {
        let bytes = jsonl(&[
            &agy(
                0,
                "USER_INPUT",
                json!({"source":"USER_EXPLICIT","content":"<USER_REQUEST>hi"}),
            ),
            &agy(
                1,
                "PLANNER_RESPONSE",
                json!({"thinking":"hmm","content":"ok","tool_calls":[
                    {"name":"read_file","args":{"Path":"a","StartLine":3}},
                    {"name":"run_command","args":{"CommandLine":"false"}}]}),
            ),
            &agy(
                2,
                "GENERIC",
                json!({"content":"data","media":[{"uri":"file:///m"}]}),
            ),
            &agy(
                3,
                "GENERIC",
                json!({"status":"ERROR","content":"","error":"denied","exit_code":1}),
            ),
            &agy(
                4,
                "SYSTEM_MESSAGE",
                json!({"source":"SYSTEM","content":"restarted"}),
            ),
            &agy(
                5,
                "PLANNER_RESPONSE",
                json!({"status":"CANCELED","content":"part"}),
            ),
            &agy(6, "PLANNER_RESPONSE", json!({"status":"CANCELED"})),
            &agy(7, "USER_INPUT", json!({"source":"NOVEL","content":"x"})),
            &agy(8, "HOLOGRAM", json!({})),
            &agy(9, "PLANNER_RESPONSE", json!({})),
        ]);
        let d = decode(Format::Agy, &bytes);
        assert_eq!(
            kinds(&d),
            vec![
                Kind::User,
                Kind::Reasoning,
                Kind::Assistant,
                Kind::ToolCall,
                Kind::ToolCall,
                Kind::ToolResult,
                Kind::ToolResult,
                Kind::Context,
                Kind::Assistant,
                Kind::Assistant,
                Kind::Unconfirmed,
            ]
        );
        let e = &d.entries;
        assert_eq!(e[0].timestamp.as_deref(), Some("t"));
        assert_eq!(e[0].text.as_deref(), Some("<USER_REQUEST>hi"));
        assert_eq!(e[3].arguments, Some(json!({"Path":"a","StartLine":3})));
        assert_eq!(e[3].call_id, Some(format!("call-{}-0", e[3].offset)));
        assert_eq!(e[3].call_id, e[5].call_id);
        assert_eq!(e[4].call_id, e[6].call_id);
        assert_ne!(e[5].call_id, e[6].call_id);
        assert!(e[4].call_id_inferred && e[6].call_id_inferred);
        assert_eq!(e[5].media, Some(json!([{"uri":"file:///m"}])));
        assert!(e[5].status.is_none() && e[5].error.is_none());
        assert_eq!(e[6].status.as_deref(), Some("ERROR"));
        assert_eq!(e[6].error.as_deref(), Some("denied"));
        assert_eq!(e[6].exit_code, Some(1));
        assert_eq!(e[8].text.as_deref(), Some("part"));
        assert_eq!(e[8].status.as_deref(), Some("CANCELED"));
        assert!(
            e[9].text.is_none() && e[9].status.is_some(),
            "the cut shows"
        );
        assert_eq!(d.skipped.get("HOLOGRAM"), Some(&1));
        assert_eq!(d.skipped.get("PLANNER_RESPONSE/empty"), Some(&1));
    }

    #[test]
    fn an_agy_batch_that_is_not_whole_is_never_paired() {
        let result = |index| agy(index, "GENERIC", json!({"content":"r"}));
        // The step the transcript lacks would shift both pairs by one.
        let hole = agy_ids(&[agy_calls(20, &["a", "b"]), result(22), result(23)]);
        assert_eq!(hole, vec![None; 4]);
        let short = agy_ids(&[agy_calls(1, &["a", "b"]), result(2)]);
        assert_eq!(short, vec![None; 3]);
        let long = agy_ids(&[agy_calls(1, &["a"]), result(2), result(3)]);
        assert_eq!(long, vec![None; 3]);
        // A hole after a whole batch leaves it, and the next one, intact.
        let later = agy_ids(&[
            agy_calls(1, &["a"]),
            result(2),
            agy_calls(4, &["b"]),
            result(5),
        ]);
        assert!(later.iter().all(Option::is_some));
        assert!(later[0] == later[1] && later[2] == later[3] && later[1] != later[2]);
        // A line that cannot be read may have been a result, between the two
        // or after them.
        let bad = || "not json".to_owned();
        let between = agy_ids(&[agy_calls(1, &["a"]), bad(), result(2)]);
        assert_eq!(between, vec![None; 2]);
        let after = agy_ids(&[agy_calls(1, &["a"]), result(2), bad()]);
        assert_eq!(after, vec![None; 2]);
        // Racing processes reuse step numbers; their pairs stay apart.
        let batch = || [agy_calls(20, &["a"]), result(21)];
        let raced = agy_ids(&[batch(), batch()].concat());
        assert!(raced[0].is_some() && raced[0] == raced[1]);
        assert!(raced[2].is_some() && raced[2] == raced[3] && raced[0] != raced[2]);
        // The last step number there is has no next one.
        let last = agy_ids(&[agy_calls(u64::MAX, &["a"]), result(0)]);
        assert_eq!(last, vec![None; 2]);
    }

    /// Claude and codex pages do not grow keys only agy fills.
    #[test]
    fn agy_only_fields_are_left_out_when_unset() {
        let d = decode(Format::Codex, &jsonl(&[&codex_user("a")]));
        let v = serde_json::to_value(&d.entries[0]).expect("json");
        for key in ["status", "error", "exit_code", "media", "call_id_inferred"] {
            assert!(v.get(key).is_none(), "{key}");
        }
    }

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
