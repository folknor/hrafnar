//! The `hrafnar` command itself: argument handling, the run and the verbs.
//! `main.rs` only dispatches between this and the keeper.

use anyhow::{Result, bail};

use crate::cli::{self, Cli};
use crate::deadline::Deadline;
use crate::exit::CommandExit;
use crate::supervisor::{Lifecycle, StopCause};
use crate::timings::STDERR_WAIT;
use crate::{
    config, config_cmd, config_write, contained, harness, input, interrupt_cmd, man, project,
    prompt,
};

mod admission;
mod brokered;
mod history;
mod hook;
mod launch;
mod message;
mod provision;
mod ps;
mod transcript;
mod usage;

use history::{run_incidents, run_launch_show, run_run_show, run_session_show, run_sessions};
use launch::{Launch, RecordCtx, run_launch};
use message::run_message;

/// Format the wall-clock runtime printed when `hrafnar` returns: sub-minute runs
/// get a decimal second (short runs differ by fractions), longer ones roll up to
/// m/s then h/m/s. `sessions::format_age` is deliberately not reused because it
/// shows whole seconds below a minute and omits seconds at longer durations.
fn format_runtime(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        return format!("{:.1}s", d.as_secs_f64());
    }
    let (mins, rem_s) = (secs / 60, secs % 60);
    if mins < 60 {
        return format!("{mins}m{rem_s:02}s");
    }
    format!("{}h{:02}m{rem_s:02}s", mins / 60, mins % 60)
}

/// The exit-status verdict for one result: no turn, no answer, or an answer
/// `hrafnar` could not verify (`Outcome::failed`) is a failure, its own kind
/// when the command's deadline is the reason. Retries are decided
/// separately: an unverified answer is a failure, but resending the request
/// would not verify it.
///
/// A run the provider refused (`HarnessResult::blocked`, set only when there
/// is no accepted answer) exits 8 or 9 instead of 1, unless a stop of
/// `hrafnar`'s ended it: then the stop's rules govern the status, as they
/// do the interrupted bit and the handoff, and the refusal is only recorded.
/// So an interrupt keeps 1, a deadline 7, and a signal or a lost caller the
/// status the supervisor fixes. The codex stall watchdog reaping a process
/// after its refusal is not such a stop: the refusal is why there is no
/// answer, and it stands.
fn run_exit(r: &harness::HarnessResult) -> CommandExit {
    let refused = || {
        r.blocked
            .as_ref()
            .map_or(CommandExit::Failed, |b| match b.kind {
                harness::BlockKind::Auth => CommandExit::AuthRefused,
                harness::BlockKind::Quota => CommandExit::QuotaRefused,
            })
    };
    match &r.output {
        Err(e) if e.downcast_ref::<crate::supervisor::Stopped>().is_some() => {
            CommandExit::of_error(e)
        }
        Err(_) => refused(),
        Ok(turn) if !turn.outcome.failed() => CommandExit::Success,
        Ok(turn) if turn.outcome.deadline_passed() => CommandExit::DeadlinePassed,
        Ok(turn)
            if !turn.outcome.interrupted()
                && matches!(
                    turn.outcome.termination(),
                    None | Some(harness::Termination::Watchdog(_))
                ) =>
        {
            refused()
        }
        Ok(_) => CommandExit::Failed,
    }
}

/// A `hrafnar` started inside a session hrafnar launched, which cannot run a
/// harness itself (`crate::broker` says why). The whole command goes to the
/// hrafnar that launched the session, which runs it exactly as typed and
/// relays the result. `None` outside such a session. Whatever it returns has
/// been said: the caller exits with it at once.
async fn nested(deadline: Option<Deadline>) -> Option<CommandExit> {
    let path = std::env::var_os(crate::broker::client::ENV).filter(|p| !p.is_empty())?;
    // First, so from here on a SIGINT or SIGTERM is passed on rather than
    // killing this process.
    let mut signals = match crate::broker::client::signals() {
        Ok(signals) => signals,
        Err(e) => {
            errln!("{}", crate::exit::error_text(&e.into()));
            return Some(CommandExit::Failed);
        }
    };
    Some(
        match relay(std::path::Path::new(&path), &mut signals, deadline).await {
            Ok(code) => CommandExit::from_code(code),
            Err(e) => {
                crate::out::post(&format!("{}\n", crate::exit::error_text(&e)));
                let expired = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d.at() + STDERR_WAIT).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = crate::out::drained() => {}
                    Some(_) = signals.recv() => {}
                    () = expired => {}
                }
                CommandExit::Failed
            }
        },
    )
}

/// Hand this command to the broker at `path` and see it through.
async fn relay(
    path: &std::path::Path,
    signals: &mut tokio::sync::mpsc::UnboundedReceiver<i32>,
    deadline: Option<Deadline>,
) -> Result<i32> {
    let hello = crate::broker::wire::Hello {
        args: relayed_args(crate::cli::args().into_iter().skip(1))?,
        cwd: relayed_text(
            std::env::current_dir()?.into_os_string(),
            "working directory",
        )?,
        deadline: deadline.map(Deadline::at_ns),
    };
    // The relayed command gets this process's own stdio and reads, writes
    // and fails on it exactly as a direct call would. Borrowed by number:
    // nothing is printed through them here (`crate::out` owns that).
    // SAFETY: fds 0, 1 and 2 stay open for the life of the process.
    let stdio = unsafe { [0, 1, 2].map(|fd| std::os::fd::BorrowedFd::borrow_raw(fd)) };
    // After a second signal, wait as long as the command's forced exit can
    // take: its teardown allowance, then its seal, then what it has to say.
    let force_wait = crate::contained::Settings::default().terminate_bound()
        + crate::timings::SEAL_WRITE
        + STDERR_WAIT;
    // Past the command's own forced exit at its deadline, with as much again
    // for the status to get here.
    let limit = deadline.map(|d| crate::broker::client::Limit {
        at: d.at(),
        backstop: d.at()
            + crate::timings::DEADLINE_SETTLE
            + 2 * (crate::timings::SEAL_WRITE + STDERR_WAIT),
    });
    crate::broker::client::run(
        path,
        &hello,
        stdio,
        signals,
        // The command holds stdin now. Keeping a copy here would keep a
        // writer blocked after the command stopped reading, instead of
        // seeing EPIPE.
        release_stdin,
        force_wait,
        limit,
    )
    .await
}

/// The arguments of a relayed command, each as it was typed. One that is
/// not UTF-8 refuses the relay: the wire carries text, and a lossy copy would
/// run a different command than the one typed, without a word.
fn relayed_args(args: impl Iterator<Item = std::ffi::OsString>) -> Result<Vec<String>> {
    args.map(|a| relayed_text(a, "argument")).collect()
}

fn relayed_text(text: std::ffi::OsString, what: &str) -> Result<String> {
    text.into_string().map_err(|raw| {
        anyhow::anyhow!(
            "nested run refused: its {what} {} is not UTF-8, and is relayed only as written",
            raw.to_string_lossy()
        )
    })
}

/// Close this process's copy of its stdin: point fd 0 at /dev/null, or,
/// failing that, close it outright. Nothing here reads stdin again.
fn release_stdin() {
    use std::os::fd::AsRawFd;
    let replaced = std::fs::File::open("/dev/null").is_ok_and(|null| {
        // SAFETY: dup2 onto fd 0, which this process owns; `null` stays
        // owned by the File and closes on drop.
        unsafe { libc::dup2(null.as_raw_fd(), 0) == 0 }
    });
    if !replaced {
        // SAFETY: closing fd 0, which this process owns and no longer uses.
        unsafe { libc::close(0) };
    }
}

/// Whether this command launches a harness, and so is a launch
/// (`crate::launches`): a run or a message that is not a dry run.
fn launch_verb(cli: &Cli) -> Option<crate::launches::Verb> {
    use crate::launches::Verb;
    match &cli.command {
        Some(cli::Command::Message { dry_run, .. }) => (!dry_run).then_some(Verb::Message),
        Some(_) => None,
        None => (!cli.dry_run).then_some(Verb::Run),
    }
}

/// Admit this command as a launch when it is one. Before anything else it
/// does, so a caller's id names it from its first effect, and a launch that
/// fails on the spot still records how it ended.
fn admit<'a>(cli: &Cli, lifecycle: &'a Lifecycle) -> Result<Option<SealOnDrop<'a>>> {
    // A command `-H` submitted from another host takes the launch id that
    // host chose or minted, and printed already if it minted it.
    let served = crate::remote::served();
    let requested = match served.and_then(|s| s.launch.as_ref()) {
        Some(name) => Some(crate::launches::LaunchId::try_from(name.id.clone())?),
        None => cli
            .launch_id
            .clone()
            .map(crate::launches::LaunchId::try_from)
            .transpose()?,
    };
    let Some(verb) = launch_verb(cli) else {
        if requested.is_some() {
            bail!(
                "--launch-id names a run or a message that is sent; this command launches nothing"
            );
        }
        if cli.deadline_secs.is_some() {
            bail!(
                "--deadline-secs bounds a run or a message that is sent; this command launches \
                 nothing"
            );
        }
        // On `hrafnar sessions` and `hrafnar ps` a label selects; anywhere
        // else it would tag nothing.
        if !cli.labels.is_empty()
            && !matches!(
                cli.command,
                Some(cli::Command::Sessions { .. } | cli::Command::Ps { .. })
            )
        {
            bail!("--label tags a run or a message that is sent; this command launches nothing");
        }
        return Ok(None);
    };
    let mut tags = crate::launches::Tags::observe(&cli.labels)?;
    if let Some(served) = served {
        // As the submitting host knew them, never looked up here.
        tags.claude_code_session
            .clone_from(&served.claude_code_session);
        tags.caller.clone_from(&served.caller);
        tags.submission = Some(served.submission.clone());
        tags.origin_host = Some(served.origin_host.clone());
    }
    let minted = requested.is_none();
    let launch = crate::launches::Launch::admit_tagged(
        crate::data::DataDir::process(),
        requested,
        verb,
        crate::broker::relay_context().parent_run.as_ref(),
        tags,
    )?;
    // Guarded from the receipt on, so a panic anywhere after it leaves the
    // launch sealed.
    let seal = SealOnDrop(launch, Some(lifecycle));
    if minted {
        errln!("launch: {}", seal.0.id());
    }
    Ok(Some(seal))
}

/// Run the command this process was started as, and return the status to exit
/// with once everything it had to say has been said.
pub async fn run() -> CommandExit {
    // Total wall clock, started before anything else runs. This deliberately
    // includes the stdin read and the global-lock wait: it is what the operator
    // waited, not just what the harnesses spent.
    let started = std::time::Instant::now();
    let cli = Cli::parse_checked();
    // The hook runs before every Bash call of a Claude Code session, inside
    // a worker hrafnar started too. It never relays: the broker's request
    // slots are for launches, and a hook has nothing to run there. It writes
    // its observation itself, into the store `--data` names, and is quiet.
    if let Some(cli::Command::Hook { event, run, data }) = &cli.command {
        if cli.host.is_some() {
            errln!("error: -H: a hook answers for the Claude Code session on this host");
            return CommandExit::Usage;
        }
        hook::run(*event, run.as_deref(), data.as_deref());
        return CommandExit::Success;
    }
    // Inside a session hrafnar launched: launches go through the hrafnar
    // that launched it (`crate::broker`). Instead of the signal supervisor:
    // the client passes its signals on to the command, which has its own.
    // Nor is anything sealed here: the launch belongs to the hrafnar that
    // relays this.
    //
    // A deadline on a command that launches nothing is left for `admit` to
    // refuse, wherever the command runs.
    let deadline = launch_verb(&cli)
        .and(cli.deadline_secs)
        .map(|secs| Deadline::new(secs, started, crate::broker::relay_context().deadline));
    if let Some(exit) = nested(deadline).await {
        return exit;
    }
    // After the relay, so a session's `-H` goes to the hrafnar that launched
    // it, which has ssh; then handed to the host as a whole.
    if let Some(host) = cli.host.as_deref() {
        // The Claude Code session this is typed in is on this host, so its
        // caller hook is provisioned here, as for a launch that runs here.
        if crate::remote::client::launches(&cli)
            && crate::broker::relay_context().parent_run.is_none()
            && !crate::broker::inside_worker()
            && std::env::var_os(crate::launches::Tags::SESSION_VAR).is_some_and(|v| !v.is_empty())
        {
            provision::ensure_hook();
        }
        return crate::remote::client::run(&cli, host, deadline).await;
    }
    let lifecycle = Lifecycle::default();
    let command = supervised(&cli, started, deadline, &lifecycle);
    let exit = match await_command(command, &lifecycle).await {
        Ok(exit) => exit,
        Err(e) => {
            crate::out::post(&format!("{}\n", crate::exit::error_text(&e)));
            CommandExit::Failed
        }
    };
    // All of stderr, however slow its reader (a pager, say), or until a
    // signal or the deadline. Here, not in `main`: once the runtime is gone
    // nobody acts on a signal, and tokio's handlers stay installed, so it
    // would be swallowed.
    let mut stop = lifecycle.subscribe();
    let given_up = async {
        let _ = stop.wait_for(|stopped| *stopped).await;
        // A command its deadline ended gets here already told to stop, with
        // its last words still queued.
        if lifecycle.stop_cause() != StopCause::Signal {
            tokio::time::sleep(STDERR_WAIT).await;
        }
    };
    tokio::select! {
        () = crate::out::drained() => {}
        () = given_up => {}
    }
    exit
}

/// If the supervisor owns the exit, unwinding through main would tear down
/// its runtime and race its exit with 101. Let the command unwind first so
/// its guard seals the launch, then keep the runtime alive for the supervisor.
async fn await_command<T>(command: impl Future<Output = T>, lifecycle: &Lifecycle) -> T {
    let mut command = std::pin::pin!(command);
    let result = std::future::poll_fn(|cx| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| command.as_mut().poll(cx)))?
            .map(Ok)
    })
    .await;
    match result {
        Ok(value) => value,
        Err(panic) if lifecycle.settle(CommandExit::Panicked).is_none() => {
            std::panic::resume_unwind(panic)
        }
        Err(_) => {
            lifecycle.reported();
            std::future::pending().await
        }
    }
}

/// The command as a direct call runs it, sealed if it is a launch. Never
/// returns once something else is ending the process (`Lifecycle::settle`):
/// the signal supervisor, or the task of an overdue deadline.
async fn supervised(
    cli: &Cli,
    started: std::time::Instant,
    deadline: Option<Deadline>,
    lifecycle: &crate::supervisor::Lifecycle,
) -> Result<CommandExit> {
    if !matches!(cli.command, Some(cli::Command::Man { .. })) {
        // Resolve once before any command work; no filesystem effects.
        let _ = crate::data::DataDir::process();
    }
    // A command submitted from another host whose deadline ran out on the
    // way is refused before it is admitted, so nothing of it starts here.
    if crate::remote::served().is_some() && deadline.is_some_and(|d| d.remaining().is_zero()) {
        errln!(
            "error: the deadline passed before this host took the command. Nothing was started."
        );
        return Ok(CommandExit::DeadlinePassed);
    }
    let seal = admit(cli, lifecycle)?;
    // A launch from a Claude Code session the operator started (not one
    // hrafnar started, whose hook is on its command line): make sure that
    // session runs the caller hook from now on. After admission, so a
    // refused id changes nothing.
    if seal.is_some()
        && crate::broker::relay_context().parent_run.is_none()
        && !crate::broker::inside_worker()
        && crate::remote::served().is_none()
        && std::env::var_os(crate::launches::Tags::SESSION_VAR).is_some_and(|v| !v.is_empty())
    {
        provision::ensure_hook();
    }
    // Every harness runs under a keeper in a process group of its own, so a
    // terminal's Ctrl-C or hangup reaches only this process; the supervisor
    // turns it into a recorded stop of every turn and keeper, and seals the
    // launch. Installed once, process-wide, and before any harness can be spawned; see
    // `supervisor::install_signal_supervisor` for why it cannot be per-run.
    crate::supervisor::install_signal_supervisor(
        lifecycle.clone(),
        seal.as_ref().map(|s| s.0.clone()),
    );
    crate::remote::say_ready();
    if let (Some(deadline), Some(seal)) = (deadline, &seal) {
        crate::supervisor::install_deadline(lifecycle.clone(), seal.0.clone(), deadline);
    }
    if let Some(lifeline) = crate::remote::take_lifeline() {
        crate::supervisor::install_caller_watch(
            lifecycle.clone(),
            seal.as_ref().map(|s| s.0.clone()),
            lifeline,
        );
    }
    let result = dispatch(cli, started, seal.as_ref().map(|s| &s.0), lifecycle).await;
    // What reached stdout is part of the status the launch is sealed with: a
    // success whose output was lost seals as the failure it exits with.
    let (result, undelivered) = crate::out::settle(result);
    // Every way out but a forced exit decides the launch's claims and seals
    // it: a refusal, an error and a finished run here, a panic in the guard's
    // drop. A claim decided already (a finished run) stays decided.
    if let Some(seal) = &seal {
        seal.0.release_claims();
    }
    let mut own = match &result {
        Ok(exit) => *exit,
        Err(e) => CommandExit::of_error(e),
    };
    // A run that ended has looked already; a launch that ends on an error
    // may have left a version check or a token command behind.
    let mut left = Vec::new();
    if let (Some(seal), Err(_)) = (&seal, &result) {
        left = left_running(lifecycle, Some(&seal.0));
        own = own.unless_left_running(!left.is_empty());
    }
    // From here the status is fixed, so the seal and the exit agree.
    let ended = lifecycle.settle(own);
    if let Some(seal) = seal {
        // A refusal is read from the error the command ends on, never from
        // one it superseded, so the seal says what this command ended on.
        // A signalled command exits with the signal's status, whatever it
        // ended on, so that is what its seal says.
        let refusal = match (ended, &result) {
            (None, Err(e)) => e
                .downcast_ref::<brokered::Refused>()
                .map(|r| r.refusal.clone()),
            (Some(_), _) | (None, Ok(_)) => None,
        };
        // A forced exit may have sealed it already; that one stands.
        seal.finish(ended.unwrap_or(own).code(), refusal);
    }
    // Said here and not by the caller: where something else ends the
    // process, an error returned from here would race that exit to be
    // printed. The supervisor waits for a launch to have said it, forced
    // exits aside.
    report_undelivered(undelivered);
    if let Err(e) = result {
        crate::out::post(&format!("{}\n", crate::exit::error_text(&e)));
    }
    if ended.is_some() {
        // Which says what is left running, too.
        lifecycle.reported();
        return std::future::pending().await;
    }
    for line in left {
        crate::out::post(&format!("{line}\n"));
    }
    Ok(own)
}

/// After the seal, so a stderr nobody drains does not delay the record.
fn report_undelivered(error: Option<std::io::Error>) {
    if let Some(e) = error {
        crate::out::post(&format!("error: writing to stdout failed: {e}\n"));
    }
}

/// Seals its launch when dropped by a panic, with the status the process
/// then exits with. The normal path seals through `finish` instead.
struct SealOnDrop<'a>(crate::launches::Launch, Option<&'a Lifecycle>);

impl SealOnDrop<'_> {
    fn finish(mut self, code: i32, refusal: Option<crate::launches::Refusal>) {
        self.1 = None;
        self.0.seal_with(code, refusal);
    }
}

impl Drop for SealOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(lifecycle) = self.1 {
            let own = CommandExit::Panicked;
            self.0.seal(lifecycle.settle(own).unwrap_or(own).code());
        }
    }
}

/// What a run that ends before its harness starts leaves undone.
const NOT_LAUNCHED: &str = "Nothing was launched.";

async fn dispatch(
    cli: &Cli,
    started: std::time::Instant,
    launch: Option<&crate::launches::Launch>,
    lifecycle: &crate::supervisor::Lifecycle,
) -> Result<CommandExit> {
    // Refused before the registry is read, so `interrupt -C typo <ID>` reports
    // the misuse rather than a lookup failure. These commands are host-wide or
    // session-addressed with no project to assert, so accepting -C would
    // suggest a scope restriction that does not exist.
    if let Some(ref sel) = cli.project
        && let cli::ProjectScope::Unscoped(what) = cli.project_scope()
    {
        bail!("-C {sel} does not apply to `{what}`, which is not scoped to a project");
    }
    // Scope is classified before dispatch: selected verbs resolve config below;
    // asserted verbs pass the selector to their recorded-target checks. Never
    // turn a wrong-scope selector into None (which would select the cwd).
    let selector = cli.project.as_deref();
    // Under a pin, before any verb reads stdin or touches a session:
    // `project::select` refuses it too, but only once a verb gets that far.
    if let Some(sel) = selector
        && let Some(file) = project::pinned()?
    {
        bail!(
            "-C {sel}: {} pins this command to {}; no other project can be selected",
            project::PIN_ENV,
            file.display()
        );
    }

    match &cli.command {
        Some(cli::Command::Man { topic }) => return Ok(man::run(topic.as_deref())),
        Some(cli::Command::Finish) => anyhow::bail!(
            "run hrafnar finish with no options inside a brokered Claude Code tool call"
        ),
        Some(cli::Command::Hook { .. }) => {
            unreachable!("run handles the hook before dispatch")
        }
        Some(cli::Command::Init) => {
            config_write::init(&project::select(selector)?)?;
            return Ok(CommandExit::Success);
        }
        Some(cli::Command::List {
            projects,
            all,
            json,
        }) => {
            let view = match (projects, all, json) {
                (true, _, _) => config_cmd::View::Projects,
                (false, true, _) => config_cmd::View::All,
                (false, false, true) => config_cmd::View::Json,
                (false, false, false) => config_cmd::View::Terse,
            };
            config_cmd::run(&project::select(selector)?, view, lifecycle).await?;
            return Ok(CommandExit::Success);
        }
        Some(cli::Command::Message {
            id,
            launch: target,
            dry_run,
            cold,
            no_continue,
        }) => {
            if let Some(target) = target {
                return message::run_launch_message(
                    target, *dry_run, selector, started, lifecycle, launch,
                )
                .await;
            }
            let Some(id) = id else {
                bail!("hrafnar message takes a session ID or --launch");
            };
            return run_message(
                id,
                *dry_run,
                *cold,
                *no_continue,
                selector,
                started,
                lifecycle,
                launch,
            )
            .await;
        }
        Some(cli::Command::Interrupt { id }) => {
            interrupt_cmd::run(id).await?;
            return Ok(CommandExit::Success);
        }
        Some(cli::Command::Sessions {
            id,
            run,
            launch: shown,
            json,
            all,
            limit,
            usage,
            since,
            by,
            claude_session,
        }) => {
            let selection = usage::Selection {
                labels: crate::launches::parse_labels(&cli.labels)?,
                claude_session: claude_session.clone(),
            };
            if *usage {
                let group_by = usage::GroupBy::parse(by.as_deref())?;
                usage::run_usage(
                    *all,
                    since.as_deref(),
                    *json,
                    selector,
                    &selection,
                    &group_by,
                )?;
                return Ok(CommandExit::Success);
            }
            if !selection.is_empty() && (id.is_some() || run.is_some() || shown.is_some()) {
                bail!(
                    "--label and --claude-session select from the session list or --usage, \
                     not one session, run or launch"
                );
            }
            match (id, run, shown) {
                (_, _, Some(shown)) => run_launch_show(shown, *json)?,
                (_, Some(run), None) => run_run_show(run, *json, selector)?,
                (Some(id), None, None) => run_session_show(id, *json, selector)?,
                (None, None, None) if *json => {
                    history::run_invocation_list(*all, *limit, selector, &selection)?;
                }
                (None, None, None) => {
                    run_sessions(*all, limit.unwrap_or(20), selector, &selection)?;
                }
            }
            return Ok(CommandExit::Success);
        }
        Some(cli::Command::Transcript {
            id,
            json,
            watch,
            from,
            limit,
            expect,
            agent,
            agents,
        }) => {
            let request = transcript::Request {
                id,
                json: *json,
                from: *from,
                limit: *limit,
                expect: expect.as_deref(),
                selector,
                agent: agent.as_deref(),
                agents: *agents,
            };
            if *watch {
                transcript::watch(&request, lifecycle)?;
            } else {
                transcript::run(&request)?;
            }
            return Ok(CommandExit::Success);
        }
        Some(cli::Command::Incidents { limit }) => {
            run_incidents(*limit)?;
            return Ok(CommandExit::Success);
        }
        Some(cli::Command::Ps {
            json,
            watch,
            claude_session,
        }) => {
            let selected = ps::Selection {
                labels: crate::launches::parse_labels(&cli.labels)?,
                claude_session: claude_session.clone(),
                project: selector.map(selected_root).transpose()?,
            };
            if *watch {
                ps::watch(&selected, lifecycle)?;
            } else {
                ps::run(*json, &selected)?;
            }
            return Ok(CommandExit::Success);
        }
        None => {}
    }

    let archetype_arg = cli.archetype.as_deref();

    // A bare `hrafnar` (no arguments at all and nothing piped in) gets the help
    // text. Read before the config so this works outside a project too. With any
    // flag given the operator meant to run something, so a missing stdin falls
    // through to `read_stdin`'s error, which says what is missing, rather than
    // answering with help that silently ignores the flags. Argv presence, not
    // parsed fields, so any argument at all requests a run.
    let early_stdin = if archetype_arg.is_none() && crate::cli::args().len() == 1 {
        match input::read_stdin_optional(lifecycle, NOT_LAUNCHED).await? {
            Some(s) => Some(s),
            None => {
                Cli::print_help();
                return Ok(CommandExit::Usage);
            }
        }
    } else {
        None
    };

    let mut cfg = config::load(&project::select(selector)?)?;
    let project_root = cfg.require_project_root()?.to_path_buf();
    let stdin_instructions = match early_stdin {
        Some(s) => s,
        None => input::read_stdin(lifecycle, NOT_LAUNCHED).await?,
    };

    if cli.dry_run {
        errln!("config: {}", cfg.searched());
        errln!("hostname: {}", cfg.hostname);
    }

    let (arch_name, prime) = cfg.select_archetype(archetype_arg)?;

    // The profile holds one entry per harness: -p wins, otherwise
    // [_defaults].profile from the first layer that sets it. It must exist
    // before anything is spawned. Then --harness, [_defaults].prefer and what
    // is installed pick the entry (`config::choose_harness`).
    let Some(profile_name) = cli.profile.as_deref().or_else(|| cfg.default_profile()) else {
        bail!(
            "no profile to run: pass -p <name> or set [_defaults].profile \
             (looked in {})",
            cfg.searched()
        );
    };
    let profile_def = cfg.require_profile(profile_name)?;
    let entry_path = |h: harness::Harness| {
        profile_def
            .entries
            .get(&h)
            .and_then(|p| p.env.as_ref())
            .is_some_and(|env| env.contains_key("PATH"))
    };
    // On the PATH each entry's run would have.
    let avail = |h: harness::Harness| {
        let env = profile_def.entries.get(&h).and_then(|p| p.env.as_ref());
        harness::is_available_to(h, &project_root, env)
    };
    let prov_name =
        config::choose_harness(profile_name, profile_def, cli.harness, cfg.prefer(), &avail)
            .map_err(|e| {
                // Only the refusal that none is installed is about this PATH.
                let none_found = cli.harness.is_none()
                    && !profile_def.harnesses().any(avail)
                    && profile_def.harnesses().any(|h| !entry_path(h));
                if none_found {
                    anyhow::anyhow!("{e}{}", crate::remote::ssh_path_note())
                } else {
                    e
                }
            })?;
    let definition = profile_def
        .entry(prov_name)
        .expect("choose_harness returns a harness the profile defines");

    let assembled = prompt::assemble(&prime, &stdin_instructions);
    let settings =
        harness::RunSettings::from_profile(prov_name, Some(&definition)).with_standing_roots(&cfg);
    let installed = harness::is_available_to(prov_name, &project_root, settings.env());
    let path_note = if settings.env().is_some_and(|env| env.contains_key("PATH")) {
        String::new()
    } else {
        crate::remote::ssh_path_note()
    };
    let target = admission::Target {
        harness: prov_name,
        project: &project_root,
        env: settings.env(),
        lifecycle,
    };

    // Dry run: print what would be sent and exit. It launches nothing, so
    // whatever a real run would refuse before its harness starts only warns:
    // the harness missing or unsupported, `harness::vet`'s vetoes (the
    // claudemd files among them), and a required broker that cannot start.
    if cli.dry_run {
        const REFUSED: &str = "A real run would be refused.";
        errln!("harness: {prov_name} ({})", definition.table);
        if installed {
            admission::warn_unsupported(&target).await;
        } else {
            errln!(
                "warning: {prov_name} is not installed on this host; a real run would fail{path_note}"
            );
        }
        if let Err(e) = harness::vet(prov_name, &settings, &project_root) {
            errln!("warning: {e:#}\n  {REFUSED}");
        }
        // Only binding says whether the broker can start, so the preview
        // binds one and lets it go (`brokered::probe`).
        if profile_def.nested.required()
            && let Err(e) = brokered::probe(crate::data::DataDir::process())
        {
            errln!("warning: {e:#}\n  {REFUSED}");
        }
        outln!("{assembled}");
        return Ok(CommandExit::Success);
    }

    // One config reaches every machine, including ones missing a harness, so
    // this is checked before anything launches. An error rather than a warning
    // and a skip, which would quietly run less than was asked for; `hrafnar
    // list` reports availability so an orchestrator can learn it up front.
    if !installed {
        bail!(
            "{prov_name} is not installed on this host (not found on the run's PATH)\n  \
             Nothing was launched. Install it, or pick another of the profile's \
             harnesses with --harness, or another profile with -p.{path_note}"
        );
    }

    // The project, family and selection are known now and nothing has
    // launched: journaled before the lock wait, so `hrafnar ps` shows a run
    // queued behind it with its project, harness and profile. The family is
    // the project's privacy alone; the audit id fixed under the lock below
    // plays no part in it.
    if let Some(launch) = launch {
        let family = if cfg.audit.private {
            crate::data::LogFamily::Private
        } else {
            crate::data::LogFamily::Public
        };
        launch.resolve_selected(
            family,
            &project_root,
            None,
            Some((prov_name, settings.origin())),
        )?;
    }

    // Once the launch can record it, and before the launch lock: a harness
    // slow to answer holds up this run alone.
    let admission = admission::admit(&target, launch, NOT_LAUNCHED).await?;

    // Harness execution and recording live in launch; views live in history.
    // The host-wide launch lock spaces out `hrafnar` calls fired together.
    let Some(held) = crate::lock::HostLock::take(lifecycle).await? else {
        return Err(lifecycle.stopped(|cause| format!("{cause}.\n  {NOT_LAUNCHED}")));
    };
    let host_lock: launch::HostLockSlot = std::sync::Arc::new(std::sync::Mutex::new(Some(held)));

    // Serves the `hrafnar` calls the session makes (`crate::broker`). Not
    // before the lock: a run queued behind it holds no socket, so a forced
    // exit while it waits leaves none behind. Before the audit id, which a
    // refusal does not need.
    let data = crate::data::DataDir::process().clone();
    if profile_def.nested.required() {
        crate::broker::require_nested();
    }
    let broker = brokered::start(&data, lifecycle, profile_def.nested)?;

    // Refresh the cached audit id from the project file. ensure_audit_id locks
    // and rereads that file, so concurrent first runs share the persisted id.
    let local_config_path = cfg
        .files()
        .local
        .as_deref()
        .expect("config::load always resolves a local config path");
    let audit_id = config_write::ensure_audit_id(local_config_path)?;
    cfg.audit.id = Some(audit_id.clone());
    let scope = crate::data::LogScope::new(audit_id, cfg.audit.private);

    // Nothing from here refuses the run, so the broker is now the launch's
    // to settle; an exit above dropped it, which removed its socket.
    if let (Some(launch), Some(_)) = (launch, &broker) {
        launch.serving();
    }

    // Codex run settings from project config: today just the stall timeout,
    // which is tunable (and disableable) because it rests on an empirical codex
    // property rather than a documented contract.
    let mut harness_runtime = harness::HarnessRuntime::from_config(
        lifecycle.clone(),
        cfg.stall_timeout(),
        cfg.claude_token_command(),
        data.clone(),
        &scope,
    );
    harness_runtime.broker = broker.as_ref().map(crate::broker::Broker::handle);
    harness_runtime.launch = launch.cloned();

    let ctx = std::sync::Arc::new(RecordCtx {
        project_root: project_root.clone(),
        data: data.clone(),
        scope: scope.clone(),
        archetype: arch_name,
        env_keys: settings.env_keys(),
        profile_origin: settings.origin().cloned(),
        parent_run: crate::broker::relay_context().parent_run.clone(),
        launch: launch.cloned(),
    });
    let job = Launch {
        spec: harness::LaunchSpec {
            harness: prov_name,
            start: harness::SessionStart::Fresh { id: None },
            settings,
            prompt: harness::Prompt::derived(assembled, stdin_instructions),
            root: project_root,
        },
        runtime: harness_runtime,
        admission,
        host_lock: std::sync::Arc::clone(&host_lock),
    };
    let mut handle = tokio::spawn(run_launch(job, std::sync::Arc::clone(&ctx)));

    // Hold the lock for the launch spacing, so the next queued `hrafnar` on this
    // host launches that much later. A run that is over sooner releases it
    // then: it is no longer talking to its harness, and its result should not
    // wait on the spacing. The claude auth retry releases it sooner still,
    // before it takes the lock for its replacement.
    let spacing = cli
        .launch_spacing_secs
        .map_or(crate::timings::LAUNCH_SPACING, |secs| {
            std::time::Duration::from_secs(secs.into())
        });
    let joined = tokio::select! {
        joined = &mut handle => Some(joined),
        () = tokio::time::sleep(spacing) => None,
    };
    launch::release_host_lock(&host_lock);
    let joined = match joined {
        Some(joined) => joined,
        None => handle.await,
    };

    // A finished task has already recorded its runs; only a panicked one
    // (which never got the chance) is recorded here.
    let (exit, result, fallback) = match joined {
        Ok(mut outcome) => {
            let fallback = outcome.fallback.take();
            (outcome.exit(), outcome.into_result(), fallback)
        }
        Err(err) => {
            let why = format!("task panicked: {err}");
            // Each attempt it admitted keeps its real run id, and what it
            // still owed is settled from what the launch saw.
            ctx.reconcile_panic(&why);
            let mut result = panicked_result(prov_name, &why);
            result.run_id = launch.and_then(|l| l.run_ids().pop());
            (CommandExit::Failed, result, None)
        }
    };

    // Before the verdict: brokered runs settle, and are recorded, first. The
    // outer session is gone, so its nested callers are too, and each of their
    // runs is already ending its turn; this closes admission and waits.
    if let Some(broker) = broker {
        let settled = broker.shutdown().await;
        if let Some(launch) = launch {
            launch.set_settled(settled);
        }
    }
    // Every receipt is published and the broker is down: decide the claims,
    // so the result says whether the session can be continued.
    let claims_kept = launch.and_then(crate::launches::Launch::release_claims);
    let warnings = left_running(lifecycle, launch);
    let left_running = !warnings.is_empty();
    let may_have_acted = matches!(
        fallback,
        Some(launch::Fallback::PossibleWork | launch::Fallback::ReplacementUncertain)
    ) || result
        .output
        .as_ref()
        .is_ok_and(|turn| turn.outcome.auth == Some(harness::AuthFailure::Unknown));
    let recovery = fallback.as_ref().map(ToString::to_string);
    harness::print_result(
        &result,
        claims_kept.as_deref(),
        &harness::NextMove {
            unsettled: left_running,
            may_have_acted,
            recovery: recovery.as_deref(),
            ..Default::default()
        },
    );
    print_teardown_warnings(&warnings);

    outln!("\nruntime: {}", format_runtime(started.elapsed()));

    // A codex run that died without a final answer returns Ok (so its session
    // id + digest survive), but it is a failure for exit-code purposes: a dead
    // hrafnar that exits 0 lies to scripts and CI. Leftovers are a separate
    // verdict that outranks it.
    Ok(exit.unless_left_running(left_running))
}

/// The result reported for a launch task that panicked.
pub(crate) fn panicked_result(harness: harness::Harness, why: &str) -> harness::HarnessResult {
    harness::HarnessResult {
        // Only printed, as `started_epoch` below.
        sent: harness::Sent::default(),
        credential: None,
        // Nobody knows whether the panicked attempt spawned anything, so its
        // credential inputs are not recorded: absent, never `null` or `[]`.
        auth_inputs: Default::default(),
        prompt_cache_ttl: None,
        context_window: None,
        claudemd: None,
        harness_version: None,
        run_id: None,
        _reservation: None,
        harness,
        output: Err(anyhow::anyhow!("{why}")),
        session_id: None,
        harness_home: None,
        transcript_span: None,
        digest: None,
        completed_epoch: harness::now_epoch_secs(),
        // Only printed: each attempt's own start is on the rows its
        // reconciliation wrote.
        started_epoch: None,
        // A task can panic after spawning. Its effective launch facts are
        // unavailable here; do not replace them with requested permissions
        // and claim they were granted.
        permissions: None,
        writable_roots: Vec::new(),
        model: None,
        effort: None,
        served: harness::Served::default(),
        grok_trust: None,
        // Whatever it had launched is in the ledger, which the exit status
        // reads.
        leftovers: contained::Leftovers::default(),
        blocked: None,
    }
}

/// What is still running, or may be, a line each: from every invocation this
/// `hrafnar` made (see `contained`), whichever results were reported, and
/// from the commands its sessions relayed, whose processes are other
/// `hrafnar`s' and which only the launch knows of. Ask once the broker has
/// shut down.
fn left_running(
    lifecycle: &crate::supervisor::Lifecycle,
    launch: Option<&crate::launches::Launch>,
) -> Vec<String> {
    let mut lines = crate::report::report_lines(&lifecycle.unresolved());
    if lines.is_empty()
        && let Some(why) = launch.and_then(crate::launches::Launch::unsettled)
    {
        lines.push(format!(
            "teardown outcome unknown: {why}; processes it started may still be running"
        ));
    }
    lines
}

fn print_teardown_warnings(lines: &[String]) {
    if !lines.is_empty() {
        outln!();
    }
    for line in lines {
        outln!("{line}");
    }
}

/// The project root `-C <sel>` names: a registered root as it stands, a path
/// walked up to its `.hrafnar.toml`.
fn selected_root(sel: &str) -> Result<project::ProjectRoot> {
    match project::select(Some(sel))? {
        config::Selection::Exact(dir) => Ok(project::ProjectRoot::observe(&dir)),
        // No HrafnarConfig exists on this path, so there is no `files.local`
        // value from which to take the filename for this diagnostic.
        discover => config::project_root(&discover)?.ok_or_else(|| {
            anyhow::anyhow!(
                "-C {sel}: no .hrafnar.toml at or above {}",
                discover.dir().display()
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn a_panic_seals_with_the_status_fixed_first() {
        use std::task::{Context, Waker};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        for (owner, expected) in [
            (None, 101),
            (Some(CommandExit::Signalled(libc::SIGTERM)), 143),
            (Some(CommandExit::LeftRunning), 3),
        ] {
            let lifecycle = Lifecycle::default();
            if let Some(exit) = owner {
                lifecycle.fix_supervisor_exit(exit);
            }
            let launch =
                crate::launches::Launch::admit(&data, None, crate::launches::Verb::Run, None)
                    .expect("admit");
            let command = async {
                let _seal = SealOnDrop(launch.clone(), Some(&lifecycle));
                panic!("command failed");
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                std::pin::pin!(await_command(command, &lifecycle))
                    .poll(&mut Context::from_waker(Waker::noop()))
            }));
            if owner.is_some() {
                assert!(result.expect("supervisor owns exit").is_pending());
            } else {
                assert!(result.is_err());
            }
            let seal = crate::launches::read_seal(&data, launch.id())
                .expect("read")
                .expect("sealed");
            assert_eq!(seal.exit_code, expected);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A relayed command is the command typed, or none: an argument that is
    /// not UTF-8 refuses the relay instead of being replaced by a lossy copy.
    #[test]
    fn a_relayed_argument_is_exact_or_refused() {
        let typed = ["-p", "review", "\u{e9}t\u{e9}"].map(std::ffi::OsString::from);
        assert_eq!(
            relayed_args(typed.into_iter()).expect("utf-8"),
            ["-p", "review", "\u{e9}t\u{e9}"]
        );
        let raw = std::ffi::OsString::from_vec(vec![b'a', 0xff]);
        let err = relayed_args(std::iter::once(raw)).expect_err("not utf-8");
        assert!(err.to_string().contains("not UTF-8"), "{err}");
    }
}
