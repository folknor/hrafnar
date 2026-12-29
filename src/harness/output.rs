//! Printing a result: the digest above the message, and the command to
//! continue the session. Live and persisted summaries share this rendering;
//! harness-specific evidence keeps its adapter's renderer.
//!
//! A result renders into strings before it prints, so what a run prints is
//! tested as text, with no process output to capture.

use super::*;
use std::fmt::Write as _;

pub(super) fn credential_lines(
    credential: Option<&str>,
    inputs: &credentials::AuthInputs,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(credential) = credential {
        lines.push(format!("credential: {credential}"));
    }
    match inputs {
        credentials::AuthInputs::Untracked => {}
        credentials::AuthInputs::NotSpawned => {
            lines.push("auth inputs: no spawn requested".to_owned());
        }
        credentials::AuthInputs::Supplied(inputs) if inputs.is_empty() => {
            lines.push("auth inputs: no tracked credential variables supplied".to_owned());
        }
        credentials::AuthInputs::Supplied(inputs) => {
            for input in inputs {
                let origin = match input.origin {
                    credentials::Origin::Ambient => "ambient",
                    credentials::Origin::Profile => "profile",
                    credentials::Origin::TokenCommand => "token command",
                    credentials::Origin::Unknown => "unknown",
                };
                let empty = if input.empty { ", blank" } else { "" };
                lines.push(format!("auth input: {} ({origin}{empty})", input.var));
            }
        }
    }
    lines
}

/// A result as the two streams it prints to: the digest and answer for
/// stdout, an error for stderr.
struct Rendered {
    stdout: String,
    stderr: String,
}

#[derive(Default)]
pub(crate) struct NextMove<'a> {
    pub unsettled: bool,
    pub may_have_acted: bool,
    pub interrupted_other_turn: bool,
    pub recorded_message: Option<&'a str>,
    pub recovery: Option<&'a str>,
}

impl NextMove<'_> {
    fn render(&self, out: &mut String, result: &HarnessResult, blocked: &Blocked) {
        // With a started turn, the absence of a tool event is not proof
        // that the provider did no work. Claude alone proves BeforeWork.
        let may_have_acted = self.may_have_acted
            || result
                .output
                .as_ref()
                .is_ok_and(|turn| turn.outcome.auth != Some(AuthFailure::BeforeWork))
            || result
                .digest
                .as_ref()
                .is_some_and(|digest| digest.no_turn == Some(NoTurn::Unknown));
        if may_have_acted {
            let _ = writeln!(
                out,
                "note: this invocation may have acted; inspect its effects before replaying"
            );
        }
        if self.interrupted_other_turn {
            let _ = writeln!(out, "note: this message already interrupted another turn");
        }
        if let Some(session) = self.recorded_message {
            let _ = writeln!(
                out,
                "note: the prompt may be in the transcript and was never resent; check hrafnar sessions {session}"
            );
        }
        if let Some(recovery) = self.recovery {
            let _ = writeln!(out, "credential fallback: {recovery}");
        }
        let advice = match blocked.kind {
            BlockKind::Auth => match blocked.auth_reason {
                Some(AuthReason::MissingLogin) => format!("log in to {}", result.harness),
                Some(AuthReason::ForcedMethod) => "use the required sign-in method".into(),
                Some(AuthReason::RefreshRejected) => {
                    format!("log out of {} and sign in again", result.harness)
                }
                _ => format!("check the credentials supplied to {}", result.harness),
            },
            BlockKind::Quota => match blocked.reset {
                Some(Reset {
                    basis: Basis::Exact,
                    ..
                }) => "use another harness now, or try this one after the reset".into(),
                Some(Reset {
                    basis: Basis::Estimated,
                    ..
                }) => "use another harness now, or try this one after the estimated reset".into(),
                None => "use another harness, or check the plan or spend limits".into(),
            },
        };
        let condition = match (self.unsettled, may_have_acted) {
            (true, true) => "once teardown is confirmed and possible effects are checked, ",
            (true, false) => "once teardown is confirmed, ",
            (false, true) => "after checking possible effects, ",
            (false, false) => "",
        };
        let _ = writeln!(out, "next: {condition}{advice}");
    }
}

/// `claims_kept` is why the session may not be continued, once the launch
/// decided its claims (`crate::claims`): then no continuation command is
/// printed. It is a different thing from the provider's verdict,
/// `result.blocked`, which says the provider refused the invocation.
fn render_result(
    result: &HarnessResult,
    claims_kept: Option<&str>,
    next: &NextMove<'_>,
) -> Rendered {
    let mut stdout = String::new();
    let mut stderr = String::new();
    let verdict = result.blocked.as_ref();
    if let Some(blocked) = verdict {
        let _ = writeln!(stdout, "--- {} ---", result.harness);
        if let Some(sid) = &result.session_id {
            let _ = writeln!(stdout, "session: {sid}");
        }
        if next.unsettled {
            let _ = writeln!(stdout, "note: teardown could not be confirmed");
        }
        let outcome = result.output.as_ref().map(|turn| &turn.outcome);
        let mut advice = String::new();
        next.render(&mut advice, result, blocked);
        let digest = result.digest.as_ref();
        let default_digest = Digest::default();
        let digest = digest.unwrap_or(&default_digest);
        let show_stderr = result.harness != Harness::Codex || digest.no_turn.is_none();
        render_invocation_digest(
            &mut stdout,
            outcome.unwrap_or(&Outcome::no_answer()),
            digest,
            &StatusFacts {
                blocked: Some(blocked),
                advice: Some(&advice),
                ..digest.status_facts()
            },
            show_stderr,
        );
        for line in credential_lines(result.credential, &result.auth_inputs) {
            let _ = writeln!(stdout, "{line}");
        }
        match &result.output {
            Ok(turn) if !turn.text.is_empty() => {
                let _ = writeln!(stdout, "interim model text:\n{}", turn.text);
            }
            // The outer error is the adapter's refusal sentence. A separate
            // cause (for example a prompt-write failure) is still evidence.
            Err(error) if error.chain().len() > 1 => {
                for cause in error.chain().skip(1) {
                    let _ = writeln!(stderr, "cause: {cause}");
                }
            }
            _ => {}
        }
        if let Some(why) = claims_kept {
            let output = if result.output.is_ok() {
                &mut stdout
            } else {
                &mut stderr
            };
            let session = result
                .session_id
                .as_deref()
                .map_or_else(|| "the session".to_owned(), |sid| format!("session {sid}"));
            let _ = writeln!(
                output,
                "{session} cannot be continued until this is resolved: {why}"
            );
        }
        return Rendered { stdout, stderr };
    }
    if let Some(recovery) = next.recovery {
        let _ = writeln!(stderr, "credential fallback: {recovery}");
    }
    match &result.output {
        Ok(turn) => {
            let _ = writeln!(stdout, "--- {} ---", result.harness);
            if let Some(ref sid) = result.session_id {
                let _ = writeln!(stdout, "session: {sid}");
            }
            // A clean answer prints no digest unless it has forensics.
            match &result.digest {
                Some(d) => render_digest(&mut stdout, &turn.outcome, d, None),
                None if !turn.outcome.is_clean() => {
                    render_digest(&mut stdout, &turn.outcome, &Digest::default(), None);
                }
                None => {}
            }
            let _ = writeln!(stdout, "{}", turn.text);
            match (
                result.session_id.as_deref(),
                turn.outcome.interrupted(),
                claims_kept,
            ) {
                // An answer needs no continuing, and the message that cut its
                // turn short may already be doing so.
                (Some(_), true, None) if turn.outcome.has_answer() => {}
                (Some(sid), true, None) => {
                    let _ = writeln!(stdout, "\n{}", resume_hint(result.harness, sid));
                }
                // A stall is a run that got nowhere, often a model at capacity:
                // the caller reads only this, so it says what to do next.
                (Some(sid), false, None)
                    if !turn.outcome.has_answer()
                        && matches!(
                            turn.outcome.termination(),
                            Some(Termination::Watchdog(WatchdogTermination::Stalled { .. }))
                        ) =>
                {
                    let _ = writeln!(stdout, "\n{}", stall_hint(result.harness, sid));
                }
                (Some(sid), true, Some(why)) => {
                    let _ = writeln!(stdout, "\n{}", kept_claims_hint(sid, why));
                }
                // An answer stands, but the session it ran in is refused:
                // say so, or the next message is the first to find out.
                (Some(sid), false, Some(why)) => {
                    let _ = writeln!(
                        stdout,
                        "\nsession {sid} cannot be continued until this is resolved: {why}"
                    );
                }
                // Stalled before codex named its session: nothing to continue,
                // but the request can still go to another harness.
                (None, false, None)
                    if !turn.outcome.has_answer()
                        && matches!(
                            turn.outcome.termination(),
                            Some(Termination::Watchdog(WatchdogTermination::Stalled { .. }))
                        ) =>
                {
                    let _ = writeln!(
                        stdout,
                        "\nstalled before codex named its session; rerun the request, on \
                         another of the profile's harnesses with --harness if a retry notice \
                         above says the model is at capacity (`hrafnar list`)"
                    );
                }
                (None, _, Some(why)) => {
                    let _ = writeln!(
                        stdout,
                        "\nthe session this ran in cannot be continued until this is resolved: \
                         {why}"
                    );
                }
                _ => {}
            }
        }
        Err(err) => {
            let _ = writeln!(stderr, "--- {} ---", result.harness);
            let _ = writeln!(stderr, "error: {err:#}");
            if let Some(why) = claims_kept {
                let session = result
                    .session_id
                    .as_deref()
                    .map_or_else(|| "the session".to_owned(), |sid| format!("session {sid}"));
                let _ = writeln!(
                    stderr,
                    "{session} cannot be continued until this is resolved: {why}"
                );
            }
        }
    }
    Rendered { stdout, stderr }
}

/// `claims_kept`: why the session's claims keep it from being continued.
pub(crate) fn print_result(result: &HarnessResult, claims_kept: Option<&str>, next: &NextMove<'_>) {
    let rendered = render_result(result, claims_kept, next);
    crate::out::stdout(&rendered.stdout);
    crate::out::stderr(&rendered.stderr);
}

/// How to continue an interrupted session, and by when: shared by the run's
/// own output and `hrafnar interrupt`, so both say the same thing.
pub fn resume_hint(harness: Harness, session_id: &str) -> String {
    let cutoff = harness.stale_cutoff().as_secs() / 60;
    format!(
        "interrupted; continue within {cutoff}m of its last model output with:\n  \
         echo \"<message>\" | hrafnar message {session_id}"
    )
}

/// What to do after a stall: continue the session, or run the request on
/// another of the profile's harnesses when the model was at capacity.
pub fn stall_hint(harness: Harness, session_id: &str) -> String {
    if harness == Harness::Agy {
        return format!(
            "stalled; continue with:\n  echo \"<message>\" | hrafnar message --cold {session_id}"
        );
    }
    let cutoff = harness.stale_cutoff().as_secs() / 60;
    format!(
        "stalled; continue within {cutoff}m of its last model output with:\n  \
         echo \"<message>\" | hrafnar message {session_id}\n\
         or, if a retry notice above says the model is at capacity, rerun the request \
         on another of the profile's harnesses with --harness (`hrafnar list`)"
    )
}

/// Why an interrupted session cannot be continued yet, its claims kept:
/// shared by the run's own output and `hrafnar interrupt`.
pub fn kept_claims_hint(session_id: &str, why: &str) -> String {
    format!(
        "interrupted, but session {session_id} cannot be continued until this is \
         resolved: {why}"
    )
}

fn render_digest(
    out: &mut String,
    outcome: &Outcome,
    d: &Digest,
    blocked: Option<&super::Blocked>,
) {
    render_invocation_digest(
        out,
        outcome,
        d,
        &StatusFacts {
            blocked,
            ..d.status_facts()
        },
        true,
    );
}

fn render_invocation_digest(
    out: &mut String,
    outcome: &Outcome,
    d: &Digest,
    status: &StatusFacts<'_>,
    show_stderr: bool,
) {
    render_status(
        out,
        d.exit.code(),
        d.exit.signal_name().as_deref(),
        outcome,
        status,
    );
    render_denials(out, &d.denials);
    render_usage(out, d.turns, d.usage.as_ref());
    if let Some(evidence) = &d.harness {
        match evidence {
            HarnessForensics::Codex(c) => c.render(out),
        }
    }
    if let Some(ref path) = d.incident_path {
        let _ = writeln!(out, "incident: {}", path.display());
    }
    if show_stderr {
        render_stderr(out, d.stderr.as_deref());
    }
}

/// Recorded invocation evidence uses the same outcome lines as live output.
pub(crate) fn print_digest_summary(
    digest: Option<&DigestSummary>,
    harness: Option<Harness>,
    blocked: Option<&Blocked>,
    indent: &str,
) {
    let rendered = match digest {
        Some(d) => render_digest_summary(d, harness, blocked),
        None => blocked.map_or_else(String::new, |b| b.lines().join("\n")),
    };
    for line in rendered.lines() {
        crate::outln!("{indent}{line}");
    }
}

fn render_digest_summary(
    d: &DigestSummary,
    harness: Option<Harness>,
    blocked: Option<&Blocked>,
) -> String {
    let mut out = String::new();
    render_status(
        &mut out,
        d.exit_code,
        d.signal.as_deref(),
        &Outcome::interpret_summary(d),
        &StatusFacts {
            blocked,
            ..d.status_facts()
        },
    );
    render_denials(&mut out, &d.denials());
    render_usage(
        &mut out,
        d.turns_known(harness),
        (!d.usage_unreported)
            .then_some(Usage {
                total_input: d.input_tokens,
                cached_input: d.cached_input_tokens,
                output: d.output_tokens,
                reasoning_output: d.reasoning_output_tokens,
            })
            .as_ref(),
    );
    if let Some(false) = d.task_complete {
        let _ = writeln!(out, "task_complete: false");
    }
    if let Some(ref path) = d.incident_path {
        let _ = writeln!(out, "incident: {path}");
    }
    render_stderr(&mut out, d.stderr.as_deref());
    out
}

/// The harness's stderr excerpt, last, for a process whose stderr is the only
/// account of how it ended. Indented under its label: the excerpt is often
/// several lines (a backtrace), and unindented they would read as digest
/// fields.
fn render_stderr(out: &mut String, stderr: Option<&str>) {
    if let Some(stderr) = stderr {
        let _ = writeln!(out, "stderr:");
        for line in stderr.lines() {
            let _ = writeln!(out, "  {line}");
        }
    }
}

fn render_status(
    out: &mut String,
    exit_code: Option<i32>,
    signal: Option<&str>,
    outcome: &Outcome,
    facts: &super::outcome::StatusFacts<'_>,
) {
    // The status is the harness process's, never hrafnar's own, and the
    // numbers overlap: agy exits 3 on a model or API failure where hrafnar's
    // 3 means something was left running. The `harness` prefix keeps the
    // two apart wherever this prints, a live run or `hrafnar sessions`, which
    // has no `--- <harness> ---` header above it. The persisted keys stay
    // `exit_code` and `signal`: `sessions.jsonl` is never migrated, and a
    // renamed key would split every `jq` over old and new rows.
    let _ = match exit_code {
        Some(code) => writeln!(out, "harness exit: {code}"),
        None => writeln!(out, "harness exit: -"),
    };
    if let Some(signal) = signal {
        let _ = writeln!(out, "harness signal: {signal}");
    }
    for line in outcome.lines(facts) {
        let _ = writeln!(out, "{line}");
    }
}

/// Right after the outcome lines: a refused gate is the first thing an
/// orchestrator needs to see, even beside a captured answer.
fn render_denials(out: &mut String, denials: &Denials) {
    if let Some(line) = denials.line() {
        let _ = writeln!(out, "{line}");
    }
}

/// The turn count and the token usage are each printed or marked unreported
/// on their own: agy knows its count when a resumed turn's spend is unknown.
fn render_usage(out: &mut String, turns: Option<u32>, usage: Option<&Usage>) {
    let _ = match turns {
        Some(turns) => writeln!(out, "turns: {turns}"),
        None => writeln!(out, "turns: unreported"),
    };
    let Some(usage) = usage else {
        let _ = writeln!(out, "usage: unreported");
        return;
    };
    let _ = writeln!(
        out,
        "usage: input={} cached={} output={} reasoning={}",
        usage.total_input, usage.cached_input, usage.output, usage.reasoning_output
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage_lines(turns: Option<u32>, usage: Option<&Usage>) -> String {
        let mut out = String::new();
        render_usage(&mut out, turns, usage);
        out
    }

    /// The count and the usage are printed or marked unreported each on its
    /// own, and known zero usage is printed as zeros, never as unreported.
    #[test]
    fn render_usage_marks_count_and_usage_unreported_apart() {
        let spent = Usage::from_parts(1, 2, 3, 4, 5).expect("usage");
        assert_eq!(
            usage_lines(Some(2), Some(&spent)),
            "turns: 2\nusage: input=6 cached=3 output=4 reasoning=5\n"
        );
        assert_eq!(
            usage_lines(Some(0), Some(&Usage::default())),
            "turns: 0\nusage: input=0 cached=0 output=0 reasoning=0\n"
        );
        assert_eq!(usage_lines(Some(3), None), "turns: 3\nusage: unreported\n");
        assert_eq!(
            usage_lines(None, Some(&spent)),
            "turns: unreported\nusage: input=6 cached=3 output=4 reasoning=5\n"
        );
        assert_eq!(
            usage_lines(None, None),
            "turns: unreported\nusage: unreported\n"
        );
    }

    /// The status line names the harness, so an agy exit 3 never reads as
    /// hrafnar's own exit 3.
    #[test]
    fn render_status_names_the_harness_process() {
        let digest_of = |exit| {
            let d = Digest {
                exit,
                ..Digest::default()
            };
            let mut out = String::new();
            render_digest(&mut out, &Outcome::no_answer(), &d, None);
            out
        };
        let out = digest_of(crate::process::Exit::Code(3));
        assert!(out.starts_with("harness exit: 3\n"), "{out}");
        let out = digest_of(crate::process::Exit::Signal(libc::SIGKILL));
        assert!(
            out.starts_with("harness exit: -\nharness signal: SIGKILL\n"),
            "{out}"
        );
    }

    /// A claude result for session `sid` with `output`, no digest of its own.
    fn result_of(sid: Option<&str>, output: anyhow::Result<Turn>) -> HarnessResult {
        HarnessResult {
            sent: super::super::Sent {
                kind: crate::sessions::SessionKind::Run,
                prompt: "prompt".into(),
            },
            credential: None,
            auth_inputs: Default::default(),
            prompt_cache_ttl: None,
            context_window: None,
            claudemd: None,
            harness_version: None,
            run_id: None,
            _reservation: None,
            harness: Harness::Claude,
            output,
            session_id: sid.map(str::to_owned),
            blocked: None,
            harness_home: None,
            transcript_span: None,
            digest: None,
            completed_epoch: 0,
            started_epoch: None,
            permissions: None,
            writable_roots: Vec::new(),
            model: None,
            effort: None,
            served: super::super::Served::default(),
            grok_trust: None,
            leftovers: crate::contained::Leftovers::default(),
        }
    }

    fn turn(outcome: Outcome) -> anyhow::Result<Turn> {
        Ok(Turn {
            text: "the text".into(),
            outcome,
            model_evidence: None,
        })
    }

    fn quota() -> super::super::Blocked {
        super::super::Blocked {
            auth_reason: None,
            kind: super::super::BlockKind::Quota,
            text: "You've hit your limit".into(),
            reset: None,
        }
    }

    /// A refused turn prints its verdict in the digest, even with no digest
    /// of its own, and no hint to continue a session that would refuse again.
    #[test]
    fn a_refused_turn_prints_its_verdict_and_no_continuation() {
        let mut outcome = Outcome::no_answer();
        outcome.stated = Some("You've hit your limit".into());
        let mut result = result_of(Some("s1"), turn(outcome));
        result.blocked = Some(quota());
        let r = render_result(&result, None, &NextMove::default());
        assert!(
            r.stdout.starts_with("--- claude ---\nsession: s1\n"),
            "{}",
            r.stdout
        );
        assert!(
            r.stdout.contains(
                "captured: false\nblocked: quota\n  You've hit your limit\nresets: unknown\n"
            ),
            "{}",
            r.stdout
        );
        for absent in ["turn failed", "run died", "hrafnar message", "stalled"] {
            assert!(!r.stdout.contains(absent), "{absent}: {}", r.stdout);
        }
        assert!(r.stderr.is_empty(), "{}", r.stderr);

        // The verdict alone forces a digest, whatever the outcome claims.
        let mut result = result_of(Some("s1"), turn(Outcome::answered(Answer::Captured)));
        result.blocked = Some(quota());
        let r = render_result(&result, None, &NextMove::default());
        assert!(r.stdout.contains("blocked: quota\n"), "{}", r.stdout);
    }

    /// A refusal that established no turn owes its verdict to stdout; the
    /// error goes to stderr, and without a verdict stdout stays empty.
    #[test]
    fn a_refusal_with_no_turn_prints_its_verdict_on_stdout() {
        let mut result = result_of(None, Err(anyhow::anyhow!("not logged in")));
        result.blocked = Some(super::super::Blocked {
            auth_reason: None,
            kind: super::super::BlockKind::Auth,
            text: "Not logged in".into(),
            reset: None,
        });
        result.digest = Some(Digest {
            no_turn: Some(NoTurn::Confirmed),
            ..Default::default()
        });
        result.output = Err(anyhow::anyhow!("broken pipe").context("not logged in"));
        let r = render_result(&result, None, &NextMove::default());
        assert!(r.stdout.contains("blocked: auth\n  Not logged in\nnext:"));
        assert!(r.stdout.contains("no turn"));
        assert_eq!(r.stderr, "cause: broken pipe\n");
        result.output = Err(anyhow::anyhow!("not logged in"));

        result.blocked = None;
        let r = render_result(&result, Some("teardown unconfirmed"), &NextMove::default());
        assert!(r.stdout.is_empty(), "{}", r.stdout);
        assert_eq!(
            r.stderr,
            "--- claude ---\nerror: not logged in\nthe session cannot be continued until \
             this is resolved: teardown unconfirmed\n"
        );
        result.session_id = Some("s1".into());
        let r = render_result(&result, Some("teardown unconfirmed"), &NextMove::default());
        assert!(
            r.stderr.ends_with(
                "session s1 cannot be continued until this is resolved: teardown unconfirmed\n"
            ),
            "{}",
            r.stderr
        );
    }

    /// Kept claims replace the continuation hint on every arm, and the
    /// resume hint prints only when the claims were released.
    #[test]
    fn kept_claims_replace_the_continuation_hint() {
        let interrupted = || turn(Outcome::no_answer().ended(true, false, None));
        let r = render_result(
            &result_of(Some("s1"), interrupted()),
            None,
            &NextMove::default(),
        );
        assert!(r.stdout.contains("hrafnar message s1"), "{}", r.stdout);

        let r = render_result(
            &result_of(Some("s1"), interrupted()),
            Some("why"),
            &NextMove::default(),
        );
        assert!(
            r.stdout
                .ends_with(&format!("\n{}\n", kept_claims_hint("s1", "why"))),
            "{}",
            r.stdout
        );
        assert!(!r.stdout.contains("hrafnar message"), "{}", r.stdout);

        let answered = || turn(Outcome::answered(Answer::Captured));
        let r = render_result(
            &result_of(Some("s1"), answered()),
            Some("why"),
            &NextMove::default(),
        );
        assert!(
            r.stdout
                .ends_with("\nsession s1 cannot be continued until this is resolved: why\n"),
            "{}",
            r.stdout
        );

        let r = render_result(
            &result_of(None, answered()),
            Some("why"),
            &NextMove::default(),
        );
        assert!(
            r.stdout.ends_with(
                "\nthe session this ran in cannot be continued until this is resolved: why\n"
            ),
            "{}",
            r.stdout
        );
        assert!(r.stderr.is_empty(), "{}", r.stderr);
    }

    fn row(fields: &serde_json::Value) -> super::super::DigestSummary {
        let mut base = serde_json::json!({
            "exit_code": 1, "captured": false, "turns": 1,
            "input_tokens": 0, "cached_input_tokens": 0,
            "output_tokens": 0, "reasoning_output_tokens": 0
        });
        if let (Some(base), Some(fields)) = (base.as_object_mut(), fields.as_object()) {
            for (k, v) in fields {
                base.insert(k.clone(), v.clone());
            }
        }
        serde_json::from_value(base).expect("row")
    }

    /// A persisted digest prints in the live digest's order, its stderr
    /// indented last, so `hrafnar sessions ID` reads as the run did.
    #[test]
    fn a_persisted_digest_renders_in_the_live_order() {
        let d = row(&serde_json::json!({
            "exit_code": 2, "signal": "SIGKILL",
            "input_tokens": 6, "cached_input_tokens": 3,
            "output_tokens": 4, "reasoning_output_tokens": 5,
            "task_complete": false,
            "permission_denials": 1, "denied": ["Bash (rm)"],
            "incident_path": "/inc/1",
            "stderr": "panic: boom\nat main"
        }));
        let out = render_digest_summary(&d, Some(Harness::Codex), None);
        let denials = d.denials().line().expect("denial line");
        assert_eq!(
            out,
            format!(
                "harness exit: 2\nharness signal: SIGKILL\ncaptured: false\n\
                 note: run died without a final answer; the text below is the last \
                 interim note, not a conclusion\n{denials}\nturns: 1\n\
                 usage: input=6 cached=3 output=4 reasoning=5\ntask_complete: false\n\
                 incident: /inc/1\nstderr:\n  panic: boom\n  at main\n"
            )
        );
        let quiet = render_digest_summary(&row(&serde_json::json!({})), None, None);
        assert!(!quiet.contains("stderr:"), "{quiet}");
        assert!(!quiet.contains("task_complete"), "{quiet}");
    }

    /// A legacy claude or maki row's zero turns beside unreported usage
    /// reads as unknown; a confirmed no-turn row's zero stands.
    #[test]
    fn a_persisted_digest_reads_legacy_turns_as_unknown() {
        let legacy = row(&serde_json::json!({ "turns": 0, "usage_unreported": true }));
        let out = render_digest_summary(&legacy, Some(Harness::Claude), None);
        assert!(
            out.contains("turns: unreported\nusage: unreported\n"),
            "{out}"
        );
        let no_turn = row(&serde_json::json!({
            "turns": 0, "usage_unreported": true, "no_turn": "confirmed"
        }));
        let out = render_digest_summary(&no_turn, Some(Harness::Claude), None);
        assert!(out.contains("turns: 0\nusage: unreported\n"), "{out}");
    }

    /// A live digest carrying stderr prints it as the persisted one does.
    #[test]
    fn a_live_digest_prints_its_stderr_last() {
        let d = Digest {
            exit: crate::process::Exit::Code(1),
            stderr: Some("panic: boom\nat main".into()),
            ..Digest::default()
        };
        let mut out = String::new();
        render_digest(&mut out, &Outcome::no_answer(), &d, None);
        assert!(
            out.ends_with("usage: unreported\nstderr:\n  panic: boom\n  at main\n"),
            "{out}"
        );
        assert!(out.contains("run died"), "{out}");
    }

    /// An unclean outcome with no digest renders a default one, which
    /// claims no spend.
    #[test]
    fn a_default_digest_reports_usage_unreported() {
        let mut out = String::new();
        render_digest(&mut out, &Outcome::no_answer(), &Digest::default(), None);
        assert!(out.contains("usage: unreported\n"), "{out}");
    }

    /// The verdict takes the place of the stated failure it was read from,
    /// with the harness's text under it and, for quota, the reset; the
    /// missing answer is not called a death.
    #[test]
    fn a_blocked_digest_leads_with_the_verdict() {
        let blocked = super::super::Blocked {
            auth_reason: None,
            kind: super::super::BlockKind::Quota,
            text: "You've hit your limit\nresets 3pm".into(),
            reset: Some(super::super::Reset {
                at: 86_400,
                basis: super::super::Basis::Exact,
            }),
        };
        let mut outcome = Outcome::no_answer();
        outcome.stated = Some("You've hit your limit".into());
        let d = Digest {
            exit: crate::process::Exit::Code(1),
            ..Digest::default()
        };
        let mut out = String::new();
        render_digest(&mut out, &outcome, &d, Some(&blocked));
        assert!(
            out.contains(
                "captured: false\nblocked: quota\n  You've hit your limit\n  resets 3pm\n\
                 resets: 1970-01-02T00:00:00Z (exact)\n"
            ),
            "{out}"
        );
        assert!(!out.contains("turn failed"), "{out}");
        assert!(!out.contains("run died"), "{out}");

        let auth = super::super::Blocked {
            auth_reason: None,
            kind: super::super::BlockKind::Auth,
            text: "Not logged in".into(),
            reset: None,
        };
        let mut out = String::new();
        render_digest(&mut out, &outcome, &d, Some(&auth));
        assert!(out.contains("blocked: auth\n  Not logged in\n"), "{out}");
        assert!(
            !out.contains("resets:"),
            "an auth refusal has no reset: {out}"
        );

        let unknown = super::super::Blocked {
            reset: None,
            ..blocked
        };
        assert_eq!(
            unknown.lines().last().map(String::as_str),
            Some("resets: unknown")
        );
    }
}
