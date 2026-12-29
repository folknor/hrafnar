//! The Claude-compatible adapters: `claude -p` and `maki -p`, both with
//! stream-json output decoded by `claude_stream`. maki's headless mode
//! reproduces Claude Code's wire format, so one runner drives both and the
//! `Dialect` owns what differs: the argv, the forced environment, and (in
//! `claude_stream`) how the result and its cost are read. Wire compatibility
//! is not equal semantics, which is why the result reading is not shared.
//!
//! The rules both dialects run under:
//!
//! - The session id is minted by the invocation owner before dispatch, so the
//!   in-flight marker goes up before the spawn. The prompt goes on stdin.
//! - Neither has a filesystem sandbox `hrafnar` controls: claude's
//!   `--permission-mode` is a tool-approval policy, and maki has only its own
//!   permission files. Profiles for both must omit `sandbox`, non-empty
//!   `writable_roots` and non-empty `config` (config parsing refuses them),
//!   and a run records no sandbox level.
//! - The result object states the outcome, so `hrafnar` reads nothing from
//!   either harness's transcript and runs no stall watchdog: codex's watchdog
//!   rests on codex writing its rollout every few minutes, which nothing has
//!   established for these harnesses. There is no auto-resume either, because
//!   a failed turn says why.
//! - A first SIGINT ends the turn with a result and keeps the session, which
//!   `hrafnar interrupt`, `hrafnar message` and a signalled `hrafnar` rely on.
//!   Before the first event the group is killed instead.
//!
//! The measured harness behaviour behind these choices is in
//! `reference/claude.md` and `reference/maki.md`.

pub(super) use super::claude_stream::Dialect;
use super::claude_stream::{ClaudeMetrics, ClaudeOutcome, is_claude_init, is_heartbeat};
use super::stream::{Capture, Observer, read_stream};
use super::*;

type SharedClaudeMetrics = std::sync::Arc<std::sync::Mutex<ClaudeMetrics>>;

/// The longest line checked for the `init` event; a longer one is not it.
const CLAUDE_INIT_SCAN_MAX: usize = 1 << 20;

/// Reads the stream for everything the run reports: the stream itself is not
/// captured, so there is no second copy of it to decide anything from.
struct ClaudeObserver {
    metrics: SharedClaudeMetrics,
    lease: Lease,
}

impl Observer for ClaudeObserver {
    fn line_cap(&self) -> Option<usize> {
        Some(STDOUT_CAPTURE_CAP)
    }

    fn line(&mut self, line: &[u8]) {
        if !self.lease.is_ready() && line.len() <= CLAUDE_INIT_SCAN_MAX && is_claude_init(line) {
            self.lease.ready();
        }
        if !is_heartbeat(line) {
            self.lease.output();
        }
        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.record_line(line);
        }
    }

    fn skipped(&mut self) {
        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.skipped();
        }
    }

    fn eof(&mut self) {
        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.eof();
        }
    }

    fn read_error(&mut self) {
        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.read_error();
        }
    }
}

/// How long `hrafnar` lets a claude shell command run in the foreground: 20
/// minutes, the allowance grok gets (`GROK_COMMAND_WAIT_SECS`) for the same
/// reason: long enough for a full gate, short enough that a wedged command
/// cannot hold a run for hours. Set as both `BASH_DEFAULT_TIMEOUT_MS` and
/// `BASH_MAX_TIMEOUT_MS`; see `forced_env` for why the default is the one that
/// matters.
pub(crate) const CLAUDE_COMMAND_WAIT_SECS: u64 = 20 * 60;

/// Claude's switch that forces the 5-minute prompt cache over every other
/// setting, `PromptCacheTtl::VAR` included. An inherited one would leave a
/// session recorded as `1h` writing 5-minute entries, so a run with that TTL
/// sets it to `0`, which claude reads as off. A claude entry's `env` may not
/// set it (`Profile::validate`): a message would lose it, where
/// `prompt_cache_ttl` is recorded and kept.
pub(crate) const FORCE_5M_VAR: &str = "FORCE_PROMPT_CACHING_5M";

/// The flags maki accepts for Claude Code compatibility and then ignores with
/// a warning (`Cli::warn_ignored_flags` in maki's `src/cli.rs`). Passing one
/// would silently drop the setting it names, so `launch_args` must never
/// emit them; the unit test holds it to that. Re-check against maki's list
/// after an upgrade.
#[cfg(test)]
const MAKI_IGNORED_FLAGS: [&str; 15] = [
    "--fallback-model",
    "--settings",
    "--setting-sources",
    "--add-dir",
    "--strict-mcp-config",
    "--include-hook-events",
    "--mcp-config",
    "--tools",
    "--betas",
    "--max-thinking-tokens",
    "--effort",
    "--json-schema",
    "--max-budget-usd",
    "--thinking",
    "--thinking-display",
];

struct WorkerHooks {
    settings: String,
    finish: bool,
}

/// The `--settings` a claude worker runs with: hrafnar's `PreToolUse` hook
/// on Bash (`app::hook`), so a launch one of the worker's agents relays
/// records which agent sent it (`crate::callers`). Exec form, this very
/// binary, with the invocation's run id and the absolute store it records
/// into, so the hook writes where the relayed launch will look and never
/// touches the broker. Claude merges it with the operator's own hooks.
/// `None` when either is unknown: the worker then runs without it.
fn worker_hook_settings(runtime: &HarnessRuntime) -> Option<WorkerHooks> {
    let exe = std::env::current_exe().ok()?;
    let base = runtime.data.absolute_base()?;
    let hook = serde_json::json!({
        "type": "command",
        "command": exe.to_str()?,
        "args": [
            "hook", "claude-pretooluse",
            "--run", runtime.run_id.as_str(),
            "--data", base.to_str()?,
        ],
    });
    let finish = serde_json::json!({
        "type": "command",
        "command": exe.to_str()?,
        "args": [
            "hook", "claude-posttoolbatch",
            "--run", runtime.run_id.as_str(),
            "--data", base.to_str()?,
        ],
    });
    let mut settings = serde_json::json!({
        "hooks": { "PreToolUse": [ { "matcher": "Bash", "hooks": [hook] } ] }
    });
    let has_finish = runtime.broker.is_some() && crate::launches::current().is_some();
    if has_finish {
        settings["hooks"]["PostToolBatch"] = serde_json::json!([{ "hooks": [finish] }]);
    }
    Some(WorkerHooks {
        settings: settings.to_string(),
        finish: has_finish,
    })
}

/// The argv for one launch, after the harness command's own leading args.
/// `settings` is claude's `--settings` overlay; maki ignores the flag, so it
/// is never given one.
fn launch_args(
    dialect: Dialect,
    session: &SessionStart,
    selection: &ModelSpec,
    settings: Option<&str>,
) -> Vec<String> {
    let id = session
        .id()
        .expect("validated caller-minted identity")
        .as_str()
        .to_string();
    // A fresh run writes the session under the id `hrafnar` minted; a resume
    // names the one it continues. Both harnesses spell these the same way.
    // maki parses a hyphenated UUID or its own base58 and echoes the caller's
    // string verbatim, so the minted UUID serves it too; a resume id stays
    // opaque, so a session maki named itself can be resumed.
    let mut args: Vec<String> = if session.is_fresh() {
        vec!["--session-id".to_string(), id]
    } else {
        vec!["--resume".to_string(), id]
    };
    // The stream ends in a result object, whatever the outcome,
    // carrying `is_error`, so the turn classifies itself, as grok's does, and a
    // failed run still names its session. Text output gives neither: only a
    // non-zero exit, and no session id to keep.
    //
    // `stream-json` rather than `json` (which prints only that object at the
    // end) for its first event: an `init`, within half a second of launch,
    // that makes the harness safe to signal (see the wait below).
    let flags: &[&str] = match dialect {
        // `--verbose` is required with stream-json under `--print`. When claude
        // wakes the model for something it waited on, the stream carries a
        // result per turn and the last is the answer. `forced_env` keeps
        // shell commands from being waited on that way. `dontAsk` uses the
        // pre-approved permissions and rejects any interactive prompt, which a
        // headless run could never answer.
        Dialect::Claude => &[
            "--print",
            "--permission-mode",
            "dontAsk",
            "--output-format",
            "stream-json",
            "--verbose",
        ],
        // maki needs no `--verbose` for stream-json, and takes no permission
        // mode outside its SDK mode (it refuses `--permission-mode` under
        // `-p`): an unattended `-p` run denies whatever would prompt,
        // which is claude's `dontAsk`. Never `--trust`: `hrafnar` grants no
        // folder trust, so an untrusted project's `.maki` config can tighten
        // maki's permissions but not loosen them (trust the operator gave
        // maki itself still applies: a saved trust answer, the operator's
        // `trust.paths`, and then a trusted project's allow rules). maki's
        // built-in rules allow file edits inside the working directory, so a
        // maki with no permissions file can edit the project.
        // Background tasks are already off under `-p`. maki reads the prompt
        // from stdin in full when no prompt argument is given.
        Dialect::Maki => &["-p", "--output-format", "stream-json"],
    };
    args.extend(flags.iter().map(ToString::to_string));
    // The profile's `model` and `effort`. For maki the model is its own
    // `provider/model-id`, provider meaning the model vendor (OpenRouter's
    // `openrouter/free` router is `openrouter/openrouter/free`), and effort
    // is refused at config parsing because maki ignores `--effort`. Without a
    // model maki takes the last one it used, then its configured default.
    args.extend_from_slice(selection.args());
    if let (Dialect::Claude, Some(settings)) = (dialect, settings) {
        args.push("--settings".to_string());
        args.push(settings.to_string());
    }
    args
}

/// Environment the adapter sets before the profile's, so a profile can
/// restate any of it.
fn forced_env(dialect: Dialect) -> Vec<(&'static str, String)> {
    match dialect {
        // Keep the model's shell commands in the foreground. `--print` waits for
        // a background command of the main conversation and wakes the model
        // with its outcome, but not so for a subagent's
        // (`reference/claude.md`, "Background work"). One the subagent put
        // there is killed if it still runs 5 seconds after the main
        // conversation's last reply. One moved there at its timeout is killed
        // when the subagent ends. The work is lost under a run that exits 0:
        // the reader refuses the first as an answer (`Background` in
        // `claude_stream`), but in the second the model has replied since, so
        // nothing marks it.
        //
        // Claude's switch removes the `run_in_background` parameter and the
        // move at a timeout: the output comes back in the call, and a command
        // that takes too long fails where the model sees it.
        //
        // The cost of the switch is Bash's 2-minute default timeout, which
        // kills a longer foreground command outright. The model can pass its
        // own `timeout`, but under `dontAsk` a permission allowlist that names
        // commands (like `Bash(python3 *)`) denies any call carrying one
        // (observed), so the default is the limit that actually applies, and it
        // is raised to `CLAUDE_COMMAND_WAIT_SECS`: a 150s command then ran to
        // completion. The maximum is raised with it, for a model that is
        // allowed to pass a timeout.
        Dialect::Claude => {
            let wait_ms = (CLAUDE_COMMAND_WAIT_SECS * 1000).to_string();
            vec![
                ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1".to_string()),
                ("BASH_DEFAULT_TIMEOUT_MS", wait_ms.clone()),
                ("BASH_MAX_TIMEOUT_MS", wait_ms),
            ]
        }
        // maki runs on the operator's own config, as claude does on its
        // settings: its bash timeout is a config option (`[plugins.bash]`),
        // not an environment variable, and is the operator's to set. Its XDG
        // directories are not isolated per run, because sessions live under
        // the state directory (isolation breaks resume) and isolating only
        // the config would hide the operator's providers and permissions.
        Dialect::Maki => Vec::new(),
    }
}

/// The leftovers with the run's token removed from their command lines: a
/// hook or wrapper can pass the token to a process as an argument.
pub(super) fn redacted_leftovers(
    mut leftovers: crate::contained::Leftovers,
    redactor: &super::claude_token::Redactor,
) -> crate::contained::Leftovers {
    for proc in leftovers
        .killed
        .iter_mut()
        .chain(leftovers.survivors.iter_mut())
    {
        proc.cmdline = redactor.redact_cut(&proc.cmdline);
    }
    leftovers
}

pub(super) async fn run_claude_compat(
    dialect: Dialect,
    claudemd: Option<String>,
    launch: &super::LaunchSpec,
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
    admission: &Admission,
) -> Result<RunOutput, NotEstablished> {
    let harness = dialect.harness();
    let session = &launch.start;
    let selection = &launch.settings.selection;
    // Over the profile's env, and over this process's environment, which the
    // child otherwise inherits: the prompt cache TTL and the context window,
    // launch policies carried to every message, and the token last, which
    // exists only because the child's own credential was already found
    // wanting.
    let ttl = launch
        .settings
        .prompt_cache_ttl
        .filter(|_| dialect == Dialect::Claude);
    let window = launch
        .settings
        .context_window
        .filter(|_| dialect == Dialect::Claude);
    // The profile's instruction files, read by `harness::vet` before anything
    // was prepared, so an unreadable one refused the launch (`claudemd`).
    let claudemd = claudemd.filter(|_| dialect == Dialect::Claude);
    let overlaid =
        (dialect == Dialect::Claude || launch.settings.claude_token.is_some()).then(|| {
            let mut env = launch.settings.env.clone().unwrap_or_default();
            // Always stated for claude, so a pinned session's `1` does not
            // reach a session it launches through `hrafnar` without one.
            let disable = if claudemd.is_some() { "1" } else { "0" };
            env.insert(
                super::claudemd::DISABLE_VAR.to_string(),
                disable.to_string(),
            );
            if claudemd.is_some() {
                env.insert(
                    super::claudemd::DISABLE_MEMORY_VAR.to_string(),
                    "1".to_string(),
                );
            }
            if let Some(ttl) = ttl {
                env.insert(super::PromptCacheTtl::VAR.to_string(), ttl.to_string());
                if ttl == super::PromptCacheTtl::OneHour {
                    env.insert(FORCE_5M_VAR.to_string(), "0".to_string());
                }
            }
            if let Some(window) = window {
                env.insert(
                    super::ContextWindow::CLAUDE_VAR.to_string(),
                    window.to_string(),
                );
            }
            if let Some(token) = &launch.settings.claude_token {
                env.insert(
                    super::claude_token::TOKEN_VAR.to_string(),
                    token.value().to_string(),
                );
            }
            env
        });
    let env = overlaid.as_ref().or(launch.settings.env.as_ref());
    // maki too: the token command's token reaches it when set, and it
    // inherits an API key like any child.
    let redactor = super::claude_token::Redactor::for_child(env);
    let prompt = launch.prompt.as_str();
    let project_root = launch.root.as_path();

    // The invocation owner supplies a fresh UUID; runners never mint IDs.
    // Entry validation also protects direct runner callers.
    selection
        .validate(harness)
        .map_err(NotEstablished::before_spawn)?;
    session
        .validate(harness)
        .map_err(NotEstablished::before_spawn)?;
    let hook_settings = (dialect == Dialect::Claude)
        .then(|| worker_hook_settings(runtime))
        .flatten();
    let mut args = launch_args(
        dialect,
        session,
        selection,
        hook_settings.as_ref().map(|hooks| hooks.settings.as_str()),
    );
    // Passed on every launch, a resume included: claude reuses the system
    // prompt it recorded until the session is compacted, and renders it
    // afresh, from these arguments, after.
    if let Some(text) = claudemd.filter(|text| !text.is_empty()) {
        args.push("--append-system-prompt".to_string());
        args.push(text);
    }
    // Open the attempt's span of the session transcript (`span`). Only
    // claude's transcript is located. A fresh session's file must not exist
    // yet; a resume's must be found exactly once. Anything else leaves the
    // attempt's bytes unattributed rather than guessed.
    let harness_home = match dialect {
        Dialect::Claude => crate::transcript::claude_config_dir(&launch.root),
        Dialect::Maki => super::home::maki_sessions(&launch.root),
    };
    let opening = match (dialect, session.id()) {
        (Dialect::Claude, Some(id)) => {
            match crate::transcript::find_claude_transcript(harness_home.as_deref(), id.as_str()) {
                crate::transcript::Located::Absent if session.is_fresh() => {
                    Some(super::span::Opening::fresh())
                }
                crate::transcript::Located::Found(path) if !session.is_fresh() => {
                    super::span::Opening::existing(&path).ok()
                }
                _ => None,
            }
        }
        _ => None,
    };

    // Launched under a keeper (`contained::spawn`), which gives the harness
    // its own process group and tears down every shell it started when the
    // run ends.
    let spec = ProcessSpec::new(
        admission,
        args,
        project_root,
        &forced_env(dialect),
        env,
        &[],
        Stdin::Pipe(prompt.as_bytes().to_vec()),
    );
    // The lifecycle clears a stale interrupt request on a resume (one would
    // mark a failed resume as interrupted, hiding claude's stated reason), and
    // refuses to launch once `hrafnar` was told to stop: a launch then would
    // only be killed before its first event, and, a stopped run being
    // recorded as interrupted, file a row and print a resume command for a
    // session claude may never have written.
    //
    // The session id is known before the run starts (generated for a fresh
    // run, passed in for a resume), so the in-flight marker goes up before the
    // spawn. That ordering is load-bearing: `hrafnar message` releases its
    // session launch lock when the launch signal below fires, and a second
    // message must then find this marker, or it launches beside this run
    // instead of interrupting it. Removed on any early return below.
    //
    // The keeper's pid is offered on the marker for `hrafnar interrupt` only
    // once the harness has printed its `init` event (`lease.ready()` in the
    // reader). A SIGINT before claude installs its handler takes the default
    // action and kills it with nothing printed; after, it ends the turn with a
    // result object. maki installs its handler after reading the prompt and
    // before printing `init` (`print::run`), so the same rule holds for it.
    // The marker declares the session's credential source, so a message can
    // prepare the credential before ending a first turn that has no row yet.
    let owner = Lease::known_as(
        session.id().expect("validated caller-minted identity"),
        harness,
        project_root,
        &runtime.data,
        &runtime.run_id,
        runtime.reservation.clone(),
        runtime.predecessor.as_ref(),
        launch.settings.credential_policy(harness),
        harness_home.as_deref(),
    );
    let lease = Lease::clone(&owner);
    let (mut run, pipes) = Run::spawn_with_hooks(
        harness,
        &spec,
        session,
        LeaseUse::Owned(owner),
        runtime,
        hook_settings.is_some_and(|hooks| hooks.finish),
    )
    .map_err(NotEstablished::before_spawn)?;

    let claude_metrics = std::sync::Arc::new(std::sync::Mutex::new(
        ClaudeMetrics::new(dialect).redacting(redactor.clone()),
    ));
    let stderr_shared = new_shared_buf();
    let stdout_task = tokio::spawn(read_stream(
        pipes.stdout,
        Capture::head(new_shared_buf(), 0),
        ClaudeObserver {
            metrics: std::sync::Arc::clone(&claude_metrics),
            lease: lease.clone(),
        },
    ));
    let stderr_task = tokio::spawn(read_capped(
        pipes.stderr,
        STDERR_CAPTURE_CAP,
        std::sync::Arc::clone(&stderr_shared),
    ));
    run.track(&stdout_task);
    run.track(&stderr_task);
    run.launch(launched).await?;

    // Wait for the harness, but end the turn if `hrafnar` is signalled to
    // stop. Probed on Claude Code 2.1.284 mid-command: a SIGINT to claude ends
    // the turn at once, kills the running command, and still prints a result
    // object (`is_error: true`, `terminal_reason: "aborted_tools"`) naming the
    // session, which then resumes normally. A SIGTERM also leaves a resumable
    // session but prints nothing, so there would be no result to record; the
    // stop path therefore always forwards SIGINT. maki answers SIGINT and
    // SIGTERM alike with a `cancelled` result (exit 130 or 143). Before the
    // first event the harness may not have a handler yet, so then the group
    // is killed instead, as codex's is (`Run::wait`'s stop arm).
    run.wait(std::future::pending::<()>()).await;
    let ended = run.finish().await;
    let interrupt_requested = ended.interrupt_requested;
    let stopped_by_signal = ended.stopped_by_signal;
    let leftovers = ended.leftovers;
    // `Unknown` when the keeper could not report it. The run still goes on to
    // what claude printed: its answer and session survive an unknown
    // teardown, which the ledger already fails the command for.
    let status = ended.status;
    let _ = collect_reader(
        stdout_task,
        &new_shared_buf(),
        runtime.drain_grace,
        &format!("{harness} stdout"),
    )
    .await;
    let stderr_buf = collect_reader(
        stderr_task,
        &stderr_shared,
        runtime.drain_grace,
        &format!("{harness} stderr"),
    )
    .await;
    let write_res = ended.stdin;
    // Read as claude wrote it. Text derived from either stream is printed and
    // recorded, so it passes `redactor` first (`claude_token`).
    let stderr = String::from_utf8_lossy(&stderr_buf).into_owned();

    // The echoed ID wins on a fresh run in case claude reassigned the requested
    // UUID; on resume, retain the ID the caller asked us to continue.
    let keep_id = |echoed: Option<String>| session.result_id(echoed);
    let metrics = claude_metrics
        .lock()
        .map(|metrics| metrics.clone())
        .unwrap_or_default();
    let mut served = metrics.served();
    let concluded = metrics.conclude(&stderr);
    let turns = metrics.turn_count();
    let usage = metrics.whole_usage();
    let denials = metrics.denials.clone();
    // Every established turn records its digest, a clean answer included:
    // exit, capture, turns and usage are what an orchestrator accounts a run
    // by, whatever became of it, as codex's always are.
    let digest = Digest {
        turns,
        usage,
        denials: denials.clone(),
        ..status_digest(status)
    };
    // An interrupt explains the missing answer, so claude's own complaint
    // about being cut off is not kept as a stated reason; `ended` applies
    // "an answer wins over an interrupt request".
    let settle = |outcome: Outcome| {
        let outcome = outcome.ended(interrupt_requested, stopped_by_signal, None);
        if outcome.interrupted() {
            Outcome {
                stated: None,
                unverified: None,
                ..outcome
            }
        } else {
            outcome
        }
    };
    // Whether the harness printed its first event, which carries the session
    // id. Past that point the session may exist, so a run that then ends
    // without a result keeps its id: a session that turns out not to exist
    // costs one resume that fails cleanly, while a dropped id loses the turn
    // most worth resuming. For claude the transcript is on disk by then. maki
    // saves only once the session holds a message, which is after it connects
    // to the model provider, so a maki killed in between leaves an id with no
    // session behind it; no stream event tells the two apart, and maki
    // refuses a resume of such an id cleanly ("not found", exit 1).
    let started = lease.is_ready();
    let stripped_stderr = super::claude_stream::strip_ansi(&stderr);
    let stderr_said = !stripped_stderr.trim().is_empty();

    let mut blocked = None;
    let mut cut_short = false;
    let (mut text, outcome, session_id) = match concluded {
        Ok(ClaudeOutcome::Answered {
            text,
            session_id,
            cut,
        }) => {
            // Only a SIGINT the keeper delivered is hrafnar's: a request
            // alone may have come after someone else's.
            cut_short = cut && ended.interrupt_delivered;
            let mut outcome = Outcome::answered(Answer::Captured);
            if cut && !cut_short {
                outcome = outcome.unverified(format!(
                    "{harness}'s Stop hooks were cut short, and not by hrafnar; one could have \
                     asked for more work"
                ));
            }
            (text, outcome, session_id)
        }
        Ok(ClaudeOutcome::NoAnswer {
            stated,
            unverified,
            stopped,
            text,
            session_id,
            auth,
            blocked: verdict,
        }) => {
            blocked = verdict;
            let mut outcome = Outcome::no_answer().auth(auth);
            if let Some(stop) = stopped {
                outcome = outcome.stop(stop);
            }
            if let Some(reason) = stated {
                outcome = outcome.stated(reason);
            }
            if let Some(reason) = unverified {
                outcome = outcome.unverified(reason);
            }
            (text, outcome, session_id)
        }
        // No result, but the harness had started: interrupted before it
        // could answer for itself, or died (killed from outside, crashed)
        // after starting. Dropping its id (as an `Err` would, `invoke`
        // setting none) makes the one turn most worth resuming unresumable.
        // A death is `Ok` with no stated reason, as for codex, because the
        // harness stated none. An interrupted one shows the interrupt text
        // instead of the error. The text names the stream's last line only
        // when stderr was blank: stderr itself goes to the digest below.
        Err(e) if started => (
            if interrupt_requested {
                String::new()
            } else if stderr_said {
                format!("({harness} ended without a result)")
            } else {
                format!("({harness} ended without a result: {e})")
            },
            Outcome::no_answer(),
            None,
        ),
        // Stopped before the first event, or no result object and claude
        // never started. A stopped group was killed before the harness could
        // have written anything, so there is no session to name: recording
        // one would print a resume command that fails. Otherwise the prompt
        // may never have arrived, which is the more useful thing to say when
        // it didn't.
        // Either way the process's evidence goes back with the error, every
        // output-bound copy of it without the token: the stderr excerpt
        // redacted before it is cut, the leftover command lines as an
        // answer's are.
        Err(e) => {
            let error = if stopped_by_signal && harness == Harness::Claude {
                // Run::wait observed the stop while the replacement was
                // live. Keep its cause so fallback can distinguish a deadline
                // from a wrapper that exited independently during teardown.
                runtime
                    .lifecycle
                    .stopped(|cause| format!("not started: {cause} before {harness}'s first event"))
            } else if stopped_by_signal {
                anyhow::anyhow!(
                    "not started: hrafnar was signalled to stop before {harness}'s first event"
                )
            } else {
                match write_res {
                    Err(write_err) => redactor.redact_error(write_err.context(e.to_string())),
                    Ok(()) => redactor.redact_error(e),
                }
            };
            let no_turn = claude_metrics
                .lock()
                .map(|metrics| metrics.no_turn())
                .unwrap_or(NoTurn::Unknown);
            return Err(NotEstablished::spawned(
                error,
                Spawned {
                    exit: status,
                    no_turn,
                    // Escapes stripped first, since one can split the token,
                    // and a token cut off at the end of the capture removed
                    // too.
                    stderr: Spawned::excerpt(&stripped_stderr, &redactor),
                    leftovers: redacted_leftovers(leftovers, &redactor),
                    // claude refuses inside a turn, so its verdicts arrive
                    // with a result, never here.
                    blocked: None,
                },
            ));
        }
    };
    let mut outcome = settle(outcome);
    if cut_short {
        outcome = outcome.cut_short(stopped_by_signal);
    }
    if harness == Harness::Claude
        && !interrupt_requested
        && !runtime.lifecycle.stop_requested()
        && status.code() == Some(0)
        && metrics.hook_stopped()
        && crate::finish::finished(&runtime.data, &runtime.run_id)
    {
        text.clear();
        outcome = Outcome {
            ended_by: super::outcome::EndedBy::SelfFinished,
            ..Outcome::no_answer()
        };
    }
    // A death's stderr, escapes stripped first since one can split the
    // token, the only account of it (`death_stderr`).
    let digest = Digest {
        stderr: death_stderr(&outcome, blocked.as_ref(), &stripped_stderr, &redactor),
        ..digest
    };
    // A run whose end hrafnar did not see as clean may have spent more than
    // its last result stated. Read from the termination evidence hrafnar
    // observed, not the outcome: an earlier answer wins the outcome over a
    // later kill. A stop claude declares itself (a turn limit) is not on this
    // list: it ends with a result, whose delta the stream checks judge.
    // `!status.success()` is also true of an exit hrafnar could not confirm.
    if (interrupt_requested || stopped_by_signal || !status.success() || outcome.interrupted())
        && let Some(ledger) = served.ledger.as_mut()
    {
        ledger.mark_partial(crate::harness::PartialReason::RunNotConfirmedClean);
    }
    let text = if outcome.interrupted() && text.trim().is_empty() {
        outcome.placeholder(harness)
    } else {
        text
    };
    // What the run printed and recorded, without its token. Command lines in
    // the teardown evidence too: a hook or wrapper can pass the token to a
    // process as an argument. The session id is left as claude gave it: a
    // changed one could not be resumed.
    let text = redactor.redact(text);
    let outcome = Outcome {
        stated: outcome.stated.map(|s| redactor.redact(s)),
        unverified: outcome.unverified.map(|s| redactor.redact(s)),
        stopped: outcome.stopped.map(|stop| Stop {
            raw: redactor.redact(stop.raw),
            ..stop
        }),
        ..outcome
    };
    let served = served.redacted(&redactor);
    let leftovers = redacted_leftovers(leftovers, &redactor);
    // Sealed after teardown: nothing of this attempt writes to it any more.
    let transcript_span = match (&opening, session.id()) {
        (Some(opening), Some(id)) => {
            match crate::transcript::find_claude_transcript(harness_home.as_deref(), id.as_str()) {
                crate::transcript::Located::Found(path) => super::span::seal(opening, &path)
                    .ok()
                    .map(|sealed| sealed.span),
                _ => None,
            }
        }
        _ => None,
    };
    Ok(RunOutput {
        transcript_span,
        text,
        digest: Some(digest),
        outcome,
        model_evidence: metrics.model_evidence.at(),
        session_id: keep_id(session_id),
        harness_home,
        served,
        leftovers,
        blocked: redacted_blocked(blocked, &redactor),
    })
}

/// The refusal without the run's token: its text is printed and recorded
/// like the outcome's reasons, and is never cut, so it is redacted whole.
fn redacted_blocked(
    blocked: Option<super::Blocked>,
    redactor: &super::claude_token::Redactor,
) -> Option<super::Blocked> {
    blocked.map(|b| super::Blocked {
        text: redactor.redact(b.text),
        ..b
    })
}

/// Sum claude's result-event metrics, mapped onto the codex-shaped `Usage`:
/// codex's `input_tokens` includes the cached part, while claude reports
/// uncached input, cache writes and cache reads separately, so all three are
/// summed and the reads are the cached share. Only result events contribute.
#[cfg(test)]
fn summarize_claude_output(stdout: &str) -> ClaudeMetrics {
    summarize_output(Dialect::Claude, stdout)
}

#[cfg(test)]
fn summarize_output(dialect: Dialect, stdout: &str) -> ClaudeMetrics {
    let mut metrics = ClaudeMetrics::new(dialect);
    for line in stdout.lines() {
        metrics.record_line(line.as_bytes());
    }
    // The whole stream, read to its end.
    metrics.eof();
    metrics
}

/// The outcome of a whole stream, read as a run reads it.
#[cfg(test)]
fn interpret_claude_output(
    redactor: &super::claude_token::Redactor,
    dialect: Dialect,
    stdout: &str,
    stderr: &str,
) -> Result<ClaudeOutcome> {
    let mut metrics = ClaudeMetrics::new(dialect).redacting(redactor.clone());
    for line in stdout.lines() {
        metrics.record_line(line.as_bytes());
    }
    metrics.eof();
    metrics.conclude(stderr)
}

#[cfg(test)]
fn claude_usage(stdout: &str) -> (Option<u32>, Option<Usage>) {
    let metrics = summarize_claude_output(stdout);
    (metrics.turn_count(), metrics.whole_usage())
}

#[cfg(test)]
fn claude_served(stdout: &str) -> Served {
    summarize_claude_output(stdout).served()
}

#[cfg(test)]
#[path = "claude_tests.rs"]
mod tests;

/// Neither dialect has hrafnar-managed permission files to prepare: each runs
/// on its own permission configuration.
pub(super) fn prepare(_launch: &super::LaunchSpec) {}

/// Refuse an environment claude would inherit, at a launch or a message
/// alike, that hides its sessions. `var` reads that environment. (A profile's
/// env is refused when the config is read: `harness::home`.)
pub(super) fn refuse_config_dir_in(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> anyhow::Result<()> {
    if var("CLAUDE_CONFIG_DIR").is_some() {
        anyhow::bail!(
            "not launched: CLAUDE_CONFIG_DIR is set in the environment hrafnar was started in. \
             hrafnar does not support a moved claude config directory: a later `hrafnar \
             message` could not find the session. Unset it."
        );
    }
    // Claude is Node, which decodes HOME as UTF-8: a HOME that is not reaches
    // it altered, so where it keeps the session is not known and its
    // transcript could not be found.
    if let Some(home) = var("HOME")
        && home.to_str().is_none()
    {
        anyhow::bail!(
            "not launched: HOME ({}) is not valid UTF-8, which claude cannot represent, so \
             hrafnar could not find the session it writes. Run hrafnar with a HOME that is.",
            std::path::Path::new(&home).display()
        );
    }
    Ok(())
}
