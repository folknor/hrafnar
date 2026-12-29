//! `hrafnar message --launch ID`: a message addressed to a launch rather than
//! a session, delivered only to a run of that launch and never continued by
//! the sender.
//!
//! A session is not bound to one launch: once a launch's run ends, another
//! launch may continue its session, and a launch may move to another session
//! (a claude token retry starts a fresh one). So the launch is the
//! destination and a session is only how one observation reaches it. Every
//! step routes afresh from the launch's own records, and the answer that the
//! launch will never take the message comes only from launch-wide evidence:
//! its seal, its owner gone, or its closure. What one session shows (another launch holds
//! it, nothing holds it) only sends the sender back to routing.
//!
//! The three refusals:
//!
//! - `Never` (exit 4): the launch is sealed, its owner is gone, or it has
//!   published that it takes no new message (`launches::Closure`). Its
//!   run in flight refusing the message (a grok turn, a build without the mailbox, a turn
//!   that ended without taking it) also exits 4 or 5, as `--no-continue`
//!   does for a session: give up on this message.
//! - `NotYet` (exit 6): no run of the launch is observed now, the launch
//!   being open and its owner alive, or no receipt of it exists yet. A
//!   caller can mint a launch id before the `hrafnar` it names has written
//!   its receipt, and an id never admitted looks the same as one about to
//!   be, so an unknown id is not yet too; retrying is bounded by the
//!   caller's own deadline, never a promise that the launch will run.
//! - anything this cannot establish (an unreadable launch record, an owner
//!   whose liveness cannot be told, two runs of the launch at once) is an
//!   error, exit 1.

use anyhow::{Result, bail};

use crate::launches::LaunchId;
use crate::{inflight, interrupt_cmd, sessions};

/// Where a launch can be reached now.
pub(super) enum Route {
    /// The launch's run in flight, or being recorded, on `session`.
    Run {
        session: String,
        marker: Box<inflight::Live>,
    },
    /// The launch will never take a message: why.
    Never(String),
    /// No run of the launch is observed now: why.
    NotYet(String),
}

/// Route a message for `launch` from its records as they are now.
pub(super) fn route(data: &crate::data::DataDir, launch: &LaunchId) -> Result<Route> {
    if let Some(why) = closed(data, launch)? {
        return Ok(why);
    }
    let observation = sessions::query::Observation::capture(None);
    let mut sessions_of: Vec<&str> = observation
        .live
        .iter()
        .filter(|m| m.launch.as_deref() == Some(launch.as_str()))
        .map(|m| m.session_id.as_str())
        .collect();
    sessions_of.sort_unstable();
    sessions_of.dedup();
    let mut found: Vec<(String, inflight::Live)> = Vec::new();
    for session in sessions_of {
        match observation.state(session) {
            sessions::query::State::InFlight(m) | sessions::query::State::HandoffPending(m)
                if m.launch.as_deref() == Some(launch.as_str()) =>
            {
                found.push((session.to_owned(), m.clone()));
            }
            sessions::query::State::Ambiguous => bail!(
                "launch {launch}: {}\n  Nothing was interrupted or sent.",
                observation.ambiguous_reason(session)
            ),
            sessions::query::State::CleanupPending(m) => {
                bail!("{}", interrupt_cmd::cleanup_pending_message(session, m))
            }
            // The session's selected run is another launch's: not a route.
            _ => {}
        }
    }
    // One run can be seen under two session ids (grok reports an id of its
    // own beside the one it was started with): one route, not two.
    let mut runs: Vec<&str> = found.iter().map(|(_, m)| m.run_id.as_str()).collect();
    runs.sort_unstable();
    runs.dedup();
    match runs.as_slice() {
        [] => Ok(Route::NotYet(format!(
            "launch {launch} has no run in flight"
        ))),
        [_] => {
            let (session, marker) = found.swap_remove(0);
            Ok(Route::Run {
                session,
                marker: Box::new(marker),
            })
        }
        _ => bail!(
            "launch {launch} has {} runs in flight at once ({}); refusing to guess which takes \
             the message\n  Nothing was interrupted or sent.",
            runs.len(),
            runs.join(", ")
        ),
    }
}

/// Whether `launch` is past taking any message, from its receipt, seal,
/// owner and closure (`launches::Closure`): `Some(Never)` or `Some(NotYet)`
/// when that alone answers, `None` when it is open and its owner alive.
fn closed(data: &crate::data::DataDir, launch: &LaunchId) -> Result<Option<Route>> {
    let receipt = crate::launches::read_receipt(data, launch)
        .map_err(|e| anyhow::anyhow!("launch {launch}: its record cannot be read: {e}"))?;
    let Some(receipt) = receipt else {
        return Ok(Some(Route::NotYet(format!(
            "no launch {launch} is recorded on this host yet"
        ))));
    };
    let host = crate::config::hostname();
    if crate::host::Host::new(&receipt.hostname) != host {
        bail!(
            "launch {launch} runs on host {}, not {host}; a message is delivered on the host \
             the launch runs on\n  Nothing was interrupted or sent.",
            receipt.hostname
        );
    }
    let seal = crate::launches::read_seal(data, launch)
        .map_err(|e| anyhow::anyhow!("launch {launch}: its end record cannot be read: {e}"))?;
    if seal.is_some() {
        return Ok(Some(Route::Never(format!("launch {launch} has ended"))));
    }
    // Before the owner's liveness: a launch that closed and then ended
    // answers the same either way.
    let closure = crate::launches::read_closure(data, launch).map_err(|e| {
        anyhow::anyhow!(
            "launch {launch}: whether it still takes messages cannot be read: {e}\n  \
             Nothing was interrupted or sent."
        )
    })?;
    if let Some(closure) = closure {
        return Ok(Some(Route::Never(closure.describe(launch))));
    }
    match receipt.owner.presence() {
        crate::process::Presence::Alive => Ok(None),
        crate::process::Presence::Gone => Ok(Some(Route::Never(format!(
            "launch {launch} has ended: its hrafnar (pid {}) is gone",
            receipt.owner.pid()
        )))),
        crate::process::Presence::Unknown => bail!(
            "launch {launch}: whether its hrafnar (pid {}) is still running cannot be told\n  \
             Nothing was interrupted or sent.",
            receipt.owner.pid()
        ),
    }
}

/// Why the launch's run in flight, recording no handoff, can never take a
/// message, from its marker alone: `steer` refuses on it after the cycle
/// check and the wait for a run being recorded, and the dry run answers it
/// the same way. A session-addressed `--no-continue` send refuses the same
/// (`super::on_running`).
pub(super) fn run_refusal(marker: &inflight::Live) -> Option<String> {
    if let Some(why) = uninterruptible(marker) {
        return Some(why);
    }
    (marker.mailbox < inflight::MAILBOX).then(|| {
        "the run in flight was started by a hrafnar build that cannot confirm taking a message"
            .into()
    })
}

/// Why a message can never interrupt the turn in flight, whatever it would do
/// next: the one wording of this refusal, which every send and preview wraps
/// in its own frame (not delivered, an error, a dry run's warning).
pub(super) fn uninterruptible(marker: &inflight::Live) -> Option<String> {
    (!interrupt_cmd::interruptible(&marker.harness)).then(|| {
        format!(
            "the turn in flight runs on {}, which cannot be interrupted",
            marker.harness
        )
    })
}

/// Whether delivering to `marker` would interrupt a run this command was
/// itself started under: refused, as `hrafnar interrupt` refuses it.
pub(super) fn refuse_cycle(session: &str, marker: &inflight::Live) -> Result<()> {
    if crate::broker::relay_context().cycle(
        &marker.run_id,
        marker
            .predecessor
            .as_ref()
            .map(crate::sessions::handoff::RunId::as_str),
        marker.launch.as_deref(),
    ) {
        bail!("{}", interrupt_cmd::cycle_message(session));
    }
    Ok(())
}

/// How a launch-addressed message ended.
pub(super) enum Steered {
    /// The launch's run took it.
    Delivered { session: String },
    /// Not delivered and never will be by this send: exit 4, or 5 when the
    /// turn it acted on was recorded as interrupted.
    Refused { interrupted: bool, why: String },
    /// No run of the launch could be reached now: exit 6.
    NotYet(String),
}

/// Steer a message to `target`'s run until it is taken or refused. Each
/// pass routes afresh (`route`) and acts on at most the one run it found;
/// before this sender has published, anything that moves (a handoff waited
/// for, a contended lock, another run seen) only routes again. Once the
/// message is in a run's slot and that run is interrupted, the answer is
/// that run's, whatever the launch does next: acting on a second run would
/// cost a second turn for one message.
///
/// `routed` holds the session a published message went to, for the caller
/// that settles `submission` after a stop or a failure.
#[allow(clippy::too_many_arguments)]
pub(super) async fn steer(
    target: &LaunchId,
    launch: &crate::launches::Launch,
    selector: Option<&str>,
    message: &str,
    submission: &mut Option<inflight::Submission>,
    routed: &mut Option<String>,
    turn: &mut super::Acted,
) -> Result<Steered> {
    let data = crate::data::DataDir::process().clone();
    let mut validated: Option<String> = None;
    loop {
        let (session, marker) = match route(&data, target)? {
            Route::Never(why) => {
                return Ok(Steered::Refused {
                    interrupted: false,
                    why,
                });
            }
            Route::NotYet(why) => return Ok(Steered::NotYet(why)),
            Route::Run { session, marker } => (session, marker),
        };
        // Each new session is validated before anything is signalled on it:
        // the project it runs in, as a session-addressed message checks it.
        if validated.as_deref() != Some(session.as_str()) {
            let snapshot = sessions::query::Snapshot::read_elided();
            let checked = super::message_target(
                &session,
                snapshot.latest(&session),
                Some(marker.project.as_str()),
                selector,
            )?;
            launch.resolve(
                checked.family(),
                checked.config.require_project_root()?.as_path(),
                Some(&session),
            )?;
            validated = Some(session.clone());
        }
        refuse_cycle(&session, &marker)?;
        if marker.phase != inflight::Phase::Running {
            // Only a wait, which acts on nothing: the turn the launch starts
            // next, on whatever session, is routed to like any other.
            errln!("launch {target}: its run is being recorded; waiting for its handoff");
            let outcome = interrupt_cmd::interrupt_observed(&session, &marker, None, true).await?;
            if let Some(why) = outcome.audit_only_refusal() {
                return Ok(Steered::Refused {
                    interrupted: false,
                    why: why.into(),
                });
            }
            if !outcome.recorded {
                bail!("{}", interrupt_cmd::unrecorded_message(&session));
            }
            continue;
        }
        if let Some(why) = run_refusal(&marker) {
            return Ok(Steered::Refused {
                interrupted: false,
                why,
            });
        }
        // The launch is checked again under the session's lock, last before
        // publishing: that lock does not hold off the launch's end.
        let open = || match closed(&data, target) {
            Ok(None) => Ok(true),
            Ok(Some(_)) => Ok(false),
            Err(e) => Err(format!("{e:#}")),
        };
        match super::publish(&session, &marker, &data, message, open) {
            Ok(super::Published::Slot(sub)) => {
                *submission = Some(sub);
                *routed = Some(session.clone());
            }
            Ok(super::Published::Busy) => {
                tokio::time::sleep(crate::timings::INTERRUPT_POLL).await;
                continue;
            }
            Ok(super::Published::Moved) => {
                tokio::time::sleep(crate::timings::INTERRUPT_PID_POLL).await;
                continue;
            }
            // Routed again, so the answer comes from the launch's records
            // as they are then, not from this one look.
            Ok(super::Published::Closed) => continue,
            Ok(super::Published::Unknown(why)) => bail!("{why}"),
            Err(e) => bail!(
                "launch {target}: could not hand the message to its run in flight on session \
                 {session}: {e}\n  Nothing was interrupted or sent."
            ),
        }
        // Last look before the signal: a launch that closed to messages
        // since the publish gets its message settled, not its turn
        // interrupted. Its end (seal, owner gone) is left to the run's
        // handoff, which answers the same.
        let closure = match crate::launches::read_closure(&data, target) {
            Ok(c) => Ok(c.map(|c| c.describe(target))),
            Err(e) => Err(format!(
                "launch {target}: whether it still takes messages cannot be read: {e}\n  \
                 Nothing was interrupted or sent."
            )),
        };
        match super::closed_since_publish(&data, submission, closure, &session)? {
            None => {}
            Some((true, _)) => return Ok(Steered::Delivered { session }),
            Some((false, why)) => {
                return Ok(Steered::Refused {
                    interrupted: false,
                    why,
                });
            }
        }
        errln!("launch {target}: interrupting its turn in flight on session {session}");
        launch.interrupting(&session, &marker.run_id)?;
        turn.requested = true;
        let outcome = interrupt_cmd::interrupt_observed(&session, &marker, None, true).await;
        if let Ok(outcome) = &outcome {
            turn.outcome = Some(outcome.interrupted);
            if let Some(kept) = outcome.kept_answer() {
                errln!("{kept}");
            }
        }
        if let Some(sub) = submission.take() {
            match sub.settle(&data) {
                inflight::Settled::Accepted => {
                    if let Ok(outcome) = &outcome {
                        launch.interrupted(&session, outcome.interrupted);
                    }
                    return Ok(Steered::Delivered { session });
                }
                inflight::Settled::Withdrawn => {}
                inflight::Settled::Unknown(why) => {
                    return Err(super::unknown_take(&session, &why));
                }
            }
        }
        if let Err(e) = &outcome
            && e.is::<interrupt_cmd::Finishing>()
        {
            return Ok(Steered::Refused {
                interrupted: false,
                why: e.to_string(),
            });
        }
        let outcome = outcome?;
        launch.interrupted(&session, outcome.interrupted);
        if let Some(why) = outcome.audit_only_refusal() {
            return Ok(Steered::Refused {
                interrupted: outcome.interrupted,
                why: why.into(),
            });
        }
        if !outcome.recorded {
            bail!("{}", interrupt_cmd::unrecorded_message(&session));
        }
        return Ok(Steered::Refused {
            interrupted: outcome.interrupted,
            why: outcome
                .delivery
                .map_or(
                    "the run in flight ended its turn without taking it",
                    crate::sessions::handoff::Delivery::reason,
                )
                .into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(harness: &str, mailbox: u32) -> inflight::Live {
        let marker: inflight::Marker = serde_json::from_value(serde_json::json!({
            "session_id": "s", "provider": harness, "project": "/p", "started_epoch": 1,
            "pid": std::process::id(), "run_id": "run", "protocol": 1, "mailbox": mailbox,
        }))
        .expect("marker");
        inflight::Live {
            marker,
            state: inflight::RunState::Running,
        }
    }

    #[test]
    fn a_run_refuses_a_message_it_cannot_be_interrupted_for_or_confirm() {
        assert!(run_refusal(&live("claude", inflight::MAILBOX)).is_none());
        let grok = run_refusal(&live("grok", inflight::MAILBOX)).expect("grok refuses");
        assert!(grok.contains("cannot be interrupted"), "{grok}");
        let old = run_refusal(&live("claude", 0)).expect("an old build refuses");
        assert!(old.contains("cannot confirm"), "{old}");
    }
}
