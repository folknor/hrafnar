//! Which tool calls maki's permission gate refused, read from its stream.
//!
//! maki reports a refusal nowhere but in the text it hands the model, and
//! that text also carries whatever the tools printed: a saved refusal in a
//! log, a batch section quoted from a transcript. So a refusal counts only
//! where the text cannot be a tool's own output, and the figure is a lower
//! bound: every rule here may miss a refusal, and none may invent one. What
//! is missed is stated in `docs/denials.md`.
//!
//! The evidence, beyond the wording, is the call the result answers. maki
//! runs the calls of one response together and prints all their results in
//! one `user` event before that agent's next response, so the calls of an
//! agent's last `assistant` event are the ones its next `user` event answers.
//!
//! The shapes were captured with `scripts/maki-probe-denial.py`
//! (`reference/maki.md`, "Permissions").
use std::collections::BTreeMap;

use serde_json::Value;

/// How maki words a refusal (`PermissionError` in maki-agent's
/// `permissions.rs`): the tool in backticks, the scope in parentheses, a
/// colon, the reason, and one of two endings: this guidance, or the words of
/// the operator's plugin that answered in the user's place.
const REFUSED: &str = "Permission denied for `";
const GUIDANCE: &str = "Do not retry. Try a different approach or ask the user for guidance.";
const PLUGIN_REFUSED: &str = "): denied by a plugin answering the prompt. Plugin `";
const PLUGIN_GUIDANCE: &str = "` denied it: ";

const BATCH: &str = "batch";
const CODE_EXECUTION: &str = "code_execution";
/// What maki's `batch` and its scripts' `gather` put before a failed call.
const FAILED: &str = "[ERROR] ";
/// What follows a result when its calls found instruction files.
const INSTRUCTIONS: &str = "\n\n---\nInstructions from: ";
const TRACEBACK: &str = "runtime error: Traceback (most recent call last):\n";
/// maki's note after the error of a script that used `asyncio.gather`.
const GATHER_HINT: &str =
    "\n\nHint: `gather(...)` keeps the other results, returning `[ERROR] ...` for the failed call.";

/// One call the model made.
#[derive(Clone, Debug)]
struct Call {
    id: String,
    tool: String,
    /// For `batch`, the tools of its children in order, when every entry
    /// names one.
    children: Option<Vec<String>>,
}

/// The calls each agent of the run is waiting on, by the `tool_use_id` of
/// the call that started the agent; `None` is the main agent.
#[derive(Clone, Debug, Default)]
pub(super) struct MakiDenials {
    pending: BTreeMap<Option<String>, Vec<Call>>,
}

impl MakiDenials {
    /// The refused calls this stream line reports, each described by its
    /// tool and what it was refused for. Two refusals of one command are two
    /// refused calls.
    pub(super) fn refused_in(&mut self, line: &[u8]) -> Vec<String> {
        // Cheap rejection first: every line of the run passes through here.
        let holds = |marker: &[u8]| line.windows(marker.len()).any(|w| w == marker);
        if !holds(br#""tool_use""#) && !holds(br#""tool_result""#) {
            return Vec::new();
        }
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            return Vec::new();
        };
        let agent = text_at(&event, "parent_tool_use_id").map(str::to_owned);
        let blocks = event
            .pointer("/message/content")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        match text_at(&event, "type") {
            Some("assistant") => {
                let calls = blocks.iter().filter_map(call).collect();
                self.pending.insert(agent, calls);
                Vec::new()
            }
            Some("user") => {
                let calls = self.pending.remove(&agent).unwrap_or_default();
                blocks
                    .iter()
                    .flat_map(|block| refused_by(&calls, block))
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

fn text_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn call(block: &Value) -> Option<Call> {
    if text_at(block, "type") != Some("tool_use") {
        return None;
    }
    let tool = text_at(block, "name")?.to_owned();
    let children = block
        .pointer("/input/tool_calls")
        .and_then(Value::as_array)
        .filter(|_| tool == BATCH)
        .and_then(|entries| entries.iter().map(child_tool).collect());
    Some(Call {
        id: text_at(block, "id").unwrap_or_default().to_owned(),
        tool,
        children,
    })
}

/// The tool a batch entry names, as maki prints it: without the
/// `functions.` some models put before a tool's name.
fn child_tool(entry: &Value) -> Option<String> {
    let tool = text_at(entry, "tool")?;
    Some(tool.strip_prefix("functions.").unwrap_or(tool).to_owned())
}

/// The refusals in one `tool_result` block.
///
/// The id is the provider's: maki writes an empty one when the provider sent
/// none, so several calls of a response can share it. A refusal names its
/// tool, so it may stand for any of them; a batch or a script has to be the
/// only one, since its text is read by what that call asked for.
fn refused_by(calls: &[Call], block: &Value) -> Vec<String> {
    if text_at(block, "type") != Some("tool_result") {
        return Vec::new();
    }
    let id = text_at(block, "tool_use_id").unwrap_or_default();
    let Some(text) = text_at(block, "content") else {
        return Vec::new();
    };
    let calls: Vec<&Call> = calls.iter().filter(|c| c.id == id).collect();
    let is_error = block.get("is_error").and_then(Value::as_bool) == Some(true);
    if is_error && let Some(refused) = calls.iter().find_map(|c| refusal_of(&c.tool, text)) {
        return vec![refused];
    }
    match calls.as_slice() {
        // Not an error unless the batch was cancelled, whatever its children
        // came to.
        [
            Call {
                children: Some(children),
                ..
            },
        ] => refused_in_batch(children, text),
        [call] if is_error && call.tool == CODE_EXECUTION => {
            refused_in_script(text).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// Describes `text` when the whole of it is maki's refusal of `tool`.
///
/// The ending is what tells a refusal from a tool that failed after printing
/// one: maki's `bash` always adds a line of its own after the output it
/// hands back (`Exit code: 1`, a cut or log notice), and its other built-in
/// tools put their own words first. So a plugin's own guidance, which can
/// end in anything, has to be one line. An MCP or plugin tool that passes on
/// a refusal naming itself is counted, as documented.
fn refusal_of(tool: &str, text: &str) -> Option<String> {
    let (named, rest) = text.strip_prefix(REFUSED)?.split_once('`')?;
    if !is_named(tool, named) {
        return None;
    }
    let rest = rest.strip_prefix(" (")?;
    let by_plugin = rest.rsplit_once(PLUGIN_REFUSED);
    let explained = || {
        let (_, guidance) = by_plugin?.1.split_once(PLUGIN_GUIDANCE)?;
        (!guidance.contains('\n')).then_some(())
    };
    if !rest.ends_with(GUIDANCE) && explained().is_none() {
        return None;
    }
    // The scope is the model's text and often holds the separator itself
    // (`def f(): ...`); maki's reasons rarely do, so the last one ends it.
    let (scope, _) = by_plugin.or_else(|| rest.rsplit_once("): "))?;
    let scope = scope.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(format!("{named} ({scope})"))
}

/// Whether the gate's name for a tool is the one it was called by. An MCP
/// tool is `server.tool` to the gate, `server__tool` to the model, and in a
/// script the same with every character Python rejects as an underscore.
fn is_named(tool: &str, named: &str) -> bool {
    let wire = named.replacen('.', "__", 1);
    let script = || wire.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    tool == named || tool == wire || tool == script()
}

/// The refused children of a batch.
///
/// The text is, per child in call order, `## <tool>`, the output with
/// `FAILED` before it if the call failed, and a blank line; then a summary
/// counting the failures, and perhaps instruction files. Output is raw, so
/// it can hold anything those lines can. It is read only when one reading is
/// possible: one line can be the summary, exactly as many lines as there are
/// children can be headers, and the failures it shows are as many as the
/// summary counts (an output can start with `FAILED` too).
fn refused_in_batch(children: &[String], text: &str) -> Vec<String> {
    let mut summaries = block_starts(text)
        .filter_map(|at| Some((at, failures_in_summary(&text[at..], children.len())?)));
    let (Some((end, failures)), None) = (summaries.next(), summaries.next()) else {
        return Vec::new();
    };
    let text = &text[..end];
    let headers: Vec<(usize, &str)> = block_starts(text)
        .filter_map(|at| {
            let (tool, _) = text[at..].strip_prefix("## ")?.split_once('\n')?;
            children.iter().any(|c| c == tool).then_some((at, tool))
        })
        .collect();
    let in_order = headers.iter().map(|(_, tool)| *tool).eq(children);
    if !in_order || headers.first().is_none_or(|(at, _)| *at != 0) {
        return Vec::new();
    }
    let ends = headers.iter().skip(1).map(|(at, _)| *at).chain([end]);
    let failed: Vec<(&str, &str)> = headers
        .iter()
        .zip(ends)
        .filter_map(|(&(at, tool), end)| {
            let (_, output) = text[at..end].split_once('\n')?;
            let error = output.strip_prefix(FAILED)?;
            Some((tool, error.strip_suffix("\n\n")?))
        })
        .collect();
    if failed.len() != failures {
        return Vec::new();
    }
    failed
        .into_iter()
        .filter_map(|(tool, error)| {
            refusal_of(tool, error).or_else(|| {
                (tool == CODE_EXECUTION)
                    .then(|| refused_in_script(error))
                    .flatten()
            })
        })
        .collect()
}

/// Where a line starts that is the first of the text or follows a blank one.
fn block_starts(text: &str) -> impl Iterator<Item = usize> {
    let after_blank = text
        .match_indices('\n')
        .map(|(at, _)| at + 1)
        .filter(|at| text[..*at].ends_with("\n\n"));
    std::iter::once(0).chain(after_blank)
}

/// The failures the summary of a batch of `total` counts, when `rest` starts
/// with one and nothing but instruction files follows it.
fn failures_in_summary(rest: &str, total: usize) -> Option<usize> {
    let (line, after) = rest.split_at(rest.find('\n').unwrap_or(rest.len()));
    if !after.is_empty() && !after.starts_with(INSTRUCTIONS) {
        return None;
    }
    if line == format!("All {total} tools executed successfully.") {
        return Some(0);
    }
    let (passed, failed) = line
        .strip_prefix("Executed ")?
        .strip_suffix(" failed.")?
        .split_once(&format!("/{total} successfully. "))?;
    let (passed, failed) = (passed.parse::<usize>().ok()?, failed.parse().ok()?);
    (passed.checked_add(failed) == Some(total)).then_some(failed)
}

/// The refusal that ended a `code_execution` script.
///
/// A refused call raises in the script, so one nothing caught is the error
/// the script ended on. The traceback underlines the expression that failed
/// when that was a call, and nothing under a `raise`, so the underline right
/// above the error is what tells a refusal from a script raising saved text.
/// The calls beside it, and those the script caught, left no sure trace.
fn refused_in_script(text: &str) -> Option<String> {
    let frames = text.strip_prefix(TRACEBACK)?;
    let frames = frames.strip_suffix(GATHER_HINT).unwrap_or(frames);
    let mut above = "";
    let mut at = 0;
    for line in frames.split_inclusive('\n') {
        if !line.starts_with(' ') {
            let (tool, error) = frames[at..]
                .strip_prefix("RuntimeError: ")?
                .split_once(": ")?;
            let underline = above.trim();
            let from_a_call = !underline.is_empty() && underline.chars().all(|c| c == '~');
            return from_a_call.then(|| refusal_of(tool, error)).flatten();
        }
        above = line;
        at += line.len();
    }
    None
}

#[cfg(test)]
#[path = "maki_denials_tests.rs"]
mod tests;
