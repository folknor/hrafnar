//! Command-owned stop, recording, keeper admission and teardown evidence.
//! Signal registration is process-wide; the state captured by it is not global.

use crate::{contained::Leftovers, keeper};
use anyhow::{Context, Result};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::process::{Child, Command};

/// One invocation whose teardown did not establish that nothing is alive.
#[derive(Clone, Debug)]
pub struct Unresolved {
    pub label: String,
    pub keeper_pid: u32,
    pub leftovers: Leftovers,
}

/// The control pipe's write end, shared by a run and the registry.
pub(crate) struct Control(pub(crate) OwnedFd);

impl Control {
    pub(crate) fn send(&self, byte: u8) -> std::io::Result<()> {
        // SAFETY: one byte from a local into a descriptor we own; the pipe is
        // non-blocking, and the keeper drains it promptly.
        let n = unsafe {
            libc::write(
                self.0.as_raw_fd(),
                (&raw const byte).cast::<libc::c_void>(),
                1,
            )
        };
        if n == 1 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[derive(Default)]
struct Registry {
    // Monotonic keeper-admission latch, not evidence that teardown finished.
    // No caller needs an escalation phase: termination is a request, while
    // completion is established separately for each registered keeper.
    closed: bool,
    /// Scopes stopped on their own (`Lifecycle::scope`), each as monotonic as
    /// `closed`. The root never appears here; it closes `closed`.
    closed_scopes: std::collections::HashSet<u64>,
    live: std::collections::HashMap<u32, Arc<Control>>,
    /// Each live keeper's scope and that scope's ancestors, so a scope's
    /// whole subtree can be terminated (`Lifecycle::terminate_scope`).
    scopes_of: std::collections::HashMap<u32, Vec<u64>>,
    bounds: std::collections::HashMap<u32, std::time::Duration>,
}

/// Shared by every attempt, wake and probe belonging to one command. Default
/// creates a fresh domain; cloning preserves it. No process-global fallback.
///
/// A domain can have scopes (`scope`): a brokered run's own cancellation
/// inside the command that serves it. A scope shares the registry, the ledger
/// and the recording count, so its keepers are torn down by a signal, its
/// leftovers reach the command's exit status, and the supervisor waits for
/// its recording. Its stop is its own: stopping a scope ends only its runs,
/// while stopping the root also stops every scope.
#[derive(Clone)]
pub struct Lifecycle(Arc<State>);

struct State {
    registry: Arc<Mutex<Registry>>,
    ledger: Arc<Mutex<Vec<Unresolved>>>,
    // Latched graceful-stop notification, not a second admission authority.
    // Escalation can close admission without publishing this notification.
    stop: tokio::sync::watch::Sender<bool>,
    unrecorded: Arc<AtomicUsize>,
    signal: Arc<Signal>,
    /// 0 for the root; a scope's id otherwise.
    scope: u64,
    /// Every scope above this one, nearest last; the root is implicit.
    ancestors: Vec<u64>,
}

/// Between the signal supervisor and the command it is ending.
#[derive(Default)]
struct Signal {
    /// What decides the status the process exits with, set once: whichever
    /// of the two comes first has it, and the other goes by that.
    end: std::sync::OnceLock<End>,
    /// The command has printed all it will.
    reported: tokio::sync::watch::Sender<bool>,
}

#[derive(Clone, Copy)]
enum End {
    /// A signal, taken by the supervisor, which then ends the process.
    Signal(crate::exit::CommandExit),
    /// The command finished by itself and exits with this.
    Command(crate::exit::CommandExit),
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self(Arc::new(State {
            registry: Arc::new(Mutex::new(Registry::default())),
            ledger: Arc::new(Mutex::new(Vec::new())),
            stop: tokio::sync::watch::channel(false).0,
            unrecorded: Arc::new(AtomicUsize::new(0)),
            signal: Arc::default(),
            scope: 0,
            ancestors: Vec::new(),
        }))
    }
}

impl Lifecycle {
    /// Whether this domain admits nothing more: the root closed, or this
    /// scope stopped on its own.
    fn closed_for(&self, registry: &Registry) -> bool {
        registry.closed
            || registry.closed_scopes.contains(&self.0.scope)
            || self
                .0
                .ancestors
                .iter()
                .any(|a| registry.closed_scopes.contains(a))
    }

    /// This scope's id and its ancestors', for the registry.
    fn chain(&self) -> Vec<u64> {
        let mut chain = self.0.ancestors.clone();
        chain.push(self.0.scope);
        chain
    }

    /// Whether this domain is `other` or lies under it.
    pub fn within(&self, other: &Lifecycle) -> bool {
        other.0.scope == 0 && Arc::ptr_eq(&self.0.registry, &other.0.registry)
            || self.0.scope == other.0.scope
            || self.0.ancestors.contains(&other.0.scope)
    }

    /// Run `f` only while this scope and every scope above it still admit,
    /// under the lock that closes them: work admitted here is counted before
    /// any closure can see the scope as empty.
    pub fn admit<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let registry = self
            .0
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (!self.closed_for(&registry)).then(f)
    }

    /// Tear down every keeper in this scope's subtree now. The escalation
    /// after a stop that did not end its runs in time.
    pub fn terminate_scope(&self) -> usize {
        let registry = self
            .0
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut told = 0;
        for (pid, chain) in &registry.scopes_of {
            if (self.0.scope == 0 || chain.contains(&self.0.scope))
                && let Some(control) = registry.live.get(pid)
            {
                let _ = control.send(keeper::Control::Terminate.byte());
                told += 1;
            }
        }
        told
    }

    /// A child scope of this domain (see the type). Must be called inside the
    /// tokio runtime: a task forwards this domain's stop to the scope, holding
    /// it weakly so a finished scope is not kept alive.
    pub fn scope(&self) -> Lifecycle {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let ancestors = if self.0.scope == 0 {
            Vec::new()
        } else {
            self.chain()
        };
        let child = Lifecycle(Arc::new(State {
            registry: Arc::clone(&self.0.registry),
            ledger: Arc::clone(&self.0.ledger),
            stop: tokio::sync::watch::channel(false).0,
            unrecorded: Arc::clone(&self.0.unrecorded),
            signal: Arc::clone(&self.0.signal),
            scope: NEXT.fetch_add(1, Ordering::Relaxed),
            ancestors,
        }));
        let weak = Arc::downgrade(&child.0);
        let mut parent = self.subscribe();
        tokio::spawn(async move {
            if parent.wait_for(|stopped| *stopped).await.is_ok()
                && let Some(state) = weak.upgrade()
            {
                Lifecycle(state).request_stop();
            }
        });
        child
    }

    /// Whether `other` is this same domain or scope.
    pub fn same(&self, other: &Lifecycle) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Observe graceful-stop requests, including one made before subscribing.
    /// This notification does not describe keeper admission or completed teardown.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<bool> {
        self.0.stop.subscribe()
    }

    /// A graceful-stop snapshot for caller policy, never permission to spawn.
    /// `terminate_all` can close admission without changing this notification.
    pub fn stop_requested(&self) -> bool {
        *self.0.stop.borrow()
    }

    /// The status a signal is ending this process with, if one is. Set before
    /// the stop is, so whoever saw the stop of a signal sees it.
    pub fn signalled(&self) -> Option<crate::exit::CommandExit> {
        match self.0.signal.end.get() {
            Some(End::Signal(exit)) => Some(*exit),
            Some(End::Command(_)) | None => None,
        }
    }

    /// The command is finished and would exit with `own`: fix that as the
    /// process's status, unless a signal came first. Then its status is
    /// returned, and the supervisor ends the process.
    pub fn settle(&self, own: crate::exit::CommandExit) -> Option<crate::exit::CommandExit> {
        let _ = self.0.signal.end.set(End::Command(own));
        self.signalled()
    }

    /// The command has said all it will: the supervisor may exit.
    pub fn reported(&self) {
        self.0.signal.reported.send_replace(true);
    }

    /// Close admission and notify turns without terminating their keepers.
    /// The registry mutex serializes this transition with spawn and recording
    /// guard registration. Never retain a watch borrow while taking this lock.
    /// On a scope this closes only the scope.
    pub fn request_stop(&self) {
        let mut registry = self
            .0
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.0.scope == 0 {
            registry.closed = true;
        } else {
            registry.closed_scopes.insert(self.0.scope);
        }
        self.0.stop.send_replace(true);
    }

    /// Run `go` (the keeper's launch byte) only while this domain still
    /// admits, under the lock that closes it: either the launch wins and the
    /// stop that follows tears it down, or the stop wins and the harness never
    /// starts.
    pub(crate) fn admit_go(&self, go: impl FnOnce() -> std::io::Result<()>) -> Result<()> {
        let registry = self
            .0
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("keeper registry unavailable"))?;
        if self.closed_for(&registry) {
            anyhow::bail!("not launched: hrafnar was signalled to stop");
        }
        go().context("could not tell the keeper to launch")
    }

    // The only keeper admission authority: closure, spawn and registration
    // serialize under this mutex. A false stop snapshot cannot authorize a
    // launch. This admits the keeper; `admit_go` admits the harness.
    pub(crate) fn spawn(
        &self,
        cmd: &mut Command,
        control: &Arc<Control>,
        bound: std::time::Duration,
    ) -> Result<Child> {
        let mut registry = self
            .0
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("keeper registry unavailable"))?;
        if self.closed_for(&registry) {
            anyhow::bail!("not launched: hrafnar was signalled to stop");
        }
        let child = cmd.spawn().context("failed to spawn the keeper")?;
        if let Some(pid) = child.id() {
            registry.live.insert(pid, Arc::clone(control));
            registry.bounds.insert(pid, bound);
            registry.scopes_of.insert(pid, self.chain());
        }
        Ok(child)
    }

    pub(crate) fn complete(
        &self,
        label: &str,
        pid: u32,
        control: &Arc<Control>,
        leftovers: &Leftovers,
    ) {
        // Publish evidence before registry removal: an empty registry must not
        // let the supervisor outrun the verdict. Recover original poisoned data
        // for accounting rather than inventing a clean/empty replacement.
        if !leftovers.is_clean() {
            self.0
                .ledger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Unresolved {
                    label: label.to_string(),
                    keeper_pid: pid,
                    leftovers: leftovers.clone(),
                });
        }
        let mut registry = self
            .0
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if registry
            .live
            .get(&pid)
            .is_some_and(|owner| Arc::ptr_eq(owner, control))
        {
            registry.live.remove(&pid);
            registry.bounds.remove(&pid);
            registry.scopes_of.remove(&pid);
        }
    }

    pub fn unresolved(&self) -> Vec<Unresolved> {
        self.0
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn live_keepers(&self) -> Vec<u32> {
        self.0
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live
            .keys()
            .copied()
            .collect()
    }

    /// Request forced termination and close keeper admission, without publishing
    /// graceful stop or claiming teardown completed. Safe without a prior stop;
    /// the signal supervisor requests graceful stop first to allow recording.
    /// Keepers leave the registry only when their exact owner completes.
    pub fn terminate_all(&self) -> usize {
        let mut registry = self
            .0
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.closed = true;
        for control in registry.live.values() {
            let _ = control.send(keeper::Control::Terminate.byte());
        }
        registry.live.len()
    }

    /// Only interruptible turns owe a graceful-stop recording wait. Refusal
    /// after stop is safe: this same domain also refuses the ensuing spawn.
    pub fn unrecorded_for(&self, harness: crate::harness::Harness) -> Option<Unrecorded> {
        let registry = self
            .0
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.closed_for(&registry) || !harness.interruptible() {
            return None;
        }
        self.0.unrecorded.fetch_add(1, Ordering::SeqCst);
        Some(Unrecorded(self.clone()))
    }

    fn unrecorded(&self) -> usize {
        self.0.unrecorded.load(Ordering::SeqCst)
    }
}

/// Held through sidecar recording, beyond harness teardown. Not clonable:
/// exactly one drop releases each registered recording obligation.
pub struct Unrecorded(Lifecycle);

impl Drop for Unrecorded {
    fn drop(&mut self) {
        self.0.0.unrecorded.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Install the one process-wide handler for `SIGINT`/`SIGTERM`.
///
/// This is deliberately a single global supervisor rather than a `select!` arm
/// inside each run. Tokio's signal registration is process-wide and permanent:
/// once a `SignalKind::terminate()` stream has been created, the default
/// "terminate the process" behaviour is gone for the rest of the run, even after
/// the stream is dropped. Installing it per-run would therefore have left
/// `hrafnar` quietly ignoring every `SIGTERM` after its first codex invocation,
/// i.e. *harder* to kill than before, the opposite of the intent.
///
/// With runs of interruptible harnesses (`Harness::interruptible`) in flight the first signal is a graceful stop: each run ends
/// its turn as `hrafnar interrupt` would, records its session, and only then does
/// `hrafnar` exit. The signal is most often an orchestrating agent stopping the
/// background task it launched `hrafnar` as (asked to "interrupt the agent",
/// Claude reaches for its own task-stop tool, not for `hrafnar interrupt`), and
/// the old kill-and-exit left a fresh session with no sidecar row, so it could
/// never be resumed. A second signal, or `GRACEFUL_STOP` passing, falls through
/// to the kill below, which forfeits the digest and the row; the rollout
/// transcript is on disk regardless, for `hrafnar sessions <id>`.
///
/// Either way `hrafnar` then terminates every keeper still running (grok runs,
/// and whatever the graceful stop did not end), waits for their teardowns up to
/// `contained::Settings::terminate_bound`, and reports anything left running or
/// unaccounted for before it exits. A keeper still tearing down at that bound
/// is named as such; it finishes on its own, writing to the orphan log.
///
/// `SIGKILL` cannot be caught, so a stop that sends only that still loses the
/// row. The keepers see their control pipes close and tear down regardless.
///
/// A command that is a launch (`crate::launches`) is then let finish: it
/// shuts its broker down, decides its claims, prints its result and seals.
/// Exiting before that would leave its sessions claimed by a gone owner and
/// its seal missing, which refuses its sessions and leaves the launch that
/// relayed it unsettled, for nothing more than an ordinary stop. A further
/// signal forces the exit: the seal, if nobody has begun it, says unsettled.
///
/// It prints through `out::post` alone: a stderr whose reader stopped reading
/// must delay neither the teardown nor the exit.
///
/// Once the command has settled (`Lifecycle::settle`) there is nothing left
/// to stop. A signal then tells it to stop waiting for its stderr, and a
/// further one exits for it, in case it is stuck writing its seal; both with
/// the status it settled on, which is what that seal says.
pub fn install_signal_supervisor(lifecycle: Lifecycle, launch: Option<crate::launches::Launch>) {
    use tokio::signal::unix::{Signal, SignalKind, signal};
    // Both registered here and kept, so a signal that arrives while nothing
    // waits for one is still there for the next wait. One whose handler is
    // unavailable stays on its OS default (losing graceful recording; keepers
    // still observe control-pipe closure and attempt teardown).
    let mut sigint = signal(SignalKind::interrupt()).ok();
    let mut sigterm = signal(SignalKind::terminate()).ok();
    async fn received(signal: &mut Option<Signal>) {
        match signal {
            Some(signal) => {
                signal.recv().await;
            }
            None => std::future::pending().await,
        }
    }
    tokio::spawn(async move {
        let mut next_signal = async || {
            tokio::select! {
                () = received(&mut sigint) => "SIGINT",
                () = received(&mut sigterm) => "SIGTERM",
            }
        };
        let name = next_signal().await;
        let exit = crate::exit::CommandExit::Signalled(if name == "SIGINT" {
            libc::SIGINT
        } else {
            libc::SIGTERM
        });
        let end = *lifecycle.0.signal.end.get_or_init(|| End::Signal(exit));
        lifecycle.request_stop();
        if let End::Command(own) = end {
            next_signal().await;
            std::process::exit(own.code());
        }
        let mut forced = false;
        let unrecorded = || lifecycle.unrecorded();
        if unrecorded() > 0 {
            crate::out::post(&format!(
                "\n{name}: ending {} turn(s) so their sessions stay resumable \
                 (signal again to kill instead)\n",
                unrecorded()
            ));
            let graceful = async {
                while unrecorded() > 0 {
                    tokio::time::sleep(crate::timings::GRACEFUL_STOP_POLL).await;
                }
            };
            tokio::select! {
                () = graceful => {}
                () = tokio::time::sleep(crate::timings::GRACEFUL_STOP) => {
                    crate::out::post("a turn did not end in time; tearing down what is left\n");
                }
                _ = next_signal() => forced = true,
            }
        }
        // Admission is closed; request teardown of every registered keeper.
        // Termination delivery is best effort; the observations below establish
        // completion or report unresolved teardown.
        let told = lifecycle.terminate_all();
        if told > 0 {
            crate::out::post(&format!(
                "\n{name}: tearing down {told} running harness(es)\n"
            ));
        }
        let bound = lifecycle
            .0
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bounds
            .values()
            .copied()
            .max()
            .unwrap_or_default();
        let drained = async {
            while !lifecycle.live_keepers().is_empty() {
                tokio::time::sleep(crate::timings::GRACEFUL_STOP_POLL).await;
            }
        };
        tokio::select! {
            () = drained => {}
            () = tokio::time::sleep(bound) => {}
            _ = next_signal() => forced = true,
        }
        if let Some(launch) = &launch {
            let forced_seal = || async {
                // Either this writes the unsettled seal, or the main flow is
                // already writing its own; one small file either way, so it
                // gets `SEAL_WRITE` and no longer: a stuck filesystem must
                // not defeat a forced exit. A seal that never lands reads as
                // unsettled.
                // A detached thread, not a blocking task: runtime shutdown
                // waits for blocking tasks, so a stalled write there would
                // hold the exit it was meant to bound.
                // Reserved here, synchronously, so the main flow can release
                // nothing from this moment; only the write is detached.
                let reserved = launch.reserve_forced();
                let forced = launch.clone();
                let code = exit.code();
                let (tx, rx) = tokio::sync::oneshot::channel();
                let _ = std::thread::Builder::new()
                    .name("forced-seal".into())
                    .spawn(move || {
                        if reserved {
                            forced.write_forced_seal(code);
                        }
                        let _ = tx.send(());
                    });
                let landed = async {
                    let _ = rx.await;
                    launch.wait_sealed().await;
                };
                let _ = tokio::time::timeout(crate::timings::SEAL_WRITE, landed).await;
            };
            if forced {
                forced_seal().await;
            } else {
                let sealed = tokio::select! {
                    () = launch.wait_sealed() => true,
                    _ = next_signal() => {
                        forced_seal().await;
                        false
                    }
                };
                // Then what the command ended on, which it prints after the
                // seal.
                if sealed {
                    let mut reported = lifecycle.0.signal.reported.subscribe();
                    tokio::select! {
                        _ = reported.wait_for(|r| *r) => {}
                        () = tokio::time::sleep(crate::timings::SEAL_WRITE) => {}
                        _ = next_signal() => {}
                    }
                }
            }
        }
        for line in crate::report::report_lines(&lifecycle.unresolved()) {
            crate::out::post(&format!("{line}\n"));
        }
        for pid in lifecycle.live_keepers() {
            crate::out::post(&format!(
                "teardown still in progress under keeper pid {pid}; its outcome is unknown, \
                 and processes it started may still be running\n"
            ));
        }
        tokio::select! {
            () = crate::out::drained() => {}
            () = tokio::time::sleep(crate::timings::STDERR_WAIT) => {}
            _ = next_signal() => {}
        }
        // Not through `main`; see `CommandExit` for why.
        std::process::exit(exit.code());
    });
}

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod tests;
