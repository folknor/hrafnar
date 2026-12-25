//! Running one harness invocation. `admit` checks the harness's version once
//! per process. `invoke` takes that `Admission` and a `LaunchSpec`, prepares
//! the adapter (`prepare::Prepared`: permissions, writable roots, model
//! arguments, a caller-minted session id where the harness accepts one),
//! dispatches to that adapter's runner, and returns a `HarnessResult`.
//! Each runner (`claude_compat` for claude and maki, `codex`, `grok`, `agy`) drives
//! the shared `lifecycle` and classifies what it observed into an `Outcome`.
//! Everything that depends on the harness is an exhaustive match on
//! `Harness` in this module tree.

mod admission;
mod agy;
mod artifacts;
mod claude_compat;
mod claude_stream;
pub mod claude_token;
pub(crate) mod claudemd;
pub(crate) mod codex;
pub mod credentials;
mod grok;
mod home;
mod kind;
mod launch;
mod lifecycle;
mod maki_denials;
mod model;
mod outcome;
mod output;
mod permissions;
mod preflight;
mod prepare;
mod result;
mod runtime;
mod session;
pub(crate) mod span;
mod stream;
mod version;

pub use admission::{Admission, Candidate, Checked, NotAdmitted, admit, check, check_all};
pub(crate) use artifacts::{
    SessionArtifacts, TranscriptView, claude_session_streams, locate_in_home, locate_recorded,
    session_artifacts, transcript_format, transcript_home_name, transcript_served_names,
};
pub(crate) use claude_compat::FORCE_5M_VAR;
use claude_compat::{Dialect, run_claude_compat};
pub use home::selector as home_selector;
pub(crate) use home::{refuse_lost, refuse_moved};
pub use kind::{Harness, UnknownHarness};
pub(crate) use kind::{and_names, or_names};
pub use launch::{
    ContextWindow, InheritedSettings, LaunchSpec, ProfileOrigin, Prompt, PromptCacheTtl,
    RunSettings, Sent,
};
use lifecycle::{Lease, LeaseUse, Run};
pub use lifecycle::{ProcessSpec, Stdin};
pub use model::{AGY_DEFAULT_MODEL, AGY_MODELS, ModelSpec};
/// Invocation metadata projected from the same record as its digest.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct RefusalEvidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<Blocked>,
    #[serde(skip_serializing_if = "credentials::AuthInputs::is_untracked")]
    pub auth_inputs: credentials::AuthInputs,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl RefusalEvidence {
    pub(crate) fn print(&self, indent: &str) {
        for line in output::credential_lines(self.credential.as_deref(), &self.auth_inputs) {
            crate::outln!("{indent}{line}");
        }
    }
}

pub use outcome::{
    Answer, AuthFailure, AuthReason, Basis, BlockKind, Blocked, EndedBy, Outcome, Reset,
    StatusFacts, Stop, StopKind, Termination, Turn, WatchdogTermination,
};
pub(crate) use output::NextMove;
pub(crate) use output::{kept_claims_hint, print_result, resume_hint};
pub use permissions::Permissions;
pub use result::{
    CodexForensics, Denials, Digest, DigestSummary, HarnessForensics, HarnessResult, ModelEvidence,
    ModelUsage, NoTurn, PartialReason, Served, Usage, UsageLedger, now_epoch_secs,
};
pub use runtime::{HarnessCommand, HarnessCommands, HarnessRuntime};
pub use session::{SessionId, SessionStart};
pub use span::TranscriptSpan;
pub use version::{Bounds, Cause, HarnessVersion, Triple, Verdict, VersionCheck};

use codex::run_codex;
use result::{
    NotEstablished, RunOutput, Spawned, answered_status_digest, death_stderr, result_served,
    status_digest,
};

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use tokio::io::AsyncWriteExt;

/// Whether a harness's binary is on this process's own PATH: what
/// `hrafnar list` shows. A run asks `is_available_to`.
pub fn is_available(harness: Harness) -> bool {
    which::which(harness.binary()).is_ok()
}

/// Whether a run in `project` with `env` over this process's environment
/// would find the harness's binary: the lookup its keeper will make, on the
/// PATH the run will have, which a profile's `env` can set.
pub fn is_available_to(
    harness: Harness,
    project: &std::path::Path,
    env: Option<&std::collections::BTreeMap<String, String>>,
) -> bool {
    let path = match env.and_then(|env| env.get("PATH")) {
        Some(path) => Some(path.into()),
        None => std::env::var_os("PATH"),
    };
    crate::process::resolve_program(
        std::ffi::OsStr::new(&HarnessCommands::default().get(harness).program),
        project,
        path.as_deref(),
    )
    .is_ok()
}

/// The refusal of a continuation of `harness` in `project` whose binary this
/// process's PATH does not hold, looked up as the keeper will look it up, from
/// the project directory. Kept apart from `refuse_lost` so a caller can tell
/// a missing binary, which may only be missing from an ssh command's PATH,
/// from a session the harness lost.
pub fn refuse_unlaunchable(harness: Harness, project: &std::path::Path) -> Result<()> {
    let program = HarnessCommands::default().get(harness).program.clone();
    if let Err(why) = crate::process::resolve_program(
        std::ffi::OsStr::new(&program),
        project,
        std::env::var_os("PATH").as_deref(),
    ) {
        anyhow::bail!(
            "'{harness}' cannot be launched from {}: {why}",
            project.display()
        );
    }
    Ok(())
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
        // A claude, maki, grok or agy turn that ends without an answer says
        // why, or was killed; none has codex's mid-turn wedge for a resume to
        // finish.
        Harness::Claude | Harness::Grok | Harness::Maki | Harness::Agy => None,
    }
}

/// Create a fresh, exclusively-owned temp file for codex's `-o` output and
/// return its path. A random unguessable name (UUID) plus `O_EXCL` creation
/// (`create_new`) makes collisions between concurrent runs impossible and
/// defeats the symlink pre-planting a predictable path would allow. The file is created empty; codex overwrites it with the final message.
fn new_output_file() -> Result<String> {
    new_temp_file("codex")
}

/// The same exclusive-creation dance for any harness temp file. `tag` only
/// distinguishes the files to a human reading the temp dir; the UUID is what
/// makes the name unique and unguessable.
fn new_temp_file(tag: &str) -> Result<String> {
    let dir = std::env::temp_dir();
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

/// Caps on how much harness output we buffer in memory. Generous: real reviews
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
/// Keyed by harness too: the lines name it, and the same set granted to a
/// second harness is a second widening.
#[allow(clippy::type_complexity)]
static ROOTS_ANNOUNCED: std::sync::Mutex<
    Option<std::collections::HashSet<(Harness, Vec<String>)>>,
> = std::sync::Mutex::new(None);

/// Whether this exact root set still needs announcing for this harness.
fn claim_roots_announcement(harness: Harness, paths: &[String]) -> bool {
    match ROOTS_ANNOUNCED.lock() {
        Ok(mut guard) => guard
            .get_or_insert_with(Default::default)
            .insert((harness, paths.to_vec())),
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
/// already in hand (the NDJSON stream, and with it the log lines and the
/// forensic `stdout.jsonl`), and throwing it away would blind exactly the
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
/// outlive the child. We give it `grace` to finish, then abort it (an aborted
/// task stops reading, whereas simply dropping the `JoinHandle` would detach it
/// and leave it running), and take whatever it has buffered either way.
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
        errln!(
            "warning: {what} was still open {}s after the process was reaped \
             (something inherited the pipe); using what was read of it so far",
            grace.as_secs()
        );
    }
    buf.lock().map(|b| b.clone()).unwrap_or_default()
}

/// Removes a path on drop, so the codex `-o` temp file is cleaned up on every
/// exit path of the runner, including error returns before the normal read.
struct RemoveOnDrop(String);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Signals the caller that the harness process has actually been spawned.
///
/// The global lock exists to space out harness *launches*, so it has to be held
/// until the spawn has happened: releasing it beforehand leaves a critical
/// section that protects nothing, and lets every queued invocation through to
/// launch simultaneously. Sending on this (or dropping it, on a failed spawn)
/// is what tells the caller it is safe to release.
pub type LaunchSignal = tokio::sync::oneshot::Sender<()>;

/// The vetoes a launch of `harness` with `settings` in `root` makes before
/// anything is prepared or spawned, none of which writes or starts anything:
/// the model selection, an environment claude would hide its sessions in,
/// the `claudemd` files (whose text it returns, for claude), and grok's home.
/// `invoke` acts on what this returns and a run's dry run warns on its error,
/// so what the preview says a real run would refuse is what it refuses.
pub(crate) fn vet(
    harness: Harness,
    settings: &RunSettings,
    root: &std::path::Path,
) -> Result<Option<String>> {
    settings.selection.validate(harness)?;
    match harness {
        Harness::Claude => {
            claude_compat::refuse_config_dir_in(|name| std::env::var_os(name))?;
            settings
                .claudemd
                .as_ref()
                .map(|files| files.resolve(root).and_then(|f| claudemd::assemble(&f)))
                .transpose()
        }
        Harness::Grok => grok::vet(settings.env.as_ref()).map(|()| None),
        Harness::Codex | Harness::Maki | Harness::Agy => Ok(None),
    }
}

/// Run one invocation of the harness `admission` admitted, on the command it
/// was admitted with.
pub async fn invoke(
    mut launch: LaunchSpec,
    launched: Option<LaunchSignal>,
    runtime: &HarnessRuntime,
    admission: &Admission,
    predecessor: Option<crate::sessions::handoff::RunId>,
) -> HarnessResult {
    let mut invocation_runtime = runtime.clone();
    invocation_runtime.predecessor = predecessor;
    invocation_runtime.run_id = crate::sessions::handoff::RunId::default();
    let mut reservation_error =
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
    // Admitted to its launch once reserved, before anything of it can be
    // observed or spawned (`crate::launches`): an attempt its launch cannot
    // name must not run. A reservation failure admits nothing.
    // When this invocation began: after any launch lock wait, before
    // anything spawns. One value for its journal line and its rows.
    let started_epoch = now_epoch_secs();
    if reservation_error.is_none()
        && let Some(owner) = &invocation_runtime.launch
        && let Err(e) = owner.attempt(
            &invocation_runtime.run_id,
            invocation_runtime.predecessor.as_ref(),
            &launch,
            invocation_runtime.reservation.clone(),
            started_epoch,
        )
    {
        reservation_error = Some(anyhow::anyhow!(
            "not launched: could not record the attempt in its launch: {e}"
        ));
    }
    let runtime = &invocation_runtime;
    let harness = launch.harness;
    let sent = launch.sent();
    let selection = &launch.settings.selection;
    let permissions = &launch.settings.permissions;
    let project_root = launch.root.as_path();
    let profile_roots = &launch.settings.writable_roots;
    let selection_check = selection.validate(harness);
    let harness_version = Some(admission.check().clone());
    let admitted_harness = admission.harness();
    // The session's policy, not this attempt's evidence: rows leave the
    // default (the session's own login) absent, as they always have.
    let credential = launch
        .settings
        .credential_policy(harness)
        .filter(|p| *p == claude_token::CREDENTIAL_TOKEN_COMMAND);
    let prompt_cache_ttl = launch
        .settings
        .prompt_cache_ttl
        .filter(|_| harness == Harness::Claude);
    let context_window = launch
        .settings
        .context_window
        .filter(|_| ContextWindow::honoured_by(harness));
    // What the run asked claude to read, recorded as the TTL and window are:
    // resolved here for the row and again by the runner, which fails the
    // launch on an entry that cannot be resolved. Resolution reads no files.
    let claudemd = launch
        .settings
        .claudemd
        .as_ref()
        .filter(|_| harness == Harness::Claude)
        .and_then(|files| files.resolve(project_root).ok());
    // The tracked credential variables the child is launched with, computed
    // as the claude adapter computes them for its environment. Recorded for
    // claude only, and only once a spawn was requested; for every harness,
    // the values are taken out of the text this invocation adds to its
    // records (below), since any child can be given them by its profile or
    // inherit an API key.
    let credentials = credentials::ChildCredentials::of(
        launch.settings.env.as_ref(),
        launch
            .settings
            .claude_token
            .as_ref()
            .map(claude_token::ClaudeToken::value),
    );
    let redactor = claude_token::Redactor::of(&credentials);
    let auth_inputs = |spawn_requested: bool| match (harness, spawn_requested) {
        (Harness::Claude, true) => credentials::AuthInputs::Supplied(credentials.inputs()),
        (Harness::Claude, false) => credentials::AuthInputs::NotSpawned,
        _ => credentials::AuthInputs::Untracked,
    };
    // The refusal text is the verdict's own copy of the harness's words and
    // is never cut, so it is redacted whole here, once for every adapter.
    let redacted = |blocked: Option<Blocked>| {
        blocked.map(|b| Blocked {
            text: redactor.redact(b.text),
            ..b
        })
    };
    if permissions.harness() != harness
        || admitted_harness != harness
        || selection_check.is_err()
        || reservation_error.is_some()
    {
        if reservation_error.is_none()
            && let Some(owner) = &runtime.launch
        {
            owner.launched_nothing(&runtime.run_id);
        }
        // Refused before admission: it never began.
        let admitted = reservation_error.is_none();
        return HarnessResult {
            sent,
            credential,
            auth_inputs: auth_inputs(false),
            // Launch settings, like the model below: nothing was launched
            // with them, so none is recorded.
            prompt_cache_ttl: None,
            context_window: None,
            claudemd: None,
            harness_version,
            run_id: reservation_error.is_none().then(|| runtime.run_id.clone()),
            _reservation: runtime.reservation.clone(),
            harness,
            output: Err(reservation_error
                .or_else(|| selection_check.err())
                .or_else(|| {
                    (admitted_harness != harness).then(|| {
                        anyhow::anyhow!(
                            "this process admitted {admitted_harness}, not {harness}, to run"
                        )
                    })
                })
                .unwrap_or_else(|| {
                    anyhow::anyhow!(
                        "permission plan belongs to {}, not {harness}",
                        permissions.harness()
                    )
                })),
            session_id: None,
            blocked: None,
            harness_home: None,
            transcript_span: None,
            digest: None,
            completed_epoch: now_epoch_secs(),
            started_epoch: admitted.then_some(started_epoch),
            permissions: None,
            writable_roots: Vec::new(),
            model: None,
            effort: None,
            served: Served::default(),
            grok_trust: None,
            leftovers: crate::contained::Leftovers::default(),
        };
    }
    let mut plan = if harness == Harness::Codex {
        codex::prepare(&launch)
    } else {
        permissions::PermissionPlan::new(
            permissions.clone(),
            project_root,
            profile_roots,
            &launch.settings.standing_roots,
        )
    };
    let setup = match launch
        .start
        .prepare(harness)
        .and_then(|()| vet(harness, &launch.settings, project_root))
    {
        Err(e) => Err(e),
        Ok(claudemd) => match harness {
            Harness::Claude => {
                claude_compat::prepare(&launch);
                Ok(prepare::Prepared::ClaudeCompat(Dialect::Claude, claudemd))
            }
            Harness::Maki => {
                claude_compat::prepare(&launch);
                Ok(prepare::Prepared::ClaudeCompat(Dialect::Maki, claudemd))
            }
            Harness::Codex => Ok(prepare::Prepared::Codex),
            Harness::Grok => grok::prepare(&launch, &mut plan)
                .await
                .map(prepare::Prepared::Grok),
            Harness::Agy => Ok(prepare::Prepared::Agy),
        },
    };
    // This invocation settles the broker registrations its own runs make, and
    // answers for the keepers they admit.
    let mut own_runtime = runtime.clone();
    own_runtime.settlements = std::sync::Arc::default();
    own_runtime.evidence = crate::contained::Evidence::default();
    let runtime = &own_runtime;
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
    if !root_paths.is_empty() && claim_roots_announcement(harness, root_paths) {
        let other = if resumes_profile {
            "recorded with the session"
        } else {
            "profile config override"
        };
        for line in announcement_lines(harness, other, granted_roots, root_paths) {
            errln!("{line}");
        }
    }
    // A workspace-write run that ends up with nothing outside the workspace is
    // usually a stripped environment rather than a workspace that needs nothing
    // (see `writable_roots::derive`, which has a legitimate zero case). It is
    // therefore a policy warning, not a correctness diagnostic, but silence
    // here is what let 40 consecutive runs record no roots unnoticed while every
    // build inside them died at a lock outside the sandbox.
    if derives && setup.is_ok() && plan.lacks_build_roots() {
        errln!(
            "warning: workspace-write run with no writable roots outside the \
             workspace; a build needing one (the build lock, the cargo home, \
             or a shared target directory) will fail read-only. Declare it with \
             `writable_roots` on this profile if so."
        );
    }

    let mut prepared = None;
    let result = match setup {
        Err(e) => Err(NotEstablished::before_spawn(e)),
        Ok(mut state) => {
            // Taken here rather than earlier so preparation's own writes are
            // not attributed to the run. See `crate::git_watch`.
            // Filesystem reads and a `git config` child: kept off the runtime's
            // worker threads.
            let root = project_root.to_path_buf();
            let git = tokio::task::spawn_blocking(move || crate::git_watch::Snapshot::take(&root))
                .await
                .ok();
            let result = state
                .run(&launch, &plan, launched, runtime, admission)
                .await;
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
        Ok(mut run) => HarnessResult {
            // A refusal is the invocation's verdict only when it has no
            // accepted answer, captured or recovered: an answer that stands
            // beside it (a grok wake that failed after one) is not blocked.
            // Judged once here, after the adapter's own answer and stop rules
            // have run, so no adapter repeats it.
            blocked: redacted(run.blocked.take().filter(|_| !run.outcome.has_answer())),
            sent,
            credential,
            auth_inputs: auth_inputs(true),
            prompt_cache_ttl,
            context_window,
            claudemd: claudemd.clone(),
            harness_version,
            run_id: Some(runtime.run_id.clone()),
            _reservation: runtime.reservation.clone(),
            harness,
            output: Ok(Turn {
                text: run.text,
                outcome: run.outcome,
                model_evidence: run.model_evidence,
            }),
            session_id: run.session_id,
            harness_home: run.harness_home,
            transcript_span: run.transcript_span,
            digest: run.digest,
            completed_epoch,
            started_epoch: Some(started_epoch),
            permissions: Some(plan.permissions.clone()),
            writable_roots: root_paths.clone(),
            model: selection.model().map(str::to_string),
            effort: selection.effort().map(str::to_string),
            served: run.served,
            grok_trust: None,
            leftovers: run.leftovers,
        },
        Err(NotEstablished {
            error,
            process,
            spawn_requested,
        }) => HarnessResult {
            sent,
            credential,
            auth_inputs: auth_inputs(spawn_requested),
            prompt_cache_ttl,
            context_window,
            claudemd: claudemd.clone(),
            harness_version,
            run_id: Some(runtime.run_id.clone()),
            _reservation: runtime.reservation.clone(),
            harness,
            // The pre-turn sentence quotes the harness's own first line: a
            // whole text, so redacted whole, its type kept when nothing in it
            // is a credential.
            output: Err(redactor.redact_error(error)),
            // A requested resume ID identifies the audit attempt, not proof
            // that a turn ran. Recording keeps Err resumes out of the sidecar.
            // Caller-minted fresh IDs likewise do not prove harness storage.
            session_id: match &launch.start {
                SessionStart::Resume(id) => Some(id.as_str().to_owned()),
                SessionStart::Fresh { .. } => None,
            },
            // A refusal before any turn: there is no answer to veto it.
            blocked: redacted(process.as_ref().and_then(|p| p.blocked.clone())),
            harness_home: None,
            transcript_span: None,
            // A process that spawned keeps its evidence, so the record has a
            // digest for it; one that never spawned has none to keep.
            digest: process.as_deref().map(Spawned::digest),
            completed_epoch,
            started_epoch: Some(started_epoch),
            // A launch that failed still launched with these permissions
            // requested, and a row that omitted them would read as a run with
            // none. The same holds for the model, effort, prompt cache TTL
            // and context window.
            permissions: Some(plan.permissions.clone()),
            writable_roots: root_paths.clone(),
            model: selection.model().map(str::to_string),
            effort: selection.effort().map(str::to_string),
            served: Served::default(),
            grok_trust: None,
            // The process evidence is for the record. The keeper ledger
            // separately decides whether teardown was confirmed.
            leftovers: process
                .map(|p| claude_compat::redacted_leftovers(p.leftovers, &redactor))
                .unwrap_or_default(),
        },
    };
    if let Some(prepared) = prepared {
        prepared.record(&mut result);
    }
    let nested = settle_nested(runtime, &mut result).await;
    // What every keeper of this invocation established, on `Err` too, where
    // the runner's own verdict was lost: the vetoes on recovery and retry
    // read `leftovers`, so an unconfirmed teardown must show there.
    let teardown = runtime.evidence.verdict();
    if let Err(why) = &teardown
        && result.leftovers.is_clean()
    {
        result.leftovers.unknown = Some(why.clone());
    }
    if let Some(owner) = &runtime.launch {
        // A fresh run's id is bound before anything reuses or records it.
        if matches!(launch.start, SessionStart::Fresh { .. })
            && let Some(sid) = result.session_id.clone()
            && let Err(why) = owner.bind_fresh(&sid)
        {
            errln!("warning: {why}; the session will not be recorded or resumed");
            if let Ok(turn) = result.output.as_mut()
                && turn.outcome.unverified.is_none()
            {
                turn.outcome.unverified = Some(why);
            }
        }
        owner.verdict(&runtime.run_id, teardown, nested);
    }
    result
}

/// Wait, bounded, for every nested run this invocation's harness asked the
/// broker for to be recorded, whatever became of the invocation itself: this
/// is what lets its handoff, an auto-resume or a retry follow it safely. A
/// nested run is settled only when its relay was reaped and the launch it
/// made is confirmed over (`launches::children_settled`). Runs that do not
/// settle in time are reported as an unconfirmed teardown, which blocks
/// auto-resume and sets the exit status, and are returned for the launch to
/// check again before it decides its claims.
async fn settle_nested(
    runtime: &HarnessRuntime,
    result: &mut HarnessResult,
) -> Vec<crate::broker::Settlement> {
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
    let children =
        crate::launches::children_settled(&runtime.data, std::slice::from_ref(&runtime.run_id));
    if pending.is_empty() && children {
        return pending;
    }
    result.leftovers.unknown.get_or_insert_with(|| {
        "nested runs this turn started were not confirmed settled".to_string()
    });
    pending
}

/// Confirm that everything started so far has settled before resuming the
/// same session within one invocation, as in grok wakes and agy continuations.
pub(crate) async fn settled_so_far(runtime: &HarnessRuntime) -> Result<(), String> {
    runtime.evidence.verdict()?;
    let settlements = runtime
        .settlements
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for settlement in settlements {
        if !settlement.settle().await {
            return Err("nested runs the previous turn started were not confirmed settled".into());
        }
    }
    if !crate::launches::children_settled(&runtime.data, std::slice::from_ref(&runtime.run_id)) {
        return Err("nested runs the previous turn started were not confirmed settled".into());
    }
    Ok(())
}

/// Warn about git metadata a run changed. Advisory: names paths and the kind
/// of change, never contents, and a run with no warning is not thereby safe.
fn report_git_changes(harness: Harness, changes: &[String]) {
    if changes.is_empty() {
        return;
    }
    errln!(
        "warning: {harness}: git metadata that git may execute from changed while \
         this run was live, by it or by anything else, or could not be checked; \
         inspect before running git in this repository:"
    );
    for line in changes {
        errln!("  {line}");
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
            // another way (a codex `config` override, or a grok profile root
            // another project added) cannot, and must not borrow a reason from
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
