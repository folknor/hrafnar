//! `hrafnar interrupt <ID>`: stop a run of an interruptible harness
//! (`Harness::interruptible`) mid-turn and hand back its session.
//!
//! # Why a verb
//!
//! A `codex exec` turn cannot be spoken to while it runs: it reads stdin once,
//! listens on nothing, and its session is locked against every other writer
//! (see `reference/codex.md`). The only way to redirect a long run is to end
//! the turn and resume the session with a new message. Doing that by hand meant
//! finding codex's pid, and then losing the race with our own auto-resume,
//! which reads an interrupted turn as a mid-turn death and resumes straight past
//! it. This verb does the whole thing and ends by printing the resume command.
//! A `claude --print` turn is no more reachable, and ends the same way on
//! `SIGINT` (see `reference/claude.md`), so it takes the same path.
//!
//! # How
//!
//! 1. The run's in-flight marker names its keeper's pid (see `keeper`), the
//!    owning `hrafnar`'s child and leader of its own process group, offered
//!    only once the harness has produced output, so the harness is never too
//!    young to handle the signal (for codex, a node wrapper that would die on
//!    it).
//! 2. An interrupt request is written beside the marker *before* the signal, so
//!    the owning `hrafnar` can tell this apart from a death once codex exits.
//! 3. `SIGINT` goes to the keeper, which forwards one SIGINT to the harness
//!    alone, through a pidfd: on a codex npm install the node wrapper, which
//!    forwards it to the native binary once. Signalling the whole group would
//!    hand the native binary a second copy. codex answers `SIGINT` with a
//!    `turn/interrupt`, so the turn ends cleanly and the session lock is freed;
//!    claude ends the turn, kills its running command and prints its result.
//! 4. We wait for the owner to consume the request (the harness has been reaped),
//!    then for its exact run handoff, published after recovery and recording.
//!    Printing the resume command any earlier would hand the operator a command
//!    that fails.

use anyhow::{Result, bail};
use std::path::Path;

use crate::sessions::{handoff, query};

pub async fn run(session_id: &str) -> Result<()> {
    let outcome = interrupt(session_id, None).await?;
    if !outcome.recorded && outcome.audit_only_refusal().is_none() {
        let why = continuation(session_id, outcome.launch.as_deref())
            .await
            .map_or_else(String::new, |why| format!("\n  {why}"));
        bail!("{}{why}", unrecorded_message(session_id));
    }
    outln!("session: {session_id}");
    outln!("project: {}", outcome.project);
    if let Some(delivery) = outcome.delivery {
        if outcome.interrupted {
            outln!("the turn was interrupted");
        } else {
            outln!("the run ended before the interrupt took effect");
        }
        outln!("refused: {}", delivery.reason());
    } else if outcome.interrupted {
        if let Some(kept) = outcome.kept_answer() {
            outln!("{kept}");
        }
        match continuation(session_id, outcome.launch.as_deref()).await {
            None => outln!(
                "{}",
                crate::harness::resume_hint(outcome.harness, session_id)
            ),
            Some(why) => outln!("{}", crate::harness::kept_claims_hint(session_id, &why)),
        }
    } else {
        // The run finished before the signal took effect; its answer is in the
        // owner's output.
        outln!(
            "the run ended before the interrupt took effect; see its output, or \
             `hrafnar sessions {session_id}`"
        );
    }
    Ok(())
}

/// Whether the session can be continued once the interrupted run's launch
/// has decided its claim (`crate::claims`): `None` when it can, otherwise
/// why not. Waits, bounded, while that launch still holds it; a claim of any
/// other launch is a later turn and not this run's verdict.
async fn continuation(session_id: &str, launch: Option<&str>) -> Option<String> {
    let sid = crate::harness::SessionId::parse(session_id).ok()?;
    let data = crate::data::DataDir::process();
    let deadline = std::time::Instant::now() + crate::timings::CLAIM_WAIT;
    loop {
        let held = match launch {
            // Only that launch's own claim is this run's verdict.
            Some(launch) => match crate::claims::own(data, &sid, launch) {
                crate::claims::Own::Released => return None,
                crate::claims::Own::Refused(why) => return Some(why),
                crate::claims::Own::Held => launch.to_owned(),
            },
            // A marker from a build that did not name its launch.
            None => match crate::claims::observe(data, &sid, None) {
                crate::claims::Seen::Free | crate::claims::Seen::Held { .. } => return None,
                crate::claims::Seen::Refused(why) => return Some(why),
            },
        };
        if std::time::Instant::now() >= deadline {
            return Some(format!(
                "launch {held} is still finishing with it; see `hrafnar sessions {session_id}`"
            ));
        }
        tokio::time::sleep(crate::timings::INTERRUPT_POLL).await;
    }
}

/// Why a run's handoff authorizes nothing: it recorded no row for the
/// session. Shared with `hrafnar message`.
pub fn unrecorded_message(session_id: &str) -> String {
    format!(
        "session {session_id}: the run finished without a recorded handoff for this session; \
         inspect its owner's output"
    )
}

/// Why a command refuses to steer a run it is itself running inside of.
pub fn cycle_message(session_id: &str) -> String {
    format!(
        "session {session_id}: its turn is the one running this command (or runs it further \
         up), so it cannot be interrupted or waited for from here: it cannot end until this \
         command has. Nothing was sent."
    )
}

/// What became of the captured invocation, after its durable handoff.
#[derive(Debug)]
pub struct Outcome {
    pub interrupted: bool,
    /// The interrupted turn's answer was finished and kept
    /// (`handoff::Handoff::answered`).
    pub answered: bool,
    run: String,
    pub project: String,
    pub harness: crate::harness::Harness,
    /// The launch the run belonged to, whose claim decides what follows.
    pub launch: Option<String>,
    /// The run recorded a row for this session, so its turn can be
    /// continued at all.
    pub recorded: bool,
    audit_only: bool,
    pub delivery: Option<handoff::Delivery>,
}

impl Outcome {
    /// Where the answer of an interrupted turn that had finished one is.
    /// Shared with `hrafnar message`. Only for a run whose row was written,
    /// which is where it points.
    pub fn kept_answer(&self) -> Option<String> {
        (self.answered && self.recorded).then(|| {
            format!(
                "the turn had finished its answer, which is kept (`hrafnar sessions --run {}`); \
                 the interrupt cut short a Stop hook, which could have asked for more work",
                self.run
            )
        })
    }

    pub fn audit_only_refusal(&self) -> Option<&'static str> {
        self.delivery
            .filter(|_| self.audit_only)
            .map(handoff::Delivery::reason)
    }
}

/// Target one observed invocation, never a row position or a replacement run.
pub async fn interrupt(session_id: &str, data_root: Option<&Path>) -> Result<Outcome> {
    let observation = query::Observation::capture(data_root);
    let marker = match observation.state(session_id) {
        query::State::InFlight(m) => m,
        query::State::HandoffPending(m) => m,
        query::State::CleanupPending(m) => bail!("{}", cleanup_pending_message(session_id, m)),
        query::State::Ambiguous => bail!("{}", observation.ambiguous_reason(session_id)),
        query::State::Queued => bail!(
            "a message to session {session_id} is waiting to launch, so there is no turn to interrupt yet\n  retry once it has launched, or send your own `hrafnar message`, which waits for it and then interrupts it"
        ),
        query::State::Inactive => bail!(
            "no run of session {session_id} is in flight on this host\n  `hrafnar ps` lists the ones that are"
        ),
    };
    interrupt_observed(session_id, marker, data_root, false).await
}

#[derive(Debug)]
pub(crate) struct Finishing;

impl std::fmt::Display for Finishing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the launch is finishing and takes no more messages")
    }
}

impl std::error::Error for Finishing {}

/// Message has already selected and project-validated this exact observation.
/// Reacquiring a different target here could interrupt an unvalidated project.
pub(crate) async fn interrupt_observed(
    session_id: &str,
    marker: &crate::inflight::Live,
    data_root: Option<&Path>,
    for_message: bool,
) -> Result<Outcome> {
    let data = crate::data::DataDir::from_override(data_root);
    let pending = marker.phase == crate::inflight::Phase::HandoffPending;
    // Before any signal or wait, for `message` and `interrupt` alike.
    if crate::broker::relay_context().cycle(
        &marker.run_id,
        marker.predecessor.as_ref().map(handoff::RunId::as_str),
        marker.launch.as_deref(),
    ) {
        bail!("{}", cycle_message(session_id));
    }
    if marker.cleanup_pending() {
        bail!("{}", cleanup_pending_message(session_id, marker));
    }
    let harness = match marker.harness.parse::<crate::harness::Harness>() {
        Ok(p) if pending || p.interruptible() => p,
        _ => bail!(
            "session {session_id} is a {} run; only {} runs can be interrupted",
            marker.harness,
            crate::harness::Harness::interruptible_names()
        ),
    };
    // Older markers have run_id too; only the explicit protocol promises a
    // completion receipt. Refuse before changing a turn we cannot hand back.
    anyhow::ensure!(
        marker.protocol == handoff::PROTOCOL,
        "session {session_id}: this run was launched by an older hrafnar without result handoff support; wait for it to finish"
    );
    let run_id: handoff::RunId = marker.run_id.clone().try_into()?;
    if pending {
        return wait_handoff(session_id, marker, harness, &data, &run_id).await;
    }
    // One invocation can run several harness processes, each under its own
    // keeper (agy continues a session past a permission denial in a new
    // process), and the marker offers each keeper only from that process's
    // readiness to its reaping. So while the same invocation is in flight, a
    // keeper not offered yet, or one confirmed gone, means wait for the next
    // one rather than give up on the interrupt. The readiness deadline is
    // counted afresh for each keeper, and waived while the keeper the marker
    // names is gone: that is the gap between processes, not a harness slow
    // to speak, and it lasts as long as the invocation's settlement does.
    let target = Target {
        session_id,
        marker,
        harness,
        data: &data,
        data_root,
        run_id: &run_id,
    };
    if for_message && crate::finish::finished(&data, &run_id) {
        return Err(Finishing.into());
    }
    let ready = target.next_signalable(None).await;
    if for_message && crate::finish::finished(&data, &run_id) {
        return Err(Finishing.into());
    }
    let Some((pinned, keeper)) = ready? else {
        return wait_handoff(session_id, marker, harness, &data, &run_id).await;
    };
    let decision = for_message
        .then(|| crate::finish::Decision::lock(&data, &run_id))
        .transpose()?;
    if let Some(decision) = &decision
        && !decision.commit_signal()?
    {
        return Err(Finishing.into());
    }
    // Exact request paths make even a late request harmless to later runs.
    marker.request(&data)?;
    if let Err(e) = pinned.signal(libc::SIGINT) {
        errln!("keeper signal failed ({e}); waiting for this run's handoff");
    } else {
        errln!(
            "interrupt sent to {harness} through its keeper (pid {}); waiting for the run to wind down",
            keeper.pid()
        );
    }
    drop(decision);
    // The request stands until the invocation consumes it, at its process's
    // settlement or before it starts another. If the signalled process ended
    // without it, a further process of the same invocation (agy's next
    // continuation) is signalled too once it is ready, so the request does
    // not sit unread under a running turn while this waits. A next process
    // that never becomes ready is held to the readiness deadline.
    let mut signalled = keeper;
    loop {
        if handoff::read(&data, &run_id)?.is_some() || !target.request_pending() {
            return wait_handoff(session_id, marker, harness, &data, &run_id).await;
        }
        match target.next_signalable(Some(signalled)).await? {
            None => return wait_handoff(session_id, marker, harness, &data, &run_id).await,
            Some((pinned, keeper)) => {
                if target.request_pending() && pinned.signal(libc::SIGINT).is_ok() {
                    errln!(
                        "interrupt sent to {harness}'s next process through its keeper (pid {})",
                        keeper.pid()
                    );
                }
                signalled = keeper;
            }
        }
    }
}

/// The one invocation an interrupter acts on.
struct Target<'a> {
    session_id: &'a str,
    marker: &'a crate::inflight::Live,
    harness: crate::harness::Harness,
    data: &'a crate::data::DataDir,
    data_root: Option<&'a Path>,
    run_id: &'a handoff::RunId,
}

impl Target<'_> {
    /// Whether this invocation's interrupt request is still unconsumed.
    fn request_pending(&self) -> bool {
        self.marker
            .request_path(self.data)
            .is_some_and(|p| p.exists())
    }

    /// Wait for a keeper of this invocation, other than `not`, offered for
    /// signalling, and pin it. `None`: the invocation is past signalling (its
    /// handoff is out, it was superseded, its owner is gone, or its keeper
    /// cannot be pinned while alive), so the caller waits for the handoff.
    async fn next_signalable(
        &self,
        not: Option<crate::process::ProcessIdentity>,
    ) -> Result<
        Option<(
            crate::process::PinnedProcess,
            crate::process::ProcessIdentity,
        )>,
    > {
        let owner = self.marker.owner;
        let session_id = self.session_id;
        let harness = self.harness;
        let mut current: crate::inflight::Live = self.marker.clone();
        let mut first = not.is_none();
        let mut waiting_on = current.keeper;
        let mut deadline = std::time::Instant::now() + crate::timings::INTERRUPT_PID_WAIT;
        loop {
            let offered = current.signal_ready && current.keeper != not;
            if !(first && offered) {
                if handoff::read(self.data, self.run_id)?.is_some() || owner.is_gone() {
                    return Ok(None);
                }
                let keeper_gone = current
                    .keeper
                    .is_some_and(crate::process::ProcessIdentity::is_gone);
                anyhow::ensure!(
                    keeper_gone
                        || (not.is_some() && current.keeper == not)
                        || std::time::Instant::now() < deadline,
                    "session {session_id} cannot be interrupted: {harness} has produced no output in {}s (hrafnar pid {})",
                    crate::timings::INTERRUPT_PID_WAIT.as_secs(),
                    owner.pid()
                );
                if !first || !current.signal_ready {
                    tokio::time::sleep(crate::timings::INTERRUPT_PID_POLL).await;
                }
            }
            first = false;
            // Reclassify immediately before signalling, even if the first
            // snapshot was already ready. A newer recovery may supersede the
            // captured target, but that never redirects an existing
            // interrupter to a different invocation.
            let observed = query::Observation::capture(self.data_root);
            current = match observed.state(session_id) {
                query::State::Ambiguous => bail!("{}", observed.ambiguous_reason(session_id)),
                query::State::CleanupPending(m) => {
                    bail!("{}", cleanup_pending_message(session_id, m))
                }
                query::State::InFlight(m) if m.run_id == self.marker.run_id && m.owner == owner => {
                    m.clone()
                }
                _ => return Ok(None),
            };
            if current.keeper != waiting_on {
                waiting_on = current.keeper;
                deadline = std::time::Instant::now() + crate::timings::INTERRUPT_PID_WAIT;
            }
            if !current.signal_ready || current.keeper == not {
                continue;
            }
            let keeper = current
                .keeper
                .ok_or_else(|| anyhow::anyhow!("session {session_id}: keeper is not recorded"))?;
            match keeper.pin() {
                Ok(p) if p.is_keeper_of(owner) => return Ok(Some((p, keeper))),
                // Reaped since it was offered: its process is over, and the
                // marker offers the next one or the handoff follows.
                _ if keeper.is_gone() => continue,
                // Alive but not pinnable: nothing safe to signal.
                _ => return Ok(None),
            }
        }
    }
}
fn handoff_outcome(
    session_id: &str,
    marker: &crate::inflight::Live,
    harness: crate::harness::Harness,
    done: &handoff::Handoff,
) -> Outcome {
    let same_session = done.final_session.as_deref() == Some(session_id);
    Outcome {
        interrupted: done.interrupted,
        answered: done.interrupted && done.answered,
        run: done.requested.as_str().to_owned(),
        project: marker.project.clone(),
        harness,
        launch: marker.launch.clone(),
        recorded: same_session && done.sidecar_written,
        audit_only: same_session && done.audit_only && !done.sidecar_written,
        delivery: done.delivery,
    }
}
async fn wait_handoff(
    session_id: &str,
    marker: &crate::inflight::Live,
    harness: crate::harness::Harness,
    data: &crate::data::DataDir,
    run_id: &handoff::RunId,
) -> Result<Outcome> {
    loop {
        if let Some(done) = handoff::read(data, run_id)? {
            return Ok(handoff_outcome(session_id, marker, harness, &done));
        }
        if marker.owner.is_gone() {
            // Publication may race the liveness observation. A final read is
            // mandatory before declaring the handoff incomplete.
            if let Some(done) = handoff::read(data, run_id)? {
                return Ok(handoff_outcome(session_id, marker, harness, &done));
            }
            bail!(
                "the owning hrafnar (pid {}) exited without recording a handoff for session {session_id}",
                marker.owner.pid()
            );
        }
        tokio::time::sleep(crate::timings::INTERRUPT_POLL).await;
    }
}

/// Why nothing may launch on, or interrupt, a session whose owning `hrafnar` is
/// gone while its keeper still tears the run down. Shared with `hrafnar
/// message`.
// This wording is CLI policy: the store reports liveness, while message
// imports the interrupt verb's explanation rather than teaching storage prose.
pub fn cleanup_pending_message(session_id: &str, marker: &crate::inflight::Live) -> String {
    format!(
        "session {session_id}: the hrafnar that ran it (pid {}) is gone and its processes are \
         still being torn down (keeper pid {}); retry shortly",
        marker.owner.pid(),
        marker
            .keeper
            .map_or_else(|| "?".to_string(), |k| k.pid().to_string())
    )
}

/// Whether a recorded run of `harness` (a marker's string) can be ended
/// mid-turn and resumed: `Harness::interruptible`, which the signal
/// supervisor's `Unrecorded` reads too. A name `hrafnar` does not drive is not.
pub(crate) fn interruptible(harness: &str) -> bool {
    harness
        .parse::<crate::harness::Harness>()
        .is_ok_and(crate::harness::Harness::interruptible)
}

#[cfg(test)]
mod handoff_tests {
    use super::*;
    #[tokio::test]
    async fn pending_handoff_waits_without_signalling_or_guessing_from_old_rows() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let id = handoff::RunId::default();
        let reserved = crate::inflight::reserve(&data, &id)
            .expect("reserve")
            .expect("storage");
        let sid = crate::harness::SessionId::parse("pending-session").expect("session");
        let mut guard = crate::inflight::mark_for(
            &sid,
            crate::harness::Harness::Grok,
            "/p",
            &data,
            &id,
            None,
            None,
            None,
        );
        reserved.register(&guard);
        guard.handoff();
        drop(guard);
        let marker = crate::inflight::live_marker(sid.as_str(), Some(&root))
            .expect("continuous pending marker");
        assert_eq!(marker.phase, crate::inflight::Phase::HandoffPending);
        let scope = crate::data::LogScope::new(
            crate::data::AuditId::from_record("a").expect("audit"),
            false,
        );
        let mut row: crate::sessions::SessionRow = serde_json::from_value(serde_json::json!({
            "timestamp": "old", "epoch_secs": 1, "project": "/p", "hostname": "h", "audit_id": "a",
            "provider": "grok", "archetype": "bare", "session_id": sid.as_str(),
            "operator_prompt": "old", "assembled_prompt": "old", "hrafnar_version": "0",
        }))
        .expect("row");
        assert!(crate::sessions::append(&data, &scope, &row));
        let waiter = interrupt(sid.as_str(), Some(&root));
        let recorder = async {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            assert!(handoff::read(&data, &id).expect("receipt").is_none());
            row.epoch_secs = Some(2);
            assert!(crate::sessions::append(&data, &scope, &row));
            handoff::publish(
                &data,
                &handoff::Handoff {
                    schema: handoff::PROTOCOL,
                    requested: id.clone(),
                    interrupted: false,
                    answered: false,
                    final_session: Some(sid.as_str().to_owned()),
                    sidecar_written: true,
                    final_run: None,
                    audit_only: false,
                    delivery: None,
                },
            )
            .expect("publish");
            reserved.complete();
        };
        let (outcome, ()) = tokio::join!(waiter, recorder);
        assert!(!outcome.expect("recorded handoff").interrupted);
        assert_eq!(crate::sessions::read_all_in(&data).len(), 2);
        assert!(crate::inflight::live_marker(sid.as_str(), Some(&root)).is_none());
        drop(reserved);
        let _ = std::fs::remove_dir_all(root);
    }
}
