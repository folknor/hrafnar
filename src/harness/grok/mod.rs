//! The grok adapter: one headless JSON result per turn, the prompt given as a
//! `--prompt-file` since grok takes none on stdin. `run_grok` repeats turns
//! until grok's own update log shows no background result the model missed,
//! resuming the session with those results in the prompt (the wake loop). A
//! `workspace-write` run needs a sandbox profile and folder trust set up in
//! grok's state directory, which `state` owns. Grok cannot be interrupted:
//! it has no external turn interrupt, so a running turn is ended by keeper
//! teardown, and a pending stop prevents a new turn, wakes included.
//!
//! Grok needs none of codex's death detection, because it classifies its own
//! turns: the result object's `stopReason` says whether `text` is an answer.
//! So a turn is a plain spawn and parse, with no watchdog, no transcript
//! forensics, no incident bundle and no auto-resume. Grok also has no
//! verified on-disk rollout, so there is nothing to recover from. The wake
//! loop answers a different question: did the model see its own work.
//!
//! `sandbox` maps honestly to grok's `--sandbox` (unlike claude, where it is
//! ignored). A fresh run with no level gets `read-only`; a resume with no
//! recorded level gets no `--sandbox`, see `run_grok_turn`. A write run does
//! not use `--always-approve` or `bypassPermissions`: those disable approval
//! for everything, where folder trust is scoped to one folder.
//!
//! Grok's observed behaviour and the upstream facts this module relies on are
//! in `reference/grok.md`.

use super::*;
use std::path::{Path, PathBuf};

mod state;

pub(super) use state::{ProfileName, RootSet};

/// Grok's headless result object (`--output-format json`). One JSON object on
/// stdout per run, whatever the outcome; the fields we don't use (usage,
/// requestId, thought) are ignored rather than modelled. The served model and
/// cost are read separately, by `result_served`.
#[derive(serde::Deserialize)]
struct GrokResult {
    #[serde(default)]
    text: String,
    #[serde(rename = "stopReason", default)]
    stop_reason: Option<String>,
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
    /// Grok also prints failures that happen *before* a turn as a typed line on
    /// stdout (`{"type":"error","message":...}`). Every field above is optional,
    /// so such a line parses cleanly as an all-default result; these two carry
    /// the reason that would otherwise be silently discarded.
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    message: Option<String>,
    /// Not read for its value, only as evidence that grok got as far as
    /// running a turn. See `ran_a_turn`. Untyped, so a count of an
    /// unexpected shape does not reject the whole result.
    #[serde(rename = "numTurns", alias = "num_turns", default)]
    num_turns: Option<serde_json::Value>,
}

impl GrokResult {
    /// Whether this object is evidence that a turn actually ran.
    ///
    /// Every field is optional, so *any* JSON object deserializes into an
    /// all-default `GrokResult`. Treating that as "a turn ran but did not
    /// answer" infers the fact from successful parsing rather than from
    /// evidence, and the inference is load-bearing: `NoAnswer` returns `Ok`,
    /// which tells `hrafnar message` the prompt cache was warmed and refreshes the
    /// staleness clock. An unrecognised pre-turn failure would therefore mark a
    /// cold session warm. Requiring one of grok's own result fields keeps that
    /// claim tied to something grok actually said.
    fn ran_a_turn(&self) -> bool {
        self.stop_reason.is_some() || self.session_id.is_some() || self.num_turns.is_some()
    }
}

/// How long `hrafnar` lets a grok shell command run: 20 minutes. Three grok
/// limits are set from it:
/// - the auto-background budget (`GROK_FOREGROUND_BLOCK_BUDGET_MS`, default
///   15s): a command holds the foreground for `min(model's timeout, this)`;
///   the model's timeout may be up to 10h, since production grok always sends
///   `max_timeout_secs` = 10h (`tools/config.rs` `PRODUCTION_MAX_TIMEOUT_SECS`),
///   and is 120s when the model sets none;
/// - the kill cap for a command that *cannot* be backgrounded
///   (`GROK_MAX_FOREGROUND_BLOCK_MS`, default 5 minutes), not the normal path,
///   set so that path gets the same allowance rather than a shorter one;
/// - how long headless grok waits for a backgrounded command after the model's
///   turn ends before killing it (`--background-wait-timeout`, default 600s).
///
/// Long enough for a full gate; short enough that a wedged command cannot hold a
/// run for hours.
pub(crate) const GROK_COMMAND_WAIT_SECS: u64 = 20 * 60;

/// The one `stopReason` that means `text` is an answer. Anything else
/// (`cancelled`, `max_tokens`, ...) means `text` is whatever the model happened
/// to have said when it was cut off: interim commentary, not a result.
const GROK_OK_STOP: &str = "end_turn";

/// How many times `run_grok` will wake a model for a background result it did
/// not read. A model that reads the result and finishes needs one; the cap only
/// stops a model that keeps backgrounding work from looping forever, and
/// hitting it fails the run rather than passing it off as done.
const GROK_MAX_WAKES: u32 = 10;

/// Run grok, and keep waking it until it has read every background result.
///
/// Headless grok ends when the model ends its turn, even if a command the model
/// started is still running in the background: it waits for the command to
/// finish, queues a wake-up message for the model, and exits without running
/// that turn (`headless.rs` has no wake handling). Whether the model waited for
/// its own command first is its choice, and a wrong choice is silent: a run
/// that looks finished, with the build's result never read and no report. So
/// the guarantee is enforced here instead of hoped for: after every turn,
/// grok's own update stream is checked for results the model never saw
/// (`state::unread_background_results`), and if there are any the session
/// is resumed, same sandbox and model, with a prompt that **contains** them
/// (`state::wake_prompt`: each command's exit status and output tail, or a
/// plain "did NOT finish"). Carrying the result rather than pointing at it is
/// what makes delivery independent of the model: a prompt that only told it to
/// go and read the output could be ignored, and the next turn boundary would
/// then look clean. The run returns once a turn ends with nothing unread.
///
/// It fails rather than returns clean whenever the results cannot be vouched
/// for: grok's home or update log cannot be read or parsed (fail closed), or
/// `GROK_MAX_WAKES` is reached (each wake delivers what it names, so the cap
/// only stops a model that keeps starting new background work). It does not
/// wake after a stated failure: grok said why the turn ended, and resending
/// buys the same answer (`Outcome::stated_failure`); that outcome already
/// fails the run. A wake turn that fails to launch keeps the first turn's output and
/// session id rather than dropping both. Verification and wake failures are
/// recorded as `unverified` (persisted as `hrafnar_error`), apart from grok's
/// own stated reason (`turn_error`), and never invent an exit code or relabel
/// a captured answer as interim text.
///
/// There is no overall wall-clock cap: each wake is one model turn plus at
/// most one `GROK_COMMAND_WAIT_SECS` background wait. Each wake is printed,
/// the answer is prefixed with the wake count, and counts, usage, cost and
/// served models cover every turn (`GrokTurn::absorb`). This is codex's
/// auto-resume idea applied to a different gap: codex's is a one-shot retry
/// for a death, grok's a loop until a verifiable condition holds.
pub(super) async fn run_grok(
    launch: &super::LaunchSpec,
    sandbox: Option<&str>,
    prepared: &Prepared,
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
    admission: &Admission,
) -> Result<RunOutput> {
    let session = &launch.start;
    let selection = &launch.settings.selection;
    let project_root = launch.root.as_path();

    selection.validate(Harness::Grok)?;
    session.validate(Harness::Grok)?;
    let session_id = session.id().expect("validated grok identity").as_str();
    let data = &runtime.data;
    // In flight for the whole run, wake turns included. Never offered a pid:
    // grok has no clean way to end a turn, so `hrafnar interrupt` refuses it.
    // What the marker buys is `hrafnar message` seeing the turn in flight and
    // refusing, as its help says, instead of launching a second turn on the
    // session beside this one, and `hrafnar sessions` showing it. A resume
    // marks before launch, including fresh caller-minted identities. If the
    // harness echoes a different identity, the lease holds a marker for both
    // through the wakes, each kept current with the turn's keeper. One lease
    // for the whole run, closed when this function returns however it does.
    let lease = Lease::known(
        session.id().expect("validated grok identity"),
        Harness::Grok,
        project_root,
        data,
        &runtime.run_id,
        runtime.reservation.clone(),
        runtime.predecessor.as_ref(),
    );
    let first = run_grok_turn(
        launch,
        sandbox,
        prepared,
        prepared.trust_grant.is_some(),
        launched,
        runtime,
        admission,
        &lease,
    )
    .await?;
    // A fresh run reports its new id (grok's echo, else the one we minted); a
    // resume was given it. So this is always known.
    let sid = first
        .out
        .session_id
        .clone()
        .unwrap_or_else(|| session_id.to_string());
    if sid != session_id {
        lease.alias(&sid);
    }
    let grok = &prepared.grok;
    let mut run = first;
    let mut wakes = 0;
    // A fresh run's id, minted or echoed, is bound to the launch before a
    // wake resumes it (`crate::claims`). One that cannot be is never woken.
    let fresh = sid != session_id || matches!(session, SessionStart::Fresh { .. });
    let bound = match (&runtime.launch, fresh) {
        (Some(owner), true) => owner.bind_fresh(&sid),
        _ => Ok(()),
    };
    let unbound = bound.is_err();
    if let Err(reason) = bound {
        errln!("grok: {reason}");
        run.out.digest = Some(wake_failure(&mut run.out, reason));
    }
    loop {
        if unbound {
            break;
        }
        // Fail closed: a run whose results cannot be checked is not a run
        // whose results were seen.
        let pending = match grok.wake_check(&sid) {
            state::WakeCheck::Clean => break,
            state::WakeCheck::Unread(pending) => pending,
            state::WakeCheck::Unverifiable(reason) => {
                let reason = format!("could not verify grok's background results: {reason}");
                errln!("grok: {reason}");
                run.out.digest = Some(wake_failure(&mut run.out, reason));
                break;
            }
        };
        // A failed turn is not fixed by waking, whether grok stated a reason or
        // hrafnar found its stop reason missing. The outcome already fails it.
        if run.out.outcome.explained_failure() {
            break;
        }
        // A signal can arrive after this turn but before we wake it. Do not
        // start another turn just to have the keeper shut it down. Preserve
        // the answer, but fail the run because its background results stayed
        // unread. This notification snapshot selects the wake result policy;
        // it does not authorize a launch. Run::spawn still uses the lifecycle's
        // admission gate if stop arrives after this check.
        if runtime.lifecycle.stop_requested() {
            let reason = "grok wake-up not launched: hrafnar was signalled to stop".to_string();
            errln!("grok: {reason}");
            run.out.digest = Some(wake_failure(&mut run.out, reason));
            break;
        }
        // A wake resumes the same session: never beside processes or nested
        // runs the turns so far left unconfirmed.
        if let Err(why) = super::settled_so_far(runtime).await {
            let reason = format!("grok wake-up not launched: {why}");
            errln!("grok: {reason}");
            run.out.digest = Some(wake_failure(&mut run.out, reason));
            break;
        }
        let names: Vec<String> = pending.iter().map(state::Unread::id).collect();
        if wakes == GROK_MAX_WAKES {
            let reason = format!(
                "grok still had unread background results after {GROK_MAX_WAKES} wake-ups: {}",
                names.join(", ")
            );
            errln!("grok: {reason}; giving up on session {sid}");
            run.out.digest = Some(wake_failure(&mut run.out, reason));
            break;
        }
        wakes += 1;
        errln!(
            "grok: session {sid} ended its turn with unread background results ({}); \
             resuming it with them (wake {wakes}/{GROK_MAX_WAKES})",
            names.join(", ")
        );
        // Same sandbox (grok refuses a different one on resume) and model; no
        // `--trust` (granted on the first turn if it was needed); no launch
        // signal (the lock was released when the first turn spawned).
        let prompt = state::wake_prompt(&pending);
        let wake = match SessionId::parse(&sid) {
            Ok(id) => SessionStart::Resume(id),
            Err(e) => {
                run.out.digest = Some(wake_failure(
                    &mut run.out,
                    format!("invalid wake session id: {e}"),
                ));
                break;
            }
        };
        let wake_launch = super::LaunchSpec {
            start: wake,
            prompt,
            ..launch.clone()
        };
        let next = match run_grok_turn(
            &wake_launch,
            sandbox,
            prepared,
            false,
            None,
            runtime,
            admission,
            &lease,
        )
        .await
        {
            Ok(next) => next,
            Err(e) => {
                // Keep what the run already has: `invoke` drops the session id
                // on `Err`, which would cost the sidecar row and any resume.
                let reason = format!("wake-up turn for session {sid} failed: {e:#}");
                errln!("grok: {reason}");
                // The wake may have run and spent before it failed, and
                // nothing it printed was read: the run's counts are
                // unknown, not the earlier turns' subtotal.
                run.turns = None;
                run.usage = None;
                run.out.digest = Some(wake_failure(&mut run.out, reason));
                break;
            }
        };
        run.absorb(next);
    }
    let mut out = run.finish();
    if wakes > 0 {
        out.text = format!(
            "(grok woken {wakes} time(s) to read background results it had not waited for)\n{}",
            out.text
        );
    }
    Ok(out)
}

/// Mark a verification failure without rewriting the harness's answer,
/// stated reason, or observed process status, and return the digest the run
/// keeps. No digest from `run_grok_turn` means it captured an answer and
/// observed a successful exit.
fn wake_failure(run: &mut RunOutput, reason: String) -> Digest {
    run.outcome.unverified = Some(reason);
    run.digest
        .take()
        .unwrap_or_else(|| status_digest(crate::process::Exit::Code(0)))
}

/// One grok turn's output with its counts, which a clean answer carries no
/// digest for, and the running total over a run's wake turns.
/// The counts are exact or `None`: one turn whose count or usage is unknown,
/// or a sum that overflows, makes the run's unknown, never a subtotal.
struct GrokTurn {
    out: RunOutput,
    turns: Option<u32>,
    usage: Option<Usage>,
}

impl GrokTurn {
    /// Fold in the next wake turn of the *same* run. Sequential-continuation
    /// rules, which is why this is grok's and not a general `RunOutput`
    /// operation (an automatic recovery has other identity and
    /// outcome rules): the wake's text, outcome and digest replace the
    /// earlier turn's whole (an outcome is never assembled from two turns);
    /// the session id stays the first turn's (a wake resumes that session),
    /// counts and usage sum, served models union, costs sum where known, and
    /// every turn's leftovers stay on the run.
    fn absorb(&mut self, next: GrokTurn) {
        self.turns = self
            .turns
            .zip(next.turns)
            .and_then(|(a, b)| a.checked_add(b));
        self.usage = self
            .usage
            .take()
            .zip(next.usage)
            .and_then(|(sum, next)| sum.checked_add(&next));
        let mut next_out = next.out;
        let mut served = std::mem::take(&mut self.out.served);
        served.merge(std::mem::take(&mut next_out.served));
        let mut leftovers = std::mem::take(&mut self.out.leftovers);
        leftovers.merge(std::mem::take(&mut next_out.leftovers));
        // A wake that shows no model work neither erases an earlier one's
        // evidence nor moves it.
        let model_evidence = self.out.model_evidence.max(next_out.model_evidence);
        self.out = RunOutput {
            session_id: self.out.session_id.take(),
            served,
            leftovers,
            model_evidence,
            ..next_out
        };
    }

    /// The run's output. Whatever digest it ends with, including one a wake
    /// failure created, describes the whole run, not its last grok process.
    fn finish(mut self) -> RunOutput {
        if let Some(d) = self.out.digest.as_mut() {
            d.turns = self.turns;
            d.usage = self.usage;
        }
        self.out
    }
}

/// One grok process: a single headless turn.
#[allow(clippy::too_many_arguments)]
async fn run_grok_turn(
    launch: &super::LaunchSpec,
    // Prepared selector: never reconstruct this from requested permissions,
    // including on a wake whose request still describes a fresh workspace.
    sandbox: Option<&str>,
    prepared: &Prepared,
    trust: bool,
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
    admission: &Admission,
    lease: &Lease,
) -> Result<GrokTurn> {
    // Grok prints one result at the end, with no time for the model's last
    // response, so a turn that shows model work is stamped at its start: the
    // only moment known not to be later than the cache write.
    let started_epoch = now_epoch_secs();
    let grok = &prepared.grok;
    let session = &launch.start;
    let selection = &launch.settings.selection;
    let env = launch.settings.env.as_ref();
    let prompt = launch.prompt.as_str();
    let project_root = launch.root.as_path();
    selection.validate(Harness::Grok)?;
    session.validate(Harness::Grok)?;
    // Grok takes no prompt on stdin: `-p` requires a value and `-p -` is read
    // literally as a one-character prompt. `--prompt-file` is the equivalent
    // escape from shell argument length limits, so the prompt goes via a temp
    // file instead of a pipe.
    let prompt_path = new_temp_file("grok-prompt")?;
    std::fs::write(&prompt_path, prompt)
        .with_context(|| format!("failed to write grok prompt file {prompt_path}"))?;
    let _prompt_file = RemoveOnDrop(prompt_path.clone());

    let session_id = session
        .id()
        .expect("validated caller-minted identity")
        .as_str();
    let fresh_id = match session {
        SessionStart::Fresh { id } => id.as_ref().map(|id| id.as_str().to_string()),
        SessionStart::Resume(_) => None,
    };

    let mut args: Vec<String> = if let Some(ref id) = fresh_id {
        vec!["--session-id".to_string(), id.clone()]
    } else {
        vec!["--resume".to_string(), session_id.to_string()]
    };
    args.push("--prompt-file".to_string());
    args.push(prompt_path.clone());
    args.push("--output-format".to_string());
    args.push("json".to_string());
    args.push("--permission-mode".to_string());
    args.push("dontAsk".to_string());
    // Unlike claude, grok has a real filesystem sandbox on the same axis as
    // codex's, so the profile field maps honestly and the default still holds:
    // a run with no profile cannot modify files.
    //
    // Except on a resume with no recorded level (a sidecar row without
    // sandbox fields): grok fixes a session's profile
    // for its lifetime and refuses an explicit `--sandbox` that differs from the
    // saved one (`resolve_startup_sandbox`: explicit + saved, different =>
    // `Conflict`), while no flag applies the saved one, so forcing `read-only`
    // there would make every such write session unresumable. Omitting the flag defers to
    // what the session already had; no trust or root setup happens, because
    // there is nothing recorded to say the session writes.
    if let Some(level) = sandbox {
        args.push("--sandbox".to_string());
        args.push(level.to_string());
    }
    // Grok's own (hidden, headless-honoured) grant: records the project in
    // `trusted_folders.toml` under grok's key and lock before the turn starts.
    // Without it every edit in an untrusted folder cancels the turn under
    // `dontAsk`. Passed only when the project has no decision yet, and
    // announced by adapter preparation, which has also refused the cases where the grant
    // would be wrong (see `prepare_grok_write`).
    if trust {
        args.push("--trust".to_string());
    }
    args.extend_from_slice(selection.args());
    // When the model ends its turn with a command still in the background,
    // headless grok waits for it, by default only 600s, then kills it
    // (`reap_pending_background_tasks`). Raised to the same wait as a foreground
    // command, so a build the model walked away from still finishes and leaves
    // its output for the wake-up turn `run_grok` then gives the model. Hidden
    // but headless-honoured (`cli.rs` `background_wait_timeout_secs`).
    args.push("--background-wait-timeout".to_string());
    args.push(GROK_COMMAND_WAIT_SECS.to_string());

    // Keep shell commands in the foreground until they finish. Grok moves any
    // command that blocks longer than 15s to the background, and headless `-p`
    // then only waits for it to *finish* before exiting; it never gives the
    // model another turn to read the result (`headless.rs`: exits once
    // `pending_bg` is empty). So a model that ends its turn on a build over
    // 15s loses the build's result, and the run looks finished with no
    // report (observed, see `reference/grok.md`). The switch itself (`toolset.bash.auto_background_on_timeout`) is
    // config.toml-only and not on the `GROK_CONFIG` allowlist, and turning it
    // off would *kill* commands at a 5-minute cap instead, so the budgets are
    // raised per run through grok's own env overrides: the auto-background
    // budget (`GROK_FOREGROUND_BLOCK_BUDGET_MS`, terminal.rs) and the
    // non-backgroundable cap (`GROK_MAX_FOREGROUND_BLOCK_MS`, bash/mod.rs), both
    // to `GROK_COMMAND_WAIT_SECS`. A command then blocks until it exits or hits
    // the timeout the model asked for (120s when it asks for none). That keeps
    // most commands in the foreground but cannot guarantee it (the model
    // chooses the timeout), which is why `run_grok` also wakes the model for any
    // result it missed. Set before the profile env so a profile can restate
    // either.
    let wait_ms = (GROK_COMMAND_WAIT_SECS * 1000).to_string();
    let spec = ProcessSpec::new(
        admission,
        args,
        project_root,
        &[
            ("GROK_FOREGROUND_BLOCK_BUDGET_MS", wait_ms.clone()),
            ("GROK_MAX_FOREGROUND_BLOCK_MS", wait_ms),
        ],
        env,
        &[],
        Stdin::Null,
    );
    // Re-checked immediately before spawn. `check_trust` in preparation and grok's
    // own grant are two separate reads of the store, and grok's grant overwrites
    // a `trusted = false`, so a "no" recorded between them (by the operator, or
    // another grok) would be overturned. This cannot close that race from
    // outside grok, which offers no "grant unless declined" operation; it
    // shrinks the window from the whole setup to the time grok takes to start.
    if trust {
        prepared.check_grant_target(project_root)?;
    }
    // The lifecycle checks the stop channel immediately before launch, and
    // records this turn's keeper on the run's lease (every marker it holds)
    // before grok starts. Grok is not interruptible, so the run has no stop
    // arm: the signal supervisor terminates its keeper.
    let (mut run, pipes) = Run::spawn(
        Harness::Grok,
        &spec,
        session,
        LeaseUse::Shared(lease.clone()),
        runtime,
    )?;
    // Read while the run goes, not after: the keeper is reaped only once the
    // teardown is done, and a reader started late could leave grok blocked on
    // a full pipe.
    let stdout_shared = new_shared_buf();
    let stderr_shared = new_shared_buf();
    let stdout_task = tokio::spawn(read_capped(
        pipes.stdout,
        STDOUT_CAPTURE_CAP,
        std::sync::Arc::clone(&stdout_shared),
    ));
    let stderr_task = tokio::spawn(read_capped(
        pipes.stderr,
        STDERR_CAPTURE_CAP,
        std::sync::Arc::clone(&stderr_shared),
    ));
    run.track(&stdout_task);
    run.track(&stderr_task);
    run.launch(launched).await?;
    run.wait(std::future::pending::<()>()).await;
    let ended = run.finish().await;
    let leftovers = ended.leftovers;
    // `Unknown` when the keeper could not report it; what grok printed still
    // stands, and the ledger fails the command for the unknown teardown.
    let status = ended.status;
    let stdout_buf = collect_reader(
        stdout_task,
        &stdout_shared,
        runtime.drain_grace,
        "grok stdout",
    )
    .await;
    let stderr_buf = collect_reader(
        stderr_task,
        &stderr_shared,
        runtime.drain_grace,
        "grok stderr",
    )
    .await;
    let stdout = String::from_utf8_lossy(&stdout_buf).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_buf).into_owned();
    // A failed `--trust` grant is printed only to stderr, which is otherwise
    // read only when interpreting an error, so it would stay invisible on any
    // turn that happened not to edit, and the next run would be untrusted.
    if trust {
        for line in state::trust_failures(&stderr) {
            errln!("warning: grok --trust: {line}");
        }
    }
    // A fresh run reports grok's echoed ID or the UUID we requested, so a
    // future grok that reassigns it cannot orphan the session. A resume reports
    // the requested ID too, so output can name the session while resume
    // recording continues to use that same caller-known ID.
    // Where to look for the event log if grok does not echo an id.
    let lookup_id = fresh_id.clone().unwrap_or_else(|| session_id.to_string());
    let keep_id = |echoed: Option<String>| session.result_id(echoed);
    let served = result_served(&stdout);
    let counts = grok_counts(&stdout);
    let (turns, usage) = (counts.turns, counts.usage);
    let with_usage = |digest: Digest| Digest {
        turns,
        usage: usage.clone(),
        ..digest
    };
    // Tokens the model generated in this process; input tokens alone could
    // be counted for a request that failed before the model answered.
    let model_evidence = counts.generated.then_some(started_epoch);

    let run = match interpret_grok_output(&stdout, &stderr)? {
        GrokOutcome::Answered(answer) => RunOutput {
            text: answer.text,
            outcome: Outcome::answered(Answer::Captured),
            model_evidence,
            session_id: keep_id(answer.session_id),
            harness_home: None,
            transcript_span: None,
            served,
            leftovers,
            // A real answer from a process that nonetheless exited non-zero is
            // still a real answer, but the status is worth surfacing rather
            // than discarding: it is the only sign that something went wrong
            // after the turn finished.
            digest: answered_status_digest(status).map(with_usage),
        },
        GrokOutcome::NoAnswer {
            reason,
            hrafnar_error,
            stopped,
            text,
            session_id,
        } => {
            // The result object says only `cancelled`; grok's own event log
            // says why, and folder trust is the cause worth naming outright.
            let cause = {
                let sid = session_id.as_deref().unwrap_or(&lookup_id);
                state::session_events(&grok.home, sid)
                    .as_deref()
                    .and_then(state::cancel_cause)
            };
            let untrusted = grok.untrusted_hint(project_root);
            let reason = explain_grok_no_answer(reason, cause.as_ref(), untrusted.as_deref());
            let outcome = if hrafnar_error {
                Outcome::no_answer().unverified(reason)
            } else {
                Outcome::no_answer().stated(reason)
            };
            let outcome = match stopped {
                Some(stop) => outcome.stop(stop),
                None => outcome,
            };
            RunOutput {
                text,
                outcome,
                model_evidence,
                session_id: keep_id(session_id),
                harness_home: None,
                transcript_span: None,
                digest: Some(with_usage(status_digest(status))),
                served,
                leftovers,
            }
        }
    };
    // Turn and token counts go back separately: a clean answer carries no
    // digest, and `run_grok` needs every turn's counts to describe the run.
    Ok(GrokTurn {
        out: run,
        turns,
        usage,
    })
}

/// Extend grok's bare stop reason with what its event log and folder trust
/// say. Pure so the wording is tested without a grok home.
fn explain_grok_no_answer(
    reason: String,
    cause: Option<&state::CancelCause>,
    untrusted: Option<&str>,
) -> String {
    let mut out = reason;
    if let Some(cause) = cause {
        out.push_str(&format!("; {cause}"));
    }
    if let Some(untrusted) = untrusted {
        out.push_str(&format!("; {untrusted}"));
    }
    out
}

/// One grok process's counts, each read on its own from the result object
/// so that one unreadable field does not take the others with it.
///
/// Every figure here is that process's own prompt, never the session's
/// running total, on a resumed process too: grok builds the result from a
/// per-prompt usage ledger that starts empty in each process and resets at
/// every prompt (grok-build `ChatState.prompt_usage`, reset by
/// `increment_prompt_index`; checked in the 1.0.38, 1.0.41 and 1.0.45
/// sources). That is why `GrokTurn::absorb` sums wake turns and
/// `Harness::digest_usage_is_session_total` is false for grok.
#[derive(Debug, Default, PartialEq)]
struct GrokCounts {
    /// `numTurns`; `None` when absent or not a count.
    turns: Option<u32>,
    /// The token usage mapped onto the codex-shaped `Usage`: codex's
    /// `input_tokens` includes the cached part, so grok's separately reported
    /// cache reads and cache writes, disjoint from its `input_tokens`, are
    /// added back in. `None` unless all five counters are readable (grok's
    /// result projection prints all five, zeros included), and `None` when
    /// grok marks the usage incomplete: a missing or short figure is
    /// unknown, never zero or a lower bound.
    usage: Option<Usage>,
    /// The model generated tokens: positive output or reasoning, read even
    /// when the rest of the usage is not.
    generated: bool,
}

fn grok_counts(stdout: &str) -> GrokCounts {
    let Ok(serde_json::Value::Object(raw)) = serde_json::from_str(stdout.trim()) else {
        return GrokCounts::default();
    };
    let turns = raw
        .get("numTurns")
        .or_else(|| raw.get("num_turns"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    let counter = |key: &str| {
        raw.get("usage")
            .and_then(|u| u.get(key))
            .and_then(serde_json::Value::as_u64)
    };
    let (input, cache_creation, cache_read, output, reasoning) = (
        counter("input_tokens"),
        counter("cache_creation_input_tokens"),
        counter("cache_read_input_tokens"),
        counter("output_tokens"),
        counter("reasoning_tokens"),
    );
    let generated = output.is_some_and(|n| n > 0) || reasoning.is_some_and(|n| n > 0);
    // Grok flags a bill it knows to be short (a subagent's spend that never
    // folded in, a drain that timed out) with `usage_is_incomplete`; its
    // counters are then a lower bound, so the usage is unknown. `numTurns`
    // is still the count of main-loop calls grok recorded, read as is.
    let incomplete = raw.get("usage_is_incomplete") == Some(&serde_json::Value::Bool(true));
    let usage = (|| {
        if incomplete {
            return None;
        }
        Usage::from_parts(input?, cache_creation?, cache_read?, output?, reasoning?)
    })();
    GrokCounts {
        turns,
        usage,
        generated,
    }
}

/// A grok run that produced a real answer.
#[derive(Debug)]
struct GrokAnswer {
    text: String,
    session_id: Option<String>,
}

/// Decide whether a finished grok run produced an answer, from its streams
/// alone.
///
/// Two distinct failures have to stay distinguishable, because the operator's
/// next move differs. A run that never reached a turn at all (unknown model,
/// missing session, auth failure) prints a bare message and no result object:
/// nothing ran, so nothing was spent. A run that reached a turn and was cut off
/// emits a full result object whose `text` is whatever the model had said at
/// that moment: interim commentary, not a result. That second shape is exactly
/// the one that cost so much effort on codex, where it is indistinguishable
/// from a real answer without going to the rollout; grok labels it itself via
/// `stopReason`, so this takes it at face value rather than re-deriving it. The
/// commentary is carried in the error text (it is often the only clue about
/// what the run was doing), but it never becomes the response.
fn interpret_grok_output(stdout: &str, stderr: &str) -> Result<GrokOutcome> {
    let Ok(result) = serde_json::from_str::<GrokResult>(stdout.trim()) else {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        anyhow::bail!("grok produced no result object: {detail}");
    };

    // A typed error line is well-formed JSON, so it survives the parse above as
    // an empty result. Check it before `stopReason`, or the reason grok gave is
    // replaced by the generic "no stop reason" complaint.
    if result.kind.as_deref() == Some("error") {
        let detail = result.message.as_deref().unwrap_or(stdout.trim());
        anyhow::bail!("grok reported an error: {detail}");
    }

    // Nothing here identifies this as a result object, so it is not evidence a
    // turn ran; treat it like any other pre-turn failure.
    if !result.ran_a_turn() {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        anyhow::bail!("grok produced no recognisable result: {detail}");
    }

    let stop = result.stop_reason.as_deref().unwrap_or("missing");
    if stop != GROK_OK_STOP {
        return Ok(GrokOutcome::NoAnswer {
            reason: format!("grok ended the turn without an answer (stopReason: {stop})"),
            hrafnar_error: result.stop_reason.is_none(),
            stopped: result.stop_reason.as_deref().map(|raw| {
                let kind = if raw == "cancelled" {
                    StopKind::Cancelled
                } else {
                    StopKind::Other
                };
                Stop::new(kind, raw)
            }),
            // Whatever the model had said when it was cut off. Kept because it
            // is all there is and often the only clue about what the run was
            // doing; the digest, not this text, is what says it is not an
            // answer.
            text: result.text,
            session_id: result.session_id,
        });
    }

    Ok(GrokOutcome::Answered(GrokAnswer {
        text: result.text,
        session_id: result.session_id,
    }))
}

/// What a finished grok run amounts to. An `Err` alongside these two means the
/// run never got as far as a turn at all.
///
/// `NoAnswer` is `Ok`, not `Err`, for the same reason codex returns a death
/// outcome as `Ok`. `invoke` forces `session_id: None` on every error path,
/// which would drop the id of the cut-off turn, the one most worth resuming.
/// And only an `Ok` turn writes the row whose model evidence moves
/// `hrafnar message`'s cold-cache clock, so a turn that ran and warmed the
/// cache would leave the clock stale and get the next message refused. The
/// run still fails: an outcome with no answer
/// makes `Outcome::failed` true, so the process exits 1 whatever grok's exit
/// code, and the digest's `turn_error` or `hrafnar_error` keeps the reason.
#[derive(Debug)]
enum GrokOutcome {
    Answered(GrokAnswer),
    /// A turn ran and either grok stated a non-answer or omitted its stop reason.
    NoAnswer {
        reason: String,
        /// `true` when hrafnar inferred a failure because grok omitted the
        /// field that says how its turn ended.
        hrafnar_error: bool,
        /// The stated `stopReason`, classified. `cancelled` stays a plain
        /// cancellation even when grok's event log names `max_turns`: that
        /// lookup scans the whole session log, so it can return an earlier
        /// turn's cause, good enough for prose and not for a verdict.
        stopped: Option<Stop>,
        text: String,
        session_id: Option<String>,
    },
}

/// How a grok run that may write is launched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GrokWrite {
    /// A fresh write run: roots derived, launched under the `hrafnar-ws-*`
    /// profile named for them.
    Fresh,
    /// A resume of a session created under a `hrafnar-ws-*` profile: the same
    /// profile, with the roots recorded with the session. Grok fixes a
    /// session's sandbox profile for its lifetime and refuses a different
    /// `--sandbox` on resume (`resolve_startup_sandbox` returns `Conflict`).
    Resume(ProfileName),
    /// A resume of a session recorded under grok's built-in `workspace`. Grok
    /// pins a session's profile, so it can only continue as it began: trusted,
    /// but without the extra roots.
    BuiltinWorkspace,
}

/// What `prepare_grok_write` decided.
#[derive(Debug, Default)]
pub(super) struct GrokPrepared {
    /// The `hrafnar-ws-*` profile to launch under, when the run uses one.
    pub(super) profile: Option<RootSet>,
    /// The trust key `--trust` will grant, when the project had no decision
    /// yet. `None` when it was already trusted: no flag, no grant, nothing to
    /// announce.
    pub(super) trust_grant: Option<PathBuf>,
}

/// Get grok's own config ready for a write run.
///
/// Trust is granted by grok (`--trust`, grok's own key and lock), and only when
/// the project has no decision yet: a grant is a **permanent**, host-wide
/// decision in `trusted_folders.toml`, and it means more than "may edit": grok's
/// folder trust gates whether the repo's own `.grok` MCP/LSP config may spawn
/// servers (`trust.rs` module docs), so from then on every grok session there,
/// interactive ones included, runs that config without asking. It is therefore
/// announced on the run that makes it, and recorded in the sidecar as
/// `grok_trust` only once a post-run read of the store shows it
/// (`Prepared::verify_trust`), because passing `--trust` is not proof that
/// grok saved it. `check_trust` refuses the cases where the grant would be
/// wrong.
///
/// Granting is accepted because a profile asking for `workspace-write`, from
/// the project's `.hrafnar.toml` or the global config, is the operator's
/// opt-in to letting an agent change this repo; making a human repeat that
/// in grok's TUI buys nothing. Grok's own `--trust` is used rather than
/// `hrafnar` writing `trusted_folders.toml`, so the entry uses grok's key and
/// lock and cannot land where grok never looks.
///
/// A setup failure (unparseable file, edited profile, declined trust,
/// symlink, grok worktree, roots not matching the recorded profile) is a
/// launch `Err`, because running anyway reproduces the build-lock and
/// cancellation failures more expensively.
///
/// Creating a profile is printed, because it edits the operator's file and an
/// edit nobody saw is the ambient widening the rest of this file refuses; an
/// existing profile is silent: it was announced when it was made.
fn prepare_grok_write(
    kind: &GrokWrite,
    project_root: &Path,
    roots: &RootSet,
    grok: &state::Grok,
) -> Result<GrokPrepared> {
    // Validate recorded binding before announcing trust or writing a profile.
    let name = match kind {
        GrokWrite::BuiltinWorkspace => None,
        GrokWrite::Fresh => Some(roots.profile_name()),
        GrokWrite::Resume(name) => {
            // The recorded roots must be the set the session's profile is named
            // for; anything else is a row edited by hand or a record from a
            // different run, and launching would grant a set nobody recorded.
            if roots.profile_name() != *name {
                anyhow::bail!(
                    "the roots recorded with this session do not match its grok \
                     sandbox profile `{name}`; start a fresh run"
                );
            }
            Some(name.clone())
        }
    };
    let mut prepared = GrokPrepared::default();
    let (key, trust) = grok.check_trust(project_root)?;
    if trust == state::Trust::Undecided {
        errln!(
            "grok: trusting {} permanently in {}: a write run's edits are cancelled in \
             an untrusted folder; grok will also run this repo's .grok MCP/LSP config \
             without asking from now on",
            key.display(),
            grok.home.join("trusted_folders.toml").display()
        );
        prepared.trust_grant = Some(key);
    }
    let Some(name) = name else {
        return Ok(prepared);
    };
    // Recreated on resume if someone deleted it: the name pins the exact set,
    // so recreating it grants nothing the session did not already have.
    if grok.ensure_profile(roots)? {
        errln!(
            "grok: created sandbox profile `{name}` in {} (writable roots: {})",
            grok.home.join("sandbox.toml").display(),
            if roots.paths().is_empty() {
                "none beyond grok's workspace".to_string()
            } else {
                roots.paths().join(", ")
            }
        );
    }
    prepared.profile = Some(roots.clone());
    Ok(prepared)
}

/// Prepared adapter state. The grant remains provisional until the post-run
/// store read; neither preparation nor passing --trust proves persistence.
///
/// `Grok` is resolved once per invocation, before any launch, and reused for
/// write setup, every wake, cancellation hints, the pre-grant check and the
/// post-run check. Every launch needs a resolvable absolute grok home,
/// read-only and inherited-selector ones included, because a turn whose
/// background results cannot be checked fails anyway; refusing before spawn
/// is cheaper. The resolved paths are a snapshot, not a frozen child
/// environment: profile `HOME`/`GROK_HOME` still layer over the process
/// environment through `ProcessSpec`.
///
/// The post-run check runs after the wake loop and its teardown return,
/// including on a returned error; cancellation or panic promises neither the
/// check nor a record. It records only a trusted decision on the key the
/// grant announced, so a trusted replacement workspace is not taken as proof.
/// Each check reads the store afresh: grok may have written it since.
pub(super) struct Prepared {
    grok: state::Grok,
    trust_grant: Option<PathBuf>,
    verified_grant: Option<String>,
}

pub(super) async fn prepare(
    launch: &super::LaunchSpec,
    plan: &mut super::permissions::PermissionPlan,
) -> Result<Prepared> {
    let grok = state::Grok::resolve(launch.settings.env.as_ref())?;
    let mut prepared = Prepared {
        grok,
        trust_grant: None,
        verified_grant: None,
    };
    if let Some(kind) = plan.permissions.write_setup() {
        let root = launch.root.clone();
        let roots = RootSet::new(&plan.paths);
        let state = prepared.grok.clone();
        // Blocking: file I/O plus a `flock` another `hrafnar` may hold.
        let write =
            tokio::task::spawn_blocking(move || prepare_grok_write(&kind, &root, &roots, &state))
                .await
                .map_err(|e| anyhow::anyhow!("grok setup task failed: {e}"))??;
        if let Some(name) = write.profile {
            plan.grok_profile(name);
        }
        prepared.trust_grant = write.trust_grant;
    }
    Ok(prepared)
}

impl Prepared {
    pub(super) async fn run(
        &mut self,
        launch: &super::LaunchSpec,
        sandbox: Option<&str>,
        launched: Option<LaunchSignal>,
        runtime: &HarnessRuntime,
        admission: &Admission,
    ) -> Result<RunOutput> {
        let result = run_grok(launch, sandbox, self, launched, runtime, admission).await;
        self.verify_trust(&launch.root);
        result
    }

    /// Only a turn passing --trust needs this extra admission check. Turns
    /// without a grant leave trust enforcement to Grok itself.
    fn check_grant_target(&self, root: &Path) -> Result<()> {
        let (current, _) = self.grok.check_trust(root)?;
        if self.trust_grant.as_deref() != Some(current.as_path()) {
            anyhow::bail!(
                "grok trust key changed before granting trust; refusing launch for {}",
                root.display()
            );
        }
        Ok(())
    }

    fn verify_trust(&mut self, root: &Path) {
        self.verified_grant = None;
        if let Some(key) = &self.trust_grant {
            match self.grok.observe_trust(root) {
                Ok((current, _)) if current != *key => {
                    errln!(
                        "warning: grok trust key changed from {} to {}; no durable grant recorded",
                        key.display(),
                        current.display()
                    );
                }
                Ok((_, decision)) => match decision {
                    state::Trust::Trusted => {
                        self.verified_grant = Some(key.to_string_lossy().into_owned());
                    }
                    state::Trust::Declined => {
                        errln!(
                            "warning: grok folder {} is explicitly untrusted; no durable grant recorded",
                            key.display()
                        );
                    }
                    state::Trust::Undecided => {
                        errln!(
                            "warning: grok --trust did not durably trust {}; the next write run there will try again",
                            key.display()
                        );
                    }
                },
                Err(e) => {
                    errln!(
                        "warning: could not verify grok trust for {}: {e:#}; no durable grant recorded",
                        key.display()
                    );
                }
            }
        }
    }

    pub(super) fn record(&self, result: &mut HarnessResult) {
        result.grok_trust = self.verified_grant.clone();
    }
}

#[cfg(test)]
mod tests;
