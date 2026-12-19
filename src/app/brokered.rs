//! Relayed commands: a nested `hrafnar` inside a session hands its command
//! to the outer one (`crate::broker`), and this runs it.
//!
//! The command runs as an ordinary `hrafnar` process outside the sandbox,
//! with the arguments and working directory the nested call had, the nested
//! call's own stdin, stdout and stderr, and this process's environment. That
//! is the whole point: a nested call does exactly what the same call does
//! typed by hand. It reads its stdin itself, writes where the caller's
//! output goes, as it goes, and meets the caller's write errors itself. The
//! relayed `hrafnar` serves a broker of its own, so what it launches can
//! nest further.
//!
//! It runs in a process group of its own, as a job the caller started would:
//! a Ctrl-C at the terminal of the `hrafnar` relaying it is not delivered to
//! it a second time, and stopping it signals the whole group, as a caller
//! killing a direct call's job would. SIGINT ends its turns and records
//! them, SIGTERM follows, and SIGKILL is the last resort; once the command
//! has exited, what is left of its group is killed before it is reaped, so
//! a helper it started that kept the caller's output open goes with it. A
//! process that left the group survives, as it would a direct call. A signal
//! the nested call received and passed on goes to the command alone, as a
//! signal to a direct call's pid would.

use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::unix::AsyncFd;

use crate::broker::wire::{Reply, Request};
use crate::broker::{self, Caller, Executor};
use crate::supervisor::{Lifecycle, Stopped};

/// How long a relayed command gets after each signal before the next.
const SIGNAL_GRACE: Duration = Duration::from_secs(30);

/// Start the broker for a run. Without one a run still works, but a nested
/// `hrafnar` inside it is not relayed: it runs inside the sandbox, as a
/// top-level call that records no parent. So a session whose profile says
/// `nested = "required"` refuses here, before its harness starts, and any
/// other run says why it has none and goes on.
///
/// Called before anything this command does that a refusal would have to
/// undo; the caller marks the launch serving only once nothing else can
/// refuse, so a broker dropped on an earlier exit leaves no unsettled
/// launch behind.
pub(super) fn start(
    data: &crate::data::DataDir,
    lifecycle: &Lifecycle,
    nested: crate::config::Nested,
) -> anyhow::Result<Option<broker::Broker>> {
    match try_start(data, lifecycle) {
        Ok(broker) => Ok(Some(broker)),
        Err(e) if nested.required() => Err(unavailable(e)),
        Err(e) => {
            errln!("warning: nested hrafnar calls unavailable for this run: {e:#}");
            Ok(None)
        }
    }
}

/// Whether `start` could start a required broker, for a dry run: the same
/// directory and socket, bound and let go at once, refused as `start`
/// refuses. It serves nothing and clears no dead broker's leftovers, but it
/// does create the directory, since whether that can be done is part of the
/// answer; it never marks this process as requiring nested calls
/// (`broker::require_nested`).
pub(super) fn probe(data: &crate::data::DataDir) -> anyhow::Result<()> {
    let dir = broker_dir(data)?;
    broker::Broker::probe(&dir)
        .map_err(|e| unavailable(e.context(format!("serving from {}", dir.display()))))
}

/// A required broker that could not start, as the typed refusal the launch
/// records.
fn unavailable(e: anyhow::Error) -> anyhow::Error {
    let detail = broker::server::SocketPathTooLong::in_chain(&e)
        .then_some(crate::launches::RefusalDetail::SocketPathTooLong);
    // As context, so the cause chain stays as it was printed.
    e.context(Refused {
        refusal: crate::launches::Refusal {
            reason: crate::launches::RefusalReason::RequiredNestedBrokerUnavailable,
            detail,
            harness_version: None,
        },
        message: "this session's profile has nested = \"required\", and the broker that \
                  serves nested hrafnar calls could not start; nothing was launched"
            .into(),
    })
}

/// The broker directory under `data`'s absolute base. Absolute, because the
/// socket path is handed to a harness whose cwd is the project root, not
/// this process's cwd (`-C`): a relative data base would name a different
/// socket there, and agy's `--add-dir` grant of this directory
/// (`harness::agy`) a different directory.
fn broker_dir(data: &crate::data::DataDir) -> anyhow::Result<std::path::PathBuf> {
    let base = data
        .absolute_base()
        .ok_or_else(|| anyhow::anyhow!("no absolute data directory to serve it from"))?;
    Ok(crate::data::DataDir::at(base)
        .root()
        .ok_or_else(|| anyhow::anyhow!("no data directory to serve it from"))?
        .join("broker"))
}

/// A command that refused before its harness started, for a reason its
/// launch records (`launches::Refusal`). The error a command ends on is
/// what its seal is read from (`app::run`), so the type must reach it:
/// anything that rebuilds an error from its text goes through `reword`.
#[derive(Debug)]
pub(super) struct Refused {
    pub refusal: crate::launches::Refusal,
    /// Its own line: the headline when it is context over the cause, the
    /// whole report once `reword` has flattened one.
    message: String,
}

impl Refused {
    /// A harness refused on its version: the check's own account of itself,
    /// then `nothing`, which says what this command therefore did not do.
    pub(super) fn version(check: crate::harness::VersionCheck, nothing: &str) -> Self {
        Self {
            message: format!("{}\n  {nothing}", check.describe()),
            refusal: crate::launches::Refusal::of_version(check),
        }
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// `text` as the error, keeping what `why` is typed as, if it decides how
/// the command ends: a refusal, or a stop.
pub(super) fn reword(why: &anyhow::Error, text: String) -> anyhow::Error {
    if let Some(refused) = why.downcast_ref::<Refused>() {
        Refused {
            refusal: refused.refusal.clone(),
            message: text,
        }
        .into()
    } else if let Some(stopped) = why.downcast_ref::<Stopped>() {
        Stopped::new(stopped.cause(), text).into()
    } else {
        anyhow::anyhow!(text)
    }
}

fn try_start(data: &crate::data::DataDir, lifecycle: &Lifecycle) -> anyhow::Result<broker::Broker> {
    let dir = broker_dir(data)?;
    let base = data.absolute_base();
    let exec: Executor = Arc::new(move |request, caller, scope, signals| {
        let base = base.clone();
        Box::pin(async move { relay(request, &caller, base.as_deref(), scope, signals).await })
    });
    broker::Broker::start(&dir, lifecycle, exec)
        .map_err(|e| e.context(format!("serving from {}", dir.display())))
}

fn failed(why: impl std::fmt::Display) -> Reply {
    Reply {
        stderr: format!("error: {why}\n"),
        code: crate::exit::CommandExit::Failed.code(),
    }
}

async fn relay(
    request: Request,
    caller: &Caller,
    data_base: Option<&std::path::Path>,
    scope: Lifecycle,
    signals: broker::Signals,
) -> Reply {
    if request.hello.args == ["finish"] {
        return match caller.finish() {
            Ok(()) => Reply {
                stderr: String::new(),
                code: 0,
            },
            Err(e) => failed(e),
        };
    }
    let Request { hello, stdio } = request;
    let [stdin, stdout, stderr] = stdio;
    use std::os::unix::process::CommandExt;
    // A std child, not tokio's: tokio can fail after the process has started
    // and drop it untracked, still holding the caller's stdio, while a std
    // spawn either returns the child or started nothing.
    let mut command = std::process::Command::new("/proc/self/exe");
    command
        .args(&hello.args)
        .current_dir(&hello.cwd)
        // An ordinary `hrafnar` from here on, one level deeper.
        .env_remove(broker::client::ENV)
        .env(broker::DEPTH_ENV, (caller.depth + 1).to_string())
        // Where it came from, stamped from the registration rather than from
        // anything in the request, so whatever it records names its parent
        // run, and in the same store as that parent.
        .env(broker::PARENT_ENV, caller.run_id.as_str());
    let (runs, launches) = broker::lineage_for(caller);
    command
        .env(broker::ANCESTOR_RUNS_ENV, runs)
        .env(broker::ANCESTOR_LAUNCHES_ENV, launches);
    match data_base {
        Some(base) => command.env(broker::DATA_ENV, base),
        None => command.env_remove(broker::DATA_ENV),
    };
    match hello.deadline {
        Some(at) => command.env(broker::DEADLINE_ENV, at.to_string()),
        None => command.env_remove(broker::DEADLINE_ENV),
    };
    command
        .process_group(0)
        .stdin(std::process::Stdio::from(stdin))
        .stdout(std::process::Stdio::from(stdout))
        .stderr(std::process::Stdio::from(stderr));
    let spawned = command.spawn();
    // The command holds the caller's stdio now; this process keeps no copy,
    // so the caller's pipes end when the command's side of them does.
    drop(command);
    let child = match spawned {
        Ok(child) => child,
        Err(e) => return failed(format!("could not start hrafnar: {e}")),
    };
    // Settles `exit_unconfirmed` on every path out that does not reach a
    // confirmed wait, a panic included.
    let mut confirmed = Unconfirmed(Some(caller));
    let status = run_to_exit(child, scope.subscribe(), signals, SIGNAL_GRACE).await;
    match status {
        Ok(status) => {
            // Reaped: it can admit nothing more.
            confirmed.0 = None;
            use std::os::unix::process::ExitStatusExt;
            Reply {
                stderr: String::new(),
                code: status
                    .code()
                    .or_else(|| status.signal().map(|s| 128 + s))
                    .unwrap_or(1),
            }
        }
        // Its exit was never observed, so it may still be running and still
        // admit nested launches under this caller; the guard says so.
        Err(e) => failed(format!("lost track of hrafnar: {e}")),
    }
}

/// Wait for `child`, the leader of its own process group, to exit, and
/// reap it. If `stop` is set first, the group is signalled SIGINT, then
/// SIGTERM, then SIGKILL, `grace` apart, and once the leader has exited what
/// is left of the group is killed before the leader is reaped.
///
/// The leader's exit is watched without reaping it, so its pid, which is
/// the group's id, stays reserved until after the last group signal: no
/// other group can have taken the number by then.
///
/// Until then, each signal in `signals` goes to the leader alone, as a
/// signal to a direct call's pid would: the command stops what it started
/// itself.
async fn run_to_exit(
    child: std::process::Child,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut signals: broker::Signals,
    grace: Duration,
) -> std::io::Result<std::process::ExitStatus> {
    let pid = child.id();
    let leader = Leader(Some(child));
    let mut exited = exit_watch(pid);
    loop {
        tokio::select! {
            biased;
            _ = exited.0.wait_for(|e| *e) => return leader.reap(),
            // A signal already passed on goes before a stop seen with it.
            Some(sig) = signals.recv() => leader.signal_leader(sig),
            _ = stop.wait_for(|s| *s) => break,
        }
    }
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGKILL] {
        leader.signal(sig);
        // Signals passed on still reach the leader through the graces, so
        // the caller can force its exit sooner than the escalation would.
        let until = (sig != libc::SIGKILL).then(|| tokio::time::Instant::now() + grace);
        let done = loop {
            tokio::select! {
                biased;
                _ = exited.0.wait_for(|e| *e) => break true,
                Some(sig) = signals.recv() => leader.signal_leader(sig),
                () = sleep_until(until) => break false,
            }
        };
        if done {
            break;
        }
    }
    // The leader is gone but not reaped; the rest of its group goes first.
    leader.signal(libc::SIGKILL);
    leader.reap()
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Set once `pid`, our child, has exited, without reaping it: through its
/// pidfd, or, with no pidfd to be had, `waitid` with `WNOWAIT` on a blocking
/// thread. Set as well if neither can watch it, so nothing waits forever.
struct ExitWatch(
    tokio::sync::watch::Receiver<bool>,
    tokio::task::JoinHandle<()>,
);

impl Drop for ExitWatch {
    fn drop(&mut self) {
        self.1.abort();
    }
}

fn exit_watch(pid: u32) -> ExitWatch {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let task = match pidfd_watch(pid) {
        Ok(pidfd) => tokio::spawn(async move {
            let _ = pidfd.readable().await;
            let _ = tx.send(true);
        }),
        Err(_) => tokio::task::spawn_blocking(move || {
            let _ = wait_exited(pid);
            let _ = tx.send(true);
        }),
    };
    ExitWatch(rx, task)
}

fn pidfd_watch(pid: u32) -> std::io::Result<AsyncFd<OwnedFd>> {
    let pidfd = crate::process::pidfd_open(pid)?;
    // SAFETY: the `OwnedFd` moves into the `AsyncFd` and is closed only when
    // it drops, so it names the same pidfd for the `AsyncFd`'s whole life.
    unsafe { AsyncFd::register_with_interest(pidfd, tokio::io::Interest::READABLE) }
        .map_err(|e| std::io::Error::other(e.to_string()))
}

/// Block until `pid`, our child, has exited, leaving it unreaped.
fn wait_exited(pid: u32) -> std::io::Result<()> {
    let id = libc::id_t::try_from(pid).map_err(std::io::Error::other)?;
    loop {
        // SAFETY: zeroed siginfo is a valid out buffer for waitid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid on our own child into a live buffer.
        let ret = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if ret == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// The relayed command, leader of its own process group. Dropped unreaped
/// (a panic, an abort), its group is killed and it is reaped, so nothing it
/// left keeps the caller's stdio and no zombie stays behind.
struct Leader(Option<std::process::Child>);

impl Leader {
    /// Signal the whole group. Only while the leader is unreaped, so its pid
    /// still names this group.
    fn signal(&self, sig: libc::c_int) {
        if let Some(pgid) = self
            .0
            .as_ref()
            .and_then(|c| libc::pid_t::try_from(c.id()).ok())
        {
            // SAFETY: signalling a group whose leader is our unreaped child.
            unsafe { libc::killpg(pgid, sig) };
        }
    }

    /// Signal the leader alone, while it is unreaped.
    fn signal_leader(&self, sig: libc::c_int) {
        if let Some(pid) = self
            .0
            .as_ref()
            .and_then(|c| libc::pid_t::try_from(c.id()).ok())
        {
            // SAFETY: signalling our own unreaped child.
            unsafe { libc::kill(pid, sig) };
        }
    }

    /// Reap the leader, which has exited, so this does not block.
    fn reap(mut self) -> std::io::Result<std::process::ExitStatus> {
        match self.0.take() {
            Some(mut child) => child.wait(),
            None => Err(std::io::Error::other("already reaped")),
        }
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
        if let Some(mut child) = self.0.take() {
            let _ = child.wait();
        }
    }
}

/// Marks its caller's request as ended unconfirmed when dropped armed.
struct Unconfirmed<'a>(Option<&'a Caller>);

impl Drop for Unconfirmed<'_> {
    fn drop(&mut self) {
        if let Some(caller) = self.0 {
            caller.exit_unconfirmed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use tokio::sync::watch;

    use std::os::unix::process::{CommandExt, ExitStatusExt};

    /// A shell leading its own group, the way a relayed command is started,
    /// running `script`, which reports a helper's pid on its first line.
    fn group_with_helper(script: &str) -> (std::process::Child, u32) {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("sh");
        let mut stdout = child.stdout.take().expect("stdout");
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while stdout.read(&mut byte).expect("read") == 1 && byte[0] != b'\n' {
            line.push(byte[0]);
        }
        let helper = String::from_utf8(line)
            .expect("utf8")
            .trim()
            .parse()
            .expect("pid");
        (child, helper)
    }

    /// A refusal reworded with a note keeps its type and its kind; any
    /// other error reworded stays untyped.
    #[test]
    fn reword_keeps_a_refusal_and_nothing_else() {
        let refusal = crate::launches::Refusal {
            reason: crate::launches::RefusalReason::RequiredNestedBrokerUnavailable,
            detail: None,
            harness_version: None,
        };
        let refused: anyhow::Error = Refused {
            refusal: refusal.clone(),
            message: "no broker".into(),
        }
        .into();
        let noted = reword(&refused, format!("{refused:#}\n  Nothing was sent."));
        assert_eq!(format!("{noted:#}"), "no broker\n  Nothing was sent.");
        assert_eq!(
            noted.downcast_ref::<Refused>().map(|r| &r.refusal),
            Some(&refusal)
        );
        let plain = reword(&anyhow::anyhow!("other"), "other, noted".into());
        assert!(plain.downcast_ref::<Refused>().is_none());
    }

    /// A broker that cannot start because its socket path is too long says
    /// so in the refusal, through the io error and the context around it.
    #[test]
    fn a_socket_path_too_long_is_classified() {
        let lifecycle = Lifecycle::default();
        let long = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join("d".repeat(120));
        let data = crate::data::DataDir::at(long.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = runtime
            .block_on(async { start(&data, &lifecycle, crate::config::Nested::Required) })
            .err()
            .expect("refused");
        let refused = err.downcast_ref::<Refused>().expect("typed");
        assert_eq!(
            refused.refusal.detail,
            Some(crate::launches::RefusalDetail::SocketPathTooLong)
        );
        assert!(format!("{err:#}").contains("socket path too long"));
        // An error is printed as `{:?}` (`exit::error_text`): the cause chain
        // must reach it unflattened.
        assert!(format!("{err:?}").contains("Caused by:"), "{err:?}");
        let _ = std::fs::remove_dir_all(long);
    }

    fn no_signals() -> broker::Signals {
        tokio::sync::mpsc::unbounded_channel().1
    }

    /// A signal passed on by the client reaches the leader alone: the leader
    /// exits on it, its helper in the same group does not get it.
    #[tokio::test]
    async fn a_passed_on_signal_reaches_the_leader_alone() {
        let (child, helper) = group_with_helper("sleep 60 >/dev/null & echo $!; wait");
        let (_stop, stop_rx) = watch::channel(false);
        let (signals, received) = tokio::sync::mpsc::unbounded_channel();
        signals.send(libc::SIGTERM).expect("open");
        let status = tokio::time::timeout(
            Duration::from_secs(10),
            run_to_exit(child, stop_rx, received, Duration::from_secs(5)),
        )
        .await
        .expect("the leader exits on the signal")
        .expect("reaped");
        assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
        assert!(alive(helper), "the group was not signalled");
        // SAFETY: cleaning up the helper this test started.
        unsafe { libc::kill(libc::pid_t::try_from(helper).expect("pid"), libc::SIGKILL) };
    }

    /// Being stopped, a leader that ignores the group SIGINT would sit out
    /// the whole grace; a signal passed on meanwhile still reaches it, so the
    /// caller can force the exit.
    #[tokio::test]
    async fn a_passed_on_signal_reaches_the_leader_through_a_stop() {
        let (child, _) = group_with_helper("trap '' INT; echo $$; exec sleep 60");
        let (stop, stop_rx) = watch::channel(false);
        let _ = stop.send(true);
        let (signals, received) = tokio::sync::mpsc::unbounded_channel();
        let forced = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            signals.send(libc::SIGTERM).expect("open");
            signals
        });
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            run_to_exit(child, stop_rx, received, Duration::from_secs(30)),
        )
        .await
        .expect("forced well inside the grace")
        .expect("reaped");
        assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
        drop(forced.await);
    }

    fn alive(pid: u32) -> bool {
        // A zombie still answers kill(0), so read its state.
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            !stat
                .rsplit(')')
                .next()
                .unwrap_or("")
                .trim_start()
                .starts_with('Z')
        })
    }

    /// Stopped, the leader exits on the first SIGINT, well inside its grace,
    /// while its helper ignores SIGINT and SIGTERM. Only the group kill
    /// after the leader's exit can end the helper, and it does, before the
    /// leader is reaped.
    #[tokio::test]
    async fn a_stopped_command_takes_its_group_with_it() {
        let (child, helper) = group_with_helper(
            "trap '' INT TERM; sleep 60 >/dev/null & echo $!; trap - INT TERM; wait",
        );
        assert!(alive(helper));
        let (stop, stop_rx) = watch::channel(false);
        let _ = stop.send(true);
        let status = tokio::time::timeout(
            Duration::from_secs(10),
            run_to_exit(child, stop_rx, no_signals(), Duration::from_secs(8)),
        )
        .await
        .expect("the leader exits on SIGINT, before any grace runs out")
        .expect("reaped");
        assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
        for _ in 0..100 {
            if !alive(helper) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the helper outlived its group's stop");
    }

    /// The fallback watch sees a child exit and leaves it to be reaped with
    /// its real status.
    #[tokio::test]
    async fn the_fallback_watch_sees_an_exit_without_reaping_it() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 3"])
            .spawn()
            .expect("sh");
        let pid = child.id();
        tokio::task::spawn_blocking(move || wait_exited(pid))
            .await
            .expect("thread")
            .expect("watched");
        assert_eq!(child.wait().expect("reaped").code(), Some(3));
    }

    /// A command that exits on its own is just reaped: nothing it left in
    /// its group is killed, as with a direct call.
    #[tokio::test]
    async fn a_command_that_exits_on_its_own_is_just_reaped() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 60 >/dev/null 2>&1 & echo $!"])
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("sh");
        let mut stdout = child.stdout.take().expect("stdout");
        let mut text = String::new();
        stdout.read_to_string(&mut text).expect("read");
        let helper: u32 = text.trim().parse().expect("pid");
        let (_stop, stop_rx) = watch::channel(false);
        let status = run_to_exit(child, stop_rx, no_signals(), Duration::from_secs(5))
            .await
            .expect("reaped");
        assert!(status.success());
        assert!(alive(helper), "a normal exit kills nothing");
        // SAFETY: cleaning up the helper this test started.
        unsafe { libc::kill(libc::pid_t::try_from(helper).expect("pid"), libc::SIGKILL) };
    }
}
