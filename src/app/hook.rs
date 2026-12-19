//! Claude Code hooks for caller attribution and finish.
//!
//! `hrafnar hook claude-pretooluse` handles `PreToolUse` on Bash.
//! It records, for each launch the command names by `--launch-id`, which
//! agent made the call (`crate::callers`). It runs before every Bash call of
//! the session, so it prints nothing, decides nothing, and exits 0 whatever
//! happens: an exit of 2 would block the call, and anything on stdout is
//! read by Claude Code as a decision.
//!
//! What counts as naming a launch is decided on the command's literal argv,
//! parsed by hrafnar's own command line parser, so `--launch-id=X`, flag
//! order, `message` and dry runs are judged exactly as the launch itself
//! will judge them. The command text is read by `simple_commands`, a lexer
//! for the shell forms whose argv can be known without running anything;
//! the rest bind nothing, and their launches record no caller.

use std::io::Read;

use crate::cli::{Cli, HookEvent};

/// Bash commands can carry whole prompts in a heredoc; past this the payload
/// is not read, and nothing is recorded.
const MAX_PAYLOAD: u64 = 16 * 1024 * 1024;

/// `run` and `data` come together, from the handler hrafnar registers in a
/// claude worker it started: the observation is that invocation's, and goes
/// to the store it records into. Without them, the process's own store.
pub(super) fn run(event: HookEvent, run: Option<&str>, data: Option<&std::path::Path>) {
    // A worker registration with a bad run id records nothing: dropped to
    // none, it would become a root observation in that store.
    if run.is_some_and(|r| !crate::callers::is_safe_id(r)) {
        return;
    }
    let store = match data {
        Some(base) if base.is_absolute() => crate::data::DataDir::at(base.to_path_buf()),
        Some(_) => return,
        None => crate::data::DataDir::process().clone(),
    };
    match event {
        HookEvent::ClaudePosttoolbatch => {
            if let Some(run) =
                run.and_then(|r| crate::sessions::handoff::RunId::try_from(r.to_owned()).ok())
                && crate::finish::finished(&store, &run)
            {
                crate::out::stdout(r#"{"continue":false}"#);
            }
        }
        HookEvent::ClaudePretooluse => {
            // One byte past the cap, so an oversized payload is seen as such
            // rather than parsed from its truncated prefix.
            let mut text = String::new();
            if std::io::stdin()
                .take(MAX_PAYLOAD + 1)
                .read_to_string(&mut text)
                .is_err()
                || text.len() as u64 > MAX_PAYLOAD
            {
                return;
            }
            // Quiet on failure too: anything it printed would surface on
            // every Bash call, and an unrecorded launch is unknown, which its
            // view says.
            for (launch, mut observation) in observations(&text, crate::harness::now_epoch_secs()) {
                observation.run = run.map(str::to_owned);
                let _ = crate::callers::record(&store, &launch, &observation);
            }
        }
    }
}

/// Every launch id the payload's Bash command names, each with what the
/// hook saw of the call. Nothing when the payload is not a Bash
/// `PreToolUse`, or names its caller in a form that cannot be trusted: an
/// `agent_id` key that is present but not an id must never read as main.
fn observations(payload: &str, now: u64) -> Vec<(String, crate::callers::Observation)> {
    let Some(v) = crate::callers::parse_strict(payload) else {
        return Vec::new();
    };
    if v["hook_event_name"] != "PreToolUse" || v["tool_name"] != "Bash" {
        return Vec::new();
    }
    let (Some(session), Some(call), Some(command)) = (
        v["session_id"].as_str(),
        v["tool_use_id"].as_str(),
        v["tool_input"]["command"].as_str(),
    ) else {
        return Vec::new();
    };
    if !crate::harness::SessionId::is_safe(session) || !crate::callers::is_safe_id(call) {
        return Vec::new();
    }
    let field = |key: &str, ok: fn(&str) -> bool| -> Result<Option<String>, ()> {
        match v.get(key) {
            None => Ok(None),
            Some(serde_json::Value::String(s)) if ok(s) => Ok(Some(s.clone())),
            Some(_) => Err(()),
        }
    };
    let (Ok(agent_id), Ok(agent_type)) = (
        field("agent_id", crate::callers::is_safe_id),
        field("agent_type", crate::callers::is_safe_label),
    ) else {
        return Vec::new();
    };
    launch_ids(command)
        .into_iter()
        .map(|launch| {
            (
                launch,
                crate::callers::Observation {
                    session: session.to_owned(),
                    tool_use_id: call.to_owned(),
                    agent_id: agent_id.clone(),
                    agent_type: agent_type.clone(),
                    run: None,
                    observed_epoch: now,
                },
            )
        })
        .collect()
}

/// The launch ids a Bash command gives to `hrafnar` launches it runs.
fn launch_ids(command: &str) -> Vec<String> {
    // How a NUL reaches Bash depends on how the harness passes the command.
    if command.contains('\0') {
        return Vec::new();
    }
    let Some(commands) = simple_commands(command) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for argv in commands.into_iter().flatten() {
        let Some(program) = argv.first() else {
            continue;
        };
        if program != "hrafnar" && !program.ends_with("/hrafnar") {
            continue;
        }
        let Ok(cli) = Cli::try_parse_checked(&argv) else {
            continue;
        };
        if super::launch_verb(&cli).is_none() {
            continue;
        }
        if let Some(id) = cli.launch_id
            && crate::launches::LaunchId::try_from(id.clone()).is_ok()
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// Words that make a command something other than a plain run of its argv:
/// control flow, which may never run a command it contains.
const RESERVED: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "function", "select", "time", "coproc", "!", "[[", "]]", "{", "}",
];

/// The simple commands of a Bash command line, each as its literal argv
/// with leading assignments and redirections removed. `Some(None)` for a
/// command whose argv expansion could change (a `$`, a glob, a leading `~`);
/// `None` for the whole line when it holds anything that could hide which
/// commands run or where one ends: substitution, a subshell, a group,
/// control flow, an unterminated quote or heredoc.
fn simple_commands(src: &str) -> Option<Vec<Option<Vec<String>>>> {
    let mut lexer = Lexer::default();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' => lexer.finish_word()?,
            '\n' => {
                lexer.end_command(Sep::Newline)?;
                i = lexer.skip_heredocs(&chars, i + 1)?;
                continue;
            }
            '#' if lexer.word.is_none() => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            // `$'...'` takes escapes, so a `\'` inside does not end it, and
            // `$"..."` is translated: neither is the quoting read here.
            '\'' | '"' if lexer.word.as_deref().is_some_and(|w| w.ends_with('$')) => {
                return None;
            }
            '\'' => {
                lexer.quote_starts();
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    lexer.push(chars[i]);
                    i += 1;
                }
                if i == chars.len() {
                    return None;
                }
            }
            '"' => {
                lexer.quote_starts();
                i += 1;
                loop {
                    match chars.get(i) {
                        None => return None,
                        Some('"') => break,
                        // A continuation is removed before Bash looks for
                        // expansions, so what it joins cannot be read here.
                        Some('\\') => match chars.get(i + 1) {
                            Some('\n') => return None,
                            Some(&e @ ('$' | '`' | '"' | '\\')) => {
                                lexer.push(e);
                                i += 1;
                            }
                            _ => lexer.push('\\'),
                        },
                        Some('`') => return None,
                        Some('$') => {
                            // `$(...)` and `${...}` can hold quotes that end
                            // somewhere this scan cannot follow.
                            if matches!(chars.get(i + 1), Some('(' | '{')) {
                                return None;
                            }
                            lexer.poisoned = true;
                            lexer.push('$');
                        }
                        Some(&ch) => lexer.push(ch),
                    }
                    i += 1;
                }
            }
            '\\' => match chars.get(i + 1) {
                None | Some('\n') => return None,
                Some(&e) => {
                    lexer.quote_starts();
                    lexer.push(e);
                    i += 1;
                }
            },
            // Unquoted braces: a group, a brace expansion that splits one word
            // into several, or a `${...}` whose operators are not boundaries.
            '`' | '(' | ')' | '{' | '}' => return None,
            '$' => {
                if matches!(chars.get(i + 1), Some('(' | '{')) {
                    return None;
                }
                lexer.poisoned = true;
                lexer.push('$');
            }
            // An array subscript or `$[...]` arithmetic: separators inside it
            // are not command boundaries.
            '[' => return None,
            '*' | '?' => {
                lexer.poisoned = true;
                lexer.push(c);
            }
            // Expanded at a word's start and after `=` or `:` too.
            '~' => {
                lexer.poisoned = true;
                lexer.push(c);
            }
            '|' => {
                lexer.end_command(Sep::Joins)?;
                if matches!(chars.get(i + 1), Some('|' | '&')) {
                    i += 1;
                }
            }
            ';' => lexer.end_command(Sep::Ends)?,
            '&' => match chars.get(i + 1) {
                Some('&') => {
                    lexer.end_command(Sep::Joins)?;
                    i += 1;
                }
                Some('>') => {
                    lexer.finish_word()?;
                    if lexer.redirect.is_some() {
                        return None;
                    }
                    lexer.redirect = Some(Redirect::Target);
                    i += 1;
                    if chars.get(i + 1) == Some(&'>') {
                        i += 1;
                    }
                }
                _ => lexer.end_command(Sep::Ends)?,
            },
            '<' | '>' => {
                lexer.drop_fd_number();
                lexer.finish_word()?;
                if lexer.redirect.is_some() {
                    return None;
                }
                let next = chars.get(i + 1).copied();
                if next == Some('(') {
                    return None;
                }
                if c == '<' && next == Some('<') {
                    i += 1;
                    if chars.get(i + 1) == Some(&'<') {
                        i += 1;
                        lexer.redirect = Some(Redirect::Target);
                    } else {
                        let strip = chars.get(i + 1) == Some(&'-');
                        if strip {
                            i += 1;
                        }
                        lexer.redirect = Some(Redirect::Heredoc { strip });
                    }
                } else {
                    // `>|` clobbers; `<|` is no operator.
                    if c == '<' && next == Some('|') {
                        return None;
                    }
                    if matches!(next, Some('>' | '&' | '|')) {
                        i += 1;
                    }
                    lexer.redirect = Some(Redirect::Target);
                }
            }
            _ => lexer.push(c),
        }
        i += 1;
    }
    lexer.end_command(Sep::Eof)?;
    if !lexer.heredocs.is_empty() {
        return None;
    }
    Some(lexer.commands)
}

/// What ended a simple command, for the operand rules Bash enforces.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sep {
    /// A newline: may follow nothing, and may stand between a `|`, `&&` or
    /// `||` and its right operand.
    Newline,
    /// `;` or `&`: needs a command before it.
    Ends,
    /// `|`, `&&` or `||`: needs a command on both sides.
    Joins,
    /// The end of the input: nothing may still be owed.
    Eof,
}

#[derive(Clone, Copy)]
enum Redirect {
    /// The next word is a file or descriptor, not an argument.
    Target,
    /// The next word ends a heredoc whose body follows the line.
    Heredoc { strip: bool },
}

/// A heredoc the current line opened, whose body follows the line.
struct Heredoc {
    delimiter: String,
    /// `<<-`: leading tabs are stripped before the delimiter is compared.
    strip: bool,
    /// Any part of the delimiter was quoted: the body is taken literally.
    /// Otherwise a backslash-newline in it joins two lines, so a delimiter
    /// split across them still ends the body only where they meet.
    quoted: bool,
}

#[derive(Default)]
struct Lexer {
    /// The word being read; `None` between words.
    word: Option<String>,
    /// Where in `word` its first quote or escape began: an assignment's name
    /// must come before it.
    quoted_from: Option<usize>,
    words: Vec<String>,
    /// Whether each of `words` held a quote or escape anywhere.
    quoted: Vec<Option<usize>>,
    poisoned: bool,
    redirect: Option<Redirect>,
    heredocs: Vec<Heredoc>,
    commands: Vec<Option<Vec<String>>>,
    /// The current command has a word of any kind, a redirection's included:
    /// it is a command for the operand rules even with no argv.
    nonempty: bool,
    /// A `|`, `&&` or `||` still waits for its right operand.
    owed: bool,
}

impl Lexer {
    fn push(&mut self, c: char) {
        self.word.get_or_insert_with(String::new).push(c);
    }

    fn quote_starts(&mut self) {
        let word = self.word.get_or_insert_with(String::new);
        if self.quoted_from.is_none() {
            self.quoted_from = Some(word.len());
        }
    }

    /// `2>` and the like: a word of digits written right against a
    /// redirection is its descriptor, not an argument, when it fits Bash's
    /// int. A larger number is an argument, as Bash passes it.
    fn drop_fd_number(&mut self) {
        if self.quoted_from.is_none()
            && self.word.as_deref().is_some_and(|w| {
                !w.is_empty() && w.chars().all(|c| c.is_ascii_digit()) && w.parse::<i32>().is_ok()
            })
        {
            self.word = None;
        }
    }

    fn finish_word(&mut self) -> Option<()> {
        let Some(word) = self.word.take() else {
            return Some(());
        };
        let quoted = self.quoted_from.take();
        self.nonempty = true;
        match self.redirect.take() {
            Some(Redirect::Target) => {}
            Some(Redirect::Heredoc { strip }) => self.heredocs.push(Heredoc {
                delimiter: word,
                strip,
                quoted: quoted.is_some(),
            }),
            None => {
                self.words.push(word);
                self.quoted.push(quoted);
            }
        }
        Some(())
    }

    fn end_command(&mut self, sep: Sep) -> Option<()> {
        self.finish_word()?;
        if self.redirect.is_some() {
            return None;
        }
        // Bash's operand rules: a command before `;`, `&`, `|`, `&&` and
        // `||`, and one after each of the last three, newlines allowed
        // between. A line that breaks them is a syntax error and runs nothing.
        if std::mem::take(&mut self.nonempty) {
            self.owed = sep == Sep::Joins;
        } else if matches!(sep, Sep::Ends | Sep::Joins) || sep == Sep::Eof && self.owed {
            return None;
        }
        let words = std::mem::take(&mut self.words);
        let quoted = std::mem::take(&mut self.quoted);
        let poisoned = std::mem::take(&mut self.poisoned);
        let start = words
            .iter()
            .zip(&quoted)
            .take_while(|(w, q)| is_assignment(w, **q))
            .count();
        let argv: Vec<String> = words[start..].to_vec();
        let Some(first) = argv.first() else {
            return Some(());
        };
        if quoted[start].is_none() && RESERVED.contains(&first.as_str()) {
            return None;
        }
        self.commands.push((!poisoned).then_some(argv));
        Some(())
    }

    /// Skip the bodies of the heredocs the line just ended opened, from
    /// `i`; returns where the next line starts.
    fn skip_heredocs(&mut self, chars: &[char], mut i: usize) -> Option<usize> {
        for heredoc in std::mem::take(&mut self.heredocs) {
            loop {
                if i >= chars.len() {
                    return None;
                }
                // One logical line: physical lines joined at an escaped
                // newline, in a body that takes escapes.
                let mut line = String::new();
                loop {
                    let end = chars[i..]
                        .iter()
                        .position(|c| *c == '\n')
                        .map_or(chars.len(), |p| i + p);
                    line.extend(&chars[i..end]);
                    i = end + 1;
                    let trailing = line.chars().rev().take_while(|c| *c == '\\').count();
                    if heredoc.quoted || trailing % 2 == 0 || end == chars.len() {
                        break;
                    }
                    line.pop();
                }
                // Bash takes the line as written first: a quoted `<<-`
                // delimiter can itself begin with a tab.
                if line == heredoc.delimiter
                    || heredoc.strip && line.trim_start_matches('\t') == heredoc.delimiter
                {
                    break;
                }
            }
        }
        Some(i)
    }
}

/// `NAME=value` or `NAME+=value` before a command: sets its environment,
/// not its argv. The name must be unquoted.
fn is_assignment(word: &str, quoted_from: Option<usize>) -> bool {
    let Some(eq) = word.find('=') else {
        return false;
    };
    let name = word[..eq].strip_suffix('+').unwrap_or(&word[..eq]);
    quoted_from.is_none_or(|q| q > eq)
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argvs(src: &str) -> Option<Vec<Option<Vec<String>>>> {
        simple_commands(src)
    }

    fn words(list: &[&str]) -> Option<Vec<String>> {
        Some(list.iter().map(|s| (*s).to_owned()).collect())
    }

    #[test]
    fn pipelines_quotes_and_heredocs_yield_literal_argv() {
        assert_eq!(
            argvs("echo 'a | b' | hrafnar -p review --launch-id j1"),
            Some(vec![
                words(&["echo", "a | b"]),
                words(&["hrafnar", "-p", "review", "--launch-id", "j1"]),
            ])
        );
        assert_eq!(
            argvs("hrafnar --launch-id=j2 <<'EOF'\nbody $(not run) `x`\nEOF\nls"),
            Some(vec![words(&["hrafnar", "--launch-id=j2"]), words(&["ls"])])
        );
        assert_eq!(
            argvs("FOO=1 hrafnar \"--launch-id\" j3 2>err.txt && true"),
            Some(vec![
                words(&["hrafnar", "--launch-id", "j3"]),
                words(&["true"])
            ])
        );
    }

    #[test]
    fn an_unquoted_heredoc_ends_where_its_joined_lines_meet_the_delimiter() {
        // Bash joins `x\` and the first EOF into `xEOF`: the hrafnar line is
        // still body, and the second EOF ends it.
        assert_eq!(
            argvs("cat <<EOF\nx\\\nEOF\nhrafnar --launch-id X\nEOF\nls"),
            Some(vec![words(&["cat"]), words(&["ls"])])
        );
        // Quoted, the body is literal: the first EOF ends it.
        assert_eq!(
            argvs("cat <<'EOF'\nx\\\nEOF\nhrafnar --launch-id X"),
            Some(vec![
                words(&["cat"]),
                words(&["hrafnar", "--launch-id", "X"])
            ])
        );
    }

    #[test]
    fn valid_operator_layouts_still_read() {
        assert_eq!(
            argvs("echo x |\n  hrafnar --launch-id j &&\n\nls &\n"),
            Some(vec![
                words(&["echo", "x"]),
                words(&["hrafnar", "--launch-id", "j"]),
                words(&["ls"]),
            ])
        );
        assert_eq!(
            argvs("A+=x hrafnar --launch-id j"),
            Some(vec![words(&["hrafnar", "--launch-id", "j"])])
        );
        assert!(launch_ids("hrafnar --launch-id j\0").is_empty());
        // A quoted `<<-` delimiter that begins with a tab ends at that line.
        assert_eq!(
            argvs("cat <<-'\tEOF'\nbody\n\tEOF\nls"),
            Some(vec![words(&["cat"]), words(&["ls"])])
        );
    }

    #[test]
    fn expansion_poisons_its_command_only() {
        assert_eq!(
            argvs("echo \"$X\" | hrafnar --launch-id j4"),
            Some(vec![None, words(&["hrafnar", "--launch-id", "j4"])])
        );
        assert_eq!(argvs("hrafnar --launch-id $ID"), Some(vec![None]));
        assert_eq!(argvs("hrafnar --launch-id j*"), Some(vec![None]));
        assert_eq!(
            argvs("hrafnar --launch-id j --label origin=~"),
            Some(vec![None])
        );
    }

    #[test]
    fn anything_hiding_which_commands_run_reads_as_nothing() {
        for src in [
            "if true; then hrafnar --launch-id j5; fi",
            "(hrafnar --launch-id j5)",
            "echo $(hrafnar --launch-id j5)",
            "echo \"$(date)\"; hrafnar --launch-id j5",
            "{ hrafnar --launch-id j5; }",
            "hrafnar --launch-id 'j5",
            "hrafnar --launch-id j5 <<EOF\nno end",
            "hrafnar --launch-id j5 >",
            // Bash runs no hrafnar here: the semicolons belong to the expansion.
            "printf '%s' ${x:-foo; hrafnar --launch-id j5; echo bar}",
            "echo \"${x:-;}\"; hrafnar --launch-id j5",
            // Brace expansion makes two words of one.
            "hrafnar -a {one,two} --launch-id j5",
            // ANSI-C quoting: Bash runs only printf.
            "printf '%s\\n' $'x\\'; hrafnar --launch-id j5; #'",
            "printf '%s' $\\\n'x\\'; hrafnar --launch-id j5; #'",
            "echo $\"x\"; hrafnar --launch-id j5",
            // A continuation joins `$` to `{` inside the quotes.
            "printf '%s' \"$\\\n{x:-\"; hrafnar --launch-id j5; #\"}\"",
            "hrafnar \\\n--launch-id j5",
            // Separators inside a subscript or `$[...]` are not boundaries.
            "declare -A a; a[x; hrafnar --launch-id j5; z]=1",
            "printf '%s' $[a[x; hrafnar --launch-id j5; z]+1]",
            // Syntax errors: Bash runs nothing.
            "hrafnar --launch-id j5 &&",
            "hrafnar --launch-id j5 | | cat",
            "hrafnar --launch-id j5 ; ;",
            "; hrafnar --launch-id j5",
            "hrafnar --launch-id j5 <| cat",
            "hrafnar --launch-id j5 &> &> /dev/null",
        ] {
            assert_eq!(argvs(src), None, "{src}");
        }
    }

    #[test]
    fn only_launches_with_an_explicit_id_are_named() {
        assert_eq!(
            launch_ids("echo x | hrafnar -p review --launch-id j6 --label role=partner"),
            ["j6"]
        );
        assert_eq!(launch_ids("hrafnar --launch-id j7 message SID"), ["j7"]);
        assert!(launch_ids("hrafnar -p review --dry-run --launch-id j8").is_empty());
        assert!(launch_ids("hrafnar sessions --launch j9").is_empty());
        assert!(launch_ids("hrafnar -p review").is_empty());
        assert!(launch_ids("echo hrafnar --launch-id j10").is_empty());
    }

    fn payload(agent: serde_json::Value) -> String {
        let mut v = serde_json::json!({
            "session_id": "899cb514-9151-4f0b-ab5f-333016ccef51",
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": "hrafnar -p review --launch-id j11"},
            "tool_use_id": "toolu_015UGVMQkfg87ayVNLZXb9br",
        });
        if let serde_json::Value::Object(extra) = agent {
            v.as_object_mut().expect("object").extend(extra);
        }
        v.to_string()
    }

    #[test]
    fn a_payload_names_main_by_absence_and_an_agent_by_its_id() {
        let main = observations(&payload(serde_json::json!({})), 5);
        assert_eq!(main.len(), 1);
        assert_eq!(main[0].0, "j11");
        assert_eq!(main[0].1.agent_id, None);
        let sub = observations(
            &payload(
                serde_json::json!({"agent_id": "ac5c150e16a4dc54f", "agent_type": "general-purpose"}),
            ),
            5,
        );
        assert_eq!(sub[0].1.agent_id.as_deref(), Some("ac5c150e16a4dc54f"));
        assert_eq!(sub[0].1.agent_type.as_deref(), Some("general-purpose"));
    }

    #[test]
    fn a_malformed_agent_field_is_no_observation_never_main() {
        assert!(observations(&payload(serde_json::json!({"agent_id": 7})), 5).is_empty());
        assert!(observations(&payload(serde_json::json!({"agent_id": "a b"})), 5).is_empty());
        assert!(observations("not json", 5).is_empty());
        // A repeated key says two things: no observation.
        let doubled = payload(serde_json::json!({})).replacen(
            "\"tool_name\":\"Bash\"",
            "\"agent_type\":null,\"agent_type\":\"general-purpose\",\"tool_name\":\"Bash\"",
            1,
        );
        assert!(doubled.contains("\"agent_type\":null"), "{doubled}");
        assert!(observations(&doubled, 5).is_empty());
    }

    #[test]
    fn a_number_past_bashs_int_before_a_redirection_is_an_argument() {
        assert_eq!(
            argvs("hrafnar --launch-id 2147483648</dev/null"),
            Some(vec![words(&["hrafnar", "--launch-id", "2147483648"])])
        );
        assert_eq!(
            argvs("hrafnar --launch-id j 2</dev/null"),
            Some(vec![words(&["hrafnar", "--launch-id", "j"])])
        );
    }
}
