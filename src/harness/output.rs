//! Printing a result: the digest above the message, and the command to
//! continue the session. Live and persisted summaries share this rendering;
//! harness-specific evidence keeps its adapter's renderer.
//!
//! Everything renders into strings first. A brokered run's result goes back
//! to the nested `hrafnar` that asked for it rather than to this process's
//! stdout, and both must read the same.

use super::*;
use std::fmt::Write as _;

/// A result as the two streams it prints to: the digest and answer for
/// stdout, an error for stderr.
pub struct Rendered {
    pub stdout: String,
    pub stderr: String,
}

/// `blocked` is why the session may not be continued, once the launch decided
/// its claims (`crate::claims`): then no continuation command is printed.
pub fn render_result(result: &HarnessResult, unresolved: Option<&str>) -> Rendered {
    let mut stdout = String::new();
    let mut stderr = String::new();
    let verdict = result.blocked.as_ref();
    match &result.output {
        Ok(turn) => {
            let _ = writeln!(stdout, "--- {} ---", result.harness);
            if let Some(ref sid) = result.session_id {
                let _ = writeln!(stdout, "session: {sid}");
            }
            // A clean answer prints no digest; any other outcome does, with or
            // without forensics behind it. A refused invocation has no
            // accepted answer, so it is never clean.
            match &result.digest {
                Some(d) => render_digest(&mut stdout, &turn.outcome, d, verdict),
                None if !turn.outcome.is_clean() => {
                    render_digest(&mut stdout, &turn.outcome, &Digest::default(), verdict);
                }
                None => {}
            }
            let _ = writeln!(stdout, "{}", turn.text);
            match (
                result.session_id.as_deref(),
                turn.outcome.interrupted(),
                unresolved,
            ) {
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
                    let _ = writeln!(stdout, "\n{}", blocked_hint(sid, why));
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
            // A refusal that established no turn still owes its verdict to
            // stdout, where a caller reads the digest.
            if let Some(verdict) = verdict {
                let _ = writeln!(stdout, "--- {} ---", result.harness);
                for line in verdict.lines() {
                    let _ = writeln!(stdout, "{line}");
                }
            }
            let _ = writeln!(stderr, "--- {} ---", result.harness);
            let _ = writeln!(stderr, "error: {err}");
            if let Some(why) = unresolved {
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

/// `unresolved`: why the session's claims keep it from being continued.
pub fn print_result(result: &HarnessResult, unresolved: Option<&str>) {
    let rendered = render_result(result, unresolved);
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
    let cutoff = harness.stale_cutoff().as_secs() / 60;
    format!(
        "stalled; continue within {cutoff}m of its last model output with:\n  \
         echo \"<message>\" | hrafnar message {session_id}\n\
         or, if a retry notice above says the model is at capacity, rerun the request \
         on another of the profile's harnesses with --harness (`hrafnar list`)"
    )
}

/// Why an interrupted session cannot be continued yet: shared by the run's
/// own output and `hrafnar interrupt`.
pub fn blocked_hint(session_id: &str, why: &str) -> String {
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
    render_status(
        out,
        d.exit.code(),
        d.exit.signal_name().as_deref(),
        outcome,
        &super::outcome::StatusFacts {
            blocked,
            ..d.status_facts()
        },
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
}

/// Print a persisted `DigestSummary` (from the sidecar) in the same shape as the
/// inline post-mortem, so `hrafnar sessions <id>` reads like a live run.
pub(crate) fn print_digest_summary(d: &super::DigestSummary, harness: Option<super::Harness>) {
    let mut out = String::new();
    render_status(
        &mut out,
        d.exit_code,
        d.signal.as_deref(),
        &Outcome::interpret_summary(d),
        &d.status_facts(),
    );
    render_denials(&mut out, &d.denials());
    if let Some(false) = d.task_complete {
        let _ = writeln!(out, "task_complete: false");
    }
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
    if let Some(ref path) = d.incident_path {
        let _ = writeln!(out, "incident: {path}");
    }
    out!("{out}");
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
