//! Every production timing default, in one place.
//!
//! They live together so the shape of the system's patience can be read in one
//! place, and so no default hides as an inline literal or a clap string.
//!
//! This module does not decide how they are *used*: `watchdog::Timings` and
//! `harness::HarnessRuntime` are still the injection points, and tests still
//! override them freely (see `tests/provider_runs.rs`, which drives 3-minute and
//! 10-second behaviours in milliseconds). What lives here is only the default
//! each of those structs starts from.
//!
//! # How they relate
//!
//! `POLL_INTERVAL` must stay well under `QUIET_GRACE`, or the effective grace is
//! quantised to the poll and the watchdog reacts a whole interval late.
//!
//! `QUIET_GRACE` and `STALL_GRACE` are *not* ordering-constrained, despite the
//! production values suggesting otherwise. The two verdicts are mutually
//! exclusive on whether this run wrote an answer (`answered && quiet >= QUIET`
//! vs `!answered && quiet >= STALL`), so a `STALL_GRACE` shorter than
//! `QUIET_GRACE` cannot steal an answered run: it matches neither branch until
//! `QUIET_GRACE`, then strands correctly. That is worth stating because the
//! opposite is easy to assume, and "clamp or reject the config" is a fix for a
//! bug that does not exist. Pinned by
//! `an_answered_run_is_stranded_even_with_a_shorter_stall_grace`.
//!
//! The teardown timings (`LEFTOVER_GRACE`, `KILL_PHASE`, `TEARDOWN_BEAT`) are
//! the keeper's (see `keeper`): they bound how long a finished run's leftovers
//! can delay its report.

use std::time::Duration;

/// Pause between looks for `ps --json --watch` and `transcript --json --watch`.
pub const WATCH_INTERVAL: Duration = Duration::from_millis(500);

/// How often `transcript --watch` searches for the transcript and reads the
/// session's rows again. Both cost far more than the stat every look makes,
/// and all that waits for them is attribution and a file that moved.
pub const WATCH_RELOCATE: Duration = Duration::from_secs(5);

/// How often a run in flight rewrites its marker only to say that its harness
/// printed something (`inflight::Marker::last_output_epoch`). The latest time
/// is always written in the end, so this delays what `ps` shows, never loses it.
pub const OUTPUT_PUBLISH: Duration = Duration::from_secs(15);

pub const AGY_STALL_GRACE: Duration = Duration::from_secs(8 * 60);

/// How often the watchdog stats the rollout. Cheap (a stat, plus a read only
/// when the file grew), and far below every grace it feeds.
pub const POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Rollout silence, *with* a final answer already written, before a run is
/// called stranded and killed.
///
/// Not a timeout: it cannot fire on a run that has not produced its answer, nor
/// while the rollout is still growing. Firing early costs a run that was about
/// to continue; firing late costs a few idle minutes, so it is set generously.
pub const QUIET_GRACE: Duration = Duration::from_secs(180);

/// Time without progress, with *no* answer written, before a run is called
/// stalled: killed, bundled, and reported as a failure.
///
/// This one is a genuine timeout. It rests on codex's empirical progress
/// cadence (2-5 minutes even while babysitting a long task, about 7 at worst
/// on recent builds) rather than any documented contract. Overridable
/// per project via `[_defaults].stall_timeout_secs`, and disableable with `0`,
/// because a future codex could change that cadence. See `watchdog`'s module
/// docs for the full argument.
pub const STALL_GRACE: Duration = Duration::from_secs(900);

/// How long a pipe reader may keep going after the child has been reaped before
/// it is aborted and we take whatever it buffered.
///
/// Reaping is the authoritative end of a run; pipe EOF is not, because any
/// process holding the write end can delay it indefinitely. This bounds that
/// exposure without discarding what was already captured.
pub const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// How long a run that is told to terminate (the watchdog, or a stop before
/// its first output) gets to honour `SIGTERM` before its keeper starts killing
/// (see `keeper`).
///
/// A codex wedged in an unbounded shutdown await may never process the first
/// signal, and a deliberately stubborn descendant may ignore it outright.
pub const SIGKILL_ESCALATION: Duration = Duration::from_secs(10);

/// How long processes a harness left behind, once it exited on its own, get
/// to honour `SIGTERM` before the keeper starts killing them. Short: the run is
/// over, and this only lets a cooperative process (codex's sandbox supervisor
/// removing the placeholder files it made in the workspace) clean up.
pub const LEFTOVER_GRACE: Duration = Duration::from_secs(2);

/// After the `SIGTERM` grace, how long the keeper's `SIGKILL` rounds may take.
/// Past it, whatever is alive is reported as surviving.
pub const KILL_PHASE: Duration = Duration::from_secs(3);

/// The keeper's pause between teardown rounds, which gives a supervising
/// process a moment to reap a killed child before its own turn.
pub const TEARDOWN_BEAT: Duration = Duration::from_millis(50);

/// How long a harness's `--version` may take before it is ended and the
/// harness refused (`harness::admission`). It answers in milliseconds; this
/// is generous because a loaded host must not cost a run, and only a harness
/// that hangs ever waits it out.
pub const VERSION_PROBE: Duration = Duration::from_secs(30);

/// How long `claude_token_command` may take: long enough for a password
/// manager to answer. A helper that waits for input it can never get (its
/// stdin is closed) is ended past it.
pub const TOKEN_COMMAND: Duration = Duration::from_secs(60);

/// How long a harness may take to exec under its keeper before the launch is
/// failed, so a stuck exec cannot hold the global launch lock.
pub const KEEPER_STARTUP: Duration = Duration::from_secs(30);

/// How long a keeper's final report may take to drain to `hrafnar`.
pub const KEEPER_FLUSH: Duration = Duration::from_secs(2);

/// How long a signalled `hrafnar` waits for its interruptible runs to end their turns and
/// be recorded before falling back to killing them.
///
/// A signal is usually an orchestrating agent stopping its background task,
/// not an operator abandoning the work, so the session is kept resumable: each
/// turn is ended the way `hrafnar interrupt` ends one. codex winds a turn down in
/// seconds; this only bounds a codex that will not. A second signal skips it.
pub const GRACEFUL_STOP: Duration = Duration::from_secs(15);

/// How often the signal supervisor checks whether those runs are recorded.
pub const GRACEFUL_STOP_POLL: Duration = Duration::from_millis(100);

/// How long after its deadline a command may take to end its turns, tear down
/// what they started and record it, before it is forced to exit saying it
/// could not confirm that (`supervisor::install_deadline`). Above the sum of
/// the bounds on the way for one nested command that will not settle:
/// `GRACEFUL_STOP`, the keeper's teardown, `DRAIN_GRACE` for each stream, the
/// git metadata check, and the broker's settlement wait twice (its run's, then
/// its own shutdown). With several, it can come first, and is right to.
pub const DEADLINE_SETTLE: Duration = Duration::from_secs(300);

/// Idle time after which `hrafnar message` requires `--cold` to continue
/// a session, for harnesses without a cutoff of their own.
///
/// Past this the harness's prompt cache is cold (Anthropic's is 5 min by
/// default, ~1h with the right env vars, so ~55 min is the realistic cap), and
/// resuming means reprocessing the whole session prefix at full cost.
pub const STALE_SESSION: Duration = Duration::from_secs(55 * 60);

/// Codex's cutoff: its prompt cache lasts ~30 min, so resumes are refused a few
/// minutes short of that, for the same reason `STALE_SESSION` stops short of 1h.
pub const STALE_SESSION_CODEX: Duration = Duration::from_secs(27 * 60);

/// agy's cutoff, measured on the gemini models hrafnar offers it
/// (`scripts/agy-probe-cache.py`, reading each resume's own response step,
/// never the conversation's cumulative `result.usage`): resumes read the
/// cached prefix after 1 and 4 idle minutes, and none did after 8 or more.
/// Four minutes is the longest gap a hit was seen at. It is an upper bound,
/// not a promise: the cache is best effort, and one resume missed at 2.
pub const STALE_SESSION_AGY: Duration = Duration::from_secs(4 * 60);

// Which harness gets which cutoff is `harness::Harness::stale_cutoff`.

/// How often `hrafnar interrupt` checks whether the interrupted run has been
/// recorded. codex winds a turn down in seconds, so this only sets how promptly
/// the resume command is printed.
pub const INTERRUPT_POLL: Duration = Duration::from_millis(500);

/// How long `hrafnar interrupt` waits for a run in flight to offer its pid, which
/// it does once the harness has printed its first output, a second or two after
/// launch. `hrafnar message` meets this window every time a second message
/// follows a first: it interrupts the first as soon as its marker is up, a
/// moment after it was admitted. Past this the harness is taken to be stuck
/// before output, and the interrupt refused.
pub const INTERRUPT_PID_WAIT: Duration = Duration::from_secs(60);

/// How long `hrafnar message` and `hrafnar interrupt` wait on a session held
/// by another live launch with no run in flight (`crate::claims`): a message
/// about to launch, or a launch finishing up after its last run, which takes
/// as long as its broker's shutdown at most. Past it the call refuses and
/// leaves the claim alone; a launch that is stuck should cost that call, not
/// wedge steering.
pub const CLAIM_WAIT: Duration = Duration::from_secs(150);

/// How long a forced exit lets a seal already being written finish: one small
/// file, so this only guards against a stuck filesystem.
pub const SEAL_WRITE: Duration = Duration::from_secs(5);

/// How long a message on stderr is waited for (`crate::out`), and how long a
/// signalled exit waits for what is still queued there. A reader that reads
/// takes it in microseconds; one that stopped costs this once while the
/// command works and once as it exits.
pub const STDERR_WAIT: Duration = Duration::from_secs(1);

/// How often `hrafnar interrupt` looks for that pid.
pub const INTERRUPT_PID_POLL: Duration = Duration::from_millis(100);

/// How long a fresh run holds the host-wide launch lock after launching, so
/// that `hrafnar` calls fired together on one host reach their harnesses spaced
/// apart rather than all at once, to avoid rate limits. Released early if the
/// run ends first. A run's `--launch-spacing-secs` replaces it for that run's
/// own hold.
pub const LAUNCH_SPACING: Duration = Duration::from_secs(30);

/// How often a launch waiting for that lock tries it again. Far below the
/// spacing it adds to.
pub const LAUNCH_LOCK_POLL: Duration = Duration::from_millis(100);

#[cfg(test)]
mod tests {
    use super::*;

    /// The one ordering that *is* required: a poll interval at or above the
    /// quiet grace would make the watchdog react a full interval late, turning
    /// the grace into a lower bound rather than the threshold it reads as.
    #[test]
    fn poll_interval_is_well_under_the_graces() {
        assert!(
            POLL_INTERVAL * 4 <= QUIET_GRACE,
            "POLL_INTERVAL ({POLL_INTERVAL:?}) must be comfortably under \
             QUIET_GRACE ({QUIET_GRACE:?}), or the grace is quantised to it"
        );
        assert!(POLL_INTERVAL * 4 <= STALL_GRACE);
    }

    /// A beat is a pause inside the kill phase; at or above it, the leaves-first
    /// rounds would collapse into one.
    #[test]
    fn the_teardown_beat_fits_many_times_in_the_kill_phase() {
        assert!(TEARDOWN_BEAT * 10 <= KILL_PHASE);
    }

    #[test]
    fn codex_sessions_go_stale_sooner() {
        use crate::harness::Harness;
        assert_eq!(Harness::Codex.stale_cutoff(), Duration::from_secs(27 * 60));
        assert_eq!(Harness::Claude.stale_cutoff(), STALE_SESSION);
        assert_eq!(Harness::Grok.stale_cutoff(), STALE_SESSION);
        assert_eq!(Harness::Maki.stale_cutoff(), STALE_SESSION);
        assert_eq!(Harness::Agy.stale_cutoff(), Duration::from_secs(4 * 60));
    }
}
