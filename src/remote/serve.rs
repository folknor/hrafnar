//! `hrafnar __serve`: the far end of `-H`, started by ssh on the host the
//! command runs on.
//!
//! Synchronous and threaded, dispatched before any runtime, like the keeper:
//! it does nothing but move bytes and watch two things, its client and the
//! command it runs. The command is an ordinary `hrafnar` child, which owns
//! everything a command on this host owns; this process gives it the
//! request, relays what it prints, passes its client's signals on, and tells
//! it through the lifeline when the client is gone.
//!
//! Its threads, so no wait can hold up another:
//!
//! - a reader of client frames, which only ever reads;
//! - one writer to the client, fed by a bounded queue, which writes whole
//!   frames;
//! - a pump for each of the command's stdout and stderr. Once the client is
//!   gone they drain the command's pipes and drop what they read, so a
//!   writer stuck on a dead link can never stall the command on its own
//!   output while it is being stopped;
//! - a waiter for the command's exit, and one for its readiness;
//! - this one, which owns the decisions: signals, heartbeats, the caller's
//!   loss, and the final `Exit`.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::{CALLER_SILENCE, CHUNK, Exit, Frame, HEARTBEAT, Hello, Kind, SERVED_ENV, Served};

/// How long the client has to send its `Hello` once greeted.
const HELLO_WAIT: Duration = Duration::from_secs(60);

/// How long the command's output pipes may stay open after it exits (a
/// process it left behind holding them) before the `Exit` goes anyway,
/// marked incomplete.
const DRAIN_WAIT: Duration = Duration::from_secs(5);

/// How long the final frames may take to go out.
const FINAL_WAIT: Duration = Duration::from_secs(10);

/// How often the loop looks at the clock, so a silence is acted on close to
/// `CALLER_SILENCE` and not a whole heartbeat later.
const TICK: Duration = Duration::from_secs(1);

/// The gap between two signals passed to the command: two sent together can
/// reach it as one, and a second must count as a second.
const SIGNAL_GAP: Duration = Duration::from_millis(250);

enum Event {
    Frame(Frame),
    /// The client's stream ended, cleanly or not.
    ClientGone,
    /// The command has its signal handling in place.
    Ready,
    Exited(std::process::ExitStatus),
}

/// A copy of one of this process's descriptors, closed on exec so nothing the
/// command starts holds the ssh channel open.
fn own(fd: libc::c_int) -> Option<std::fs::File> {
    // SAFETY: duplicating a descriptor of this process.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    // SAFETY: a descriptor just made, owned here alone.
    (copy >= 0).then(|| unsafe { std::fs::File::from_raw_fd(copy) })
}

/// Serve one command; the process's exit status.
pub fn main() -> i32 {
    let (Some(input), Some(output)) = (own(0), own(1)) else {
        return 1;
    };
    // The originals are ssh's; nothing started here may keep them.
    // SAFETY: setting close-on-exec on this process's own descriptors.
    unsafe {
        for fd in [0, 1, 2] {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    let (out, writer) = writer(output);
    // Greeted first, newline-led, so noise a login script left unterminated
    // cannot run into it.
    let _ = out.send(Outgoing::Greeting(format!("\n{}\n", super::greeting())));
    let (events, inbox) = mpsc::channel();
    reader(input, events.clone());
    let code = match inbox.recv_timeout(HELLO_WAIT) {
        Ok(Event::Frame(frame)) if frame.kind == Kind::Hello => match frame.decode::<Hello>() {
            Ok(hello) => serve(&hello, &out, &events, &inbox),
            Err(e) => refuse(&out, "", &format!("{e}"), 1),
        },
        _ => 1,
    };
    drop(out);
    let _ = join_within(writer, FINAL_WAIT);
    code
}

/// What goes to the client: frames, and the greeting before any of them.
enum Outgoing {
    Frame(Frame),
    Greeting(String),
}

type Out = mpsc::SyncSender<Outgoing>;

fn send(out: &Out, frame: Frame) {
    let _ = out.send(Outgoing::Frame(frame));
}

/// The one writer to the client. A failed write ends delivery: what is
/// queued after it is dropped.
fn writer(mut to: std::fs::File) -> (Out, std::thread::JoinHandle<bool>) {
    let (tx, rx) = mpsc::sync_channel::<Outgoing>(64);
    let handle = std::thread::spawn(move || {
        let mut broken = false;
        for item in rx {
            if broken {
                continue;
            }
            let written = match item {
                Outgoing::Frame(frame) => frame.write_to(&mut to),
                Outgoing::Greeting(line) => to.write_all(line.as_bytes()).and_then(|()| to.flush()),
            };
            broken = written.is_err();
        }
        true
    });
    (tx, handle)
}

fn reader(mut from: std::fs::File, events: mpsc::Sender<Event>) {
    std::thread::spawn(move || {
        loop {
            match Frame::read_from(&mut from) {
                Ok(Some(frame)) => {
                    if events.send(Event::Frame(frame)).is_err() {
                        return;
                    }
                }
                Ok(None) | Err(_) => {
                    let _ = events.send(Event::ClientGone);
                    return;
                }
            }
        }
    });
}

fn refuse(out: &Out, submission: &str, why: &str, code: i32) -> i32 {
    send(
        out,
        Frame::new(Kind::Stderr, format!("error: {why}\n").into_bytes()),
    );
    send(
        out,
        Frame::json(
            Kind::Exit,
            &Exit {
                code,
                settled: None,
                admitted: None,
                complete: true,
                submission: submission.to_owned(),
            },
        ),
    );
    0
}

fn serve(
    hello: &Hello,
    out: &Out,
    events: &mpsc::Sender<Event>,
    inbox: &mpsc::Receiver<Event>,
) -> i32 {
    let host = crate::config::hostname().to_string();
    let nonce = hello.submission.as_str();
    // A deadline gone before the request was taken runs nothing at all.
    if hello.deadline_ms == Some(0) {
        return refuse(
            out,
            nonce,
            "the deadline passed before this host took the command. Nothing was started.",
            crate::exit::CommandExit::DeadlinePassed.code(),
        );
    }
    let dir = match workdir(hello, &host) {
        Ok((dir, note)) => {
            if let Some(note) = note {
                send(out, Frame::new(Kind::Stderr, note.into_bytes()));
            }
            dir
        }
        Err(why) => return refuse(out, nonce, &why, crate::exit::CommandExit::Failed.code()),
    };
    // Where the command runs is where this process reads its record from:
    // a relative data directory resolves the same way for both.
    if let Err(e) = std::env::set_current_dir(&dir) {
        return refuse(
            out,
            nonce,
            &format!("cannot enter {}: {e}", dir.display()),
            1,
        );
    }
    let (Ok((lifeline_read, lifeline_write)), Ok((ready_read, ready_write))) = (pipe(), pipe())
    else {
        return refuse(out, nonce, "could not make the command's pipes", 1);
    };
    let served = Served {
        submission: hello.submission.clone(),
        launch: hello.launch.clone(),
        claude_code_session: hello.claude_code_session.clone(),
        caller: hello.caller.clone(),
        origin_host: hello.origin_host.clone(),
        lifeline: lifeline_read.as_raw_fd(),
        ready: ready_write.as_raw_fd(),
    };
    let mut command = std::process::Command::new("/proc/self/exe");
    command
        .args(&hello.args)
        // The command runs as if typed on this host, and these describe the
        // connection it came over, not the host. A harness reads them as
        // "this is an ssh login": agy 1.6.1 then keeps its login in a file
        // store of its own instead of the keyring it was signed in to, and
        // reports itself signed out.
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_TTY")
        .env(
            SERVED_ENV,
            serde_json::to_string(&served).unwrap_or_default(),
        )
        .process_group(0)
        .stdin(if hello.stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // The two ends the command keeps stay open across its exec; every other
    // descriptor of this process is closed on exec.
    let keep = [lifeline_read.as_raw_fd(), ready_write.as_raw_fd()];
    // SAFETY: fcntl only, which is async-signal-safe, between fork and exec.
    unsafe {
        command.pre_exec(move || {
            for fd in keep {
                libc::fcntl(fd, libc::F_SETFD, 0);
            }
            Ok(())
        });
    }
    // The deadline as this host's clock reckons it, from the time left when
    // the client sent it: measured once, here.
    if let Some(ms) = hello.deadline_ms {
        let at = crate::deadline::monotonic_ns().saturating_add(ms.saturating_mul(1_000_000));
        command.env(crate::broker::DEADLINE_ENV, at.to_string());
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            return refuse(
                out,
                nonce,
                &format!("could not start hrafnar on {host}: {e}"),
                1,
            );
        }
    };
    // The command holds its ends now; this process keeps only the write end
    // of the lifeline, so its own death closes it too.
    drop(lifeline_read);
    drop(ready_write);
    let mut lifeline = Some(lifeline_write);
    let pid = libc::pid_t::try_from(child.id()).unwrap_or(0);
    if let (Some(text), Some(mut stdin)) = (hello.stdin.clone(), child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = stdin.write_all(text.as_bytes());
        });
    }
    let lost = Arc::new(AtomicBool::new(false));
    let pumps = [
        child
            .stdout
            .take()
            .map(|s| pump(s, Kind::Stdout, out.clone(), Arc::clone(&lost))),
        child
            .stderr
            .take()
            .map(|s| pump(s, Kind::Stderr, out.clone(), Arc::clone(&lost))),
    ];
    let waiter = events.clone();
    std::thread::spawn(move || {
        if let Ok(status) = child.wait() {
            let _ = waiter.send(Event::Exited(status));
        }
    });
    let readiness = events.clone();
    std::thread::spawn(move || {
        let mut file = std::fs::File::from(ready_read);
        let mut byte = [0u8; 1];
        // A byte once its handlers are in place; EOF if it exits first.
        if matches!(file.read(&mut byte), Ok(1)) {
            let _ = readiness.send(Event::Ready);
        }
    });

    let mut heard = Instant::now();
    let mut beat = Instant::now();
    let mut last_seq = 0;
    let mut ready = false;
    // Signals for the command, held until it can take them, and then passed
    // on one at a time.
    let mut pending: std::collections::VecDeque<i32> = std::collections::VecDeque::new();
    let mut last_signal: Option<Instant> = None;
    let lose = |lifeline: &mut Option<OwnedFd>| {
        lost.store(true, Ordering::SeqCst);
        *lifeline = None;
    };
    let status = loop {
        if ready
            && !pending.is_empty()
            && last_signal.is_none_or(|at| at.elapsed() >= SIGNAL_GAP)
            && let Some(signal) = pending.pop_front()
        {
            if pid > 0 {
                // To the leader only: the command's own supervisor turns it
                // into a recorded stop of what it runs.
                // SAFETY: signalling the child this process started.
                unsafe { libc::kill(pid, signal) };
            }
            last_signal = Some(Instant::now());
        }
        let wait = if pending.is_empty() || !ready {
            TICK
        } else {
            SIGNAL_GAP
        };
        match inbox.recv_timeout(wait) {
            Ok(Event::Frame(frame)) => match frame.kind {
                Kind::ClientHeartbeat if frame.payload.is_empty() => heard = Instant::now(),
                Kind::Signal => {
                    if let Ok(signal) = frame.decode::<super::Signal>() {
                        heard = Instant::now();
                        if signal.seq > last_seq
                            && crate::broker::wire::FORWARDED.contains(&signal.signal)
                        {
                            last_seq = signal.seq;
                            pending.push_back(signal.signal);
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Ready) => ready = true,
            Ok(Event::ClientGone) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                lose(&mut lifeline);
            }
            Ok(Event::Exited(status)) => break status,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if lifeline.is_some() && heard.elapsed() >= CALLER_SILENCE {
            lose(&mut lifeline);
        }
        if beat.elapsed() >= HEARTBEAT {
            beat = Instant::now();
            let _ = out.try_send(Outgoing::Frame(Frame::new(
                Kind::ServerHeartbeat,
                Vec::new(),
            )));
        }
    };
    drop(lifeline);
    let mut complete = true;
    for pump in pumps.into_iter().flatten() {
        complete &= join_within(pump, DRAIN_WAIT).unwrap_or(false);
    }
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    let (settled, admitted) = evidence(hello);
    send(
        out,
        Frame::json(
            Kind::Exit,
            &Exit {
                code,
                settled,
                admitted,
                complete,
                submission: hello.submission.clone(),
            },
        ),
    );
    0
}

/// What the launch's record says, when the request was a launch: whether
/// the record under its id is this submission's, and whether its seal
/// certifies everything it started over. `None` where the record could not
/// be read: that is not evidence either way.
fn evidence(hello: &Hello) -> (Option<bool>, Option<bool>) {
    let Some(name) = &hello.launch else {
        return (None, None);
    };
    let Ok(id) = crate::launches::LaunchId::try_from(name.id.clone()) else {
        return (Some(false), Some(false));
    };
    let data = crate::data::DataDir::process();
    let admitted = match crate::launches::read_receipt(data, &id) {
        Ok(None) => Some(false),
        Ok(Some(receipt)) => {
            Some(receipt.tags.submission.as_deref() == Some(hello.submission.as_str()))
        }
        Err(_) => None,
    };
    let settled = match admitted {
        Some(true) => match crate::launches::read_seal(data, &id) {
            Ok(seal) => Some(seal.is_some_and(|s| s.certifies())),
            Err(_) => None,
        },
        Some(false) => Some(false),
        None => None,
    };
    (settled, admitted)
}

/// Where the command runs: the caller's directory as the same path here.
/// When that is missing, only a command that selects its project from the
/// directory or is given a relative `-C` needs it, and is refused, unless `-C`
/// names the project without it (a registered name or an absolute path) or it
/// is `list`, which shows the global layer alone outside a project. One whose project comes
/// from a record, and one that acts on the whole host, run from the home
/// here instead, saying so.
fn workdir(hello: &Hello, host: &str) -> Result<(std::path::PathBuf, Option<String>), String> {
    let cwd = std::path::PathBuf::from(&hello.cwd);
    if cwd.is_dir() {
        return Ok((cwd, None));
    }
    let argv = std::iter::once("hrafnar".to_owned()).chain(hello.args.iter().cloned());
    let parsed = <crate::cli::Cli as clap::Parser>::try_parse_from(argv).ok();
    let listing = parsed
        .as_ref()
        .filter(|cli| cli.project.is_none())
        .is_some_and(|cli| matches!(cli.command, Some(crate::cli::Command::List { .. })));
    let named = parsed
        .as_ref()
        .and_then(|cli| cli.project.as_deref())
        .is_some_and(|sel| {
            !(sel == "." || sel == ".." || sel.starts_with("./") || sel.starts_with("../"))
        });
    // A relative `-C` read from the home would name another project.
    let needs_dir = parsed.as_ref().is_none_or(|cli| {
        cli.project_scope() == crate::cli::ProjectScope::Selected
            || (cli.project.is_some() && !named)
    });
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    match home {
        Some(home) if listing || named || !needs_dir => Ok((
            home.clone(),
            Some(format!(
                "note: {} does not exist on {host}; running from {}\n",
                hello.cwd,
                home.display()
            )),
        )),
        _ => Err(format!(
            "{} does not exist on {host}: name the project there with -C. Nothing was started.",
            hello.cwd
        )),
    }
}

/// A pipe, both ends closed on exec; the ends the command keeps are opened
/// for it alone, between fork and exec.
fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 into a live two-element array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just made and are owned here.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Relay one of the command's streams as frames until it ends; `true` when
/// it ended cleanly with everything relayed. Once the client is gone it
/// keeps draining, so the command never blocks on its output.
fn pump(
    mut from: impl Read + Send + 'static,
    kind: Kind,
    out: Out,
    lost: Arc<AtomicBool>,
) -> std::thread::JoinHandle<bool> {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; CHUNK];
        let mut whole = true;
        loop {
            match from.read(&mut buf) {
                Ok(0) => return whole,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return false,
                Ok(n) => {
                    if lost.load(Ordering::SeqCst) {
                        whole = false;
                    } else {
                        send(&out, Frame::new(kind, buf[..n].to_vec()));
                    }
                }
            }
        }
    })
}

/// Wait for `handle` at most `bound`: its result, or `None` for a thread
/// still running, which is left behind.
fn join_within<T>(handle: std::thread::JoinHandle<T>, bound: Duration) -> Option<T> {
    let started = Instant::now();
    while !handle.is_finished() {
        if started.elapsed() >= bound {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.join().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(cwd: &str, args: &[&str]) -> Hello {
        Hello {
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            cwd: cwd.to_owned(),
            stdin: None,
            deadline_ms: None,
            submission: "n".into(),
            launch: None,
            claude_code_session: None,
            caller: None,
            origin_host: "here".into(),
        }
    }

    /// A missing directory refuses only what selects its project from it.
    #[test]
    fn a_missing_directory_refuses_only_what_needs_it() {
        let gone = "/nonexistent/hrafnar/project";
        for needs in [
            &[][..],
            &["init"],
            &["sessions"],
            &["-C", "./rel"],
            &["ps", "-C", "."],
            &["list", "-C", "./rel"],
        ] {
            assert!(workdir(&hello(gone, needs), "h").is_err(), "{needs:?}");
        }
        if std::env::var_os("HOME").is_some() {
            for fine in [
                &["list"][..],
                &["-C", "registered"],
                &["sessions", "--launch", "x"],
                &["ps"],
                &["ps", "-C", "registered"],
                &["message", "s"],
            ] {
                let (_, note) = workdir(&hello(gone, fine), "h").expect("runs from home");
                assert!(
                    note.is_some_and(|n| n.contains("does not exist")),
                    "{fine:?}"
                );
            }
        }
    }
}
