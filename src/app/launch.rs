//! A run's invocations, automatic recovery, and recording.

use crate::exit::CommandExit;
use crate::supervisor::{StopCause, Stopped};
use crate::{audit, harness, sessions};
use sessions::handoff::Delivery;

/// The persisted summary of a run (`HarnessResult::summary`): its turn's
/// outcome over its forensics, or the evidence of a process that
/// established no turn.
pub(super) fn summary_of(r: &harness::HarnessResult) -> Option<harness::DigestSummary> {
    r.summary()
}

/// The outcome of a run that established a turn.
fn outcome_of(r: &harness::HarnessResult) -> Option<&harness::Outcome> {
    r.output.as_ref().ok().map(|turn| &turn.outcome)
}

/// What a run needs to record its invocations.
pub(super) struct RecordCtx {
    pub(super) project_root: std::path::PathBuf,
    pub(super) data: crate::data::DataDir,
    pub(super) scope: crate::data::LogScope,
    pub(super) archetype: String,
    pub(super) env_keys: Vec<String>,
    pub(super) profile_origin: Option<harness::ProfileOrigin>,
    /// The run that relayed this command, which every row it records names.
    pub(super) parent_run: Option<crate::sessions::handoff::RunId>,
    /// The launch this command is, which every row names and whose journal
    /// learns each attempt's outcome before its rows are written.
    pub(super) launch: Option<crate::launches::Launch>,
}

#[derive(Clone, Copy)]
pub(super) struct Recording {
    audited: bool,
    sidecar: Sidecar,
}

#[derive(Clone, Copy)]
enum Sidecar {
    Written,
    Skipped,
    Failed,
}

impl Recording {
    pub(super) fn written(self) -> bool {
        matches!(self.sidecar, Sidecar::Written)
    }

    fn succeeded(self) -> bool {
        self.audited && !matches!(self.sidecar, Sidecar::Failed)
    }
}

impl RecordCtx {
    /// Record an invocation that ended, distinguishing a skipped row from a failed write.
    pub(super) fn record(&self, result: &harness::HarnessResult) -> Recording {
        // A resume that never established a turn writes no row: a requested
        // ID is not proof a turn ran, and a launch that failed never warmed
        // the cache, so it must not become the latest row the age gate and
        // inheritance read. Every turn that ran writes one, a death
        // included: the handoff a waiting message reads requires it, and the
        // row's `warmth` carries what the cache clock needs, whatever became
        // of the answer (`query::Session::cache_clock`).
        // A run claude refused credentials for before doing anything never
        // reached the model either, though it comes back as a turn: a resume
        // must not refresh the cache clock, and a fresh session holding only
        // the refused prompt must not look resumable.
        let refused =
            outcome_of(result).is_some_and(|o| o.auth == Some(harness::AuthFailure::BeforeWork));
        let sidecar = !refused
            && (result.sent.kind != sessions::SessionKind::Resume || result.output.is_ok());
        self.record_policy(result, sidecar)
    }

    /// Save the dead attempt's facts for panic reconciliation while its rows
    /// wait for auto-resume. The journal outcome is best effort: a failed
    /// append warns once and leaves the recovery intent without the source's
    /// outcome line. Recovery admission depends on the intent write. Session
    /// and audit rows have independent write obligations.
    pub(super) fn note_outcome(&self, result: &harness::HarnessResult) {
        if let Some(launch) = &self.launch {
            launch.outcome(&self.row(result), result);
        }
    }

    fn row(&self, result: &harness::HarnessResult) -> sessions::SessionRow {
        let mut row = sessions::SessionRow {
            timestamp: audit::chrono_utc(result.completed_epoch),
            epoch_secs: Some(result.completed_epoch),
            started_epoch: result.started_epoch,
            project: self.project_root.to_string_lossy().into_owned(),
            hostname: crate::config::hostname().to_string(),
            audit_id: self.scope.id().as_str().to_owned(),
            harness: result.harness.as_str().to_owned(),
            archetype: self.archetype.clone(),
            session_id: result.session_id.clone().unwrap_or_default(),
            kind: result.sent.kind.clone(),
            profile_origin: self.profile_origin.clone(),
            model: result.model.clone(),
            effort: result.effort.clone(),
            env_keys: self.env_keys.clone(),
            sandbox: result
                .permissions
                .as_ref()
                .and_then(harness::Permissions::recorded_level)
                .map(str::to_owned),
            harness_sandbox: result
                .permissions
                .as_ref()
                .and_then(harness::Permissions::native_to_record)
                .map(str::to_owned),
            writable_roots: result.writable_roots.clone(),
            served_model: result.served.model_label(),
            cost_usd: result.served.cost_usd,
            grok_trust: result.grok_trust.clone(),
            operator_prompt: result.sent.prompt.brief().to_owned(),
            assembled_prompt: result.sent.prompt.as_str().to_owned(),
            // A provider refusal is recorded in blocked. An established turn
            // can still leave interim text and has no pre-turn error.
            response: result.output.as_ref().ok().map(|t| t.text.clone()),
            error: result
                .output
                .as_ref()
                .err()
                .map(|error| format!("{error:#}")),
            hrafnar_version: env!("CARGO_PKG_VERSION").to_owned(),
            digest: summary_of(result),
            leftovers: (!result.leftovers.is_empty()).then(|| result.leftovers.clone()),
            transcript_span: result.transcript_span.clone(),
            codex_home: result
                .harness_home
                .clone()
                .filter(|_| result.harness == harness::Harness::Codex)
                .map(Into::into),
            claude_config_dir: result
                .harness_home
                .clone()
                .filter(|_| result.harness == harness::Harness::Claude)
                .map(Into::into),
            agy_dir: result
                .harness_home
                .clone()
                .filter(|_| result.harness == harness::Harness::Agy)
                .map(Into::into),
            maki_sessions_dir: result
                .harness_home
                .clone()
                .filter(|_| result.harness == harness::Harness::Maki)
                .map(Into::into),
            grok_home: result
                .harness_home
                .clone()
                .filter(|_| result.harness == harness::Harness::Grok)
                .map(Into::into),
            run_id: result.run_id.as_ref().map(|id| id.as_str().to_owned()),
            parent_run: self.parent_run.as_ref().map(|id| id.as_str().to_owned()),
            launch: self.launch.as_ref().map(|l| l.id().as_str().to_owned()),
            // The session's credential source, recorded whatever became of
            // this attempt. Filtering on the outcome lost it whenever the
            // evidence was cut short (a first turn ended by `hrafnar message`
            // has no answer), and the message then resumed without the token.
            // An attempt refused before it did any work leaves no session
            // row (`record`), so a refused token sets no policy there.
            credential: result.credential.map(str::to_owned),
            auth_inputs: result.auth_inputs.clone(),
            usage_ledger: result.served.ledger.clone(),
            prompt_cache_ttl: result.prompt_cache_ttl,
            context_window: result.context_window,
            claudemd: result.claudemd.clone(),
            harness_version: result.harness_version.clone(),
            reported_version: result.served.reported_version.clone(),
            nested_required: crate::broker::nested_required(),
            // The launch's provenance, below, through `Tags::stamp`.
            labels: std::collections::BTreeMap::new(),
            claude_code_session: None,
            caller: None,
            warmth: Some(sessions::Warmth {
                at: result
                    .output
                    .as_ref()
                    .ok()
                    .and_then(|turn| turn.model_evidence),
            }),
            blocked: result.blocked.clone(),
        };
        if let Some(launch) = &self.launch {
            launch.tags().stamp(&mut row);
        }
        row
    }

    fn record_policy(&self, result: &harness::HarnessResult, sidecar: bool) -> Recording {
        let row = self.row(result);
        use crate::launches::{Obligation, State};
        let run = result.run_id.as_ref();
        // The launch's journal first: a panic between here and the rows
        // still leaves the outcome where the launch's caller looks for it.
        if let Some(launch) = &self.launch {
            launch.outcome(&row, result);
            launch.begin(run, Obligation::Audit);
        }
        let audit_written = audit::log_result(&self.data, &self.scope, &row);
        // A manual failed launch did not warm the cache. Automatic recovery is
        // already an established invocation and retains its historical row policy.
        // A row is what lets a session be continued, so it is written only
        // under the launch's claim (`crate::claims`): a session that could not
        // be claimed gets no row, and cannot be continued at all.
        let claimed = match (&self.launch, result.session_id.as_deref()) {
            (Some(launch), Some(sid)) if sidecar => launch.may_record(sid).map_err(|why| {
                errln!("warning: not recording session {sid}: {why}");
            }),
            _ => Ok(()),
        };
        // A row owed but refused for want of a claim is a row not written,
        // never a skip: the launch's verdict must not read it as recorded.
        let unclaimable = sidecar && result.session_id.is_some() && claimed.is_err();
        let sidecar_owed = sidecar && result.session_id.is_some() && claimed.is_ok();
        if let Some(launch) = &self.launch {
            launch.settle(run, Obligation::Audit, done(audit_written));
            if sidecar_owed {
                launch.begin(run, Obligation::Sidecar);
            }
        }
        let sidecar_written = sidecar_owed && sessions::append(&self.data, &self.scope, &row);
        let sidecar = if sidecar_written {
            Sidecar::Written
        } else if sidecar_owed || unclaimable {
            Sidecar::Failed
        } else {
            Sidecar::Skipped
        };
        if let Some(launch) = &self.launch {
            let state = match sidecar {
                Sidecar::Written => State::Done,
                Sidecar::Skipped => State::Skipped,
                Sidecar::Failed => State::Failed,
            };
            launch.settle(run, Obligation::Sidecar, state);
        }
        Recording {
            audited: audit_written,
            sidecar,
        }
    }

    #[cfg(test)]
    fn record_task(&self, outcome: &TaskOutcome) {
        let rows = self.record_rows(outcome);
        self.publish_receipts(outcome, rows);
    }

    /// Write the rows of `outcome`'s pending invocations, and say which of
    /// them is the final run and whether its sidecar row was written; None
    /// when nothing was pending. Their receipts are `publish_receipts`'s,
    /// split off so a message can be taken (`take_message`) between the two:
    /// after the rows, so its age gate sees them, and before the receipts,
    /// which tell its sender the run has decided.
    fn record_rows(&self, outcome: &TaskOutcome) -> Option<FinalRun> {
        let pending = &outcome.invocations[outcome.prerecorded..];
        if pending.is_empty() {
            return None;
        }
        // The final run is the last invocation that launched: one refused
        // before it got a run id never ran, and must not hand off over the
        // run before it.
        let mut final_run = FinalRun {
            index: pending.len() - 1,
            launched: false,
            recording: Recording {
                audited: false,
                sidecar: Sidecar::Skipped,
            },
            succeeded: true,
        };
        for (index, invocation) in pending.iter().enumerate() {
            let recording = self.record(invocation);
            final_run.succeeded &= recording.succeeded();
            if invocation.run_id.is_some() {
                final_run = FinalRun {
                    index,
                    launched: true,
                    recording,
                    succeeded: final_run.succeeded,
                };
            }
        }
        Some(final_run)
    }

    fn publish_receipts(&self, outcome: &TaskOutcome, rows: Option<FinalRun>) {
        let Some(rows) = rows else {
            return;
        };
        let pending = &outcome.invocations[outcome.prerecorded..];
        let final_run = &pending[rows.index];
        let delivery = outcome.delivery_refusal();
        for invocation in pending {
            let _ = self.publish(
                invocation,
                final_run,
                rows.recording,
                rows.succeeded,
                delivery,
            );
        }
    }

    /// Record an attempt that is being abandoned for a replacement: audit only,
    /// never the session sidecar (it advanced no session), and publish its own
    /// receipt now, naming itself with no sidecar written, so anything waiting
    /// on its id settles instead of waiting on an unrelated replacement. This
    /// is where its id stops being a target for `hrafnar interrupt`. False when
    /// its audit row could not be written or its receipt could not be
    /// published, in which case the replacement must not launch: the
    /// abandoned attempt would be unaccounted for, or its waiters stuck.
    fn settle_abandoned(&self, result: &harness::HarnessResult) -> bool {
        let recording = self.record_policy(result, false);
        let published = self.publish_single(result, recording);
        recording.audited && published
    }

    /// Journal that a replacement for `source` is about to be admitted
    /// (`launches::Event::RecoveryIntent`). An error means it must not be:
    /// an inspector could not tell it ever ran.
    fn recovery_intent(
        &self,
        source: &harness::HarnessResult,
        kind: crate::launches::RecoveryKind,
    ) -> Result<(), String> {
        match (&self.launch, &source.run_id) {
            (Some(launch), Some(run)) => launch
                .recovery_intent(run, kind)
                .map_err(|e| format!("could not record the recovery in its launch: {e}")),
            _ => Ok(()),
        }
    }

    /// Journal what became of the replacement for `source`. A failure is
    /// reported and stops nothing: the replacement ran, and keeps its result.
    fn recovery_outcome(
        &self,
        source: &harness::HarnessResult,
        replacement: &harness::HarnessResult,
        entry: Option<crate::launches::Entry>,
        selected: bool,
    ) {
        if let (Some(launch), Some(run)) = (&self.launch, &source.run_id)
            && let Err(e) =
                launch.recovery_outcome(run, replacement.run_id.as_ref(), entry, selected)
        {
            errln!(
                "warning: launch {}: could not record what became of its recovery: {e}",
                launch.id()
            );
        }
    }

    pub(super) fn publish_single(
        &self,
        result: &harness::HarnessResult,
        recording: Recording,
    ) -> bool {
        self.publish(
            result,
            result,
            recording,
            recording.succeeded(),
            result
                .blocked
                .as_ref()
                .map(|blocked| Delivery::Refused(blocked.kind)),
        )
    }

    fn publish(
        &self,
        requested: &harness::HarnessResult,
        final_run: &harness::HarnessResult,
        recording: Recording,
        writes_succeeded: bool,
        delivery: Option<Delivery>,
    ) -> bool {
        // No run id: no marker was ever published, so nothing waits on one.
        let Some(id) = &requested.run_id else {
            return true;
        };
        let handoff = sessions::handoff::Handoff {
            schema: sessions::handoff::PROTOCOL,
            requested: id.clone(),
            interrupted: outcome_of(requested).is_some_and(harness::Outcome::interrupted),
            answered: outcome_of(requested).is_some_and(|o| o.interrupted() && o.has_answer()),
            final_run: final_run.run_id.clone(),
            final_session: final_run.session_id.clone(),
            sidecar_written: recording.written(),
            audit_only: writes_succeeded && matches!(recording.sidecar, Sidecar::Skipped),
            delivery,
        };
        use crate::launches::{Obligation, State};
        // Kept above the panic boundary before it is published, so a panic
        // from here on publishes exactly this.
        if let Some(launch) = &self.launch {
            launch.payload(&handoff);
            launch.begin(Some(id), Obligation::Handoff);
        }
        let published = match sessions::handoff::publish(&self.data, &handoff) {
            Ok(()) => {
                if let Some(reservation) = &requested._reservation {
                    reservation.complete();
                }
                true
            }
            Err(e) => {
                errln!("warning: failed to publish run handoff: {e}");
                false
            }
        };
        if let Some(launch) = &self.launch {
            let state = if published {
                State::Done
            } else {
                State::Failed
            };
            launch.settle(Some(id), Obligation::Handoff, state);
        }
        published
    }

    /// The audit row of an attempt a panicked launch could not record
    /// itself: its real run id, so a nested run naming it still resolves, and
    /// what it was sent.
    fn record_panicked(&self, r: &crate::launches::PanicRecord<'_>) -> bool {
        let mut row = sessions::SessionRow::blank();
        row.started_epoch = Some(r.started_epoch);
        row.project = self.project_root.to_string_lossy().into_owned();
        row.audit_id = self.scope.id().as_str().to_owned();
        row.harness = r.harness.as_str().to_owned();
        row.archetype = self.archetype.clone();
        row.session_id = r.session.unwrap_or_default().to_owned();
        row.kind = r.sent.kind.clone();
        row.operator_prompt = r.sent.prompt.brief().to_owned();
        row.assembled_prompt = r.sent.prompt.as_str().to_owned();
        row.error = Some(r.why.to_owned());
        row.run_id = Some(r.run.as_str().to_owned());
        row.parent_run = self.parent_run.as_ref().map(|id| id.as_str().to_owned());
        row.launch = self.launch.as_ref().map(|l| l.id().as_str().to_owned());
        if let Some(launch) = &self.launch {
            launch.tags().stamp(&mut row);
        }
        audit::log_result(&self.data, &self.scope, &row)
    }

    /// Settle what a panicked launch task left owed (`crate::launches`).
    pub(super) fn reconcile_panic(&self, why: &str) {
        let Some(launch) = &self.launch else {
            return;
        };
        launch.reconcile_panic(why, &|r| match r.row {
            Some(row) => audit::log_result(&self.data, &self.scope, row),
            None => self.record_panicked(r),
        });
    }
}

fn done(written: bool) -> crate::launches::State {
    if written {
        crate::launches::State::Done
    } else {
        crate::launches::State::Failed
    }
}

/// Scheduling and execution context around one complete launch request.
pub(super) struct Launch {
    pub(super) spec: harness::LaunchSpec,
    pub(super) runtime: harness::HarnessRuntime,
    /// What every invocation of this launch runs on: its recovery, its token
    /// retry and the messages it takes are never checked again.
    pub(super) admission: harness::Admission,
    /// The host launch lock the first attempt was started under, held for
    /// the launch spacing (`app::run`) unless something takes it sooner. The
    /// claude auth retry takes it before taking the lock again: the lock is
    /// per open file, so this process would otherwise wait on its own hold.
    pub(super) host_lock: HostLockSlot,
}

/// The first attempt's hold on the host launch lock; empty once released.
pub(super) type HostLockSlot = std::sync::Arc<std::sync::Mutex<Option<crate::lock::HostLock>>>;

/// Release the hold in `slot`, if any is left. Idempotent.
pub(super) fn release_host_lock(slot: &HostLockSlot) {
    drop(
        slot.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(),
    );
}

impl Launch {
    async fn invoke(
        &self,
        start: harness::SessionStart,
        prompt: harness::Prompt,
        predecessor: Option<crate::sessions::handoff::RunId>,
    ) -> harness::HarnessResult {
        let spec = harness::LaunchSpec {
            start,
            prompt,
            ..self.spec.clone()
        };
        // The run holds the launch lock for its spacing rather than until spawn,
        // and internal retries hold none, so no launch handshake is needed.
        harness::invoke(spec, None, &self.runtime, &self.admission, predecessor).await
    }
}

/// The invocations to record, in the order they were made, which is
/// independent of which one supplies the displayed result.
#[derive(Debug)]
pub(super) enum Fallback {
    MissingHelper,
    ExplicitCredentials(String),
    PossibleWork,
    Teardown,
    Handoff,
    HelperFailed(String),
    Lock(String),
    Intent(String),
    Stopped,
    ReplacementNotStarted,
    ReplacementUncertain,
    ReplacementRefused,
}

impl std::fmt::Display for Fallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingHelper => f.write_str(
                "configure claude_token_command to supply a token. Claude Code does not pass                  CLAUDE_CODE_OAUTH_TOKEN to the commands it runs; a terminal can supply it",
            ),
            Self::ExplicitCredentials(names) => {
                write!(f, "{names} present; check the supplied credentials")
            }
            Self::PossibleWork => f.write_str("skipped because the attempt may have acted"),
            Self::Teardown => f.write_str("skipped because teardown could not be confirmed"),
            Self::Handoff => f.write_str(
                "skipped because the failed attempt's audit or handoff could not be written",
            ),
            Self::HelperFailed(why) => write!(f, "fix claude_token_command: {why}"),
            Self::Lock(why) => write!(f, "could not take the launch lock: {why}"),
            Self::Intent(why) => write!(f, "could not record the intent: {why}"),
            Self::Stopped => f.write_str("stopped before launching the replacement"),
            Self::ReplacementNotStarted => f.write_str("the replacement did not start"),
            Self::ReplacementUncertain => {
                f.write_str("the replacement never reached claude; it may have executed")
            }
            Self::ReplacementRefused => f.write_str("claude refused the replacement token too"),
        }
    }
}

pub(super) struct TaskOutcome {
    invocations: Vec<harness::HarnessResult>,
    selected: usize,
    /// Leading invocations already recorded and published before the task
    /// went on (an abandoned attempt settled before its replacement launched).
    prerecorded: usize,
    /// The recovery that was to replace the displayed result was given up
    /// because `hrafnar` was told to stop, and why that was: then the stop,
    /// not the failure it was recovering from, is why there is no answer.
    /// Set only where the stop is what ended the recovery, typed from that
    /// boundary, never from a later look at whether a stop was asked for: a
    /// recovery that had already failed on its own keeps the status of what
    /// it was recovering from, even when a deadline lands after.
    recovery_stopped: Option<StopCause>,
    pub(super) fallback: Option<Fallback>,
}

impl TaskOutcome {
    fn single(result: harness::HarnessResult) -> Self {
        Self::unrecovered(result, None)
    }
    /// `result` alone, its recovery not run, `stopped` saying when a stop
    /// is why.
    fn unrecovered(result: harness::HarnessResult, stopped: Option<StopCause>) -> Self {
        Self {
            invocations: vec![result],
            selected: 0,
            prerecorded: 0,
            recovery_stopped: stopped,
            fallback: None,
        }
    }
    /// The status of the run, leftovers aside. A deadline that ended the
    /// recovery is why there is no accepted result, so it outranks the
    /// failure or refusal being recovered from.
    pub(super) fn exit(&self) -> CommandExit {
        match (
            super::run_exit(&self.invocations[self.selected]),
            self.recovery_stopped,
        ) {
            (
                CommandExit::Failed | CommandExit::AuthRefused | CommandExit::QuotaRefused,
                Some(StopCause::Deadline { .. }),
            ) => CommandExit::DeadlinePassed,
            (exit, _) => exit,
        }
    }
    #[cfg(test)]
    fn result(&self) -> &harness::HarnessResult {
        &self.invocations[self.selected]
    }
    /// The last invocation that launched, the one a message would have been
    /// sent to: one refused before it got a run id had no marker to target.
    fn last_launched(&self) -> &harness::HarnessResult {
        let last = self.invocations.last().expect("nonempty");
        self.invocations
            .iter()
            .rev()
            .find(|r| r.run_id.is_some())
            .unwrap_or(last)
    }
    /// The last run owns the mailbox, but a selected refusal also bars its take.
    fn delivery_refusal(&self) -> Option<Delivery> {
        self.last_launched()
            .blocked
            .as_ref()
            .or(self.invocations[self.selected].blocked.as_ref())
            .map(|blocked| Delivery::Refused(blocked.kind))
    }

    /// The run id of the invocation whose result is reported, if it got one.
    fn selected_run(&self) -> Option<&crate::sessions::handoff::RunId> {
        self.invocations[self.selected].run_id.as_ref()
    }
    pub(super) fn into_result(mut self) -> harness::HarnessResult {
        self.invocations.swap_remove(self.selected)
    }
}

/// What to do about a fresh run that has just ended.
#[derive(Debug, PartialEq)]
enum AfterRun {
    /// Report it as it is.
    Report,
    /// The operator interrupted it; resuming past that would undo exactly what
    /// they asked for.
    Interrupted,
    /// It stated why it produced nothing; a retry would buy the same refusal.
    StatedFailure(String),
    /// The provider refused it (`HarnessResult::blocked`), on sign-in or
    /// limits: a resume buys the same refusal. Judged apart from a stated
    /// reason, since codex can record its refusal only on its rollout.
    Blocked,
    /// Its teardown left processes running, or could not say: a resume would
    /// run beside processes that may still hold the session or edit the tree.
    LeftRunning,
    /// A death its harness recovers from (`harness::recovery`): resume this
    /// session once with the given nudge, cache still warm.
    AutoResume {
        session: String,
        nudge: &'static str,
    },
}

/// Whether to auto-resume a fresh run that has just ended, on the same
/// profile. Whether an outcome is a recoverable death at all is the harness
/// adapter's reading (`harness::recovery`; today only codex's mid-turn wedge
/// qualifies). The vetoes here hold for every harness and are applied first:
/// an interrupted run, a stated reason for producing nothing, a refusal by
/// the provider, and a teardown that left processes running are left alone.
fn after_run(first: &harness::HarnessResult) -> AfterRun {
    let outcome = outcome_of(first);
    if outcome.is_some_and(harness::Outcome::interrupted) {
        return AfterRun::Interrupted;
    }
    // A stated reason for producing nothing is a verdict on the request
    // itself: resending it buys the identical failure at full cost, and files
    // a second incident bundle that looks like a second death.
    if let Some(why) = outcome.and_then(harness::Outcome::stated_failure) {
        return AfterRun::StatedFailure(why.to_string());
    }
    // After the stated reason, whose branch runs claude's token fallback
    // first; a refusal with no stated reason (codex's on its rollout alone)
    // must still not be resumed.
    if first.blocked.is_some() {
        return AfterRun::Blocked;
    }
    let Some(nudge) = harness::recovery(first) else {
        return AfterRun::Report;
    };
    // Only a run its harness would resume has a resume to withhold.
    if !first.leftovers.is_clean() {
        return AfterRun::LeftRunning;
    }
    match &first.session_id {
        Some(sid) if harness::SessionId::parse(sid).is_ok() => AfterRun::AutoResume {
            session: sid.clone(),
            nudge,
        },
        Some(_) | None => AfterRun::Report,
    }
}

/// Which of a dead run and its auto-resume to report. The resume wins when it
/// produced an answer; when the operator interrupted it, since then it is the
/// run the interrupt is about, and reporting the first run's death instead
/// would hide the resume command; and when it stopped for a classified reason
/// (`Stop`) or the provider refused it (`HarnessResult::blocked`), either of
/// which says more about what to do next than the first run's unexplained
/// death. The death keeps its own row and incident either way.
fn after_auto_resume(
    first: harness::HarnessResult,
    mut second: harness::HarnessResult,
) -> TaskOutcome {
    let answered = outcome_of(&second).is_some_and(harness::Outcome::has_answer);
    // A refused resume wins too, turn or not: the refusal is what to act
    // on, and the death before it is no longer the reason there is no
    // answer.
    let blocked = second.blocked.is_some();
    let selected = usize::from(
        answered
            || blocked
            || outcome_of(&second).is_some_and(|o| o.interrupted() || o.stopped.is_some()),
    );
    if answered && let Ok(turn) = second.output.as_mut() {
        // Existing application annotation is also persisted in the response;
        // it is independent of the prompt the result says it was sent.
        turn.text = format!(
            "(auto-resumed after the initial run died without a final answer)\n\n{}",
            turn.text
        );
    }
    // Neither attempt answered. The caller reads only the reported one, so it
    // says the other happened and how it ended: two stall timeouts in a row
    // are two budgets of waiting, and the caller must be able to tell.
    // A refused resume's text is left as the harness gave it: the refusal
    // says what happened, and a note would pass for the harness's words.
    let mut first = first;
    if !answered && !blocked {
        let (reported, other, note) = if selected == 1 {
            (
                &mut second,
                &first,
                "the initial run, auto-resumed by this one,",
            )
        } else {
            (&mut first, &second, "its one auto-resume")
        };
        let how = outcome_of(other).map_or_else(
            || "did not start".to_owned(),
            |o| match o.termination() {
                Some(why) => format!("was ended by hrafnar ({why})"),
                None => "ended without a final answer".to_owned(),
            },
        );
        if let Ok(turn) = reported.output.as_mut() {
            turn.text = format!("({note} {how})\n\n{}", turn.text);
        }
    }
    let stopped = second.output.as_ref().err();
    let recovery_stopped = stopped
        .and_then(|e| e.downcast_ref::<Stopped>())
        .map(Stopped::cause);
    TaskOutcome {
        invocations: vec![first, second],
        selected,
        prerecorded: 0,
        recovery_stopped,
        fallback: None,
    }
}

/// Whether a claude token fallback's replacement reached claude, the
/// evidence a replacement is selected on. Claude's adapter returns a turn
/// only once claude printed its `init` event or a result, so a turn, or a
/// refusal in claude's own words, is entry. Anything else leaves the first
/// attempt selected: a profile wrapper's banner, the keeper's `Spawned`
/// alone (also sent for a child killed before `exec`), a death before
/// `exec`, a lost acknowledgement. Of those, nothing ran when nothing was
/// spawned and either the stop refused it or no keeper was told to start
/// it; otherwise a process may have run, and what it did is unknown.
/// Judged for claude only: another harness's turn need not prove entry (a
/// codex a stop ended stays a turn).
fn replacement_entry(r: &harness::HarnessResult) -> crate::launches::Entry {
    use crate::launches::Entry;
    let Err(e) = &r.output else {
        return Entry::Entered;
    };
    if r.blocked.is_some() {
        return Entry::Entered;
    }
    let told_to_start = matches!(r.auth_inputs, harness::credentials::AuthInputs::Supplied(_));
    if r.digest.is_none() && (e.downcast_ref::<Stopped>().is_some() || !told_to_start) {
        Entry::NotStarted
    } else {
        Entry::Uncertain
    }
}

/// A first attempt the claude token fallback handed back unsettled, and the
/// stop's cause when a stop is why the fallback did not run.
struct NotRetried {
    first: Box<harness::HarnessResult>,
    stopped: Option<StopCause>,
    fallback: Option<Fallback>,
}

/// A fresh claude run that failed to authenticate before doing anything is
/// launched once more as a new session, with a token from the global
/// `claude_token_command`. `Err` hands the first result back untouched when
/// that does not apply; otherwise the first attempt is already settled.
///
/// Only a failure the stream shows came before any model output or tool
/// activity, in a fully observed stream, is resent: anything else may have
/// done work a resend would repeat. An explicit credential, inherited or
/// from the profile, also vetoes fallback. Its presence says nothing about
/// which credential the provider read.
/// Not after a stop. Startup hooks run again, as on any relaunch. The first
/// attempt is settled (audited, kept out of the sidecar, its receipt
/// published) before the command runs, so its id stops being a target for
/// `hrafnar interrupt` there; a receipt that cannot be published stops the
/// retry, since waiters on that id would otherwise hang behind it. The
/// replacement is journaled before it is admitted, and its result reported
/// only when it reached claude (`replacement_entry`); otherwise the first
/// attempt's refusal stands.
///
/// A recovery's disposition belongs with the selected refusal digest, so
/// the caller prints it once after it has checked teardown.
async fn claude_auth_retry(
    launch: &Launch,
    ctx: &RecordCtx,
    first: harness::HarnessResult,
    why: &str,
) -> Result<TaskOutcome, NotRetried> {
    let prov = launch.spec.harness;
    let Some(auth) = outcome_of(&first).and_then(|o| o.auth) else {
        if first.blocked.is_none() {
            errln!("{prov} ended the turn without a final answer: {why}");
        }
        return Err(NotRetried {
            first: Box::new(first),
            stopped: None,
            fallback: None,
        });
    };
    let lifecycle = &launch.runtime.lifecycle;
    let own = launch.spec.settings.own_claude_credentials();
    let (fallback, stopped) = if !own.is_empty() {
        (Some(Fallback::ExplicitCredentials(own.join(" and "))), None)
    } else if launch.runtime.claude_token.is_none() {
        (Some(Fallback::MissingHelper), None)
    } else if auth != harness::AuthFailure::BeforeWork {
        (Some(Fallback::PossibleWork), None)
    } else if !first.leftovers.is_clean() {
        (Some(Fallback::Teardown), None)
    } else if lifecycle.stop_requested() {
        (Some(Fallback::Stopped), Some(lifecycle.stop_cause()))
    } else {
        (None, None)
    };
    if fallback.is_some() {
        if first.blocked.is_none() {
            errln!("{prov} ended the turn without a final answer: {why}");
        }
        return Err(NotRetried {
            first: Box::new(first),
            stopped,
            fallback,
        });
    }
    let settled = |first, fallback, stopped| TaskOutcome {
        invocations: vec![first],
        selected: 0,
        prerecorded: 1,
        recovery_stopped: stopped,
        fallback: Some(fallback),
    };
    if !ctx.settle_abandoned(&first) {
        return Ok(settled(first, Fallback::Handoff, None));
    }
    let token = match launch.runtime.fetch_claude_token().await {
        Some(Ok(token)) => token,
        Some(Err(harness::claude_token::NoToken::Stopped(cause))) => {
            return Ok(settled(first, Fallback::Stopped, Some(cause)));
        }
        Some(Err(harness::claude_token::NoToken::Failed(why))) => {
            return Ok(settled(first, Fallback::HelperFailed(why), None));
        }
        None => return Ok(settled(first, Fallback::MissingHelper, None)),
    };
    let spec = harness::LaunchSpec {
        start: harness::SessionStart::Fresh { id: None },
        settings: launch.spec.settings.clone().with_claude_token(token),
        ..launch.spec.clone()
    };
    // A launch of its own, so it takes the host's launch lock like any other
    // and releases it once spawned. The first attempt ended, so its hold is
    // released first, as it would be at the end of any run: the lock is per
    // open file, and taking it again while this process still held it would
    // wait out the rest of its spacing on itself, then print that wait as if
    // another launch had caused it.
    release_host_lock(&launch.host_lock);
    let lock = match crate::lock::HostLock::take(&launch.runtime.lifecycle).await {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            // The supervisor can end the command before its refusal digest.
            errln!("hrafnar is stopping; not retrying.");
            return Ok(settled(
                first,
                Fallback::Stopped,
                Some(lifecycle.stop_cause()),
            ));
        }
        Err(e) => return Ok(settled(first, Fallback::Lock(format!("{e:#}")), None)),
    };
    if let Err(why) = ctx.recovery_intent(&first, crate::launches::RecoveryKind::ClaudeToken) {
        return Ok(settled(first, Fallback::Intent(why), None));
    }
    let (launched_tx, launched_rx) = tokio::sync::oneshot::channel();
    let invoke = harness::invoke(
        spec,
        Some(launched_tx),
        &launch.runtime,
        &launch.admission,
        first.run_id.clone(),
    );
    tokio::pin!(invoke);
    let second = tokio::select! {
        result = &mut invoke => {
            drop(lock);
            result
        }
        _ = launched_rx => {
            drop(lock);
            invoke.await
        }
    };
    // Selected only on evidence it reached claude (`replacement_entry`).
    // Otherwise the first attempt's refusal is the result, the replacement
    // is still recorded and settled, and a stop that kept it from claude
    // is why the recovery ended.
    let entry = replacement_entry(&second);
    let entered = entry == crate::launches::Entry::Entered;
    ctx.recovery_outcome(&first, &second, Some(entry), entered);
    let stopped = second
        .output
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<Stopped>())
        .map(Stopped::cause);
    let (fallback, recovery_stopped) = match (entry, stopped) {
        (crate::launches::Entry::Entered, _) => (
            second
                .blocked
                .as_ref()
                .filter(|b| b.kind == harness::BlockKind::Auth)
                .map(|_| Fallback::ReplacementRefused),
            None,
        ),
        (crate::launches::Entry::NotStarted, Some(cause)) => (Some(Fallback::Stopped), Some(cause)),
        (crate::launches::Entry::NotStarted, None) => (Some(Fallback::ReplacementNotStarted), None),
        (_, stopped) => (Some(Fallback::ReplacementUncertain), stopped),
    };
    Ok(TaskOutcome {
        invocations: vec![first, second],
        selected: usize::from(entered),
        prerecorded: 1,
        recovery_stopped,
        fallback,
    })
}

/// One run: launch, maybe auto-resume, then record.
///
/// Recorded here, after any recovery, as soon as the run ends: `hrafnar message`
/// needs the sidecar row, and `hrafnar interrupt` waits for it. Rows are written
/// in launch order, so the most recent invocation also wins a same-second
/// timestamp tie.
pub(super) async fn run_launch(launch: Launch, ctx: std::sync::Arc<RecordCtx>) -> TaskOutcome {
    // Held until the rows below are written, so a signalled `hrafnar` does not
    // exit with this session unrecorded (see `supervisor::install_signal_supervisor`).
    let _unrecorded = launch.runtime.lifecycle.unrecorded_for(launch.spec.harness);
    // From the first turn on: a stop then is what a sender most needs to see.
    let _stopping = StopWatch::start(&launch.runtime.lifecycle, ctx.launch.as_ref());
    let prov = launch.spec.harness;
    let first = launch
        .invoke(
            harness::SessionStart::Fresh { id: None },
            launch.spec.prompt.clone(),
            None,
        )
        .await;
    let mut verdict = after_run(&first);
    // An id the launch could not bind is never resumed (`crate::claims`):
    // vetoed here, before the recovery is admitted at all.
    if let AfterRun::AutoResume { session, .. } = &verdict
        && ctx.launch.as_ref().is_some_and(|l| l.unbindable(session))
    {
        verdict = AfterRun::Report;
    }
    let outcome = match verdict {
        AfterRun::Report => TaskOutcome::single(first),
        AfterRun::Interrupted => {
            if first.blocked.is_none() {
                errln!("{prov} run interrupted; not auto-resuming");
            }
            TaskOutcome::single(first)
        }
        AfterRun::LeftRunning => {
            errln!(
                "{prov} run died without a final answer; not auto-resuming: processes \
                 it started survived teardown, or its teardown could not be confirmed"
            );
            TaskOutcome::single(first)
        }
        AfterRun::StatedFailure(why) => match claude_auth_retry(&launch, &ctx, first, &why).await {
            Ok(outcome) => outcome,
            Err(NotRetried {
                first,
                stopped,
                fallback,
            }) => {
                if first.blocked.is_none() {
                    errln!(
                        "not auto-resuming: {prov} stated a reason, so a retry would hit it again"
                    );
                }
                let mut outcome = TaskOutcome::unrecovered(*first, stopped);
                outcome.fallback = fallback;
                outcome
            }
        },
        // The digest already says it was refused, and why.
        AfterRun::Blocked => TaskOutcome::single(first),
        // A stop during teardown leaves the first attempt's outcome intact,
        // but can prevent its recovery. Settle before creating a replacement
        // whose audit-only row would shadow the first turn's handoff.
        AfterRun::AutoResume { .. } if launch.runtime.lifecycle.stop_requested() => {
            TaskOutcome::unrecovered(first, Some(launch.runtime.lifecycle.stop_cause()))
        }
        AfterRun::AutoResume {
            session: sid,
            nudge,
        } => match ctx.recovery_intent(&first, crate::launches::RecoveryKind::AutoResume) {
            Err(why) => {
                errln!(
                    "{prov} session {sid} died without a final answer; not auto-resuming: {why}"
                );
                TaskOutcome::single(first)
            }
            Ok(()) => {
                errln!("{prov} session {sid} died without a final answer; auto-resuming once");
                ctx.note_outcome(&first);
                let second = launch
                    .invoke(
                        harness::SessionStart::Resume(
                            harness::SessionId::parse(&sid)
                                .expect("auto-resume identity validated before selection"),
                        ),
                        // The nudge serves the brief the dead run was given.
                        harness::Prompt::derived(nudge, launch.spec.prompt.brief()),
                        first.run_id.clone(),
                    )
                    .await;
                let outcome = after_auto_resume(first, second);
                // Codex reports no entry evidence a turn could stand on.
                ctx.recovery_outcome(
                    &outcome.invocations[0],
                    &outcome.invocations[1],
                    None,
                    outcome.selected == 1,
                );
                outcome
            }
        },
    };
    // Both runs are recorded only now, after any auto-resume. Keep paired rows
    // in launch order so the resume remains latest when their epoch seconds tie.
    // Pending markers stay discoverable across the recovery/recording gap.
    // The second marker names its direct predecessor so new messages can
    // target recovery, while existing waiters retain the original run ID.
    // A graceful stop lets the command finish and print its result, hint
    // included, once its claims are decided (`supervisor`), so nothing is
    // printed early here.
    let mut outcome = outcome;
    let mut taken = 0;
    loop {
        // Rows, then the message, then the receipts (`RecordCtx::record_rows`).
        // A run whose own row was not written is never continued: the age
        // gate would be judging a session without it.
        let rows = ctx.record_rows(&outcome);
        let next = match rows {
            Some(rows)
                if rows.launched
                    && rows.recording.written()
                    && outcome.delivery_refusal().is_none() =>
            {
                take_message(&ctx, &launch.runtime, outcome.last_launched(), taken)
            }
            _ => None,
        };
        let previous = outcome.last_launched().run_id.clone();
        let kept = answered_run(outcome.last_launched());
        let on_token = outcome.last_launched().credential
            == Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND);
        ctx.publish_receipts(&outcome, rows);
        let Some((sid, message)) = next else {
            break;
        };
        taken += 1;
        took_message(&ctx, taken);
        let spec = harness::LaunchSpec {
            start: harness::SessionStart::Resume(sid.clone()),
            prompt: message.into(),
            settings: continuation_settings(&launch, on_token).await,
            ..launch.spec.clone()
        };
        let next = harness::invoke(spec, None, &launch.runtime, &launch.admission, previous).await;
        outcome = TaskOutcome {
            invocations: vec![continued_by_message(next, sid.as_str(), kept.as_deref())],
            selected: 0,
            prerecorded: 0,
            recovery_stopped: None,
            fallback: None,
        };
    }
    // The launch's seal names the attempt whose result it reports.
    if let (Some(launch), Some(run)) = (&ctx.launch, outcome.selected_run()) {
        launch.select(run);
    }
    outcome
}

/// `RecordCtx::record_rows`: which pending invocation is the final run, and
/// whether it launched and its sidecar row was written.
#[derive(Clone, Copy)]
struct FinalRun {
    index: usize,
    launched: bool,
    recording: Recording,
    /// A failed write anywhere in the handoff batch must not appear to a
    /// waiter as an intentional audit-only settlement.
    succeeded: bool,
}

/// The settings a turn continuing this launch's session with a message runs
/// on: the launch's own, except that a session running on a
/// `claude_token_command` token (`on_token`: the turn it continues did, as
/// after the claude auth retry) continues as one, on a freshly fetched token
/// unless the environment already supplies one, as `hrafnar message` does.
/// Without it claude falls back to its own login, the one already refused.
async fn continuation_settings(launch: &Launch, on_token: bool) -> harness::RunSettings {
    let settings = launch.spec.settings.clone();
    if !on_token {
        return settings;
    }
    if settings.has_own_claude_token() {
        return settings.in_token_command_session();
    }
    match launch.runtime.fetch_claude_token().await {
        Some(Ok(token)) => settings.with_claude_token(token),
        Some(Err(why)) => {
            errln!("claude_token_command gave no token for the continued turn: {why}");
            settings.in_token_command_session()
        }
        None => settings.in_token_command_session(),
    }
}

/// How many messages one launch takes into its own session
/// (`take_message`). Past it a message is left to its sender, which then
/// continues the session itself, so two sessions messaging each other from
/// inside their turns cannot keep one launch alive forever.
const MESSAGES_PER_LAUNCH: usize = 16;

/// The owner loop has taken its `taken`th message and is about to start the
/// turn that carries it. Once that is the last one `take_message` allows,
/// the launch publishes that it takes no more (`launches::Closure`), before
/// that turn's marker goes up, so a sender never interrupts that turn for a
/// message it would decline. Both owner loops call this, so the cap and its
/// publication cannot drift apart.
pub(super) fn took_message(ctx: &RecordCtx, taken: usize) {
    if taken >= MESSAGES_PER_LAUNCH
        && let Some(launch) = &ctx.launch
    {
        launch.close_mailbox(crate::launches::Declines::Cap);
    }
}

/// Publishes that the launch takes no new message once `lifecycle` is told
/// to stop (`launches::Closure`), for as long as it is held. `lifecycle` must
/// be the one `take_message` reads (`HarnessRuntime::lifecycle` of the owner
/// loop): a stop of another scope proves nothing about this owner. The write
/// follows the stop asynchronously; a sender that checks in between finds the
/// launch open and learns of the decline after the turn, as before.
pub(super) struct StopWatch(Option<tokio::task::JoinHandle<()>>);

impl StopWatch {
    pub(super) fn start(
        lifecycle: &crate::supervisor::Lifecycle,
        launch: Option<&crate::launches::Launch>,
    ) -> Self {
        let Some(launch) = launch.cloned() else {
            return Self(None);
        };
        let mut stop = lifecycle.subscribe();
        Self(Some(tokio::spawn(async move {
            if stop.wait_for(|stopped| *stopped).await.is_ok() {
                launch.close_mailbox(crate::launches::Declines::Stopping);
            }
        })))
    }
}

impl Drop for StopWatch {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// The message `hrafnar message` left for the run that just ended
/// (`inflight::Marker::deliver`), taken so this launch continues the session
/// with it, in its own process and environment, rather than the sender: the
/// turn it interrupted is then not the end of this run, and the sender
/// returns as soon as the message is taken. Taken before the ended run's
/// receipt is published, which is when the sender looks: a message still
/// there then is one this launch will never take, and the sender withdraws
/// it and continues the session itself.
///
/// Not taken when a resume could not follow safely, the same vetoes an
/// auto-resume has: processes the run started survived teardown, the
/// session's id could not be bound to this launch, or `hrafnar` is stopping.
/// Nor past `MESSAGES_PER_LAUNCH`. Only the cap and a stop are certain
/// before the turn ends, so only they are published for senders to refuse on
/// up front (`took_message`, `StopWatch`); an unbindable id is not one of
/// them, since `harness::invoke` binds a fresh id only after the turn
/// returns, and the rest read the turn's own outcome and rows.
///
/// Nor when the session's cache is past the continuation limit
/// (`cache_is_warm`): a turn interrupted deep in a long tool call may hold no
/// model evidence for longer than the cache lives. The message is left to its
/// sender, whose own age gate then judges the session with this run's rows in
/// it, and either refuses or, under `--cold`, continues it saying so. So the
/// rows must be written before this is called (`RecordCtx::record_rows`): a
/// caller that takes first is judged on the rows before the turn, which is
/// provisional.
pub(super) fn take_message(
    ctx: &RecordCtx,
    runtime: &harness::HarnessRuntime,
    ended: &harness::HarnessResult,
    taken: usize,
) -> Option<(harness::SessionId, String)> {
    if taken >= MESSAGES_PER_LAUNCH
        || ended.blocked.is_some()
        || !ended.harness.interruptible()
        || !ended.leftovers.is_clean()
        || runtime.lifecycle.stop_requested()
    {
        return None;
    }
    let run = ended.run_id.as_ref()?;
    let sid = harness::SessionId::parse(ended.session_id.as_deref()?).ok()?;
    if ctx
        .launch
        .as_ref()
        .is_some_and(|l| l.unbindable(sid.as_str()))
    {
        return None;
    }
    if !cache_is_warm(&ctx.data, sid.as_str(), ended.harness) {
        return None;
    }
    let message = crate::inflight::take_message(&runtime.data, &sid, run)?;
    errln!(
        "session {}: a message was sent to it; continuing the session with it",
        sid.as_str()
    );
    // Said now, whatever becomes of the next turn: one that cannot start
    // reports only its error, and one more message replaces its result.
    if let Some(kept) = answered_run(ended) {
        errln!("the turn it ended had finished its answer: `hrafnar sessions --run {kept}`");
    }
    Some((sid, message))
}

/// Whether a message may continue `session` without `--cold`, by the rule
/// `hrafnar message` applies to a turn it starts itself
/// (`message::continuation_gate`): refused when no window can be bounded
/// (`CacheClock::Unanchored`) or when the clock is past the harness's
/// `stale_cutoff`; allowed when the age is unknown. A session with no rows
/// here is not one this run can judge, so it is declined too.
fn cache_is_warm(data: &crate::data::DataDir, session: &str, harness: harness::Harness) -> bool {
    // Quiet: every launch asks this at the end of its turn, before it knows
    // whether a message is waiting, and then the answer informs nothing. The
    // cost is when one is waiting: a message left untaken because rows could
    // not be read goes back to its sender with no warning saying so.
    let snapshot = sessions::query::Snapshot::read_elided_quiet_in(data);
    let Some(clock) = snapshot.find(session).map(|s| s.cache_clock()) else {
        return false;
    };
    warm_by_clock(clock, crate::harness::now_epoch_secs(), harness)
}

pub(super) fn warm_by_clock(
    clock: sessions::query::CacheClock,
    now: u64,
    harness: harness::Harness,
) -> bool {
    if clock == sessions::query::CacheClock::Unanchored {
        return false;
    }
    sessions::Age::at_epoch(clock.epoch(), now)
        .elapsed_secs()
        .is_none_or(|elapsed| elapsed <= harness.stale_cutoff().as_secs())
}

/// The run id of a turn that has an answer, which a message now moves the
/// caller past.
pub(super) fn answered_run(ended: &harness::HarnessResult) -> Option<String> {
    outcome_of(ended).filter(|o| o.has_answer())?;
    Some(ended.run_id.as_ref()?.as_str().to_owned())
}

/// Label the answer of a turn a message started, so whoever reads this
/// run's result knows it answers that message, not the prompt they sent.
/// `kept`: the ended turn's run (`answered_run`). Its answer is what the
/// caller asked for, and this result is all they are given, so it says where
/// that answer is even when this turn has none.
pub(super) fn continued_by_message(
    mut result: harness::HarnessResult,
    session: &str,
    kept: Option<&str>,
) -> harness::HarnessResult {
    if let Ok(turn) = result.output.as_mut() {
        let answers = turn.outcome.has_answer();
        if !answers && kept.is_none() {
            return result;
        }
        let mut note = format!(
            "continued by a message sent to session {session} while this run was in flight"
        );
        if answers {
            note.push_str("; this answers that message");
        }
        if let Some(run) = kept {
            note.push_str(&format!(
                "; the turn before it had finished its own answer: `hrafnar sessions --run {run}`"
            ));
        }
        turn.text = format!("({note})\n\n{}", turn.text);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contained;

    fn sent(kind: sessions::SessionKind, prompt: harness::Prompt) -> harness::Sent {
        harness::Sent { kind, prompt }
    }

    /// A codex result with session `sid`: `answered` says whether `-o` captured
    /// a final answer; `interrupted` whether `hrafnar interrupt` ended it.
    fn codex_run(sid: &str, answered: bool, interrupted: bool) -> harness::HarnessResult {
        let answer = if answered {
            harness::Answer::Captured
        } else {
            harness::Answer::None
        };
        harness::HarnessResult {
            sent: sent(sessions::SessionKind::Run, "assembled".into()),
            credential: None,
            auth_inputs: Default::default(),
            prompt_cache_ttl: None,
            context_window: None,
            claudemd: None,
            harness_version: None,
            run_id: None,
            _reservation: None,
            harness: harness::Harness::Codex,
            output: Ok(harness::Turn {
                text: format!("text of {sid}"),
                outcome: harness::Outcome::answered(answer).ended(interrupted, false, None),
                model_evidence: None,
            }),
            session_id: Some(sid.into()),
            blocked: None,
            harness_home: None,
            transcript_span: None,
            digest: Some(harness::Digest {
                exit: crate::process::Exit::Code(i32::from(!answered)),
                turns: Some(1),
                ..harness::Digest::default()
            }),
            completed_epoch: 0,
            started_epoch: None,
            permissions: None,
            writable_roots: Vec::new(),
            model: None,
            effort: None,
            served: harness::Served::default(),
            grok_trust: None,
            leftovers: contained::Leftovers::default(),
        }
    }

    fn auto_resume(sid: &str) -> AfterRun {
        let nudge = harness::recovery(&codex_run(sid, false, false)).expect("codex recovers");
        AfterRun::AutoResume {
            session: sid.into(),
            nudge,
        }
    }

    #[test]
    fn recording_keeps_completion_time_and_failed_recovery_out_of_cache_history() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let scope = crate::data::LogScope::new(
            crate::data::AuditId::from_record("audit").expect("id"),
            false,
        );
        let ctx = RecordCtx {
            project_root: root.join("project"),
            data: data.clone(),
            scope: scope.clone(),
            archetype: "bare".into(),
            env_keys: Vec::new(),
            profile_origin: None,
            parent_run: None,
            launch: None,
        };
        let mut first = codex_run("session", false, false);
        first.run_id = Some(crate::sessions::handoff::RunId::default());
        first.completed_epoch = 42;
        let mut second = codex_run("session", false, false);
        second.run_id = Some(crate::sessions::handoff::RunId::default());
        second.output = Err(anyhow::anyhow!("failed to write prompt").context("no turn started"));
        second.completed_epoch = 43;
        second.sent = sent(sessions::SessionKind::Resume, "nudge".into());
        let outcome = after_auto_resume(first, second);
        let requested = outcome.invocations[0].run_id.as_ref().expect("run");
        assert!(
            sessions::handoff::read(&data, requested)
                .expect("receipt")
                .is_none()
        );
        ctx.record_task(&outcome);
        let rows = sessions::read_all_in(&data);
        assert_eq!(rows.len(), 1, "failed recovery must not refresh the cache");
        assert_eq!(rows[0].epoch_secs, Some(42));
        let audit_path = data
            .audit(&ctx.project_root, &scope)
            .expect("audit path")
            .join("audit.jsonl");
        let audit = std::fs::read_to_string(audit_path).expect("audit");
        let audit_rows: Vec<serde_json::Value> = audit
            .lines()
            .map(|l| serde_json::from_str(l).expect("audit row"))
            .collect();
        assert_eq!(audit_rows.len(), 2);
        assert_eq!(audit_rows[0]["timestamp"], rows[0].timestamp);
        assert_eq!(audit_rows[1]["session"], "session");
        assert_eq!(
            audit_rows[1]["error"],
            "no turn started: failed to write prompt"
        );
        let handoff = sessions::handoff::read(&data, requested)
            .expect("read")
            .expect("published");
        assert!(
            !handoff.interrupted && !handoff.sidecar_written,
            "a prior successful append cannot substitute for final handoff"
        );
        assert_eq!(handoff.final_session.as_deref(), Some("session"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_interrupted_turn_keeps_its_sessions_credential_source() {
        // A first turn ended by `hrafnar message` has no answer. Its row is the
        // session's `run` row, and the message that follows reads the
        // session's credential source from it.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let ctx = RecordCtx {
            project_root: root.join("project"),
            data: crate::data::DataDir::at(root.clone()),
            scope: crate::data::LogScope::new(
                crate::data::AuditId::from_record("audit").expect("id"),
                false,
            ),
            archetype: "bare".into(),
            env_keys: Vec::new(),
            profile_origin: None,
            parent_run: None,
            launch: None,
        };
        let mut result = codex_run("session", false, true);
        result.credential = Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND);
        let row = ctx.row(&result);
        assert_eq!(
            row.credential.as_deref(),
            Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND)
        );
    }

    #[test]
    fn recording_routes_both_families_through_one_injected_domain() {
        use crate::data::{AuditId, DataDir, LogFamily, LogScope};
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = DataDir::at(root.clone());
        let project = root.join("project");
        for (private, sid) in [(false, "public"), (true, "private")] {
            let scope = LogScope::new(AuditId::from_record("beef").expect("test fixture"), private);
            let ctx = RecordCtx {
                project_root: project.clone(),
                data: data.clone(),
                scope: scope.clone(),
                archetype: "bare".into(),
                env_keys: Vec::new(),
                profile_origin: None,
                parent_run: None,
                launch: None,
            };
            let mut result = codex_run(sid, true, false);
            ctx.record(&result);
            result.sent = sent(sessions::SessionKind::Resume, "followup".into());
            ctx.record(&result);
            let rows =
                std::fs::read_to_string(data.sessions(scope.family()).expect("test fixture"))
                    .expect("test fixture");
            let rows: Vec<sessions::SessionRecord> = rows
                .lines()
                .map(|line| serde_json::from_str(line).expect("test fixture"))
                .collect();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].session_id, sid);
            assert_eq!(rows[0].audit_id, "beef");
            assert_eq!(rows[0].kind, sessions::SessionKind::Run);
            assert_eq!(rows[1].kind, sessions::SessionKind::Resume);
            assert_eq!(rows[1].assembled_prompt, "followup");
            let audit = std::fs::read_to_string(
                data.audit(&project, &scope)
                    .expect("test fixture")
                    .join("audit.jsonl"),
            )
            .expect("test fixture");
            assert_eq!(audit.lines().count(), 2);
            let runtime = harness::HarnessRuntime::from_config(
                crate::supervisor::Lifecycle::default(),
                None,
                None,
                data.clone(),
                &scope,
            );
            assert_eq!(
                runtime.data.orphan_log(runtime.log_family),
                Some(root.join(if private {
                    "hrafnar/teardowns-private.jsonl"
                } else {
                    "hrafnar/teardowns.jsonl"
                }))
            );
        }
        assert_eq!(sessions::read_all_in(&data).len(), 4);
        assert!(
            data.sessions(LogFamily::Public)
                .expect("test fixture")
                .exists()
        );
        assert!(
            data.sessions(LogFamily::Private)
                .expect("test fixture")
                .exists()
        );
        std::fs::remove_dir_all(root).expect("test fixture");
    }

    /// A launch whose task panics in a later attempt: every attempt's audit
    /// line says what that attempt was sent.
    #[test]
    fn a_panic_records_what_each_attempt_was_sent() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let owner = crate::launches::Launch::admit(&data, None, crate::launches::Verb::Run, None)
            .expect("admit");
        owner
            .resolve(crate::data::LogFamily::Public, &root, None)
            .expect("resolve");
        let ctx = RecordCtx {
            project_root: root.join("project"),
            data: data.clone(),
            scope: crate::data::LogScope::new(
                crate::data::AuditId::from_record("audit").expect("id"),
                false,
            ),
            archetype: "bare".into(),
            env_keys: Vec::new(),
            profile_origin: None,
            parent_run: None,
            launch: Some(owner.clone()),
        };
        let resume = || harness::SessionStart::Resume(harness::SessionId::parse("s").expect("id"));
        let brief = harness::Prompt::derived("prime and brief", "brief");
        let mut runs = Vec::new();
        for (start, prompt) in [
            (harness::SessionStart::Fresh { id: None }, brief.clone()),
            (resume(), harness::Prompt::derived("nudge", brief.brief())),
            (resume(), "a message".into()),
        ] {
            let spec = harness::LaunchSpec {
                harness: harness::Harness::Codex,
                start,
                settings: harness::RunSettings::from_profile(harness::Harness::Codex, None),
                prompt,
                root: root.clone(),
            };
            let run = crate::sessions::handoff::RunId::default();
            owner
                .attempt(&run, runs.last(), &spec, None, 7)
                .expect("attempt");
            runs.push(run);
        }
        ctx.reconcile_panic("task panicked: boom");

        let index = sessions::tree::Index::read_in(&data);
        let seen: Vec<_> = runs
            .iter()
            .map(|run| {
                let node = index.node(run.as_str()).expect("audited");
                assert_eq!(node.harness, "codex");
                (
                    node.kind.as_deref().expect("kind"),
                    node.assembled_prompt.as_deref().expect("sent"),
                    node.operator_prompt.as_deref().expect("brief"),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("run", "prime and brief", "brief"),
                ("session", "nudge", "brief"),
                ("session", "a message", "a message"),
            ]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_invocations_stay_in_the_order_they_were_made() {
        for (answered, interrupted, selected) in
            [(true, false, 1), (false, true, 1), (false, false, 0)]
        {
            let mut second = codex_run("s", answered, interrupted);
            second.sent = sent(sessions::SessionKind::Resume, "actual nudge".into());
            let outcome = after_auto_resume(codex_run("s", false, false), second);
            assert_eq!(outcome.selected, selected);
            let order = outcome.invocations.iter().map(|r| r.sent.prompt.as_str());
            assert_eq!(order.collect::<Vec<_>>(), ["assembled", "actual nudge"]);
        }
    }

    #[test]
    fn a_message_is_taken_only_within_the_continuation_limit() {
        use sessions::query::CacheClock;
        let codex = harness::Harness::Codex;
        let cutoff = codex.stale_cutoff().as_secs();
        let now = 1_000_000;
        assert!(warm_by_clock(CacheClock::Warm(now - cutoff), now, codex));
        assert!(!warm_by_clock(
            CacheClock::Warm(now - cutoff - 1),
            now,
            codex
        ));
        assert!(warm_by_clock(
            CacheClock::Unknown { opener: Some(now) },
            now,
            codex
        ));
        assert!(!warm_by_clock(
            CacheClock::Unknown {
                opener: Some(now - cutoff - 1)
            },
            now,
            codex
        ));
        assert!(warm_by_clock(
            CacheClock::Unknown { opener: None },
            now,
            codex
        ));
        assert!(!warm_by_clock(CacheClock::Unanchored, now, codex));
    }

    #[test]
    fn only_a_harness_that_recovers_is_auto_resumed() {
        // The same dead outcome on claude is reported as it is: claude has no
        // mid-turn wedge for a resume to finish.
        let mut claude = codex_run("s", false, false);
        claude.harness = harness::Harness::Claude;
        assert_eq!(after_run(&claude), AfterRun::Report);
        // And a claude death with leftovers has no resume to withhold.
        claude.leftovers.unknown = Some("keeper died".into());
        assert_eq!(after_run(&claude), AfterRun::Report);
    }

    #[test]
    fn a_codex_death_is_auto_resumed() {
        assert_eq!(after_run(&codex_run("s", false, false)), auto_resume("s"));
    }

    #[test]
    fn a_death_that_left_processes_running_is_not_auto_resumed() {
        let mut dead = codex_run("s", false, false);
        dead.leftovers.survivors.push(crate::keeper::Proc {
            pid: 1,
            cmdline: "python3 loop.py".into(),
            truncated: false,
        });
        assert_eq!(after_run(&dead), AfterRun::LeftRunning);
        let mut unknown = codex_run("s", false, false);
        unknown.leftovers.unknown = Some("keeper died".into());
        assert_eq!(after_run(&unknown), AfterRun::LeftRunning);
        // Cleanly killed leftovers change nothing.
        let mut killed = codex_run("s", false, false);
        killed.leftovers.killed.push(crate::keeper::Proc {
            pid: 1,
            cmdline: "sleep 600".into(),
            truncated: false,
        });
        assert_eq!(after_run(&killed), auto_resume("s"));
    }

    #[test]
    fn an_interrupted_run_is_not_auto_resumed() {
        assert_eq!(
            after_run(&codex_run("s", false, true)),
            AfterRun::Interrupted
        );
    }

    #[test]
    fn an_answered_run_is_reported() {
        assert_eq!(after_run(&codex_run("s", true, false)), AfterRun::Report);
    }

    #[test]
    fn an_interrupted_auto_resume_is_the_run_reported() {
        // Reporting the first run's death instead would hide the resume
        // command, and its row must come first so the resume is the latest.
        let outcome = after_auto_resume(
            codex_run("first", false, false),
            codex_run("second", false, true),
        );
        let reported = outcome
            .result()
            .output
            .as_ref()
            .ok()
            .map(|t| t.text.clone())
            .unwrap_or_default();
        assert!(
            reported.starts_with("(the initial run, auto-resumed by this one, ")
                && reported.ends_with("text of second"),
            "got {reported:?}"
        );
        assert!(
            outcome.invocations[0]
                .output
                .as_ref()
                .is_ok_and(|t| t.text == "text of first")
        );
    }

    #[test]
    fn a_failed_auto_resume_keeps_the_death_as_the_result() {
        let outcome = after_auto_resume(
            codex_run("first", false, false),
            codex_run("second", false, false),
        );
        // The death is reported, and says a resume was tried: the caller
        // reads only this, and two failed attempts are two waits.
        let reported = outcome
            .result()
            .output
            .as_ref()
            .ok()
            .map(|t| t.text.clone())
            .unwrap_or_default();
        assert_eq!(
            reported,
            "(its one auto-resume ended without a final answer)\n\ntext of first"
        );
    }

    /// The death is what is reported, for its digest, but the deadline is why
    /// nothing came of it.
    #[test]
    fn an_auto_resume_the_deadline_kept_from_starting_is_the_deadlines() {
        for (cause, expected) in [
            (StopCause::Deadline { secs: 9 }, CommandExit::DeadlinePassed),
            (StopCause::Signal, CommandExit::Failed),
        ] {
            let mut second = codex_run("s", false, false);
            second.output = Err(Stopped::new(cause, "not launched".into()).into());
            let outcome = after_auto_resume(codex_run("s", false, false), second);
            assert_eq!(outcome.selected, 0);
            assert_eq!(outcome.exit(), expected);
        }
        let died = after_auto_resume(codex_run("s", false, false), codex_run("s", false, false));
        assert_eq!(died.exit(), CommandExit::Failed);
    }

    fn refused(
        kind: harness::BlockKind,
        killed: Option<harness::Termination>,
    ) -> harness::HarnessResult {
        let mut run = codex_run("s", false, false);
        run.blocked = Some(harness::Blocked {
            auth_reason: None,
            kind,
            text: "refused".into(),
            reset: None,
        });
        if let Ok(turn) = run.output.as_mut() {
            turn.outcome = harness::Outcome::no_answer().ended(false, false, killed);
        }
        run
    }

    fn stalled() -> harness::Termination {
        harness::Termination::Watchdog(harness::WatchdogTermination::Stalled { quiet_secs: 9 })
    }

    /// A codex refusal recorded only on its rollout states no reason, so
    /// only the verdict itself keeps it from being resumed into the same
    /// refusal; and the stall watchdog reaping it afterwards leaves it the
    /// refusal's status.
    #[test]
    fn a_refused_run_is_not_resumed_and_exits_with_its_refusal() {
        for killed in [None, Some(stalled())] {
            let quota = refused(harness::BlockKind::Quota, killed.clone());
            assert_eq!(after_run(&quota), AfterRun::Blocked);
            assert_eq!(TaskOutcome::single(quota).exit(), CommandExit::QuotaRefused);
            let auth = refused(harness::BlockKind::Auth, killed);
            assert_eq!(TaskOutcome::single(auth).exit(), CommandExit::AuthRefused);
        }
        // Refused before any turn: an `Err` with the verdict beside it.
        let mut early = refused(harness::BlockKind::Auth, None);
        early.output = Err(anyhow::anyhow!("codex did not start a turn"));
        assert_eq!(TaskOutcome::single(early).exit(), CommandExit::AuthRefused);
    }

    /// A resume the provider refused is the run reported, turn or not, with
    /// its text as the harness gave it, and exits with its refusal.
    #[test]
    fn a_refused_auto_resume_wins_the_launch() {
        let mut as_err = refused(harness::BlockKind::Auth, None);
        as_err.output = Err(anyhow::anyhow!("codex did not start a turn"));
        for second in [refused(harness::BlockKind::Quota, None), as_err] {
            let kind = second.blocked.as_ref().map(|b| b.kind);
            let outcome = after_auto_resume(codex_run("s", false, false), second);
            assert_eq!(outcome.selected, 1);
            if let Ok(turn) = &outcome.result().output {
                assert_eq!(turn.text, "text of s", "no note added");
            }
            let expected = match kind {
                Some(harness::BlockKind::Quota) => CommandExit::QuotaRefused,
                _ => CommandExit::AuthRefused,
            };
            assert_eq!(outcome.exit(), expected);
        }
    }

    /// A claude token fallback's replacement is selected only on evidence it
    /// reached claude; a process that may have run is told from one that
    /// never could.
    #[test]
    fn a_replacement_is_judged_on_evidence_it_reached_claude() {
        use crate::launches::Entry;
        let turn = codex_run("s", false, false);
        assert_eq!(replacement_entry(&turn), Entry::Entered);
        let mut refused_early = refused(harness::BlockKind::Auth, None);
        refused_early.output = Err(anyhow::anyhow!("did not start"));
        assert_eq!(replacement_entry(&refused_early), Entry::Entered);

        let unspawned = || {
            let mut run = codex_run("s", false, false);
            run.digest = None;
            run
        };
        let mut never = unspawned();
        never.output = Err(anyhow::anyhow!("admission refused"));
        assert_eq!(replacement_entry(&never), Entry::NotStarted);
        let mut stopped = unspawned();
        stopped.auth_inputs = harness::credentials::AuthInputs::Supplied(Vec::new());
        stopped.output = Err(Stopped::new(StopCause::Signal, "not launched".into()).into());
        assert_eq!(
            replacement_entry(&stopped),
            Entry::NotStarted,
            "the stop refused the keeper's go"
        );
        let mut lost = unspawned();
        lost.auth_inputs = harness::credentials::AuthInputs::Supplied(Vec::new());
        lost.output = Err(anyhow::anyhow!("the keeper's acknowledgement was lost"));
        assert_eq!(replacement_entry(&lost), Entry::Uncertain);
        let mut spawned = codex_run("s", false, false);
        spawned.output = Err(Stopped::new(StopCause::Signal, "not started".into()).into());
        assert_eq!(
            replacement_entry(&spawned),
            Entry::Uncertain,
            "a process ran before the stop"
        );
    }

    /// A stop of `hrafnar`'s governs the status of a refused run: an
    /// interrupt keeps 1, the deadline 7, whatever the provider said.
    #[test]
    fn a_stop_beside_a_refusal_keeps_the_stops_status() {
        let mut interrupted = refused(harness::BlockKind::Quota, None);
        if let Ok(turn) = interrupted.output.as_mut() {
            turn.outcome = harness::Outcome::no_answer().ended(true, false, Some(stalled()));
        }
        assert_eq!(after_run(&interrupted), AfterRun::Interrupted);
        assert_eq!(TaskOutcome::single(interrupted).exit(), CommandExit::Failed);

        let deadline = StopCause::Deadline { secs: 5 };
        let ended = refused(
            harness::BlockKind::Quota,
            Some(harness::Termination::Stop(deadline)),
        );
        assert_eq!(
            TaskOutcome::single(ended).exit(),
            CommandExit::DeadlinePassed
        );
        let signalled = refused(
            harness::BlockKind::Quota,
            Some(harness::Termination::Stop(StopCause::Signal)),
        );
        assert_eq!(TaskOutcome::single(signalled).exit(), CommandExit::Failed);

        let mut stopped = refused(harness::BlockKind::Auth, None);
        stopped.output = Err(Stopped::new(deadline, "not launched".into()).into());
        assert_eq!(
            TaskOutcome::single(stopped).exit(),
            CommandExit::DeadlinePassed
        );
    }

    /// The deadline ending the recovery of a refusal is why there is no
    /// accepted result; a recovery given up for a reason of its own leaves
    /// the refusal's status.
    #[test]
    fn a_recovery_the_deadline_ended_outranks_the_refusal() {
        let deadline = StopCause::Deadline { secs: 5 };
        for (stopped, expected) in [
            (Some(deadline), CommandExit::DeadlinePassed),
            (Some(StopCause::Signal), CommandExit::AuthRefused),
            (None, CommandExit::AuthRefused),
        ] {
            let outcome =
                TaskOutcome::unrecovered(refused(harness::BlockKind::Auth, None), stopped);
            assert_eq!(outcome.exit(), expected);
        }
    }

    #[test]
    fn an_auto_resume_that_stopped_on_a_limit_is_the_run_reported() {
        let mut second = codex_run("second", false, false);
        if let Ok(turn) = second.output.as_mut() {
            turn.outcome = turn.outcome.clone().stop(harness::Stop::new(
                harness::StopKind::OutputLimit,
                "max_output_tokens",
            ));
        }
        let outcome = after_auto_resume(codex_run("first", false, false), second);
        let result = outcome.into_result();
        let turn = result.output.expect("text");
        assert!(turn.text.ends_with("text of second"), "{:?}", turn.text);
        assert!(turn.outcome.stopped.is_some());
    }

    #[test]
    fn a_rescuing_auto_resume_is_reported_and_labelled() {
        let outcome = after_auto_resume(
            codex_run("first", false, false),
            codex_run("second", true, false),
        );
        let text = outcome.into_result().output.expect("text").text;
        assert!(text.starts_with("(auto-resumed"), "got {text:?}");
        assert!(text.ends_with("text of second"));
    }
}
