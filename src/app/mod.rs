//! The `hrafnar` command itself: argument handling, the run and the verbs.
//! `main.rs` only dispatches between this and the keeper.

use anyhow::{Result, bail};

use crate::cli::{self, Cli};
use crate::exit::CommandExit;
use crate::{
    config, config_cmd, config_write, contained, harness, input, interrupt_cmd, lock, man, project,
    prompt,
};

mod brokered;
mod history;
mod hook;
mod launch;
mod message;
mod provision;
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
/// `hrafnar` could not verify (`Outcome::failed`). Retries are decided
/// separately: an unverified answer is a failure, but resending the request
/// would not verify it.
fn run_failed(r: &harness::HarnessResult) -> bool {
    !r.output.as_ref().is_ok_and(|turn| !turn.outcome.failed())
}

/// The archetype selection: `-a`, or the hidden positional alias.
///
/// The archetype is a flag because a positional archetype shares one namespace
/// with the subcommands, where every new subcommand would shadow any project's
/// archetype of that name. The positional alias is accepted with a warning so
/// orchestration procedures written against it keep working, and while it
/// exists the subcommand names stay reserved (`config::reserved_names`). A
/// stray word such as `hrafnar secruity` is taken as an archetype and reported
/// as an unknown one. A positional `bare` means no archetype.
fn resolve_archetype_arg(flag: Option<&str>, legacy: Option<&str>) -> Result<Option<String>> {
    match (flag, legacy) {
        (Some(_), Some(positional)) => {
            bail!("archetype given twice: -a and a positional '{positional}'\n  Use -a only.")
        }
        (Some(a), None) => Ok(Some(a.to_string())),
        (None, Some("bare")) => {
            errln!("warning: `hrafnar bare` is now plain `hrafnar`; no -a means no archetype");
            Ok(None)
        }
        // The name is not echoed back: this runs before the config is loaded,
        // so a typo would be recommended verbatim (`use hrafnar -a secruity`).
        // The unknown-archetype error that follows lists what is configured.
        (None, Some(positional)) => {
            errln!("warning: the archetype is now a flag; use `hrafnar -a <name>`");
            Ok(Some(positional.to_string()))
        }
        (None, None) => Ok(None),
    }
}

/// A `hrafnar` started inside a session hrafnar launched, which cannot run a
/// harness itself (`crate::broker` says why). The whole command goes to the
/// hrafnar that launched the session, which runs it exactly as typed and
/// relays the result. `None` outside such a session.
async fn nested() -> Result<Option<CommandExit>> {
    let Some(path) = std::env::var_os(crate::broker::client::ENV).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    // First, so from here on a SIGINT or SIGTERM is passed on rather than
    // killing this process.
    let signals = crate::broker::client::signals()?;
    let hello = crate::broker::wire::Hello {
        args: std::env::args_os()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    // The relayed command gets this process's own stdio and reads, writes
    // and fails on it exactly as a direct call would. Borrowed by number:
    // nothing is printed through them here (`crate::out` owns that).
    // SAFETY: fds 0, 1 and 2 stay open for the life of the process.
    let stdio = unsafe { [0, 1, 2].map(|fd| std::os::fd::BorrowedFd::borrow_raw(fd)) };
    // After a second signal, wait as long as the command's forced exit can
    // take: its teardown allowance, then its seal.
    let force_wait =
        crate::contained::Settings::default().terminate_bound() + crate::timings::SEAL_WRITE;
    let code = crate::broker::client::run(
        std::path::Path::new(&path),
        &hello,
        stdio,
        signals,
        // The command holds stdin now. Keeping a copy here would keep a
        // writer blocked after the command stopped reading, instead of
        // seeing EPIPE.
        release_stdin,
        force_wait,
    )
    .await?;
    Ok(Some(CommandExit::from_code(code)))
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
        Some(cli::Command::Message { dry_run, .. } | cli::Command::Resume { dry_run, .. }) => {
            (!dry_run).then_some(Verb::Message)
        }
        Some(_) => None,
        None if cli.session.is_some() => (!cli.dry_run).then_some(Verb::Message),
        None => (!cli.dry_run).then_some(Verb::Run),
    }
}

/// Admit this command as a launch when it is one. Before anything else it
/// does, so a caller's id names it from its first effect, and a launch that
/// fails on the spot still records how it ended.
fn admit(cli: &Cli) -> Result<Option<SealOnDrop>> {
    let requested = cli
        .launch_id
        .clone()
        .map(crate::launches::LaunchId::try_from)
        .transpose()?;
    let Some(verb) = launch_verb(cli) else {
        if requested.is_some() {
            bail!(
                "--launch-id names a run or a message that is sent; this command launches nothing"
            );
        }
        // On `hrafnar sessions` a label selects; anywhere else it would tag
        // nothing.
        if !cli.labels.is_empty() && !matches!(cli.command, Some(cli::Command::Sessions { .. })) {
            bail!("--label tags a run or a message that is sent; this command launches nothing");
        }
        return Ok(None);
    };
    let tags = crate::launches::Tags::observe(&cli.labels)?;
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
    let seal = SealOnDrop(launch, false);
    if minted {
        errln!("launch: {}", seal.0.id());
    }
    Ok(Some(seal))
}

pub async fn run() -> Result<CommandExit> {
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
        hook::run(*event, run.as_deref(), data.as_deref());
        return Ok(CommandExit::Success);
    }
    // Inside a session hrafnar launched: launches go through the hrafnar
    // that launched it (`crate::broker`). Instead of the signal supervisor:
    // the client passes its signals on to the command, which has its own.
    if let Some(exit) = nested().await? {
        // No seal here: the launch belongs to the hrafnar that relayed this.
        let (result, undelivered) = crate::out::settle(Ok(exit));
        report_undelivered(undelivered);
        return result;
    }
    if !matches!(cli.command, Some(cli::Command::Man { .. })) {
        // Resolve once before any command work; no filesystem effects.
        let _ = crate::data::DataDir::process();
    }
    let seal = admit(&cli)?;
    // A launch from a Claude Code session the operator started (not one
    // hrafnar started, whose hook is on its command line): make sure that
    // session runs the caller hook from now on. After admission, so a
    // refused id changes nothing.
    if seal.is_some()
        && crate::broker::relay_context().parent_run.is_none()
        && !crate::broker::inside_worker()
        && std::env::var_os(crate::launches::Tags::SESSION_VAR).is_some_and(|v| !v.is_empty())
    {
        provision::ensure_hook();
    }
    let result = dispatch(&cli, started, seal.as_ref().map(|s| &s.0)).await;
    // What reached stdout is part of the status the launch is sealed with: a
    // success whose output was lost seals as the failure it exits with.
    let (result, undelivered) = crate::out::settle(result);
    // Every way out but a forced exit decides the launch's claims and seals
    // it: a refusal, an error and a finished run here, a panic in the guard's
    // drop. A claim decided already (a finished run) stays decided.
    if let Some(seal) = seal {
        seal.0.release_claims();
        let launch = seal.0.clone();
        seal.finish(match &result {
            Ok(exit) => exit.code(),
            Err(_) => CommandExit::Failed.code(),
        });
        // Read once the seal's winner is fixed: a forced exit that took it
        // decides this command's status, never what it finished with.
        if let Some(code) = launch.forced_exit() {
            return Ok(CommandExit::from_code(code));
        }
    }
    report_undelivered(undelivered);
    result
}

/// After the seal, so a stderr nobody drains cannot hold up the record.
fn report_undelivered(error: Option<std::io::Error>) {
    if let Some(e) = error {
        errln!("error: writing to stdout failed: {e}");
    }
}

/// Seals its launch when dropped by a panic, with the status the process
/// then exits with. The normal path seals through `finish` instead.
struct SealOnDrop(crate::launches::Launch, bool);

/// What an unwinding panic out of `main` exits with.
const PANIC_EXIT: i32 = 101;

impl SealOnDrop {
    fn finish(mut self, code: i32) {
        self.1 = true;
        self.0.seal(code);
    }
}

impl Drop for SealOnDrop {
    fn drop(&mut self) {
        if !self.1 {
            self.0.seal(PANIC_EXIT);
        }
    }
}

async fn dispatch(
    cli: &Cli,
    started: std::time::Instant,
    launch: Option<&crate::launches::Launch>,
) -> Result<CommandExit> {
    // Forward SIGINT/SIGTERM to any running codex process groups before exiting.
    // codex runs in its own process group (so we can kill it and its children as
    // a unit), which means it no longer receives a terminal Ctrl-C implicitly;
    // without this, killing `hrafnar` would leave codex running detached.
    // Installed once, process-wide, and before any harness can be spawned; see
    // `supervisor::install_signal_supervisor` for why it cannot be per-run.
    let lifecycle = crate::supervisor::Lifecycle::default();
    crate::supervisor::install_signal_supervisor(lifecycle.clone(), launch.cloned());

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
        Some(cli::Command::Hook { .. }) => {
            unreachable!("run handles the hook before dispatch")
        }
        Some(cli::Command::Init) => {
            config_write::init(&project::select(selector)?)?;
            return Ok(CommandExit::Success);
        }
        Some(cli::Command::List { projects, all }) => {
            let view = match (projects, all) {
                (true, _) => config_cmd::View::Projects,
                (false, true) => config_cmd::View::All,
                (false, false) => config_cmd::View::Terse,
            };
            config_cmd::run(&project::select(selector)?, view)?;
            return Ok(CommandExit::Success);
        }
        Some(cli::Command::Config) => {
            errln!("warning: `hrafnar config` is now `hrafnar list --all`");
            config_cmd::run(&project::select(selector)?, config_cmd::View::All)?;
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
                    target, *dry_run, selector, started, &lifecycle, launch,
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
                &lifecycle,
                launch,
            )
            .await;
        }
        Some(cli::Command::Resume { id, dry_run }) => {
            errln!("warning: `hrafnar resume <ID>` is now `hrafnar message <ID>`");
            return run_message(
                id, *dry_run, false, false, selector, started, &lifecycle, launch,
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
            from,
            limit,
            expect,
            agent,
            agents,
        }) => {
            transcript::run(&transcript::Request {
                id,
                json: *json,
                from: *from,
                limit: *limit,
                expect: expect.as_deref(),
                selector,
                agent: agent.as_deref(),
                agents: *agents,
            })?;
            return Ok(CommandExit::Success);
        }
        Some(cli::Command::Incidents { limit }) => {
            run_incidents(*limit)?;
            return Ok(CommandExit::Success);
        }
        None => {}
    }

    // Migration: `--session <ID>` is the old spelling of `hrafnar resume <ID>`.
    // Everything that rode along with it is ignored rather than refused, so a
    // procedure written against the old form keeps working until it is updated.
    if let Some(ref session_id) = cli.session {
        errln!("warning: `--session <ID>` is now `hrafnar message <ID>`");
        if cli.profile.is_some() || cli.harness.is_some() || cli.retired_provider.is_some() {
            errln!(
                "warning: --profile/--harness/--provider are ignored on a resume; the \
                 session keeps its own harness and settings"
            );
        }
        return run_message(
            session_id,
            cli.dry_run,
            false,
            false,
            selector,
            started,
            &lifecycle,
            launch,
        )
        .await;
    }

    // Retired: replaced by -p and --harness. Still parsed, so the refusal can
    // say what replaced it rather than clap's "unexpected argument".
    if let Some(ref p) = cli.retired_provider {
        bail!(
            "--provider was removed: pick the profile with -p <name> and its harness \
             with --harness {p}\n  `hrafnar list` lists each profile's harnesses."
        );
    }

    let archetype_arg =
        resolve_archetype_arg(cli.archetype.as_deref(), cli.legacy_archetype.as_deref())?;
    let archetype_arg = archetype_arg.as_deref();

    // A bare `hrafnar` (no arguments at all and nothing piped in) gets the help
    // text. Read before the config so this works outside a project too. With any
    // flag given the operator meant to run something, so a missing stdin falls
    // through to `read_stdin`'s error, which says what is missing, rather than
    // answering with help that silently ignores the flags. Argv presence, not
    // parsed fields, so any argument at all requests a run.
    let early_stdin = if archetype_arg.is_none() && std::env::args_os().len() == 1 {
        match input::read_stdin_optional()? {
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
        None => input::read_stdin()?,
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
    let prov_name = config::choose_harness(
        profile_name,
        profile_def,
        cli.harness,
        cfg.prefer(),
        &harness::is_available,
    )?;
    let definition = profile_def
        .entry(prov_name)
        .expect("choose_harness returns a harness the profile defines");

    let installed = harness::is_available(prov_name);
    let assembled = prompt::assemble(&prime, &stdin_instructions);

    // Dry run: print what would be sent and exit. It launches nothing, so a
    // missing harness only warns.
    if cli.dry_run {
        errln!("harness: {prov_name} ({})", definition.table);
        if !installed {
            errln!("warning: {prov_name} is not installed on this host; a real run would fail");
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
            "{prov_name} is not installed on this host (not found on PATH)\n  \
             Nothing was launched. Install it, or pick another of the profile's \
             harnesses with --harness, or another profile with -p."
        );
    }

    // Harness execution and recording live in launch; views live in history.
    // The host-wide launch lock spaces out `hrafnar` calls fired together.
    let lock_path = std::env::temp_dir().join("hrafnar.lock");
    let lock_file = lock::open_lock_file(&lock_path)?;
    lock::acquire_blocking(&lock_file)?;
    let host_lock: launch::HostLockSlot =
        std::sync::Arc::new(std::sync::Mutex::new(Some(lock_file)));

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
    let data = crate::data::DataDir::process().clone();
    // The project and family are known now; nothing has launched.
    if let Some(launch) = launch {
        launch.resolve(scope.family(), &project_root, None)?;
    }

    // Serves the `hrafnar` calls the session makes (`crate::broker`).
    let broker = brokered::start(&data, &lifecycle);
    if let (Some(launch), Some(_)) = (launch, &broker) {
        launch.serving();
    }

    // Codex run settings from project config: today just the stall timeout,
    // which is tunable (and disableable) because it rests on an empirical codex
    // property rather than a documented contract.
    let mut harness_runtime = harness::HarnessRuntime::from_config(
        lifecycle.clone(),
        cfg.stall_timeout(),
        cfg.claude_token_command.as_deref(),
        data.clone(),
        &scope,
    );
    harness_runtime.broker = broker.as_ref().map(crate::broker::Broker::handle);
    harness_runtime.launch = launch.cloned();

    let settings = harness::RunSettings::from_profile(prov_name, Some(&definition));
    let ctx = std::sync::Arc::new(RecordCtx {
        project_root: project_root.clone(),
        data: data.clone(),
        scope: scope.clone(),
        archetype: arch_name,
        env_keys: settings.env_keys(),
        profile_origin: settings.origin().cloned(),
        operator_prompt: stdin_instructions,
        parent_run: crate::broker::relay_context().parent_run.clone(),
        launch: launch.cloned(),
    });
    let job = Launch {
        spec: harness::LaunchSpec {
            harness: prov_name,
            start: harness::SessionStart::Fresh { id: None },
            settings,
            prompt: assembled.clone(),
            root: project_root,
        },
        runtime: harness_runtime,
        host_lock: std::sync::Arc::clone(&host_lock),
        host_lock_path: lock_path.clone(),
    };
    let mut handle = tokio::spawn(run_launch(job, std::sync::Arc::clone(&ctx)));

    // Hold the lock for the launch spacing, so the next queued `hrafnar` on this
    // host launches that much later. A run that is over sooner releases it
    // then: it is no longer talking to its harness, and its result should not
    // wait on the spacing. The claude auth retry releases it sooner still,
    // before it takes the lock for its replacement.
    let joined = tokio::select! {
        joined = &mut handle => Some(joined),
        () = tokio::time::sleep(crate::timings::LAUNCH_SPACING) => None,
    };
    launch::release_host_lock(&host_lock);
    let joined = match joined {
        Some(joined) => joined,
        None => handle.await,
    };

    // A finished task has already recorded its runs; only a panicked one
    // (which never got the chance) is recorded here.
    let result = match joined {
        Ok(outcome) => outcome.into_result(),
        Err(err) => {
            let why = format!("task panicked: {err}");
            // Each attempt it admitted keeps its real run id, and what it
            // still owed is settled from what the launch saw.
            ctx.reconcile_panic(
                prov_name,
                &why,
                launch::Prompts {
                    sent: &assembled,
                    brief: None,
                },
                launch::PanicSource::Launch,
            );
            let mut result = panicked_result(prov_name, &why);
            result.run_id = launch.and_then(|l| l.run_ids().pop());
            result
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
    let blocked = launch.and_then(crate::launches::Launch::release_claims);
    harness::print_result(&result, blocked.as_deref());
    let left_running = print_left_running(&lifecycle);

    outln!("\nruntime: {}", format_runtime(started.elapsed()));

    // A codex run that died without a final answer returns Ok (so its session
    // id + digest survive), but it is a failure for exit-code purposes: a dead
    // hrafnar that exits 0 lies to scripts and CI. Leftovers are a separate
    // verdict that outranks it.
    Ok(CommandExit::of_runs(run_failed(&result), left_running))
}

/// The result reported for a launch task that panicked.
fn panicked_result(harness: harness::Harness, why: &str) -> harness::HarnessResult {
    harness::HarnessResult {
        credential: None,
        prompt_cache_ttl: None,
        context_window: None,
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
    }
}

/// Print what is still running, or may be, from every invocation this
/// `hrafnar` made (see `contained`), whichever results were reported. Returns
/// whether there was anything: exit 0 promises nothing the run started is
/// alive.
fn print_left_running(lifecycle: &crate::supervisor::Lifecycle) -> bool {
    let lines = crate::report::report_lines(&lifecycle.unresolved());
    if lines.is_empty() {
        return false;
    }
    outln!();
    for line in &lines {
        outln!("{line}");
    }
    true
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

    #[test]
    fn the_archetype_flag_is_taken_as_given() {
        let got = resolve_archetype_arg(Some("security"), None).expect("ok");
        assert_eq!(got.as_deref(), Some("security"));
        assert_eq!(resolve_archetype_arg(None, None).expect("ok"), None);
    }

    #[test]
    fn the_old_positional_archetype_still_works() {
        // Orchestration procedures written against `hrafnar security` keep
        // working until they are updated; they get a warning, not a failure.
        let got = resolve_archetype_arg(None, Some("security")).expect("ok");
        assert_eq!(got.as_deref(), Some("security"));
    }

    #[test]
    fn a_positional_bare_means_no_archetype() {
        // `hrafnar bare` was the old way to say "no priming".
        assert_eq!(resolve_archetype_arg(None, Some("bare")).expect("ok"), None);
    }

    #[test]
    fn an_archetype_given_both_ways_is_refused() {
        let err = resolve_archetype_arg(Some("a"), Some("b"))
            .expect_err("ambiguous")
            .to_string();
        assert!(err.contains("twice"), "{err}");
    }
}
