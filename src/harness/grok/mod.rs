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
//! So there is no watchdog, no answer recovery, no incident bundle and no
//! auto-resume. What a result cannot say is whether a turn ran when grok
//! printed none, which is read from grok's event log (`state::EventScope`).
//! The wake loop answers a different question: did the model see its own work.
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

/// The grok home a child of this process opens with no env of its own, and
/// the one it opens with `GROK_HOME` empty, which grok reads as unset.
pub(super) fn homes() -> (Option<PathBuf>, Option<PathBuf>) {
    let home = |env| state::Grok::resolve(env).ok().map(|grok| grok.home);
    let unset = std::collections::BTreeMap::from([("GROK_HOME".to_owned(), String::new())]);
    (home(None), home(Some(&unset)))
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

const GROK_CANCELLED: &str = "cancelled";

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
/// wake a turn that ended without an answer: grok said why, and resending
/// buys the same answer (`Outcome::stated_failure`), or it died, and a death
/// is never resumed; that outcome already fails the run. A wake whose turn
/// never started keeps the first turn's output and session id rather than
/// dropping both; one that ran and failed is how the run ended
/// (`GrokTurn::absorb`). A failed verification and a wake that never started
/// are recorded as `unverified` (persisted as `hrafnar_error`), apart from
/// grok's own stated reason (`turn_error`), and never relabel a captured
/// answer as interim text.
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
) -> Result<RunOutput, NotEstablished> {
    let session = &launch.start;
    let selection = &launch.settings.selection;
    let project_root = launch.root.as_path();

    selection
        .validate(Harness::Grok)
        .map_err(NotEstablished::before_spawn)?;
    session
        .validate(Harness::Grok)
        .map_err(NotEstablished::before_spawn)?;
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
    let lease = Lease::known_as(
        session.id().expect("validated grok identity"),
        Harness::Grok,
        project_root,
        data,
        &runtime.run_id,
        runtime.reservation.clone(),
        runtime.predecessor.as_ref(),
        None,
        Some(&prepared.grok.home),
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
    // wake resumes it (`crate::claims`). One that cannot be is never woken,
    // and neither is a turn without an answer, which `invoke` binds.
    let fresh = sid != session_id || matches!(session, SessionStart::Fresh { .. });
    let bound = match (&runtime.launch, fresh && run.out.outcome.has_answer()) {
        (Some(owner), true) => owner.bind_fresh(&sid),
        _ => Ok(()),
    };
    let unbound = bound.is_err();
    if let Err(reason) = bound {
        errln!("grok: {reason}");
        run.out.digest = Some(wake_failure(&mut run.out, reason));
    }
    loop {
        // A turn without an answer already fails the run, and no wake mends
        // it. Its update log is not checked either: a process that died can
        // leave it torn, which would add a second diagnosis to the real one.
        if unbound || !run.out.outcome.has_answer() {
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
        // A signal can arrive after this turn but before we wake it. Do not
        // start another turn just to have the keeper shut it down. Preserve
        // the answer, but fail the run because its background results stayed
        // unread. This notification snapshot selects the wake result policy;
        // it does not authorize a launch. Run::spawn still uses the lifecycle's
        // admission gate if stop arrives after this check.
        if runtime.lifecycle.stop_requested() {
            let cause = runtime.lifecycle.stop_cause();
            let reason = format!("grok wake-up not launched: {cause}");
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
        errln!(
            "grok: session {sid} ended its turn with unread background results ({}); \
             resuming it with them (wake {}/{GROK_MAX_WAKES})",
            names.join(", "),
            wakes + 1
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
            prompt: prompt.into(),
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
            Err(NotEstablished { error, process, .. }) => {
                // Nothing shows this wake's turn ran, so what the run already
                // has stands: `invoke` drops the session id on `Err`, which
                // would cost the sidecar row and any resume. What the wake's
                // process left behind stays on the run.
                if let Some(spawned) = process {
                    run.out.leftovers.merge(spawned.leftovers);
                }
                let reason = format!("wake-up turn for session {sid} failed: {error:#}");
                errln!("grok: {reason}");
                // That is no proof it did not run: the event log can have
                // been unreadable. The run's counts are unknown, not the
                // earlier turns' subtotal.
                run.turns = None;
                run.usage = None;
                run.out.digest = Some(wake_failure(&mut run.out, reason));
                break;
            }
        };
        wakes += 1;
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
    /// earlier turn's whole (an outcome is never assembled from two turns),
    /// but a wake without an answer does not cost what was written before it:
    /// that text follows its own, marked as the earlier turn's;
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
        if !next_out.outcome.has_answer() && !self.out.text.trim().is_empty() {
            if next_out.text.trim().is_empty() {
                next_out.text = next_out.outcome.placeholder(Harness::Grok);
            }
            next_out.text.push_str(&format!(
                "\n\n(written before that wake-up)\n{}",
                self.out.text
            ));
        }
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
        if !self.out.outcome.has_answer() && self.out.text.trim().is_empty() {
            self.out.text = self.out.outcome.placeholder(Harness::Grok);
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
) -> Result<GrokTurn, NotEstablished> {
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
    selection
        .validate(Harness::Grok)
        .map_err(NotEstablished::before_spawn)?;
    session
        .validate(Harness::Grok)
        .map_err(NotEstablished::before_spawn)?;
    // Grok takes no prompt on stdin: `-p` requires a value and `-p -` is read
    // literally as a one-character prompt. `--prompt-file` is the equivalent
    // escape from shell argument length limits, so the prompt goes via a temp
    // file instead of a pipe.
    let prompt_path = new_temp_file("grok-prompt").map_err(NotEstablished::before_spawn)?;
    std::fs::write(&prompt_path, prompt)
        .with_context(|| format!("failed to write grok prompt file {prompt_path}"))
        .map_err(NotEstablished::before_spawn)?;
    let _prompt_file = RemoveOnDrop(prompt_path.clone());

    let known_id = session.id().expect("validated caller-minted identity");
    let session_id = known_id.as_str();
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
        prepared
            .check_grant_target(project_root)
            .map_err(NotEstablished::before_spawn)?;
    }
    // Measured before grok can write: what its log holds beyond this is what
    // this process did.
    let events = state::EventScope::open(&grok.home, known_id);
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
    )
    .map_err(NotEstablished::before_spawn)?;
    // Read while the run goes, not after: the keeper is reaped only once the
    // teardown is done, and a reader started late could leave grok blocked on
    // a full pipe. stdout notes its end, so a process that established no
    // turn can be told from one whose output was cut short.
    let stdout_shared = new_shared_buf();
    let stderr_shared = new_shared_buf();
    let stdout_whole = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stdout_task = tokio::spawn(super::stream::read_stream(
        pipes.stdout,
        super::stream::Capture::head(std::sync::Arc::clone(&stdout_shared), STDOUT_CAPTURE_CAP),
        super::stream::ReadToEnd(std::sync::Arc::clone(&stdout_whole)),
    ));
    let stderr_task = tokio::spawn(read_capped(
        pipes.stderr,
        STDERR_CAPTURE_CAP,
        std::sync::Arc::clone(&stderr_shared),
    ));
    run.track(&stdout_task);
    run.track(&stderr_task);
    run.launch(launched)
        .await
        .map_err(NotEstablished::before_spawn)?;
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
    let keep_id = |echoed: Option<String>| session.result_id(echoed);
    let served = result_served(&stdout);
    let counts = grok_counts(&stdout);
    let log = events.turns(&grok.home);
    let ran = log.ran() || counts.show_a_turn();
    // The model generated in this process, by grok's bill or, where a turn
    // died unbilled, by its event log. Input tokens alone could be counted
    // for a request that failed before the model answered.
    let model_evidence = (counts.generated || log.generated()).then_some(started_epoch);
    let (turns, usage) = (counts.turns, counts.usage);
    let with_usage = |digest: Digest| Digest {
        turns,
        usage: usage.clone(),
        ..digest
    };

    let (text, outcome, echoed) = match interpret_grok_output(&stdout, &stderr) {
        GrokOutcome::Answered { text, session_id } => {
            (text, Outcome::answered(Answer::Captured), session_id)
        }
        GrokOutcome::NoAnswer {
            stop_reason,
            text,
            session_id,
        } => {
            // The result object says only `cancelled`; grok's own event log
            // says why, if the result is of the session that log is of.
            let cause = session_id
                .as_deref()
                .is_none_or(|sid| events.covers(sid))
                .then(|| log.cancel_cause())
                .flatten();
            let outcome = no_answer(stop_reason.as_deref(), cause.as_ref(), || {
                grok.untrusted_hint(project_root)
            });
            (text, outcome, session_id)
        }
        // Grok prints the same typed error whether the turn never started or
        // died under way, and nothing at all when it is killed. Only a turn
        // that ran is an `Ok`: that is what keeps its session id and spend,
        // and a run that never started has no session to name. An object that
        // names its session is proof by itself, as for any other result.
        GrokOutcome::NoResult(no_result) if ran || no_result.names_a_session() => {
            match no_result {
                NoResult::Stated(reason) => {
                    (String::new(), Outcome::no_answer().stated(reason), None)
                }
                NoResult::Unrecognised {
                    reason,
                    text,
                    session_id,
                } => (text, Outcome::no_answer().unverified(reason), session_id),
                // Grok has no interrupt arm (`Run::wait`), so the stop is read
                // here: the supervisor ended this run's keeper for it.
                NoResult::Silent(_) if runtime.lifecycle.stop_requested() => (
                    String::new(),
                    Outcome::no_answer().ended(true, true, None),
                    None,
                ),
                // A death: grok stated nothing, so neither does the outcome.
                // stderr goes to the digest (`death_stderr`); the text names
                // what grok printed instead only when stderr was blank.
                NoResult::Silent(_) if !stderr.trim().is_empty() => (
                    "(grok ended without a result)".to_owned(),
                    Outcome::no_answer(),
                    None,
                ),
                NoResult::Silent(detail) => (
                    format!("(grok ended without a result: {detail})"),
                    Outcome::no_answer(),
                    None,
                ),
            }
        }
        // No turn ran by any sign. It is confirmed only when every sign was
        // read whole: stdout to its end and under its cap, holding nothing or
        // grok's typed error and nothing else, and the event log's part for
        // this process complete. Anything less leaves a turn possible.
        GrokOutcome::NoResult(no_result) => {
            let stdout_complete = stdout_whole.load(std::sync::atomic::Ordering::SeqCst)
                && stdout_buf.len() < STDOUT_CAPTURE_CAP;
            let printed_nothing_else = match &no_result {
                NoResult::Stated(_) => true,
                NoResult::Silent(_) => stdout.trim().is_empty(),
                NoResult::Unrecognised { .. } => false,
            };
            let no_turn = if stdout_complete && printed_nothing_else && log.complete() {
                NoTurn::Confirmed
            } else {
                NoTurn::Unknown
            };
            // The missing login is classified only where nothing could have
            // been a turn: a confirmed no-turn whose stdout is grok's fixed
            // startup refusal and nothing else.
            let blocked = (no_turn == NoTurn::Confirmed)
                .then(|| missing_login(&stdout))
                .flatten();
            let error = match no_result {
                NoResult::Silent(_) if runtime.lifecycle.stop_requested() => runtime
                    .lifecycle
                    .stopped(|cause| format!("not started: {cause} before grok's turn began")),
                no_result => no_result.into_error(),
            };
            return Err(NotEstablished::spawned(
                error,
                Spawned {
                    exit: status,
                    no_turn,
                    stderr: Spawned::excerpt(
                        &stderr,
                        &super::claude_token::Redactor::for_child(env),
                    ),
                    leftovers,
                    blocked,
                },
            ));
        }
    };
    let digest = if outcome.has_answer() {
        // A real answer from a process that nonetheless exited non-zero is
        // still a real answer, but the status is worth surfacing rather than
        // discarding: it is the only sign that something went wrong after
        // the turn finished.
        answered_status_digest(status)
    } else {
        Some(Digest {
            stderr: death_stderr(
                &outcome,
                None,
                &stderr,
                &super::claude_token::Redactor::for_child(env),
            ),
            ..status_digest(status)
        })
    };
    let run = RunOutput {
        text,
        outcome,
        model_evidence,
        session_id: keep_id(echoed),
        harness_home: Some(grok.home.clone()),
        transcript_span: None,
        digest: digest.map(with_usage),
        served,
        leftovers,
        // A turn ran, and grok's in-turn refusals reach its typed error with
        // their code dropped, so none is classified. That is also why a wake
        // that fails can never block a run whose earlier answer stands: a
        // wake that ran carries no verdict, and one that did not is an `Err`
        // whose process `run_grok` drops.
        blocked: None,
    };
    // Turn and token counts go back separately: a clean answer carries no
    // digest, and `run_grok` needs every turn's counts to describe the run.
    Ok(GrokTurn {
        out: run,
        turns,
        usage,
    })
}

/// The outcome of a turn whose result is not an answer: grok's stop reason,
/// with what its event log and folder trust say of a cancellation.
///
/// `cancelled` is also what grok prints for `--max-turns`, which only the log
/// tells apart. A missing stop reason is hrafnar's own diagnosis; every other
/// is grok's account. Folder trust is named only where it can be the cause:
/// an untrusted folder is the normal state of a read-only run's.
fn no_answer(
    stop_reason: Option<&str>,
    cause: Option<&state::CancelCause>,
    untrusted: impl FnOnce() -> Option<String>,
) -> Outcome {
    let mut reason = format!(
        "grok ended the turn without an answer (stopReason: {})",
        stop_reason.unwrap_or("missing")
    );
    let Some(raw) = stop_reason else {
        return Outcome::no_answer().unverified(reason);
    };
    let cause = cause.filter(|_| raw == GROK_CANCELLED);
    if let Some(cause) = cause {
        reason.push_str(&format!("; {cause}"));
    }
    if raw == GROK_CANCELLED
        && cause.is_none_or(state::CancelCause::is_permission)
        && let Some(untrusted) = untrusted()
    {
        reason.push_str(&format!("; {untrusted}"));
    }
    let stop = match (raw, cause) {
        (_, Some(cause)) if cause.is_turn_limit() => {
            Stop::new(StopKind::TurnLimit, cause.category.as_str())
        }
        (GROK_CANCELLED, _) => Stop::new(StopKind::Cancelled, raw),
        ("max_tokens", _) => Stop::new(StopKind::OutputLimit, raw),
        ("max_turn_requests", _) => Stop::new(StopKind::TurnLimit, raw),
        _ => Stop::new(StopKind::Other, raw),
    };
    Outcome::no_answer().stated(reason).stop(stop)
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

impl GrokCounts {
    /// The bill shows a model call was made, which a count of zero does not.
    fn show_a_turn(&self) -> bool {
        self.generated || self.turns.is_some_and(|n| n > 0)
    }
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

/// What a finished grok process printed, from its streams alone.
#[derive(Debug)]
enum GrokOutcome {
    Answered {
        text: String,
        session_id: Option<String>,
    },
    /// A turn's result that is not an answer. `text` is whatever the model
    /// had said when it was cut off: often the only clue about what the run
    /// was doing, and never the response.
    NoAnswer {
        stop_reason: Option<String>,
        text: String,
        session_id: Option<String>,
    },
    NoResult(NoResult),
}

/// Why there is no result of a turn. None of these says whether one ran: an
/// unknown model and a rate limit under way print the same typed error. The
/// caller decides that from the event log and the bill.
#[derive(Debug)]
enum NoResult {
    /// Grok's typed error.
    Stated(String),
    /// A JSON object that is neither an error nor a turn's result.
    Unrecognised {
        reason: String,
        text: String,
        session_id: Option<String>,
    },
    /// No object at all, and what grok printed instead.
    Silent(String),
}

impl NoResult {
    fn names_a_session(&self) -> bool {
        matches!(
            self,
            Self::Unrecognised {
                session_id: Some(_),
                ..
            }
        )
    }

    /// The error of a run whose turn never started.
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Stated(reason) | Self::Unrecognised { reason, .. } => anyhow::anyhow!(reason),
            Self::Silent(detail) => anyhow::anyhow!("grok produced no result object: {detail}"),
        }
    }
}

/// What grok's headless mode prints for a missing login, the two fixed texts
/// of `auth_required_message` (grok-build `xai-grok-pager` `headless.rs`):
/// the first when stdin is a local terminal, the second otherwise, which is
/// hrafnar's case. Its third refusal from the same place, the provider's
/// answer to an authenticate request, is free text and stays unclassified,
/// as does anything that merely starts "Not signed in.".
const GROK_MISSING_LOGIN: [&str; 2] = [
    "Not signed in. Run `grok login` to authenticate \
     (or `grok login --device-code` if no browser is available).",
    "Not signed in. To authenticate without a browser, run:\n  grok login --device-code\n\n\
     Alternatively, set the XAI_API_KEY environment variable \
     or run `grok login` on a machine with a browser.",
];

/// grok's missing-login refusal: stdout is exactly one typed error, with no
/// field but `type` and `message`, whose message is one of the fixed texts.
fn missing_login(stdout: &str) -> Option<Blocked> {
    let Ok(serde_json::Value::Object(raw)) = serde_json::from_str(stdout.trim()) else {
        return None;
    };
    let message = raw.get("message").and_then(serde_json::Value::as_str)?;
    let shape = raw.len() == 2
        && raw.get("type").and_then(serde_json::Value::as_str) == Some("error")
        && GROK_MISSING_LOGIN.contains(&message);
    shape.then(|| Blocked {
        kind: BlockKind::Auth,
        text: message.to_owned(),
        reset: None,
    })
}

/// Classify what grok printed under `--output-format json`: one object, a
/// turn's result or a typed error. Usage, the served model and cost are read
/// from either, by `grok_counts` and `result_served`.
///
/// A result labels itself through `stopReason`, which is taken at face value.
/// One without it still counts as a turn's result when it names its session:
/// nothing else prints that. Fields are read one by one, so one of an
/// unexpected shape cannot make an object look like no output at all.
fn interpret_grok_output(stdout: &str, stderr: &str) -> GrokOutcome {
    let detail = || {
        let said = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        if said.is_empty() {
            "it printed nothing".to_string()
        } else {
            said.to_string()
        }
    };
    let Ok(serde_json::Value::Object(raw)) = serde_json::from_str(stdout.trim()) else {
        return GrokOutcome::NoResult(NoResult::Silent(detail()));
    };
    let field = |key: &str| {
        raw.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    if field("type").as_deref() == Some("error") {
        let message = field("message")
            .filter(|message| !message.trim().is_empty())
            .unwrap_or_else(|| stdout.trim().to_string());
        return GrokOutcome::NoResult(NoResult::Stated(format!(
            "grok reported an error: {message}"
        )));
    }
    let text = field("text");
    let unreadable = text.is_none() && raw.contains_key("text");
    let text = text.unwrap_or_default();
    let (stop_reason, session_id) = (field("stopReason"), field("sessionId"));
    let answered = stop_reason.as_deref() == Some(GROK_OK_STOP);
    if (stop_reason.is_none() && session_id.is_none()) || (answered && unreadable) {
        return GrokOutcome::NoResult(NoResult::Unrecognised {
            reason: format!("grok produced no recognisable result: {}", detail()),
            text,
            session_id,
        });
    }
    if answered {
        return GrokOutcome::Answered { text, session_id };
    }
    GrokOutcome::NoAnswer {
        stop_reason,
        text,
        session_id,
    }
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

/// Whether grok's home can be located from `env` and this process's
/// environment, as `prepare` will locate it (`harness::vet`).
pub(super) fn vet(env: Option<&std::collections::BTreeMap<String, String>>) -> Result<()> {
    state::Grok::resolve(env).map(|_| ())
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
    ) -> Result<RunOutput, NotEstablished> {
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
