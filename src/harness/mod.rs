//! Running one harness invocation. `invoke` takes a `LaunchSpec`, prepares
//! the adapter (`prepare::Prepared`: permissions, writable roots, model
//! arguments, a caller-minted session id where the harness accepts one),
//! dispatches to that adapter's runner, and returns a `HarnessResult`.
//! Each runner (`claude_compat` for claude and maki, `codex`, `grok`) drives
//! the shared `lifecycle` and classifies what it observed into an `Outcome`.
//! Everything that depends on the harness is an exhaustive match on
//! `Harness` in this module tree.

mod artifacts;
mod claude_compat;
mod claude_stream;
pub mod claude_token;
pub(crate) mod codex;
mod grok;
mod kind;
mod launch;
mod lifecycle;
mod model;
mod outcome;
mod output;
mod permissions;
mod prepare;
mod result;
mod runtime;
mod session;
mod stream;

pub(crate) use artifacts::session_artifacts;
use claude_compat::{Dialect, run_claude_compat};
pub use kind::{Harness, UnknownHarness};
pub use launch::{InheritedSettings, LaunchSpec, ProfileOrigin, RunSettings};
use lifecycle::{Lease, LeaseUse, Run};
pub use lifecycle::{ProcessSpec, Stdin};
pub use model::ModelSpec;
pub use outcome::{
    Answer, AuthFailure, EndedBy, Outcome, StatusFacts, Termination, Turn, WatchdogTermination,
};
pub use output::{Rendered, print_result, render_result, resume_hint};
pub use permissions::Permissions;
pub use result::{
    CodexForensics, Denials, Digest, DigestSummary, HarnessForensics, HarnessResult, Served, Usage,
    now_epoch_secs,
};
pub use runtime::{HarnessCommand, HarnessCommands, HarnessRuntime};
pub use session::{SessionId, SessionStart};

use codex::run_codex;
use result::{RunOutput, answered_status_digest, result_served, status_digest};

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use tokio::io::AsyncWriteExt;

/// Check whether a harness binary is available on PATH.
pub fn is_available(harness: Harness) -> bool {
    which::which(harness.binary()).is_ok()
}

/// The continuation to send when a fresh run of `r`'s harness ended in a way
/// that harness recovers from by resuming once, or `None`.
///
/// Whether a no-answer outcome is a recoverable death is the adapter's reading
/// of its own failure evidence, so it is asked here rather than decided by
/// orchestration from the harness's name. It must stay a pure reading of the
/// result. The vetoes every harness shares stay in `app::launch::after_run`:
/// an interrupted run and a stated failure are settled before this is asked;
/// an unclean teardown and a missing session id are checked after, because
/// they only withhold a resume this function asked for, and reporting a
/// withheld resume for a harness that never resumes would be false.
pub fn recovery(r: &HarnessResult) -> Option<&'static str> {
    match r.harness {
        Harness::Codex => codex::recovery(r),
        // A claude, maki or grok turn that ends without an answer says why, or
        // was killed; none has codex's mid-turn wedge for a resume to finish.
        Harness::Claude | Harness::Grok | Harness::Maki => None,
    }
}

/// Create a fresh, exclusively-owned scratch file for codex's `-o` output and
/// return its path. The file is created empty; codex overwrites it with the
/// final message.
fn new_output_file(data: &crate::data::DataDir) -> Result<String> {
    new_temp_file(data, "codex")
}

/// A fresh scratch file a harness is handed by path, in hrafnar's private
/// scratch directory (`DataDir::scratch`, which says why not the temp
/// directory). A random unguessable name (UUID) plus `O_EXCL` creation
/// (`create_new`) makes collisions between concurrent runs impossible. `tag`
/// only distinguishes the files to a human reading the directory.
///
/// No data directory means no scratch directory, and the run fails rather
/// than falling back to the temp directory, which would reopen the race.
fn new_temp_file(data: &crate::data::DataDir, tag: &str) -> Result<String> {
    use std::os::unix::fs::DirBuilderExt;
    let Some(dir) = data.scratch() else {
        anyhow::bail!("no data directory for the {tag} scratch file: set HOME or XDG_DATA_HOME");
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("failed to create scratch directory {}", dir.display()))?;
    for _ in 0..8 {
        let path = dir.join(format!("hrafnar-{tag}-{}.txt", crate::ids::generate_uuid()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path.to_string_lossy().into_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(anyhow::anyhow!("failed to create {tag} temp file: {e}"));
            }
        }
    }
    anyhow::bail!("could not create a unique {tag} temp file after 8 tries")
}

/// Caps on how much harness output we buffer in memory. Generous - real reviews
/// are far under these; the cap only stops a runaway stream from OOMing hrafnar.
const STDOUT_CAPTURE_CAP: usize = 64 << 20; // 64 MiB
const STDERR_CAPTURE_CAP: usize = 8 << 20; // 8 MiB

/// Root sets already announced this process, so an identical set is printed once
/// while a *different* one always prints.
///
/// A run and its automatic retries or resumes share one profile in one
/// directory, so every invocation derives the same set and a plain "have we
/// announced?" flag would do. Keying on the set instead costs nothing and
/// removes the trap: the moment roots can differ between invocations, a flag
/// would leave the *wider* run unannounced while the
/// operator had seen only the narrower block, which is precisely the invisible
/// permission this announcement exists to prevent.
static ROOTS_ANNOUNCED: std::sync::Mutex<Option<std::collections::HashSet<Vec<String>>>> =
    std::sync::Mutex::new(None);

/// Whether this exact root set still needs announcing.
fn claim_roots_announcement(paths: &[String]) -> bool {
    match ROOTS_ANNOUNCED.lock() {
        Ok(mut guard) => guard
            .get_or_insert_with(Default::default)
            .insert(paths.to_vec()),
        // A poisoned lock means another thread panicked mid-announcement.
        // Announcing twice is noise; staying silent about a widening is not.
        Err(_) => true,
    }
}

/// Buffer shared between a reader task and the runner.
///
/// The reader appends as bytes arrive rather than returning at EOF, so the
/// runner can take whatever has been captured *so far* even if the reader never
/// finishes. That matters because the drain grace can expire with real output
/// already in hand - the NDJSON stream, and with it the log lines and the
/// forensic `stdout.jsonl` - and throwing it away would blind exactly the
/// failure this code exists to diagnose.
type SharedBuf = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

fn new_shared_buf() -> SharedBuf {
    std::sync::Arc::new(std::sync::Mutex::new(Vec::new()))
}

/// Append `chunk` to a shared buffer, respecting `cap`. The lock is taken and
/// released inside this call and never held across an await.
fn push_capped(buf: &SharedBuf, chunk: &[u8], cap: usize) {
    if let Ok(mut guard) = buf.lock()
        && guard.len() < cap
    {
        let take = (cap - guard.len()).min(chunk.len());
        guard.extend_from_slice(&chunk[..take]);
    }
}

/// Read `r` to EOF into `out`, buffering at most `cap` bytes but continuing to
/// drain the rest (so the child never blocks on a full pipe).
async fn read_capped<R>(r: R, cap: usize, out: SharedBuf)
where
    R: tokio::io::AsyncRead + Unpin,
{
    stream::read_stream(r, stream::Capture::head(out, cap), stream::Ignore).await;
}

/// Take a reader's output once the child is reaped, without waiting on it
/// forever.
///
/// Pipe EOF needs *every* holder of the write end to close it, so a reader can
/// outlive the child. We give it `grace` to finish, then abort it - an aborted
/// task stops reading, whereas simply dropping the `JoinHandle` would detach it
/// and leave it running - and take whatever it has buffered either way.
async fn collect_reader(
    mut handle: tokio::task::JoinHandle<()>,
    buf: &SharedBuf,
    grace: std::time::Duration,
    what: &str,
) -> Vec<u8> {
    if tokio::time::timeout(grace, &mut handle).await.is_err() {
        handle.abort();
        // Abort requests cancellation; joining also waits for any synchronous
        // chunk processing and its fact publication to finish before snapshot.
        let _ = handle.await;
        eprintln!(
            "warning: {what} was still open {}s after the process was reaped \
             (something inherited the pipe); using the {} bytes captured so far",
            grace.as_secs(),
            buf.lock().map(|b| b.len()).unwrap_or(0)
        );
    }
    buf.lock().map(|b| b.clone()).unwrap_or_default()
}

/// Removes a path on drop, so the codex `-o` temp file is cleaned up on every
/// exit path of the runner - including error returns before the normal read.
struct RemoveOnDrop(String);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Signals the caller that the harness process has actually been spawned.
///
/// The global lock exists to space out harness *launches*, so it has to be held
/// until the spawn has happened - releasing it beforehand leaves a critical
/// section that protects nothing, and lets every queued invocation through to
/// launch simultaneously. Sending on this (or dropping it, on a failed spawn)
/// is what tells the caller it is safe to release.
pub type LaunchSignal = tokio::sync::oneshot::Sender<()>;

pub async fn invoke(
    mut launch: LaunchSpec,
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
    predecessor: Option<crate::sessions::handoff::RunId>,
) -> HarnessResult {
    let mut invocation_runtime = runtime.clone();
    invocation_runtime.predecessor = predecessor;
    invocation_runtime.run_id = crate::sessions::handoff::RunId::default();
    let reservation_error =
        match crate::inflight::reserve(&invocation_runtime.data, &invocation_runtime.run_id) {
            Ok(reservation) => {
                invocation_runtime.reservation = reservation.map(std::sync::Arc::new);
                None
            }
            Err(e) => {
                invocation_runtime.reservation = None;
                Some(anyhow::anyhow!("cannot reserve invocation markers: {e}"))
            }
        };
    let runtime = &invocation_runtime;
    let harness = launch.harness;
    let selection = &launch.settings.selection;
    let permissions = launch.settings.permissions.clone();
    let project_root = launch.root.as_path();
    let profile_roots = &launch.settings.writable_roots;
    let selection_check = selection.validate(harness);
    let credential = launch
        .settings
        .uses_claude_token()
        .then_some(claude_token::CREDENTIAL_TOKEN_COMMAND);
    if permissions.harness() != harness || selection_check.is_err() || reservation_error.is_some() {
        return HarnessResult {
            credential,
            run_id: reservation_error.is_none().then(|| runtime.run_id.clone()),
            _reservation: runtime.reservation.clone(),
            harness,
            output: Err(reservation_error
                .or_else(|| selection_check.err())
                .unwrap_or_else(|| {
                    anyhow::anyhow!(
                        "permission plan belongs to {}, not {harness}",
                        permissions.harness()
                    )
                })),
            session_id: None,
            codex_home: None,
            digest: None,
            completed_epoch: now_epoch_secs(),
            permissions: None,
            writable_roots: Vec::new(),
            model: None,
            effort: None,
            served: Served::default(),
            grok_trust: None,
            leftovers: crate::contained::Leftovers::default(),
        };
    }
    let mut plan = permissions::PermissionPlan::new(permissions, project_root, profile_roots);
    let setup = match launch.start.prepare(harness) {
        Err(e) => Err(e),
        Ok(()) => match harness {
            Harness::Claude => {
                claude_compat::prepare(&launch);
                Ok(prepare::Prepared::ClaudeCompat(Dialect::Claude))
            }
            Harness::Maki => {
                claude_compat::prepare(&launch);
                Ok(prepare::Prepared::ClaudeCompat(Dialect::Maki))
            }
            Harness::Codex => {
                codex::prepare(&launch, &mut plan);
                Ok(prepare::Prepared::Codex)
            }
            Harness::Grok => grok::prepare(&launch, &mut plan)
                .await
                .map(prepare::Prepared::Grok),
        },
    };
    let (setup, runtime_with_delegation) = delegate(&launch, &mut plan, setup, runtime);
    let runtime = &runtime_with_delegation;
    let derives = plan.derives();
    let resumes_profile = plan.uses_recorded_roots();
    let root_paths = &plan.paths;
    let granted_roots = &plan.granted;
    // Announced once per distinct root set, not once per invocation: an
    // automatic retry or resume relaunches the same profile and would
    // otherwise repeat an identical block.
    //
    // What is announced is the *effective* set, not the derived one. Keying
    // either the guard or the loop on `granted_roots` broke the "every grant is
    // printed" fence three ways: a profile `config` override that replaced the
    // roots printed the derived paths instead of the ones the run actually got,
    // one that *added* roots to an empty derivation printed nothing at all, and
    // an override to `[]` printed grants the run did not receive. The whole
    // justification for deriving from ambient environment is that the result is
    // visible rather than inferred, so the line must follow the run.
    if !root_paths.is_empty() && claim_roots_announcement(root_paths) {
        let other = if resumes_profile {
            "recorded with the session"
        } else {
            "profile config override"
        };
        for line in announcement_lines(harness, other, granted_roots, root_paths) {
            eprintln!("{line}");
        }
    }
    // A workspace-write run that ends up with nothing outside the workspace is
    // usually a stripped environment rather than a workspace that needs nothing
    // (see `writable_roots::derive`, which has a legitimate zero case). It is
    // therefore a policy warning, not a correctness diagnostic - but silence
    // here is what let 40 consecutive runs record no roots unnoticed while every
    // build inside them died at a lock outside the sandbox.
    if derives && setup.is_ok() && plan.lacks_build_roots() {
        eprintln!(
            "warning: workspace-write run with no writable roots outside the \
             workspace - a build needing one (the build lock, the cargo home, \
             or a shared target directory) will fail read-only. Declare it with \
             `writable_roots` on this profile if so."
        );
    }

    let mut prepared = None;
    let result = match setup {
        Err(e) => Err(e),
        Ok(mut state) => {
            // Taken here rather than earlier so preparation's own writes are
            // not attributed to the run. See `crate::git_watch`.
            // Filesystem reads and a `git config` child: kept off the runtime's
            // worker threads.
            let root = project_root.to_path_buf();
            // A brokered invocation's `git` is pinned by its host plan: the
            // session that asked for it may write a directory on `PATH`.
            let pinned = runtime.git.clone();
            let git = tokio::task::spawn_blocking(move || {
                crate::git_watch::Snapshot::take_with(&root, &pinned)
            })
            .await
            .ok();
            let result = state.run(&launch, &plan, launched, runtime).await;
            match git {
                Some(git) => {
                    let changes = tokio::task::spawn_blocking(move || git.changes())
                        .await
                        .unwrap_or_else(|_| vec!["git metadata check failed".into()]);
                    report_git_changes(harness, &changes);
                }
                None => report_git_changes(harness, &["git metadata check failed".into()]),
            }
            prepared = Some(state);
            result
        }
    };
    let completed_epoch = now_epoch_secs();
    let mut result = match result {
        Ok(run) => HarnessResult {
            credential,
            run_id: Some(runtime.run_id.clone()),
            _reservation: runtime.reservation.clone(),
            harness,
            output: Ok(Turn {
                text: run.text,
                outcome: run.outcome,
            }),
            session_id: run.session_id,
            codex_home: run.codex_home,
            digest: run.digest,
            completed_epoch,
            permissions: Some(plan.permissions.clone()),
            writable_roots: root_paths.clone(),
            model: selection.model().map(str::to_string),
            effort: selection.effort().map(str::to_string),
            served: run.served,
            grok_trust: None,
            leftovers: run.leftovers,
        },
        Err(e) => HarnessResult {
            credential,
            run_id: Some(runtime.run_id.clone()),
            _reservation: runtime.reservation.clone(),
            harness,
            output: Err(e),
            // A requested resume ID identifies the audit attempt, not proof
            // that a turn ran. Recording keeps Err resumes out of the sidecar.
            // Caller-minted fresh IDs likewise do not prove harness storage.
            session_id: match &launch.start {
                SessionStart::Resume(id) => Some(id.as_str().to_owned()),
                SessionStart::Fresh { .. } => None,
            },
            codex_home: None,
            digest: None,
            completed_epoch,
            // A launch that failed still launched with these permissions
            // requested, and a row that omitted them would read as a run with
            // none.
            permissions: Some(plan.permissions.clone()),
            writable_roots: root_paths.clone(),
            model: selection.model().map(str::to_string),
            effort: selection.effort().map(str::to_string),
            served: Served::default(),
            grok_trust: None,
            // A runner that failed after its launch left its verdict in the
            // ledger (`contained::Contained`'s drop), which the exit status
            // reads; this row has no outcome to carry.
            leftovers: crate::contained::Leftovers::default(),
        },
    };
    if let Some(prepared) = prepared {
        prepared.record(&mut result);
    }
    settle_nested(runtime, &mut result).await;
    result
}

/// Wait, bounded, for every nested run this invocation's harness asked the
/// broker for to be recorded, whatever became of the invocation itself: this
/// is what lets its handoff, an auto-resume or a retry follow it safely.
/// Runs that do not settle in time are reported as an unconfirmed teardown,
/// which blocks auto-resume and sets the exit status, and fence the session
/// (`crate::broker::fence`) until they do.
async fn settle_nested(runtime: &HarnessRuntime, result: &mut HarnessResult) {
    let settlements = std::mem::take(
        &mut *runtime
            .settlements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let mut pending = Vec::new();
    for settlement in settlements {
        if !settlement.settle().await {
            pending.push(settlement);
        }
    }
    if pending.is_empty() {
        return;
    }
    result.leftovers.unknown.get_or_insert_with(|| {
        format!(
            "{} nested run(s) this turn started were not confirmed settled",
            pending.len()
        )
    });
    let Some(session) = result
        .session_id
        .as_deref()
        .and_then(|s| SessionId::parse(s).ok())
    else {
        return;
    };
    crate::broker::fence::raise(&runtime.data, &session);
    let data = runtime.data.clone();
    tokio::spawn(async move {
        for settlement in &pending {
            settlement.settled().await;
        }
        crate::broker::fence::clear(&data, &session);
    });
}

/// Apply the broker's policy to a prepared launch (see `crate::broker::policy`).
///
/// A brokered run's grants are clamped to its caller's and the run admitted
/// against it here, after preparation has settled the plan and before
/// anything launches: the plan is what the run will actually get, whatever
/// config said. A refusal fails the launch like a failed preparation.
///
/// Every run also gets its own delegation from the plan, for its harness's
/// nested calls; the runtime returned carries it to `Run::spawn`.
fn delegate(
    launch: &LaunchSpec,
    plan: &mut permissions::PermissionPlan,
    setup: Result<prepare::Prepared>,
    runtime: &HarnessRuntime,
) -> (Result<prepare::Prepared>, HarnessRuntime) {
    use crate::broker::policy::{Delegation, LaunchFacts};
    let harness = launch.harness;
    let env_keys = launch.settings.env_keys();
    let ceiling = launch.settings.ceiling.as_deref();
    // The TMPDIR this run's harness gets: a brokered run is given its
    // caller's, any other run its profile's or this process's.
    let tmpdir = match ceiling {
        Some(ceiling) => ceiling.tmpdir.clone(),
        None => launch
            .settings
            .env
            .as_ref()
            .and_then(|env| env.get("TMPDIR"))
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("TMPDIR").map(std::path::PathBuf::from)),
    }
    .map(|t| std::fs::canonicalize(&t).unwrap_or(t));
    let mut runtime = runtime.clone();
    runtime.settlements = std::sync::Arc::default();
    let setup = match (setup, ceiling) {
        (Ok(state), Some(ceiling)) => {
            let (kept, dropped) = ceiling.clamp_roots(&plan.paths);
            plan.granted.retain(|g| kept.contains(&g.path));
            plan.paths = kept;
            let facts = LaunchFacts {
                permissions: &plan.permissions,
                roots: &plan.paths,
                workspace: &launch.root,
                config: &launch.settings.config,
                env_keys: &env_keys,
                tmpdir: tmpdir.as_deref(),
            };
            let host = ceiling.admit(&facts).and_then(|()| {
                crate::broker::host::plan(
                    &runtime.commands.get(harness).program,
                    &ceiling.host_view,
                    ceiling.tmpdir.as_deref(),
                )
            });
            match host {
                Ok(host) => {
                    // Only for a run that will launch: a refused one gets the
                    // refusal and nothing about grants it never had.
                    for path in &dropped {
                        eprintln!(
                            "note: {harness}: nested run not granted {path}: its caller \
                             lacks it, or could change what it names"
                        );
                    }
                    runtime.commands.set(
                        harness,
                        HarnessCommand {
                            program: host.program.to_string_lossy().into_owned(),
                            leading_args: Vec::new(),
                        },
                    );
                    runtime.host_env = host.env;
                    runtime.git = host.git;
                    Ok(state)
                }
                Err(why) => Err(anyhow::anyhow!("nested run refused: {why}")),
            }
        }
        (setup, _) => setup,
    };
    let above = ceiling.map(|c| c.host_view.clone()).unwrap_or_default();
    runtime.delegation = Some(
        Delegation::for_run(
            &LaunchFacts {
                permissions: &plan.permissions,
                roots: &plan.paths,
                workspace: &launch.root,
                config: &launch.settings.config,
                env_keys: &env_keys,
                tmpdir: tmpdir.as_deref(),
            },
            &above,
        )
        .map(std::sync::Arc::new),
    );
    (setup, runtime)
}

/// Warn about git metadata a run changed. Advisory: names paths and the kind
/// of change, never contents, and a run with no warning is not thereby safe.
fn report_git_changes(harness: Harness, changes: &[String]) {
    if changes.is_empty() {
        return;
    }
    eprintln!(
        "warning: {harness}: git metadata that git may execute from changed while \
         this run was live, by it or by anything else, or could not be checked - \
         inspect before running git in this repository:"
    );
    for line in changes {
        eprintln!("  {line}");
    }
}

/// The `writable root` lines for a launch: one per **effective** root, carrying
/// the derivation's reason where the path came from the derivation and saying so
/// plainly where it did not.
///
/// Split out from `invoke` because the defect this replaced was invisible in
/// hrafnar: the announcement read from the derived set while the run used the
/// effective one, so the two could disagree with nothing failing. A pure
/// function over both sets is the only shape that can be tested.
fn announcement_lines(
    harness: Harness,
    other: &str,
    granted_roots: &[crate::writable_roots::GrantedRoot],
    root_paths: &[String],
) -> Vec<String> {
    root_paths
        .iter()
        .map(|path| {
            // A derived root can state why a build needs it; one that arrived
            // another way - a codex `config` override, or a grok profile root
            // another project added - cannot, and must not borrow a reason from
            // a derivation it did not come from.
            match granted_roots.iter().find(|g| &g.path == path) {
                Some(grant) => format!("{harness}: writable root {} ({})", grant.path, grant.why),
                None => format!("{harness}: writable root {path} ({other})"),
            }
        })
        .collect()
}

/// Write the prompt to stdin and close it. Run on the task `lifecycle::Run`
/// owns, so aborting that task cancels the write itself.
async fn write_stdin(
    mut stdin: tokio::process::ChildStdin,
    prompt_bytes: Vec<u8>,
) -> Result<(), anyhow::Error> {
    let result = stdin.write_all(&prompt_bytes).await;
    drop(stdin);
    result.map_err(|e| anyhow::anyhow!("failed to write prompt to stdin: {e}"))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push_str("...");
    out
}

pub(crate) use output::print_digest_summary;
