//! The codex adapter. A fresh run is `codex exec --json -o FILE` (the stream
//! carries `thread_id`); a resume is `codex exec resume ID --json -o FILE`.
//! The prompt goes on stdin. `rollout` decodes rollouts and the exec stream,
//! `watch` is the progress watchdog's codex source, `roots` renders writable
//! roots as a config override, and `forensics` renders codex evidence into
//! digests and incident bundles.
//!
//! Argv order is a rule: the fixed overrides (`--skip-git-repo-check`,
//! `approval_policy`, `--ignore-rules`, `--ignore-user-config`, the reasoning
//! summary, the sandbox selection, derived writable roots, workspace network)
//! come before the profile's raw `config` entries. Codex takes the last `-c`,
//! so a profile can restate any fixed override and win. The reason for each
//! flag is on the line that passes it.
//!
//! The final message is picked in priority order:
//!
//! 1. The `-o` file, which codex writes only for a real final message.
//! 2. An answer recovered from the rollout: the exact answer the watchdog
//!    killed on, else the current turn's phase-tagged `final_answer`.
//! 3. The last unphased stream message, as interim text only.
//!
//! With none of them, `Outcome::placeholder` supplies the wording and stderr
//! is appended as detail. The runner never fails on a non-zero exit once a
//! turn started, so the session ID and digest survive a dead run.
//!
//! Rollout reads (watchdog, recovery, incident tail) all use the one `Scope`
//! computed here from the rollout's length before spawn, so none of them can
//! attribute an earlier turn's bytes to this run.

pub(crate) mod forensics;
mod ledger;
pub(crate) mod rollout;
mod roots;
mod verdict;
pub(crate) mod watch;

use super::*;
use crate::transcript::{RolloutOffset, Scope};

/// Nudge sent when auto-resuming a codex run that died without a final answer.
const RESUME_NUDGE: &str = "The previous turn ended without a final answer. \
Continue from exactly where you left off and produce your complete final response now.";

/// Codex's recovery from its mid-turn death: a run that ended with no real
/// final answer (no `-o` capture and nothing recovered from the rollout) is
/// resumed once with a nudge, cache still warm, because the work was real and
/// a warm resume can finish it. A run that captured or recovered an answer is
/// not retried. `harness::recovery` applies the vetoes before this: a stated
/// failure (codex's `error` + `turn.failed` pair) is a verdict on the request,
/// so resending it costs a second run to hear the same refusal, and an
/// operator interrupt is a decision, not a death. A stall timeout is a death
/// like any other, whatever stdout said before it: a turn that reported
/// `turn.completed` and left no answer in `-o` or the rollout is nudged once
/// for its answer, as it is when codex exits cleanly in that state.
pub(super) fn recovery(r: &HarnessResult) -> Option<&'static str> {
    r.output
        .as_ref()
        .is_ok_and(|turn| !turn.outcome.has_answer())
        .then_some(RESUME_NUDGE)
}

// Readiness is a byte-level fact; session discovery and model evidence are
// bounded line-level facts.
pub(super) struct CodexObserver {
    pub(super) lease: Lease,
    /// Still looking for `thread.started`.
    pub(super) scanning: bool,
    pub(super) evidence: CodexEvidence,
    /// What the stall watchdog reads from stdout (`watch::StdoutProgress`).
    pub(super) progress: std::sync::Arc<watch::StdoutProgress>,
    /// The invocation's usage, read from every line; the runner reads it
    /// once the reader has been joined.
    pub(super) usage: std::sync::Arc<std::sync::Mutex<rollout::ExecUsage>>,
    /// Whether a turn was established, as stdout shows it.
    pub(super) start: std::sync::Arc<std::sync::Mutex<StartFacts>>,
}

/// What stdout says about turn establishment. `thread.started` is its own
/// fact, never inferred from the session id, which a resume knows before it
/// spawns. Its absence proves no turn only on a read that was whole: EOF
/// reached and no line skipped.
#[derive(Default)]
pub(super) struct StartFacts {
    thread_started: bool,
    /// A JSON line with a string `type`: an exec event, which only a started
    /// thread prints, so its presence leaves a turn possible.
    event: bool,
    eof: bool,
    skipped: bool,
}

/// How the process ended its turn establishment, read once it is reaped.
enum Establishment {
    /// `thread.started` was seen, or something that could have belonged to a
    /// turn: the adapter reports the turn.
    Turn,
    /// No turn was seen; `NoTurn::Confirmed` only when stdout was read whole
    /// and held nothing.
    None(NoTurn),
}

impl super::stream::Observer for CodexObserver {
    fn first_bytes(&mut self) {
        self.lease.ready();
    }
    // A longer line is skipped unread: an item the model produced then goes
    // unstamped, which errs towards a colder clock, never a warmer one.
    fn line_cap(&self) -> Option<usize> {
        Some(1 << 20)
    }
    fn skipped(&mut self) {
        if let Ok(mut usage) = self.usage.lock() {
            usage.skipped();
        }
        if let Ok(mut start) = self.start.lock() {
            start.skipped = true;
        }
    }
    fn eof(&mut self) {
        if let Ok(mut usage) = self.usage.lock() {
            usage.eof();
        }
        if let Ok(mut start) = self.start.lock() {
            start.eof = true;
        }
    }
    fn line(&mut self, line: &[u8]) {
        self.lease.output();
        if let Ok(mut usage) = self.usage.lock() {
            usage.line(line);
        }
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(line) else {
            return;
        };
        let kind = val.get("type").and_then(|t| t.as_str());
        if let (Some(kind), Ok(mut start)) = (kind, self.start.lock()) {
            start.event = true;
            start.thread_started |= kind == "thread.started";
        }
        if self.scanning
            && kind == Some("thread.started")
            && let Some(id) = val.get("thread_id").and_then(|t| t.as_str())
        {
            self.lease.set_session(id);
            self.scanning = false;
        }
        self.evidence.observe(&val);
        if let Some(notice) = self.progress.observe(&val) {
            self.lease.retry_notice(&notice.message);
        }
    }
}

/// Model evidence in codex's exec JSON (`ModelEvidence`). Each item type
/// named here comes from a model response: exec submits no user shell
/// commands, so a `command_execution` is one the agent called, and the
/// unified-exec sources are processes the agent started. Anything else,
/// `error` and any type a later exec adds, counts for nothing until it is
/// checked. A message or reasoning item counts on arrival: exec emits those
/// only once the model has produced them. A tool item counts at its start,
/// which is when the model called it; it completes when the tool ends, long
/// after the model's request, so a completion whose start was seen adds
/// nothing, and one whose start was missed proves only that the model ran
/// sometime in the invocation, so it counts at the invocation's start.
/// `turn.completed` alone counts for nothing: a prompt-submit hook can block
/// the input before any sampling and still complete the turn.
#[derive(Clone)]
pub(super) struct CodexEvidence {
    pub(super) stamp: super::ModelEvidence,
    pub(super) started_epoch: u64,
    /// Tool items started and not yet completed.
    open_items: std::collections::HashSet<String>,
}

const CODEX_MODEL_OUTPUT: [&str; 2] = ["agent_message", "reasoning"];
const CODEX_MODEL_TOOLS: [&str; 6] = [
    "command_execution",
    "file_change",
    "mcp_tool_call",
    "collab_tool_call",
    "web_search",
    "todo_list",
];

impl CodexEvidence {
    pub(super) fn new(started_epoch: u64) -> Self {
        Self {
            stamp: super::ModelEvidence::default(),
            started_epoch,
            open_items: std::collections::HashSet::new(),
        }
    }

    fn observe(&mut self, event: &serde_json::Value) {
        let phase = match event.get("type").and_then(|t| t.as_str()) {
            Some("item.started" | "item.updated") => Phase::Started,
            Some("item.completed") => Phase::Completed,
            _ => return,
        };
        let Some(item) = event.get("item") else {
            return;
        };
        let Some(kind) = item.get("type").and_then(|t| t.as_str()) else {
            return;
        };
        let id = item.get("id").and_then(|i| i.as_str()).map(str::to_owned);
        if CODEX_MODEL_OUTPUT.contains(&kind) {
            self.stamp.stamp();
        } else if CODEX_MODEL_TOOLS.contains(&kind) {
            match phase {
                Phase::Started => {
                    self.stamp.stamp();
                    self.open_items.extend(id);
                }
                Phase::Completed => {
                    let was_open = id.is_some_and(|id| self.open_items.remove(&id));
                    if !was_open {
                        self.stamp.stamp_at(self.started_epoch);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Started,
    Completed,
}

/// Name of the codex permissions profile `hrafnar` synthesises for `read-only`.
///
/// Never read from the operator's config (`--ignore-user-config` drops that
/// file, and the profile is defined entirely by the `-c` overrides below), so
/// the name only has to avoid colliding with a built-in (those all start `:`).
const CODEX_READ_ONLY_PROFILE: &str = "hrafnar-read-only";

/// The codex arguments that select a sandbox level.
///
/// Every level but `read-only` is `--sandbox <level>`. `read-only` is not,
/// and the reason is worth the paragraph.
///
/// A `read-only` run needs sockets for the same reason a `workspace-write` one
/// does: the seccomp filter codex installs when network access is off denies
/// `bind`, `connect`, `listen`, `accept`, `getsockname`, `getsockopt`,
/// `setsockopt` and `sendto` outright, and permits `socket()` only for
/// AF_UNIX, so a unix socket can be created and then used for nothing. That
/// filter is not scoped to a sandbox level; it is installed whenever the
/// network policy is `Restricted`, which `read-only` always was.
///
/// There is no `sandbox_read_only.network_access` to turn it off.
/// `SandboxPolicy::ReadOnly` does carry a `network_access` field, but nothing
/// in the legacy `sandbox_mode` pipeline ever sets it: `derive_permission_
/// profile` maps `SandboxMode::ReadOnly` to `PermissionProfile::read_only()`,
/// whose network policy is hardcoded `Restricted`. Only the workspace-write
/// arm consults config, which is why the sibling override below exists and has
/// no read-only counterpart.
///
/// The one surface that *can* express "read-only filesystem, network enabled"
/// is codex's named-permissions pipeline: a `[permissions.<id>]` profile
/// extending the built-in `:read-only` with `network.enabled = true`. The
/// catch is that `resolve_permission_config_syntax` returns `Legacy` the
/// instant a `sandbox_mode` override is present, and `Legacy` makes
/// `[permissions]` profiles inert. So selecting the profile means **not**
/// passing `--sandbox` at all; the two mechanisms cannot be combined.
///
/// Giving up `--sandbox` on the path that matters most deserved evidence
/// rather than a reading of the source, so `scripts/readonly_network_check.py`
/// measures three configurations against one witness program. Verified on
/// codex-cli 0.151.0:
///
/// ```text
///                      --sandbox read-only   profile, restricted   profile, enabled
///   write_cwd          EROFS                 EROFS                 EROFS
///   read_etc_hostname  ok                    ok                    ok
///   unix_connect       EPERM                 EPERM                 ok
///   unix_sockopt       EPERM                 EPERM                 ok
///   inet_socket_create EPERM                 EPERM                 ok
///   inet_bind_listen   EPERM                 EPERM                 ok
///   tcp_connect        EPERM                 EPERM                 ok
/// ```
///
/// The middle column is the load-bearing one. It is the same profile with
/// network left restricted, and it reproduces `--sandbox read-only` exactly,
/// which is what establishes that dropping the flag does not widen the
/// filesystem, separately from the network change. `write_cwd` stays `EROFS`
/// in all three: the guarantee `.hrafnar.toml` advertises for `read-only` is
/// intact, and only the socket lines move.
///
/// Note the witnesses are `connect()` and socket options, not `bind()` on a
/// unix path. Under `read-only` nothing is writable, so binding an AF_UNIX
/// socket cannot succeed on filesystem grounds however the filter is set; what
/// a read-only run gains is the ability to *reach* something already
/// listening, plus AF_INET egress.
///
/// Enabling network is as blunt here as it is for `workspace-write`: the
/// filter is all-or-nothing and codex exposes no AF_UNIX-only knob on Linux
/// (`NetworkToml` has `unix_sockets` and `allow_local_binding`, but only
/// `seatbelt.rs` reads them; the Linux path is `landlock.rs`, where network
/// `Enabled` with no proxy means no filter is installed at all). Deliberately
/// *not* configuring a proxy also keeps us out of `NetworkSeccompMode::
/// ProxyRouted`, which would be worse than the status quo: it denies AF_UNIX
/// `socket()` entirely.
fn codex_sandbox_args(level: &str) -> Vec<String> {
    if level != "read-only" {
        return vec!["--sandbox".to_string(), level.to_string()];
    }
    vec![
        "-c".to_string(),
        format!(r#"permissions.{CODEX_READ_ONLY_PROFILE}.extends=":read-only""#),
        "-c".to_string(),
        format!("permissions.{CODEX_READ_ONLY_PROFILE}.network.enabled=true"),
        "-c".to_string(),
        format!(r#"default_permissions="{CODEX_READ_ONLY_PROFILE}""#),
    ]
}

pub(super) async fn run_codex(
    launch: &super::LaunchSpec,
    sandbox: &str,
    root_paths: &[String],
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
    admission: &Admission,
) -> Result<RunOutput, NotEstablished> {
    let session = &launch.start;
    let selection = &launch.settings.selection;

    selection
        .validate(Harness::Codex)
        .map_err(NotEstablished::before_spawn)?;
    session
        .validate(Harness::Codex)
        .map_err(NotEstablished::before_spawn)?;
    // The helper returns the exclusively-created path needed in argv. Cleanup
    // transfers to run_codex_json, which handles its pre-guard stop and guards
    // every fallible launch path after that.
    let last_msg_path = new_output_file().map_err(NotEstablished::before_spawn)?;

    // Exec-level options shared by both paths.
    let mut args: Vec<String> = vec![
        "exec".to_string(),
        // `hrafnar` is routinely launched from a directory that is not itself a
        // git repo (an umbrella dir whose repos live in subdirectories). Codex
        // refuses to start there ("Not inside a trusted directory and
        // --skip-git-repo-check was not specified"), so pass it always.
        // Marking the directory `trust_level = "trusted"` does not help
        // (verified on 0.149.0): the repo check runs ahead of project trust,
        // so there is no config-side fix. The filesystem guarantee is the
        // sandbox selection, which this flag does not touch: it only waives
        // codex's own "am I in a repo?" precondition.
        "--skip-git-repo-check".to_string(),
        // `--sandbox` alone is not a filesystem guarantee. The model can ask
        // to leave the sandbox, and only `approval_policy = "never"` has that
        // refused outright. Exec does not default to it: a new thread takes
        // the configured policy, a resumed one the policy it was saved with.
        // Under any other, a request goes to the configured reviewer, and
        // codex's own `auto_review` one grants them, layering write access
        // onto the read-only profile for the turn: a bare
        // `codex exec --sandbox read-only` was seen to write a file that way,
        // with `auto_review` set in the operator's config. An explicit `-c`
        // outranks the configured and the saved policy alike, so this holds
        // the guarantee whatever the operator's config or an interactive turn
        // left behind.
        "-c".to_string(),
        "approval_policy=\"never\"".to_string(),
        // The second, independent hole in the same guarantee, and the one that
        // fires in the field. Codex's execpolicy `.rules` files are not
        // only an approval allowlist: a `prefix_rule(..., decision="allow")`
        // whose pattern matches *every* parsed segment of a command makes
        // `exec_policy.rs` return `Skip { bypass_sandbox: true }`, which the
        // orchestrator resolves to `SandboxType::None`. On Linux the sandbox is
        // purely an argv wrapper, so that is not a weakened sandbox; it is no
        // sandbox at all. `approval_policy="never"` does not gate this branch,
        // and `read-only` is exposed exactly as much as `workspace-write`
        // (`unsandboxed_execution_allowed` only tests for deny-*read* entries,
        // which neither level has). Verified on 0.151.0 against an operator
        // `~/.codex/rules/default.rules` carrying `["brokkr","status"]` and
        // `["ln","-s"]`: under `--sandbox read-only`, `ln -s /etc/hostname x`
        // created the link, and `brokkr status` wrote a row into
        // `~/.local/share/brokkr/history.db`, both outside every writable root.
        // Prefixing one non-allowlisted segment (`echo probe; ...`) made the
        // identical command sandboxed, so enforcement tracks the shape of the
        // command the model happened to type and reads as flaky. Upstream
        // documents this ("control which commands Codex can run outside the
        // sandbox"): codex works as intended, it is hrafnar's guarantee that
        // breaks. `--ignore-rules` drops the user and project rule layers for
        // this invocation only, leaving interactive codex untouched; the
        // root-owned `/etc/codex/rules/` layer still loads, correctly.
        // Redirecting `CODEX_HOME` would also kill the bypass but would move
        // auth, sessions and rollout discovery with it.
        "--ignore-rules".to_string(),
        // The general form of the same rule: a `hrafnar` run is a function of
        // `.hrafnar.toml` plus argv, never of a file the operator edited for
        // unrelated reasons. Both holes above are ambient global codex config
        // voiding a profile's advertised guarantee, and pinning each hole as
        // it is found leaves the next one live, so drop
        // `$CODEX_HOME/config.toml` wholesale. Auth is unaffected: it resolves
        // from `CODEX_HOME` independently of this flag (verified: a run with
        // it authenticates and completes). It does not replace
        // `--ignore-rules`: rules live outside config.toml, and measured, this
        // flag alone leaves the bypass open. Two deliberate consequences: a
        // profile with no `model` takes codex's built-in default rather than
        // the operator's, and a profile naming a custom `model_provider` must
        // define it in its own `config`.
        "--ignore-user-config".to_string(),
        // Rollout reasoning items carry `encrypted_content` (sealed server-side
        // and undecryptable here), and on the default `auto` summary setting
        // their `summary` arrays come back empty, so a rollout records *what* a
        // run did and never *why*, and intent has to be inferred from the
        // command sequence. `detailed` fills the summaries, which `src/transcript.rs` forensics
        // and `hrafnar sessions <id>` can then surface. Passed before profile
        // `config` overrides, so a profile can still set `none` where the
        // summaries are not worth their tokens.
        "-c".to_string(),
        "model_reasoning_summary=\"detailed\"".to_string(),
    ];
    args.extend(codex_sandbox_args(sandbox));
    args.extend_from_slice(selection.args());
    // Writable roots the host needs for a build, derived by the caller (see
    // `invoke`, and `src/writable_roots/` for why they are derived at all).
    // Placed before profile `config` so a profile can restate
    // `sandbox_workspace_write.writable_roots` and win.
    //
    // A `workspace-write` resume states them even when there are none: codex
    // otherwise restores the roots its session last had, which the row would
    // not record and `hrafnar message` promises to derive afresh.
    let stated = !session.is_fresh() && sandbox == "workspace-write";
    if stated || !root_paths.is_empty() {
        args.push("-c".to_string());
        args.push(roots::config_override_paths(root_paths));
    }
    // A `workspace-write` run gets network access, because without it codex
    // cannot use **unix domain sockets**, which has nothing to do with the
    // network and everything to do with how the filter is written.
    //
    // The seccomp filter codex installs when network access is off
    // (`linux-sandbox/src/landlock.rs`) unconditionally denies `bind`,
    // `connect`, `listen` and `accept`, returning `EPERM`. It carves out
    // AF_UNIX for `socket()` and `socketpair()` only, so an AF_UNIX socket can
    // be created and then used for nothing that needs a pathname. A daemon or
    // worker test suite that binds a socket under its own target directory
    // fails with `Operation not permitted` on a path that is demonstrably
    // writable: verified by binding in the cwd, which codex grants
    // unconditionally, and getting the same errno. So no `writable_roots`
    // entry can fix it; there is no path for which it works. `socketpair`
    // has the carve-out, so socketpair-only tests pass, which makes the
    // failure look flaky.
    //
    // Enabling network access is blunt: the filter is all-or-nothing, so this
    // restores AF_INET egress too, and codex offers no AF_UNIX-only knob. It
    // matches what an operator execpolicy allowlist gives a matching command
    // without `--ignore-rules` (no wrapper, so no filter), applied to every
    // command instead of the ones whose argv matched a rule. The upstream
    // asymmetry looks like an oversight: `landlock.rs` keeps `recvfrom`
    // allowed so `cargo clippy`'s socketpair machinery works, and misses the
    // four pathname syscalls.
    //
    // Scoped to `workspace-write` because this key only exists for that level.
    // `read-only` needs the same grant (the filter denies `connect` there too)
    // and gets it from the permissions profile in `codex_sandbox_args`, there
    // being no `sandbox_read_only.network_access`.
    if sandbox == "workspace-write" {
        args.push("-c".to_string());
        args.push("sandbox_workspace_write.network_access=true".to_string());
    }

    // The profile's context window, carried to every resume from the session
    // record (`ContextWindow`). Config validation refuses a raw override of
    // the same key, so the value recorded is the one codex got.
    if let Some(window) = launch.settings.context_window {
        args.push("-c".to_string());
        args.push(format!("{}={window}", super::ContextWindow::CODEX_KEY));
    }

    // Keep raw config after generated settings; ModelSpec owns its selector
    // precedence and the values recorded for restoration.
    args.extend_from_slice(selection.config_args());

    // A fresh run captures the new session id from the stream; the `resume`
    // subcommand carries the id we already know. Both stream `--json` and take
    // `-o` (placed at the subcommand level for resume, exec level for fresh).
    let known_session_id = if session.is_fresh() {
        args.push("--json".to_string());
        args.push("-o".to_string());
        args.push(last_msg_path.clone());
        None
    } else {
        // Without `-C`, codex resumes in the directory the session last ran
        // in, not the one it is started in: elsewhere when the project moved,
        // or the operator took the session up from another directory. A
        // message runs in the recorded project, so the directory is stated.
        args.push("-C".to_string());
        args.push(launch.root.to_string_lossy().into_owned());
        args.push("resume".to_string());
        let session_id = session.id().expect("resume identity").as_str();
        args.push(session_id.to_string());
        args.push("--json".to_string());
        args.push("-o".to_string());
        args.push(last_msg_path.clone());
        session.id().cloned()
    };
    // The prompt is on stdin, said explicitly: with no prompt argument codex
    // reads a piped stdin unasked and announces it on stderr ("Reading
    // prompt from stdin..."), ahead of any error it then prints, such as a
    // missing login, whose line `verdict::login_refusal` must find first.
    // `-` selects the same read with no notice, on `exec` and `exec resume`.
    args.push("-".to_string());

    run_codex_json(
        launch,
        args,
        &last_msg_path,
        known_session_id,
        launched,
        runtime,
        admission,
    )
    .await
}

/// Shared codex runner. `args` must include `--json` and `-o <last_msg_path>`.
/// Pipes the prompt on stdin and distills a `Digest` (usage, turns, captured,
/// exit/signal, log lines, transcript) from the NDJSON stream plus the `-o`
/// backstop. `known_session_id` is `Some` on resume (we already know it) and
/// `None` on a fresh run (parsed from `thread.started`). Never bails on a
/// non-zero exit: a halted/errored run still reports what it produced.
async fn run_codex_json(
    launch: &super::LaunchSpec,
    args: Vec<String>,
    last_msg_path: &str,
    known_session_id: Option<SessionId>,
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
    admission: &Admission,
) -> Result<RunOutput, NotEstablished> {
    let env = launch.settings.env.as_ref();
    let prompt = launch.prompt.as_str();
    let project_root = launch.root.as_path();
    // Launched under a keeper (`contained::spawn`), which puts codex in a
    // process group of its own, out of reach of a terminal SIGINT (the signal
    // supervisor stops runs instead), and tears down everything codex started
    // (exec-server, unified-exec cells, sandboxed shells in sessions of their
    // own, MCP servers) when the run ends, however it ends.
    let spec = ProcessSpec::new(
        admission,
        args,
        project_root,
        // Make a codex panic legible: without this it exits 1 with no trace,
        // and the rollout records no reason for the death either. A
        // default, so an explicit profile override still wins; and part of the
        // spec, so the incident replay carries it by construction.
        &[("RUST_BACKTRACE", "1".to_string())],
        env,
        &[],
        Stdin::Pipe(prompt.as_bytes().to_vec()),
    );
    // Size of the rollout transcript *before* this run appends to it. A resume
    // writes into the same file as every earlier turn, so the watchdog needs to
    // know where this run's events begin; otherwise a previous turn's
    // `final_answer` would look like proof that this run had finished, and a
    // quiet mid-turn wedge would be killed as a "stranded completion".
    //
    // A byte offset rather than a timestamp on purpose: rollout timestamps carry
    // milliseconds but our own clock string is second-resolution, so a turn that
    // completed in the same second as this run's launch would slip through a
    // time-based filter. The offset has no such race: it is exact. Zero for a
    // fresh run, whose rollout does not exist yet.
    // An unknown baseline becomes Scope::Untrusted, which withholds every rollout
    // answer for this run: the watchdog never strands it and recovery never reads
    // one, though the stall timeout still bounds it. It is emphatically not the same as
    // Scope::From(0): falling back to zero for a *resume* whose rollout could not be
    // read would scope the scan to the entire session history, and an old
    // `final_answer` from a previous turn could then authorise killing a genuine
    // mid-turn wedge, or be recovered as this run's answer.
    // Resolve once so baseline, watchdog and recovery search the same home.
    let codex_home = crate::transcript::codex_home(
        env.and_then(|e| e.get("CODEX_HOME")).map(String::as_str),
        env.and_then(|e| e.get("HOME")).map(String::as_str),
        project_root,
    );
    let mut baseline_problem = None;
    // The same measurement opens the attempt's transcript span (`span`), with
    // a digest of the prefix the seal checks after teardown.
    let mut opening = None;
    let rollout_baseline: Option<u64> = match (codex_home.as_deref(), known_session_id.as_ref()) {
        (None, _) => {
            baseline_problem = Some("Codex home is unknown".to_string());
            None
        }
        // Fresh run: a new session id, so its rollout does not exist yet and
        // every byte in it will be ours. Zero is exact here, not a fallback.
        (Some(_), None) => {
            opening = Some(super::span::Opening::fresh());
            Some(0)
        }
        // Resume: the rollout already holds earlier turns, so we must know
        // exactly where they end. If we cannot read it, we do not guess.
        (Some(_), Some(sid)) => {
            let opened = crate::transcript::find_codex_rollout(codex_home.as_deref(), sid.as_str())
                .for_run()
                .and_then(|path| {
                    super::span::Opening::existing(&path)
                        .map_err(|e| format!("the rollout could not be read: {e}"))
                });
            match opened {
                Ok(opened) => {
                    let start = opened.start();
                    opening = Some(opened);
                    Some(start)
                }
                Err(why) => {
                    baseline_problem = Some(why);
                    None
                }
            }
        }
    };
    let rollout_scope = rollout_baseline.map_or(Scope::Untrusted, |offset| {
        Scope::From(RolloutOffset(offset))
    });
    if let Some(problem) = baseline_problem {
        errln!(
            "warning: {problem} for session {}; no answer can be read from the rollout \
             for this run, so it is neither recovered nor taken as finished; the stall \
             timeout still applies",
            known_session_id
                .as_ref()
                .map(SessionId::as_str)
                .unwrap_or("?")
        );
    }

    let start = std::time::Instant::now();
    // Installed before anything can return, so the `-o` file goes on every
    // path, the lifecycle's stop refusal included.
    let _output_cleanup = RemoveOnDrop(last_msg_path.to_string());
    // A resume knows its session id, so its in-flight marker goes up before the
    // spawn: `hrafnar message` releases its session launch lock when the launch
    // signal fires, and a second message must then find this marker to
    // interrupt the run rather than launch beside it. A fresh run's marker goes
    // up when `thread.started` reaches the reader (`Lease::set_session`);
    // nobody can message a session whose id has not been printed. The marker
    // shows `hrafnar sessions` the turn in flight instead of the previous
    // turn's response, so a hung run does not look like an idle session.
    //
    // The keeper's pid is offered on the marker only from codex's first stdout
    // byte. On an npm install the pid is a node wrapper (`codex-cli/bin/
    // codex.js`) that forwards one SIGINT to the native binary, but installs
    // that forwarding only after spawning it. A SIGINT before then kills the
    // wrapper and orphans codex, still holding the session's writer lock
    // (`$CODEX_HOME/thread-writer-locks/ID.lock`), so the resume `hrafnar
    // interrupt` hands back would fail "already has an active writer". The
    // interrupt signals the leader only, never the group: the wrapper already
    // forwards, and a group signal would hand the native binary a second copy.
    let session = match known_session_id.as_ref() {
        Some(sid) => SessionStart::Resume(sid.clone()),
        None => SessionStart::Fresh { id: None },
    };
    // The marker carries the resolved home: until this run's row is written,
    // it is the only record of where `hrafnar transcript` finds the rollout.
    let owner = match session.id() {
        Some(sid) => Lease::known_as(
            sid,
            Harness::Codex,
            project_root,
            &runtime.data,
            &runtime.run_id,
            runtime.reservation.clone(),
            runtime.predecessor.as_ref(),
            None,
            codex_home.as_deref(),
        ),
        None => Lease::learned_in(
            Harness::Codex,
            project_root,
            &runtime.data,
            &runtime.run_id,
            runtime.reservation.clone(),
            runtime.predecessor.as_ref(),
            codex_home.as_deref(),
        ),
    };
    let lease = Lease::clone(&owner);
    let scanning_for_session_id = known_session_id.is_none();
    let (mut run, pipes) = Run::spawn(
        Harness::Codex,
        &spec,
        &session,
        LeaseUse::Owned(owner),
        runtime,
    )
    .map_err(NotEstablished::before_spawn)?;

    // Bound in-memory buffering: a runaway/noisy harness could otherwise OOM
    // `hrafnar` long before the 1 MiB forensic tail is applied. Buffer up to a
    // generous cap and keep draining past it so codex never blocks on a full
    // pipe. Real reviews are far under the cap.
    //
    // These are spawned rather than joined inline because the wait below has to
    // be interruptible, and because pipe EOF is *not* a reliable completion
    // signal; see the reaping comment further down.
    let evidence = CodexEvidence::new(super::now_epoch_secs());
    let progress = std::sync::Arc::new(watch::StdoutProgress::default());
    let exec_usage = std::sync::Arc::new(std::sync::Mutex::new(rollout::ExecUsage::default()));
    let start_facts = std::sync::Arc::new(std::sync::Mutex::new(StartFacts::default()));
    let stdout_shared = new_shared_buf();
    let stderr_shared = new_shared_buf();
    let stdout_task = tokio::spawn(super::stream::read_stream(
        pipes.stdout,
        super::stream::Capture::head(std::sync::Arc::clone(&stdout_shared), STDOUT_CAPTURE_CAP),
        CodexObserver {
            lease: lease.clone(),
            scanning: scanning_for_session_id,
            evidence: evidence.clone(),
            progress: std::sync::Arc::clone(&progress),
            usage: std::sync::Arc::clone(&exec_usage),
            start: std::sync::Arc::clone(&start_facts),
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

    // Records that *we* ended the run, and why. See `Outcome::ended`.
    let mut terminated_by_hrafnar: Option<crate::harness::Termination> = None;
    // Forensics from the watchdog verdict, carried onto the digest and into the
    // incident bundle.
    let mut watchdog_answer: Option<String> = None;
    let mut quiet_secs: Option<u64> = None;
    let mut last_rollout_event: Option<crate::transcript::EventKind> = None;
    let mut rollout_unobserved = false;

    // Wait for codex, but stay interruptible: the wait ends on reap, and the
    // watchdog can pre-empt it. Everything `hrafnar` knows about a run (digest,
    // incident bundle, sidecar row) is computed below this point, so a wait
    // that blocks on a codex that finished its turn and never exits (observed
    // on 0.147.0: answer on disk, 10+ hours hung) produces nothing at all.
    // On a stranded completion the run is terminated, reaped, and the
    // recovered `final_answer` reported as usual. A signalled `hrafnar` ends
    // the turn as `hrafnar interrupt` would, through the lifecycle's stop arm.
    // The watchdog judges codex only, never the teardown of what it left.
    let watchdog = {
        let watchdog = crate::watchdog::wait_for_stranded_completion(
            lease.session_watch(),
            codex_home.clone(),
            rollout_scope,
            std::sync::Arc::clone(&progress),
            runtime.timings,
        );
        async move {
            let verdict = watchdog.await;
            errln!("watchdog: {}", verdict.reason);
            verdict
        }
    };
    if let Some(verdict) = run.wait(watchdog).await {
        terminated_by_hrafnar = Some(verdict.termination());
        watchdog_answer = verdict.final_answer;
        quiet_secs = Some(verdict.quiet_secs);
        last_rollout_event = verdict.last_event.clone();
        rollout_unobserved = !verdict.source_observed;
    }
    // The keeper was waited for before the marker goes, so the session read
    // as in flight until nothing of the run was left. Whether the consumed
    // interrupt request *counts* waits until we know if an answer was produced.
    let ended = run.finish().await;
    let ended_at = std::time::Instant::now();
    let interrupt_requested = ended.interrupt_requested;
    let stopped_by_signal = ended.stopped_by_signal;
    let leftovers = ended.leftovers;
    // `None` when the keeper could not report it: the digest then shows no
    // exit code, the run reads as suspicious (bundled, transcript read), and
    // its session and any answer survive; the ledger already fails the
    // command for the unknown teardown.
    let status = ended.status;

    // The child is reaped, so the run is over regardless of what the pipes do.
    //
    // Waiting on pipe EOF here would reintroduce a hang of its own: EOF needs
    // *every* holder of the write end to close it, which includes any process
    // codex spawned that inherited the descriptors. Reaping is the authoritative
    // signal; give the readers a moment to drain what is already buffered, then
    // take what they have. (Codex 0.147.0 has no production `Stdio::inherit`
    // on the exec path: `codex-rs/core/src/spawn.rs` gives children null or
    // piped stdio, so this is defence in depth rather than a known live path.)
    let stdout_buf = collect_reader(
        stdout_task,
        &stdout_shared,
        runtime.drain_grace,
        "codex stdout",
    )
    .await;
    let stderr_buf = collect_reader(
        stderr_task,
        &stderr_shared,
        runtime.drain_grace,
        "codex stderr",
    )
    .await;
    let write_res = ended.stdin;
    // Read after the drain: a `thread.started` the reader saw late is still
    // this run's id, though it no longer puts a marker up.
    let watched_session_id = lease.session();
    let duration_ms = start.elapsed().as_millis();

    // Parse the NDJSON stream: session id, streamed final message, turn count
    // and any non-JSON log lines. We do NOT bail on a non-zero
    // exit here: the whole point of the digest is that a halted or errored run
    // still yields whatever it produced, with the exit status recorded.
    let stdout = String::from_utf8_lossy(&stdout_buf);
    let rollout::Stream {
        session_id: parsed_session_id,
        interim_message: stream_message,
        turns,
        log_lines,
        turn_error,
        retry_notice: parsed_retry_notice,
        stop,
    } = rollout::stream(&stdout);
    // `collect_reader` joined the reader, even one it aborted, so the live
    // fold is final here.
    let usage = exec_usage
        .lock()
        .ok()
        .and_then(|u| u.usage(matches!(status, crate::process::Exit::Code(0))));
    // The live reader's copy knows when it arrived; the parsed one is the
    // fallback for a reader cut off before it.
    let retry_notice = progress
        .retry_notice()
        .map(|notice| notice.line_at(ended_at))
        .or(parsed_retry_notice);

    // The -o file is written via a path separate from the NDJSON stream, only
    // on a real final message. A non-empty file is thus the authoritative
    // completed signal; it survives a frozen stream. Its absence means the run
    // ended without a final report (crashed, killed, or yielded out).
    let final_from_file = match tokio::fs::read_to_string(&last_msg_path).await {
        Ok(s) => {
            let s = s.trim().to_string();
            if s.is_empty() { None } else { Some(s) }
        }
        Err(_) => None,
    };
    // (the `-o` temp file is removed by `_output_cleanup` on scope exit)

    let captured = final_from_file.is_some();

    // On resume we already know the session id; on a fresh run it comes from
    // the stream. `watched_session_id` is the same id as published live by the
    // stdout reader, and is the fallback for when that reader was aborted before
    // EOF: `parsed_session_id` comes from re-parsing `stdout_buf`, which a
    // truncated capture can leave without the `thread.started` line. Losing the
    // id would cost us the transcript, the recovery path and the sidecar row.
    let session_id = known_session_id
        .map(|id| id.as_str().to_owned())
        .or(parsed_session_id)
        .or(watched_session_id);

    // Only pay for transcript forensics when the run looks wrong; a clean
    // captured run needs no post-mortem. Look under the run's effective
    // CODEX_HOME (a profile env override) so a custom codex home is searched.
    // Read before choosing the final message: codex routinely finishes the turn
    // on disk (task_complete) yet exits non-zero and truncates both the `--json`
    // stream and the `-o` file, so the rollout is the authoritative record.
    let suspicious = !captured || !status.success();
    let transcript = if suspicious {
        // Scoped to the bytes this run appended (see `rollout_baseline`), so a
        // previous turn's `final_answer` can never be recovered as ours.
        // With no baseline there is nothing to read it for, and the missing
        // answer stays unknown rather than reading as none from no bytes.
        match session_id.as_deref() {
            Some(sid) if rollout_scope != Scope::Untrusted => {
                let summary = crate::transcript::find_codex_rollout(codex_home.as_deref(), sid)
                    .for_run()
                    .and_then(|path| {
                        crate::transcript::summarize(&path, rollout_scope)
                            .map_err(|e| format!("the rollout could not be read: {e}"))
                    });
                match summary {
                    Ok(summary) => Some(summary),
                    Err(why) => {
                        errln!("warning: no answer recovered for codex session {sid}: {why}");
                        None
                    }
                }
            }
            _ => None,
        }
    } else {
        None
    };

    // Final-message priority is in the module doc. Recovery keys on the
    // rollout's phase-tagged `final_answer`, never on `task_complete`: codex
    // fires `task_complete` on aborted turns too, so it cannot tell a
    // truncated-but-completed run (answer on disk, exit 1 at shutdown, closing
    // stream events and `-o` lost) from a genuine mid-turn death. Both look
    // like `exit 1 / captured false / turns 0` on stdout.
    // A trailing turn can reset the summary's answer. Preserve the exact
    // scoped evidence that licensed our kill even if the rollout later changes.
    // Final rollout bytes alone cannot reconstruct this decision: detection's
    // saved answer is a separate temporal input. Pure fold/outcome tests cover
    // their own rules; invoke fixtures exercise this live composition.
    let recovered =
        watchdog_answer.or_else(|| transcript.as_ref().and_then(|t| t.final_answer.clone()));
    // The bundle's answer flag must agree with recovery: a trailing
    // turn resets the summary's `final_answer`, but the watchdog's scoped
    // answer still proves this run produced one.
    let answer_in_scope = recovered.is_some();
    let recovered_from_transcript = final_from_file.is_none() && recovered.is_some();
    let final_message = final_from_file.or(recovered).or(stream_message);

    // A process that ended on its own having printed no exec event and left
    // no answer established no turn. A stop by hrafnar (watchdog, interrupt,
    // signal) keeps the turn path, which owns how a stopped run reads, even
    // before `thread.started`: its termination and `quiet_secs` live on the
    // `Outcome`, a stall reaped there is bundled, and an interrupt or signal
    // explains itself. Moving it to the no-turn `Err` would copy the stop
    // into `Spawned` for no better record; a resume stopped there names the
    // session it was asked for, which exists.
    let establishment = {
        let facts = start_facts.lock().ok();
        let turn_seen = facts.as_ref().is_none_or(|f| f.thread_started || f.event);
        let stopped = terminated_by_hrafnar.is_some() || interrupt_requested || stopped_by_signal;
        if turn_seen || final_message.is_some() || stopped {
            Establishment::Turn
        } else {
            let whole = facts.as_ref().is_some_and(|f| f.eof && !f.skipped)
                && stdout_buf.len() < STDOUT_CAPTURE_CAP;
            if whole && stdout.trim().is_empty() {
                Establishment::None(NoTurn::Confirmed)
            } else {
                Establishment::None(NoTurn::Unknown)
            }
        }
    };
    if let Establishment::None(no_turn) = establishment {
        let stderr = String::from_utf8_lossy(&stderr_buf);
        let blocked = (no_turn == NoTurn::Confirmed
            && matches!(status, crate::process::Exit::Code(1)))
        .then(|| verdict::login_refusal(&stderr))
        .flatten();
        // The pre-turn sentence: codex's own when it refused, else its
        // first stderr line. The excerpt keeps the rest. No incident bundle:
        // the record could not point at one, and the excerpt, which keeps
        // stderr's tail where a crash trace sits, is the evidence.
        let error = match (&blocked, stderr.lines().find(|l| !l.trim().is_empty())) {
            (Some(blocked), _) => anyhow::anyhow!("codex did not start a turn: {}", blocked.text),
            (None, Some(line)) => anyhow::anyhow!("codex did not start a turn: {}", line.trim()),
            (None, None) => anyhow::anyhow!("codex did not start a turn and printed nothing"),
        };
        let error = match write_res {
            Err(write_err) => write_err.context(error.to_string()),
            Ok(()) => error,
        };
        let redactor = super::claude_token::Redactor::for_child(env);
        return Err(NotEstablished::spawned(
            redactor.redact_error(error),
            Spawned {
                exit: status,
                no_turn,
                stderr: Spawned::excerpt(&stderr, &redactor),
                leftovers,
                blocked,
            },
        ));
    }

    let answer = if captured {
        Answer::Captured
    } else if recovered_from_transcript {
        Answer::Recovered
    } else {
        Answer::None
    };
    let mut outcome = Outcome::answered(answer);
    outcome.stated = turn_error;
    // A stopped turn's text is not an answer, recovered or interim. The `-o`
    // file outranks the stop: exec writes it only when the turn completed,
    // so a capture says the stop did not end this turn's answer.
    if let Some(stop) = stop.filter(|_| !captured) {
        outcome = outcome.stop(stop);
    }
    // Killed by the watchdog: whatever it spent after its last record is
    // unaccounted, so its ledger cannot be complete.
    let killed = terminated_by_hrafnar.is_some();
    let outcome = outcome.ended(
        interrupt_requested,
        stopped_by_signal,
        terminated_by_hrafnar,
    );
    let interrupted = outcome.interrupted();

    // Seal the attempt's span of the rollout now, after teardown and before
    // any recovery attempt appends to the same file, and read what it spent
    // from its own records (`ledger`).
    let sealed = match (&opening, session_id.as_deref()) {
        (Some(opening), Some(sid)) => {
            let located = crate::transcript::find_codex_rollout(codex_home.as_deref(), sid);
            seal_rollout(opening, located)
        }
        (None, _) => Err("the rollout start was unknown".to_owned()),
        (_, None) => Err("the session is unknown".to_owned()),
    };
    // Codex's own refusal on this invocation's terminal rollout record. It
    // decides over stdout's `turn.failed`, and a refusal only the rollout
    // shows is enough. With no sealed span nothing is attributed, so nothing
    // is classified. A watchdog reaping the process after the refusal leaves
    // it standing.
    let mut blocked = None;
    let (transcript_span, ledger) = match sealed {
        Ok(sealed) => {
            let whole = sealed.bytes.len() as u64 == sealed.span.end;
            blocked = verdict::terminal_refusal(sealed.own(), whole);
            let ended_cleanly = !interrupted && !killed && !stopped_by_signal;
            let ledger = ledger::ledger(
                sealed.before(),
                sealed.own(),
                opening.as_ref().is_some_and(super::span::Opening::is_fresh),
                ended_cleanly,
            );
            (Some(sealed.span), Some(ledger))
        }
        Err(why) => {
            if session_id.is_some() {
                errln!("warning: this run's part of the rollout is not attributed: {why}");
            }
            (None, None)
        }
    };

    // Whether to bundle is this adapter's policy over its own evidence, not a
    // property of the outcome: a suspicious codex run is bundled even when it
    // answered (recovered, or captured with a bad exit), while a claude or grok
    // answer with a bad exit is not. So there is deliberately no
    // `is_incident` on `Outcome`; only the interrupt exclusion is shared.
    // Dump a full forensic bundle for the same suspicious runs we post-mortem:
    // stderr with its backtraces, the raw stream, the transcript tail, the
    // exact argv, and codex's version. Then the next death is over-instrumented and
    // diagnosable without a repro, since codex records no reason for a death
    // in its rollout. A stated failure is still bundled; its stated reason
    // becomes the bundle's verdict, so it does not read as a hang.
    // An operator interrupt is not an incident: the missing answer is explained.
    // Nor is a refusal codex classified (`blocked`) that left no answer: its
    // reason is known, and `invoke` records it as the verdict.
    let refused = blocked.is_some() && !outcome.has_answer();
    let incident_path = if suspicious && !interrupted && !refused {
        // A prompt write failure is incident evidence when the run reported a turn.
        let stdin_write_error = write_res.err().map(|e| e.to_string());
        match crate::incident::write_bundle(&crate::incident::Incident {
            harness_version: admission.check().version.clone(),
            harness: Harness::Codex,
            // The process exactly as it was spawned (program, argv, cwd and
            // every env override, the runner's own included), so the replay
            // in meta.json is the spawn by construction.
            process: &spec,
            session_id: session_id.as_deref(),
            prompt,
            exit: status,
            stdin_write_error: stdin_write_error.as_deref(),
            stdout: &stdout_buf,
            stderr: &stderr_buf,
            duration_ms,
            data: &runtime.data,
            outcome: &outcome,
            turns,
            forensics: Some(crate::incident::IncidentForensics::Codex(
                crate::incident::CodexIncident {
                    transcript_path: transcript.as_ref().map(|t| t.path.as_path()),
                    scope: rollout_scope,
                    final_answer_present: forensics::answer_presence(
                        answer_in_scope,
                        transcript.as_ref(),
                    ),
                    quiet_secs,
                    last_rollout_event: last_rollout_event.as_ref(),
                },
            )),
        }) {
            crate::incident::BundleWriteOutcome::Written(path) => Some(path),
            crate::incident::BundleWriteOutcome::Unavailable(reason) => {
                errln!("warning: incident bundle was not written: {reason}");
                None
            }
            crate::incident::BundleWriteOutcome::Incomplete {
                directory,
                failures,
            } => {
                for failure in failures {
                    let path = failure
                        .path
                        .as_deref()
                        .map(|path| format!(" {}", path.display()))
                        .unwrap_or_default();
                    errln!(
                        "warning: incident bundle write failed{path}: {}",
                        failure.message
                    );
                }
                if let Some(directory) = directory {
                    errln!(
                        "warning: incomplete incident bundle at {}",
                        directory.display()
                    );
                }
                None
            }
        }
    } else {
        None
    };

    let digest = Digest {
        exit: status,
        // The `turn.completed` events seen, so zero is a count, not unknown.
        turns: Some(turns),
        // Exact or unknown: `rollout::ExecUsage` says when it is the whole.
        usage,
        incident_path,
        denials: super::Denials::default(),
        // A process that established no turn returned above.
        no_turn: None,
        // A turn that died with nothing else saying why, a watchdog's stall
        // included, keeps its stderr here rather than in its text.
        stderr: death_stderr(
            &outcome,
            blocked.as_ref(),
            &String::from_utf8_lossy(&stderr_buf),
            &super::claude_token::Redactor::for_child(env),
        ),
        harness: Some(super::HarnessForensics::Codex(super::CodexForensics {
            log_lines,
            transcript,
            quiet_secs,
            last_rollout_event,
            retry_notice,
            rollout_unobserved,
        })),
    };

    // Even when no message came back (a hard freeze before any agent_message,
    // the very case forensics exist to explain), return the digest rather than a
    // bare error; otherwise `invoke` would drop the session id and transcript.
    // A death's stderr is on the digest; codex's stated failure and a stop
    // say why the rest ended, and a suspicious run's bundle keeps it whole.
    let text = final_message.unwrap_or_else(|| {
        if refused {
            String::new()
        } else {
            outcome.placeholder(Harness::Codex)
        }
    });
    Ok(RunOutput {
        text,
        outcome,
        model_evidence: evidence.stamp.at(),
        session_id,
        harness_home: codex_home,
        transcript_span,
        digest: Some(digest),
        served: Served::ledger_only(ledger),
        leftovers,
        blocked,
    })
}

/// Seal the attempt's part of the rollout a search located. Where the search
/// could not finish, only growth shows that the file seen is the one codex
/// wrote to: an empty span over it could be a stale copy's, recorded as a run
/// that spent nothing.
fn seal_rollout(
    opening: &super::span::Opening,
    located: crate::transcript::Located,
) -> std::result::Result<super::span::Sealed, String> {
    let unsure = matches!(located, crate::transcript::Located::Incomplete { .. });
    let path = located.for_run()?;
    let sealed = super::span::seal(opening, &path)?;
    if unsure && sealed.own().is_empty() {
        return Err(format!(
            "nothing was appended to {}, and the search for another copy could not finish",
            path.display()
        ));
    }
    Ok(sealed)
}

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;

/// A raw override replaces the entire set, including standing roots and .git.
pub(super) fn prepare(launch: &super::LaunchSpec) -> super::permissions::PermissionPlan {
    use super::permissions::PermissionPlan;
    let settings = &launch.settings;
    let permissions = settings.permissions.clone();
    if let Some(paths) = config_writable_roots_override(&settings.config) {
        let plan =
            PermissionPlan::codex_override(permissions, &launch.root, paths, settings.env.as_ref());
        if plan.derives() && !settings.standing_roots.is_empty() {
            errln!(
                "note: codex: profile config override of sandbox_workspace_write.writable_roots replaces standing writable_roots"
            );
        }
        return plan;
    }
    PermissionPlan::new(
        permissions,
        &launch.root,
        &settings.writable_roots,
        &settings.standing_roots,
        settings.env.as_ref(),
    )
}

/// Whether the profile leaves `/tmp` writable: codex grants it, and again
/// through `TMPDIR` when that names it, unless told not to.
pub(super) fn slash_tmp_writable(settings: &super::RunSettings) -> bool {
    use crate::writable_roots::{Host, RealHost};
    let excluded = |name: &str| {
        let key = format!("sandbox_workspace_write.{name}");
        settings
            .config
            .iter()
            .rev()
            .filter_map(|entry| entry.split_once('='))
            .find(|(k, _)| k.trim() == key)
            .is_some_and(|(_, value)| value.trim() == "true")
    };
    let env = settings.env.as_ref();
    !excluded("exclude_slash_tmp")
        || (RealHost { env }.var("TMPDIR").as_deref() == Some("/tmp")
            && !excluded("exclude_tmpdir_env_var"))
}

/// The writable roots a profile `config` entry sets, when one does.
///
/// Profile overrides are passed after the derived `-c`, so codex takes the last
/// one and a profile restating this key replaces the derivation entirely. The
/// last entry wins here for the same reason. Returns `None` when no entry
/// touches the key, and `Some(vec![])` for an explicit empty override, which is
/// a real, recordable state, not the absence of one.
pub(super) fn config_writable_roots_override(config: &[String]) -> Option<Vec<String>> {
    const KEY: &str = "sandbox_workspace_write.writable_roots";
    // Keep this override supported: the typed `writable_roots` field adds to
    // derived roots, while codex `-c` deliberately replaces the whole list.
    // Match the complete key before parsing its value. A neighboring setting
    // such as `sandbox_workspace_write.writable_roots_extra` must not hide an
    // earlier override of the actual roots key.
    let value = config.iter().rev().find_map(|entry| {
        let (key, value) = entry.split_once('=')?;
        (key.trim() == KEY).then_some(value.trim())
    })?;
    // Parse rather than string-scrape: the value is TOML, and a hand-written
    // profile can spell an array in ways a regex would get wrong. Codex falls
    // back to a string for values that are not TOML, but this setting requires
    // an array of paths; such a string is not an effective writable-roots
    // override.
    let parsed = format!("{KEY} = {value}").parse::<toml::Table>().ok()?;
    let roots = parsed
        .get("sandbox_workspace_write")?
        .get("writable_roots")?
        .as_array()?;
    Some(
        roots
            .iter()
            .filter_map(|v| v.as_str().map(ToString::to_string))
            .collect(),
    )
}

/// Codex alone has a measured wake cadence; unmeasured sources default off.
pub(super) fn watchdog_timings() -> crate::watchdog::Timings {
    crate::watchdog::Timings {
        stall_grace: Some(crate::timings::STALL_GRACE),
        ..crate::watchdog::Timings::default()
    }
}
