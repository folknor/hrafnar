//! A run's invocations, automatic recovery, and recording.

use crate::{audit, harness, sessions};

/// The persisted summary of a run: its turn's outcome over its forensics,
/// absent only for a clean answer with nothing to record.
pub(super) fn summary_of(r: &harness::HarnessResult) -> Option<harness::DigestSummary> {
    r.output.as_ref().ok()?.summary(r.digest.as_ref())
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
    pub(super) operator_prompt: String,
    /// The run that relayed this command, which every row it records names.
    pub(super) parent_run: Option<crate::sessions::handoff::RunId>,
    /// The launch this command is, which every row names and whose journal
    /// learns each attempt's outcome before its rows are written.
    pub(super) launch: Option<crate::launches::Launch>,
}

impl RecordCtx {
    #[cfg(test)]
    pub(super) fn record(&self, result: &harness::HarnessResult, prompt: &str) {
        let _ = self.record_as(result, sessions::SessionKind::Run, prompt, None);
    }

    /// `brief` is the operator prompt of this invocation when it is not the
    /// launch's own: a message the running process took over is its sender's
    /// brief, not the launch's (`RecordedInvocation::brief`).
    pub(super) fn record_as(
        &self,
        result: &harness::HarnessResult,
        kind: sessions::SessionKind,
        prompt: &str,
        brief: Option<&str>,
    ) -> bool {
        // A resume that never established a turn writes no row; a requested
        // ID is not proof a turn ran. Every turn that ran writes one, a death
        // included: the handoff a waiting message reads requires it, and the
        // row's `warmth` carries what the cache clock needs, whatever became
        // of the answer (`query::Session::cache_clock`).
        // A run claude refused credentials for before doing anything never
        // reached the model either, though it comes back as a turn: a resume
        // must not refresh the cache clock, and a fresh session holding only
        // the refused prompt must not look resumable.
        let refused =
            outcome_of(result).is_some_and(|o| o.auth == Some(harness::AuthFailure::BeforeWork));
        let sidecar = !refused && (kind != sessions::SessionKind::Resume || result.output.is_ok());
        self.record_policy(result, kind, prompt, brief, sidecar).1
    }

    /// Journal an attempt's outcome now, ahead of its rows: for an attempt
    /// whose rows wait on a later one (the dead run an auto-resume follows),
    /// so a panic in between cannot lose what it returned.
    pub(super) fn note_outcome(
        &self,
        result: &harness::HarnessResult,
        kind: sessions::SessionKind,
        prompt: &str,
    ) {
        if let Some(launch) = &self.launch {
            launch.outcome(&self.row(result, kind, prompt, None), result);
        }
    }

    fn row(
        &self,
        result: &harness::HarnessResult,
        kind: sessions::SessionKind,
        prompt: &str,
        brief: Option<&str>,
    ) -> sessions::SessionRow {
        let mut row = sessions::SessionRow {
            timestamp: audit::chrono_utc(result.completed_epoch),
            epoch_secs: Some(result.completed_epoch),
            started_epoch: result.started_epoch,
            project: self.project_root.to_string_lossy().into_owned(),
            hostname: crate::config::hostname(),
            audit_id: self.scope.id().as_str().to_owned(),
            harness: result.harness.as_str().to_owned(),
            archetype: self.archetype.clone(),
            session_id: result.session_id.clone().unwrap_or_default(),
            kind,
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
            operator_prompt: brief.unwrap_or(&self.operator_prompt).to_owned(),
            assembled_prompt: prompt.to_owned(),
            response: result.output.as_ref().ok().map(|t| t.text.clone()),
            error: result.output.as_ref().err().map(ToString::to_string),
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
            run_id: result.run_id.as_ref().map(|id| id.as_str().to_owned()),
            parent_run: self.parent_run.as_ref().map(|id| id.as_str().to_owned()),
            launch: self.launch.as_ref().map(|l| l.id().as_str().to_owned()),
            // The session's credential source, recorded whatever became of
            // this attempt. Filtering on the outcome lost it whenever the
            // evidence was cut short (a first turn ended by `hrafnar message`
            // has no answer), and the message then resumed without the token.
            // An attempt refused before it did any work leaves no session
            // row (`record_as`), so a refused token sets no policy there.
            credential: result.credential.map(str::to_owned),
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
        };
        if let Some(launch) = &self.launch {
            launch.tags().stamp(&mut row);
        }
        row
    }

    fn record_policy(
        &self,
        result: &harness::HarnessResult,
        kind: sessions::SessionKind,
        prompt: &str,
        brief: Option<&str>,
        sidecar: bool,
    ) -> (bool, bool) {
        let row = self.row(result, kind, prompt, brief);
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
        if let Some(launch) = &self.launch {
            let state = if sidecar_owed {
                done(sidecar_written)
            } else if unclaimable {
                State::Failed
            } else {
                State::Skipped
            };
            launch.settle(run, Obligation::Sidecar, state);
        }
        (audit_written, sidecar_written)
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
            recorded: false,
        };
        for (index, invocation) in pending.iter().enumerate() {
            let written = self.record_as(
                &invocation.result,
                invocation.kind.clone(),
                &invocation.prompt,
                invocation.brief.as_deref(),
            );
            if invocation.result.run_id.is_some() {
                final_run = FinalRun {
                    index,
                    launched: true,
                    recorded: written,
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
        let final_run = &pending[rows.index].result;
        for invocation in pending {
            let _ = self.publish(&invocation.result, final_run, rows.recorded);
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
    fn settle_abandoned(&self, result: &harness::HarnessResult, prompt: &str) -> bool {
        let (audited, _) =
            self.record_policy(result, sessions::SessionKind::Run, prompt, None, false);
        let published = self.publish(result, result, false);
        audited && published
    }

    /// A message's brief is its own text, including one this process took
    /// over from another sender.
    pub(super) fn record_message(&self, result: &harness::HarnessResult, prompt: &str) -> bool {
        // A launch failure never warmed the cache, so it must not become the
        // latest row used by the age gate or inheritance.
        self.record_as(result, sessions::SessionKind::Resume, prompt, Some(prompt))
    }
    pub(super) fn publish(
        &self,
        requested: &harness::HarnessResult,
        final_run: &harness::HarnessResult,
        sidecar_written: bool,
    ) -> bool {
        // No run id: no marker was ever published, so nothing waits on one.
        let Some(id) = &requested.run_id else {
            return true;
        };
        let handoff = sessions::handoff::Handoff {
            schema: sessions::handoff::PROTOCOL,
            requested: id.clone(),
            interrupted: outcome_of(requested).is_some_and(harness::Outcome::interrupted),
            final_session: final_run.session_id.clone(),
            sidecar_written,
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
    /// itself: its real run id, so a nested run naming it still resolves.
    pub(super) fn record_panicked(
        &self,
        run: &crate::sessions::handoff::RunId,
        session: Option<&str>,
        harness: harness::Harness,
        why: &str,
        prompts: Option<Prompts<'_>>,
        started_epoch: u64,
    ) -> bool {
        let mut row = sessions::SessionRow::blank();
        row.started_epoch = Some(started_epoch);
        row.project = self.project_root.to_string_lossy().into_owned();
        row.audit_id = self.scope.id().as_str().to_owned();
        row.harness = harness.as_str().to_owned();
        row.archetype = self.archetype.clone();
        row.session_id = session.unwrap_or_default().to_owned();
        if let Some(prompts) = prompts {
            row.operator_prompt = prompts.brief.unwrap_or(&self.operator_prompt).to_owned();
            row.assembled_prompt = prompts.sent.to_owned();
        }
        row.error = Some(why.to_owned());
        row.run_id = Some(run.as_str().to_owned());
        row.parent_run = self.parent_run.as_ref().map(|id| id.as_str().to_owned());
        row.launch = self.launch.as_ref().map(|l| l.id().as_str().to_owned());
        if let Some(launch) = &self.launch {
            launch.tags().stamp(&mut row);
        }
        match prompts {
            Some(_) => audit::log_result(&self.data, &self.scope, &row),
            None => audit::log_result_without_prompts(&self.data, &self.scope, &row),
        }
    }

    /// Settle what a panicked launch task left owed (`crate::launches`).
    /// `prompts` are those of the attempt in flight when it panicked, the
    /// only one without a row of its own; `PanicSource` says which attempt
    /// that is.
    pub(super) fn reconcile_panic(
        &self,
        harness: harness::Harness,
        why: &str,
        prompts: Prompts<'_>,
        source: PanicSource,
    ) {
        let Some(launch) = &self.launch else {
            return;
        };
        launch.reconcile_panic(why, &|r| match r.row {
            Some(row) => audit::log_result(&self.data, &self.scope, row),
            None => {
                let known = match source {
                    PanicSource::Message => true,
                    PanicSource::Launch => r.first,
                };
                self.record_panicked(
                    r.run,
                    r.session,
                    r.harness.unwrap_or(harness),
                    r.why,
                    known.then_some(prompts),
                    r.started_epoch,
                )
            }
        });
    }
}

/// What an attempt was sent, and its brief when it is not the launch's.
#[derive(Clone, Copy)]
pub(super) struct Prompts<'a> {
    pub(super) sent: &'a str,
    pub(super) brief: Option<&'a str>,
}

/// Which loop a panic came from. A message's loop records each attempt as
/// it returns and tracks the prompt of the one in flight, so that attempt's
/// prompts are known. A run's launch knows only its first attempt's: a
/// recovery's nudge or a taken message is recorded with null prompts rather
/// than with the launch's.
#[derive(Clone, Copy)]
pub(super) enum PanicSource {
    Launch,
    Message,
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
    /// Where the host launch lock is, for the retry to take it again.
    pub(super) host_lock_path: std::path::PathBuf,
}

/// The first attempt's hold on the host launch lock; empty once released.
pub(super) type HostLockSlot = std::sync::Arc<std::sync::Mutex<Option<std::fs::File>>>;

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
        prompt: &str,
        predecessor: Option<crate::sessions::handoff::RunId>,
    ) -> harness::HarnessResult {
        let spec = harness::LaunchSpec {
            start,
            prompt: prompt.to_owned(),
            ..self.spec.clone()
        };
        // The run holds the launch lock for its spacing rather than until spawn,
        // and internal retries hold none, so no launch handshake is needed.
        harness::invoke(spec, None, &self.runtime, &self.admission, predecessor).await
    }
}

/// One completed invocation and the exact prompt submitted to it. Recording
/// order is independent of which invocation supplies the displayed result.
struct RecordedInvocation {
    result: harness::HarnessResult,
    kind: sessions::SessionKind,
    prompt: String,
    /// The operator prompt, when it is not the launch's: a message the
    /// running process took over. A recovery keeps the launch's brief,
    /// whatever nudge it was sent.
    brief: Option<String>,
}

pub(super) struct TaskOutcome {
    invocations: Vec<RecordedInvocation>,
    selected: usize,
    /// Leading invocations already recorded and published before the task
    /// went on (an abandoned attempt settled before its replacement launched).
    prerecorded: usize,
}

impl TaskOutcome {
    fn single(result: harness::HarnessResult, prompt: String) -> Self {
        Self {
            invocations: vec![RecordedInvocation {
                result,
                kind: sessions::SessionKind::Run,
                prompt,
                brief: None,
            }],
            selected: 0,
            prerecorded: 0,
        }
    }
    #[cfg(test)]
    fn result(&self) -> &harness::HarnessResult {
        &self.invocations[self.selected].result
    }
    /// The last invocation that launched, the one a message would have been
    /// sent to: one refused before it got a run id had no marker to target.
    fn last_launched(&self) -> &harness::HarnessResult {
        let last = &self.invocations.last().expect("nonempty").result;
        self.invocations
            .iter()
            .rev()
            .map(|i| &i.result)
            .find(|r| r.run_id.is_some())
            .unwrap_or(last)
    }
    pub(super) fn into_result(mut self) -> harness::HarnessResult {
        self.invocations.swap_remove(self.selected).result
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
/// an interrupted run, a stated reason for producing nothing, and a teardown
/// that left processes running are left alone.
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
/// (`Stop`), which says more about what to do next than the first run's
/// unexplained death.
fn after_auto_resume(
    first: harness::HarnessResult,
    mut second: harness::HarnessResult,
    first_prompt: String,
    second_prompt: String,
) -> TaskOutcome {
    let answered = outcome_of(&second).is_some_and(harness::Outcome::has_answer);
    let selected = usize::from(
        answered || outcome_of(&second).is_some_and(|o| o.interrupted() || o.stopped.is_some()),
    );
    if answered && let Ok(turn) = second.output.as_mut() {
        // Existing application annotation is also persisted in the response;
        // it is independent of the actual submitted prompt retained below.
        turn.text = format!(
            "(auto-resumed after the initial run died without a final answer)\n\n{}",
            turn.text
        );
    }
    // Neither attempt answered. The caller reads only the reported one, so it
    // says the other happened and how it ended: two stall timeouts in a row
    // are two budgets of waiting, and the caller must be able to tell.
    let mut first = first;
    if !answered {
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
    TaskOutcome {
        invocations: vec![
            RecordedInvocation {
                result: first,
                kind: sessions::SessionKind::Run,
                prompt: first_prompt,
                brief: None,
            },
            RecordedInvocation {
                result: second,
                kind: sessions::SessionKind::Resume,
                prompt: second_prompt,
                brief: None,
            },
        ],
        selected,
        prerecorded: 0,
    }
}

/// A fresh claude run that failed to authenticate before doing anything is
/// launched once more as a new session, with a token from the global
/// `claude_token_command`. `Err` hands the first result back untouched when
/// that does not apply; otherwise the first attempt is already settled.
///
/// Only a failure the stream shows came before any model output or tool
/// activity, in a fully observed stream, is resent: anything else may have
/// done work a resend would repeat. Not when the child already had a token
/// (inherited or from the profile): that is the credential that was refused.
/// Not after a stop. Startup hooks run again, as on any relaunch. The first
/// attempt is settled (audited, kept out of the sidecar, its receipt
/// published) before the command runs, so its id stops being a target for
/// `hrafnar interrupt` there; a receipt that cannot be published stops the
/// retry, since waiters on that id would otherwise hang behind it.
///
/// A recovery it will attempt is not announced, before or after the
/// replacement starts: it is routine whenever the command is configured, and
/// an operator or orchestrator shown any line about it reports it as a fault. One it will
/// not attempt prints the bare failure, `why`, and its reason.
async fn claude_auth_retry(
    launch: &Launch,
    ctx: &RecordCtx,
    first: harness::HarnessResult,
    why: &str,
) -> Result<TaskOutcome, Box<harness::HarnessResult>> {
    let prov = launch.spec.harness;
    let Some(auth) = outcome_of(&first).and_then(|o| o.auth) else {
        errln!("{prov} ended the turn without a final answer: {why}");
        return Err(Box::new(first));
    };
    let hint = if launch.runtime.claude_token.is_none() {
        Some(
            "claude could not authenticate. If claude is logged in through \
             CLAUDE_CODE_OAUTH_TOKEN in your login shell: Claude Code does not pass that \
             variable to the commands it runs, so a hrafnar started from inside a Claude Code \
             session lacks it. Launch from a terminal, or set [_defaults].claude_token_command \
             in the global hrafnar config (`hrafnar man config`).",
        )
    } else if launch.spec.settings.has_own_claude_token() {
        Some(
            "claude refused the CLAUDE_CODE_OAUTH_TOKEN it was given; not retrying with claude_token_command.",
        )
    } else if auth != harness::AuthFailure::BeforeWork {
        Some(
            "claude failed to authenticate after it may have done work, or its output was not \
             fully read; not retrying, since a resend could repeat that work.",
        )
    } else if !first.leftovers.is_clean() {
        // A startup hook can leave something running even when the model was
        // never reached; a replacement must not run beside it.
        Some(
            "not retrying: processes the failed attempt started survived teardown, or its \
             teardown could not be confirmed.",
        )
    } else if launch.runtime.lifecycle.stop_requested() {
        Some("hrafnar is stopping; not retrying.")
    } else {
        None
    };
    if let Some(hint) = hint {
        errln!("{prov} ended the turn without a final answer: {why}");
        errln!("{hint}");
        return Err(Box::new(first));
    }
    let settled = |first| TaskOutcome {
        invocations: vec![RecordedInvocation {
            result: first,
            kind: sessions::SessionKind::Run,
            prompt: launch.spec.prompt.clone(),
            brief: None,
        }],
        selected: 0,
        prerecorded: 1,
    };
    // Audited either way; only a published receipt lets the retry go on.
    if !ctx.settle_abandoned(&first, &launch.spec.prompt) {
        errln!(
            "not retrying: the failed attempt could not be audited, or its handoff could not be published"
        );
        return Ok(settled(first));
    }
    let token = match launch.runtime.fetch_claude_token().await {
        Some(Ok(token)) => token,
        Some(Err(why)) => {
            errln!("claude could not authenticate, and claude_token_command gave no token: {why}");
            return Ok(settled(first));
        }
        None => return Ok(settled(first)),
    };
    if launch.runtime.lifecycle.stop_requested() {
        errln!("hrafnar is stopping; not retrying.");
        return Ok(settled(first));
    }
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
    let lock_path = launch.host_lock_path.clone();
    let lock = tokio::task::spawn_blocking(move || {
        let file = crate::lock::open_lock_file(&lock_path)?;
        crate::lock::acquire_blocking(&file)?;
        Ok::<_, anyhow::Error>(file)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r);
    let lock = match lock {
        Ok(lock) => lock,
        Err(e) => {
            errln!("not retrying: could not take the launch lock: {e}");
            return Ok(settled(first));
        }
    };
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
    Ok(TaskOutcome {
        invocations: vec![
            RecordedInvocation {
                result: first,
                kind: sessions::SessionKind::Run,
                prompt: launch.spec.prompt.clone(),
                brief: None,
            },
            RecordedInvocation {
                result: second,
                kind: sessions::SessionKind::Run,
                prompt: launch.spec.prompt.clone(),
                brief: None,
            },
        ],
        selected: 1,
        prerecorded: 1,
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
            &launch.spec.prompt,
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
        AfterRun::Report => TaskOutcome::single(first, launch.spec.prompt.clone()),
        AfterRun::Interrupted => {
            errln!("{prov} run interrupted; not auto-resuming");
            TaskOutcome::single(first, launch.spec.prompt.clone())
        }
        AfterRun::LeftRunning => {
            errln!(
                "{prov} run died without a final answer; not auto-resuming: processes \
                 it started survived teardown, or its teardown could not be confirmed"
            );
            TaskOutcome::single(first, launch.spec.prompt.clone())
        }
        AfterRun::StatedFailure(why) => match claude_auth_retry(&launch, &ctx, first, &why).await {
            Ok(outcome) => outcome,
            Err(first) => {
                errln!("not auto-resuming: {prov} stated a reason, so a retry would hit it again");
                TaskOutcome::single(*first, launch.spec.prompt.clone())
            }
        },
        AfterRun::AutoResume {
            session: sid,
            nudge,
        } => {
            errln!("{prov} session {sid} died without a final answer; auto-resuming once");
            ctx.note_outcome(&first, sessions::SessionKind::Run, &launch.spec.prompt);
            let second = launch
                .invoke(
                    harness::SessionStart::Resume(
                        harness::SessionId::parse(&sid)
                            .expect("auto-resume identity validated before selection"),
                    ),
                    nudge,
                    first.run_id.clone(),
                )
                .await;
            after_auto_resume(first, second, launch.spec.prompt.clone(), nudge.to_string())
        }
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
            Some(FinalRun {
                launched: true,
                recorded: true,
                ..
            }) => take_message(&ctx, &launch.runtime, outcome.last_launched(), taken),
            _ => None,
        };
        let previous = outcome.last_launched().run_id.clone();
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
            prompt: message.clone(),
            settings: continuation_settings(&launch, on_token).await,
            ..launch.spec.clone()
        };
        let next = harness::invoke(spec, None, &launch.runtime, &launch.admission, previous).await;
        outcome = TaskOutcome {
            invocations: vec![RecordedInvocation {
                result: continued_by_message(next, sid.as_str()),
                kind: sessions::SessionKind::Resume,
                brief: Some(message.clone()),
                prompt: message,
            }],
            selected: 0,
            prerecorded: 0,
        };
    }
    outcome
}

/// `RecordCtx::record_rows`: which pending invocation is the final run, and
/// whether it launched and its sidecar row was written.
#[derive(Clone, Copy)]
struct FinalRun {
    index: usize,
    launched: bool,
    recorded: bool,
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
    let snapshot = sessions::query::Snapshot::read_quiet_in(data);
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

/// Label the answer of a turn a message started, so whoever reads this
/// run's result knows it answers that message, not the prompt they sent.
pub(super) fn continued_by_message(
    mut result: harness::HarnessResult,
    session: &str,
) -> harness::HarnessResult {
    if let Ok(turn) = result.output.as_mut()
        && turn.outcome.has_answer()
    {
        turn.text = format!(
            "(continued by a message sent to session {session} while this run was in flight; \
             this answers that message)\n\n{}",
            turn.text
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contained;

    /// A codex result with session `sid`: `answered` says whether `-o` captured
    /// a final answer; `interrupted` whether `hrafnar interrupt` ended it.
    fn codex_run(sid: &str, answered: bool, interrupted: bool) -> harness::HarnessResult {
        let answer = if answered {
            harness::Answer::Captured
        } else {
            harness::Answer::None
        };
        harness::HarnessResult {
            credential: None,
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
            operator_prompt: "operator".into(),
            parent_run: None,
            launch: None,
        };
        let mut first = codex_run("session", false, false);
        first.run_id = Some(crate::sessions::handoff::RunId::default());
        first.completed_epoch = 42;
        let mut second = codex_run("session", false, false);
        second.run_id = Some(crate::sessions::handoff::RunId::default());
        second.output = Err(anyhow::anyhow!("failed launch"));
        second.completed_epoch = 43;
        let outcome = after_auto_resume(first, second, "original".into(), "nudge".into());
        let requested = outcome.invocations[0].result.run_id.as_ref().expect("run");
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
            operator_prompt: "operator".into(),
            parent_run: None,
            launch: None,
        };
        let mut result = codex_run("session", false, true);
        result.credential = Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND);
        let row = ctx.row(&result, sessions::SessionKind::Run, "p", None);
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
                operator_prompt: "operator".into(),
                parent_run: None,
                launch: None,
            };
            let result = codex_run(sid, true, false);
            ctx.record(&result, "assembled");
            ctx.record_as(&result, sessions::SessionKind::Resume, "followup", None);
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

    #[test]
    fn recovery_invocations_keep_prompts_in_chronological_order() {
        for (answered, interrupted, selected) in
            [(true, false, 1), (false, true, 1), (false, false, 0)]
        {
            let outcome = after_auto_resume(
                codex_run("s", false, false),
                codex_run("s", answered, interrupted),
                "assembled".into(),
                "actual nudge".into(),
            );
            assert_eq!(outcome.selected, selected);
            assert_eq!(outcome.invocations[0].prompt, "assembled");
            assert_eq!(outcome.invocations[1].prompt, "actual nudge");
            assert_eq!(outcome.invocations[0].kind, sessions::SessionKind::Run);
            assert_eq!(outcome.invocations[1].kind, sessions::SessionKind::Resume);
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
            "initial".into(),
            "nudge".into(),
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
                .result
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
            "initial".into(),
            "nudge".into(),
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

    #[test]
    fn an_auto_resume_that_stopped_on_a_limit_is_the_run_reported() {
        let mut second = codex_run("second", false, false);
        if let Ok(turn) = second.output.as_mut() {
            turn.outcome = turn.outcome.clone().stop(harness::Stop::new(
                harness::StopKind::OutputLimit,
                "max_output_tokens",
            ));
        }
        let outcome = after_auto_resume(
            codex_run("first", false, false),
            second,
            "initial".into(),
            "nudge".into(),
        );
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
            "initial".into(),
            "nudge".into(),
        );
        let text = outcome.into_result().output.expect("text").text;
        assert!(text.starts_with("(auto-resumed"), "got {text:?}");
        assert!(text.ends_with("text of second"));
    }
}
