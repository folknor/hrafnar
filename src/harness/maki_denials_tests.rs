use serde_json::{Value, json};

use super::MakiDenials;

/// The refused calls of a stream captured from maki 0.7.4 by
/// `scripts/maki-probe-denial.py`, cut to its tool calls and results.
macro_rules! captured {
    ($scenario:literal) => {
        refused(include_str!(concat!(
            "maki_denials_fixtures/",
            $scenario,
            ".jsonl"
        )))
    };
}

fn refused(stream: &str) -> Vec<String> {
    let mut denials = MakiDenials::default();
    stream
        .lines()
        .flat_map(|line| denials.refused_in(line.as_bytes()))
        .collect()
}

const ASK: &str = "Do not retry. Try a different approach or ask the user for guidance.";

fn refusal(tool: &str, scope: &str) -> String {
    format!("Permission denied for `{tool}` ({scope}): needs an allow rule. {ASK}")
}

fn calls(calls: &[(&str, &str, Value)]) -> String {
    let content: Vec<Value> = calls
        .iter()
        .map(|(id, name, input)| json!({"type":"tool_use","id":id,"name":name,"input":input}))
        .collect();
    json!({"type":"assistant","message":{"content":content}}).to_string()
}

fn results(results: &[(&str, &str, bool)]) -> String {
    let content: Vec<Value> = results
        .iter()
        .map(|(id, text, failed)| match failed {
            true => json!({"type":"tool_result","tool_use_id":id,"content":text,"is_error":true}),
            false => json!({"type":"tool_result","tool_use_id":id,"content":text}),
        })
        .collect();
    json!({"type":"user","message":{"content":content}}).to_string()
}

/// One failed call of `tool`, whose whole error is `text`.
fn failed(tool: &str, text: &str) -> Vec<String> {
    let stream = [
        calls(&[("t", tool, json!({}))]),
        results(&[("t", text, true)]),
    ];
    refused(&stream.join("\n"))
}

/// One batch of `tools` whose result is `text`.
fn batch(tools: &[&str], text: &str) -> Vec<String> {
    let entries: Vec<Value> = tools.iter().map(|t| json!({ "tool": t })).collect();
    let stream = [
        calls(&[("t", "batch", json!({ "tool_calls": entries }))]),
        results(&[("t", text, false)]),
    ];
    refused(&stream.join("\n"))
}

#[test]
fn captured_refusals_are_counted() {
    assert_eq!(
        captured!("direct"),
        ["bash (rm -f x)", "bash (touch x)", "write (/nonexistent/x)"]
    );
    assert_eq!(
        captured!("batch"),
        [
            "bash (rm -f x)",
            "bash (touch x)",
            "bash (touch x)",
            "write (/nonexistent/x)"
        ]
    );
    assert_eq!(captured!("batch_instructions"), ["bash (touch x)"]);
    assert_eq!(captured!("batch_of_code"), ["bash (touch x)"]);
    assert_eq!(captured!("code_raised"), ["bash (touch x)"]);
    assert_eq!(captured!("subagent"), ["bash (touch s)", "bash (touch t)"]);
    // A real model's turn: a direct call, a batch and a script.
    assert_eq!(
        captured!("real"),
        [
            "bash (touch direct.txt)",
            "bash (touch batched.txt)",
            "bash (touch coded.txt)"
        ]
    );
}

#[test]
fn captured_output_that_quotes_a_refusal_is_not_one() {
    // Allowed calls that failed after printing a saved refusal, directly
    // and as a child of a batch.
    assert!(captured!("direct_quoted").is_empty());
    assert!(captured!("batch_quoted_only").is_empty());
    // Four scripts that end on saved or raised-again text, and one whose
    // call was refused in a function of its own.
    assert_eq!(captured!("code_made_up"), ["bash (touch x)"]);
}

/// The documented misses: each of these streams holds a refusal that its
/// text cannot prove, or cannot prove to be more than one.
#[test]
fn captured_refusals_without_proof_are_missed() {
    assert!(captured!("batch_quoted").is_empty());
    assert!(captured!("batch_header_in_command").is_empty());
    assert!(captured!("code_gathered").is_empty());
    assert!(captured!("code_swallowed").is_empty());
    assert_eq!(captured!("code_asyncio"), ["bash (touch x)"]);
}

#[test]
fn a_refusal_names_the_called_tool_and_ends_as_maki_ends_one() {
    assert_eq!(failed("bash", &refusal("bash", "a\n  b")), ["bash (a b)"]);
    assert_eq!(
        failed("bash", &refusal("bash", "python -c 'def f(): g(): 1'")),
        ["bash (python -c 'def f(): g(): 1')"]
    );
    assert!(failed("write", &refusal("bash", "a")).is_empty());
    assert!(failed("bash", "Permission denied for `bash` (a): x.").is_empty());
    // The gate names an MCP tool its own way.
    assert_eq!(
        failed("srv__get-docs", &refusal("srv.get-docs", "{}")),
        ["srv.get-docs ({})"]
    );
    assert!(failed("srv__get", &refusal("other.get", "{}")).is_empty());
    // A plugin's words count on one line; a second can be the tool's own.
    let plugin = "Permission denied for `bash` (rm x): denied by a plugin answering the prompt. \
                  Plugin `trash` denied it: use trash instead";
    assert_eq!(failed("bash", plugin), ["bash (rm x)"]);
    assert!(failed("bash", &format!("{plugin}\nExit code: 1")).is_empty());
    // Not an error, so the tool ran.
    let ran = [
        calls(&[("t", "bash", json!({}))]),
        results(&[("t", &refusal("bash", "a"), false)]),
    ];
    assert!(refused(&ran.join("\n")).is_empty());
}

#[test]
fn a_batch_is_read_only_when_one_reading_is_possible() {
    let denied = refusal("bash", "a");
    let one = format!("## bash\n[ERROR] {denied}\n\n## read\nok\n\n");
    let end = "Executed 1/2 successfully. 1 failed.";
    let tools = ["bash", "read"];
    assert_eq!(batch(&tools, &format!("{one}{end}")), ["bash (a)"]);
    assert_eq!(
        batch(&["functions.bash", "read"], &format!("{one}{end}")),
        ["bash (a)"]
    );
    for text in [
        // No summary, one for another count, one that does not end it, two.
        one.clone(),
        format!("{one}Executed 2/3 successfully. 1 failed."),
        format!("{one}{end}\nmore"),
        format!("{one}{end}\n\n---\nInstructions from: /a\nx\n\n{end}"),
        // A note ahead of the first section.
        format!("[note]\n\n{one}{end}"),
        // An output that starts like a failure beside a real one.
        format!("## bash\n[ERROR] {denied}\n\n## read\n[ERROR] printed\n\n{end}"),
        // Counts that do not add up.
        format!("{one}Executed 2/2 successfully. 1 failed."),
        // A child that failed after printing a saved refusal.
        format!("## bash\n[ERROR] {denied}\nExit code: 1\n\n## read\nok\n\n{end}"),
        // All went well, so the refusal was printed.
        format!("{one}All 2 tools executed successfully."),
    ] {
        assert!(batch(&tools, &text).is_empty(), "{text}");
    }
    assert!(batch(&["read", "bash"], &format!("{one}{end}")).is_empty());
    assert!(batch(&["bash"], &format!("{one}{end}")).is_empty());
    // A cancelled batch is an error with the same sections.
    let cancelled = [
        calls(&[(
            "t",
            "batch",
            json!({"tool_calls": [{"tool": "bash"}, {"tool": "read"}]}),
        )]),
        results(&[(
            "t",
            &format!(
                "## bash\n[ERROR] {denied}\n\n## read\n[ERROR] cancelled\n\n\
                 Executed 0/2 successfully. 2 failed."
            ),
            true,
        )]),
    ];
    assert_eq!(refused(&cancelled.join("\n")), ["bash (a)"]);
}

/// maki writes an empty id when the provider sent none, and some providers
/// number their ids from the start each turn.
#[test]
fn repeated_ids_neither_hide_nor_confuse_refusals() {
    let denied = refusal("bash", "a");
    let turn = [
        calls(&[("", "bash", json!({})), ("", "bash", json!({}))]),
        results(&[("", &denied, true), ("", &denied, true)]),
    ];
    let twice = [turn.join("\n"), turn.join("\n")].join("\n");
    assert_eq!(refused(&twice), ["bash (a)"; 4]);

    // Which of two calls a batch's text answers is unknown.
    let text = format!("## bash\n[ERROR] {denied}\n\nExecuted 0/1 successfully. 1 failed.");
    let input = json!({"tool_calls": [{"tool": "bash"}]});
    let shared = [
        calls(&[("", "batch", input), ("", "read", json!({}))]),
        results(&[("", &text, false), ("", "ok", false)]),
    ];
    assert!(refused(&shared.join("\n")).is_empty());

    // A result no seen call explains.
    assert!(refused(&results(&[("t", &denied, true)])).is_empty());
}

#[test]
fn lines_that_are_not_events_are_passed_over() {
    let mut denials = MakiDenials::default();
    for line in [
        "",
        r#"{"type":"user" "tool_result""#,
        r#"{"type":"user","message":{"content":"tool_result"}}"#,
        r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use"}]}}"#,
        r#"["tool_use"]"#,
    ] {
        assert!(denials.refused_in(line.as_bytes()).is_empty(), "{line}");
    }
}
