//! The calling end of `-H HOST`: hand the command to `hrafnar __serve` on
//! HOST over one ssh connection, relay what it prints, and report how it
//! ended (see `remote` for the contract).
//!
//! Signals follow the nested relay's rules (`broker::client`): the first two
//! go to the command, the second also starting the wait for its forced exit,
//! and a third gives up. Before the `Hello` is sent nothing has started, so a
//! signal, the deadline or a failure there ends this process with nothing
//! to report but itself. After it, any ending of a launch without its `Exit`
//! is an unknown outcome, exit 3.

use std::os::unix::process::CommandExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{CALLER_SILENCE, Exit, Frame, GREETING, HEARTBEAT, Hello, Kind, LaunchName, MISSING};
use crate::cli::{Cli, Command};
use crate::deadline::Deadline;
use crate::exit::CommandExit;

/// The program run as ssh: `HRAFNAR_SSH` when set, so a wrapper of the
/// operator's own (or a test's stand-in) can carry the connection.
pub const SSH_ENV: &str = "HRAFNAR_SSH";

/// What the far login shell runs. Its only syntax is `exec /bin/sh -c '...'`,
/// which every shell parses alike, so the far user's shell does not matter.
/// It finds hrafnar on the PATH, else in `~/.cargo/bin`, which it then adds
/// to the PATH so nested calls and hooks there find it too; else it says so
/// in a line the client knows.
const REMOTE_COMMAND: &str = "exec /bin/sh -c 'if command -v hrafnar >/dev/null 2>&1; then exec hrafnar __serve; fi; if [ -x \"$HOME/.cargo/bin/hrafnar\" ]; then PATH=\"$PATH:$HOME/.cargo/bin\"; export PATH; exec \"$HOME/.cargo/bin/hrafnar\" __serve; fi; printf \"\\nhrafnar-serve-missing\\n\"; exit 127'";

/// How much a login script may print before the greeting.
const GREETING_LIMIT: usize = 64 * 1024;

/// How long connecting and being greeted may take.
const GREETING_WAIT: Duration = Duration::from_secs(60);

/// How long ssh gets to go once it is no longer wanted.
const SSH_EXIT_WAIT: Duration = Duration::from_secs(5);

/// Run `cli` on `host`; whatever this returns has been said.
pub async fn run(cli: &Cli, host: &str, deadline: Option<Deadline>) -> CommandExit {
    let mut signals = match crate::broker::client::signals() {
        Ok(signals) => signals,
        Err(e) => {
            errln!("{}", crate::exit::error_text(&e.into()));
            return CommandExit::Failed;
        }
    };
    let exit = match connect_and_run(cli, host, deadline, &mut signals).await {
        Ok(exit) => {
            let (exit, undelivered) = crate::out::settle(Ok(exit));
            if let Some(e) = undelivered {
                crate::out::post(&format!("error: writing to stdout failed: {e}\n"));
            }
            exit.unwrap_or(CommandExit::Failed)
        }
        Err(e) => {
            crate::out::post(&format!("{}\n", crate::exit::error_text(&e)));
            CommandExit::Failed
        }
    };
    // What the far command said last, however slow this stderr's reader,
    // or until a signal.
    tokio::select! {
        () = crate::out::drained() => {}
        Some(_) = signals.recv() => {}
    }
    exit
}

/// Whether this command reads its instructions from stdin: a run or a
/// message, dry runs included.
fn reads_stdin(cli: &Cli) -> bool {
    matches!(cli.command, None | Some(Command::Message { .. }))
}

/// Whether it is a launch: a run or a message that is sent.
pub(crate) fn launches(cli: &Cli) -> bool {
    match &cli.command {
        Some(Command::Message { dry_run, .. }) => !dry_run,
        Some(_) => false,
        None => !cli.dry_run,
    }
}

async fn connect_and_run(
    cli: &Cli,
    host: &str,
    deadline: Option<Deadline>,
    signals: &mut tokio::sync::mpsc::UnboundedReceiver<i32>,
) -> anyhow::Result<CommandExit> {
    if !super::valid_host(host) {
        anyhow::bail!("-H {host}: not a host ssh can be given");
    }
    if std::env::var_os(crate::project::PIN_ENV).is_some_and(|v| !v.is_empty()) {
        anyhow::bail!(
            "-H cannot be used under {}: the file it pins is on this host",
            crate::project::PIN_ENV
        );
    }
    let args = crate::cli::strip_host(std::env::args_os().skip(1))?;
    let cwd = std::env::current_dir()?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("the working directory is not UTF-8, so -H cannot name it"))?;

    // Everything the far end needs is gathered first, so a stop here starts
    // nothing anywhere.
    let stdin = if reads_stdin(cli) {
        tokio::select! {
            read = read_stdin() => read?,
            Some(signal) = signals.recv() => return Ok(CommandExit::Signalled(signal)),
            () = expired(deadline) => return Ok(passed_before_sending()),
        }
    } else {
        None
    };
    let launch = if launches(cli) {
        Some(match &cli.launch_id {
            Some(id) => LaunchName {
                id: crate::launches::LaunchId::try_from(id.clone())?.to_string(),
                supplied: true,
            },
            None => {
                let id = crate::launches::LaunchId::mint().to_string();
                errln!("launch: {id}");
                LaunchName {
                    id,
                    supplied: false,
                }
            }
        })
    } else {
        None
    };
    let claude_code_session = std::env::var(crate::launches::Tags::SESSION_VAR)
        .ok()
        .filter(|id| crate::harness::SessionId::is_safe(id));
    let caller = resolve_caller(launch.as_ref(), claude_code_session.as_deref());
    let submission = crate::ids::generate_uuid();

    let ssh = std::env::var_os(SSH_ENV)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "ssh".into());
    let mut command = std::process::Command::new(ssh);
    command
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "RequestTTY=no",
            "-o",
            "RemoteCommand=none",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=8",
            "--",
            host,
            REMOTE_COMMAND,
        ])
        // In a process group of its own, so a terminal's Ctrl-C reaches this
        // process alone, which passes it on as a frame.
        .process_group(0)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("could not run ssh: {e}"))?;
    let to_far = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("ssh has no stdin"))?;
    let mut from_far = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("ssh has no stdout"))?;

    let greeted = tokio::select! {
        greeted = tokio::time::timeout(GREETING_WAIT, greeting(&mut from_far)) => greeted,
        Some(signal) = signals.recv() => {
            end_ssh(&mut child).await;
            return Ok(CommandExit::Signalled(signal));
        }
        () = expired(deadline) => {
            end_ssh(&mut child).await;
            return Ok(passed_before_sending());
        }
    };
    let rest = match greeted {
        Ok(Ok(Greeted::Build { line, rest })) => {
            let ours = super::greeting();
            if line != ours {
                end_ssh(&mut child).await;
                anyhow::bail!(
                    "{host} runs another hrafnar build ({}) than this one ({}): install the \
                     same build there. Nothing was sent.",
                    line.trim_start_matches(GREETING).trim(),
                    ours.trim_start_matches(GREETING).trim()
                );
            }
            rest
        }
        Ok(Ok(Greeted::Missing)) => {
            end_ssh(&mut child).await;
            anyhow::bail!("{host} has no hrafnar on its PATH or in ~/.cargo/bin. Nothing was sent.")
        }
        Ok(Ok(Greeted::Nothing) | Err(_)) => {
            // ssh has said all it will, or is still talking: ended either
            // way, its status read within a bound.
            let status = match tokio::time::timeout(SSH_EXIT_WAIT, child.wait()).await {
                Ok(Ok(status)) => status.code(),
                _ => {
                    end_ssh(&mut child).await;
                    None
                }
            };
            anyhow::bail!(match status {
                Some(255) => format!(
                    "could not reach {host} over ssh (it exited 255, saying why above). \
                     Nothing was sent."
                ),
                Some(code) => format!(
                    "{host} did not answer as hrafnar does (ssh exited {code}). Nothing was sent."
                ),
                None => format!("{host} did not answer as hrafnar does. Nothing was sent."),
            })
        }
        Err(_) => {
            end_ssh(&mut child).await;
            anyhow::bail!(
                "{host} did not answer within {}s. Nothing was sent.",
                GREETING_WAIT.as_secs()
            )
        }
    };

    let deadline_ms = match deadline {
        Some(d) => {
            let left = d.remaining();
            if left.is_zero() {
                end_ssh(&mut child).await;
                return Ok(passed_before_sending());
            }
            Some(u64::try_from(left.as_millis()).unwrap_or(u64::MAX).max(1))
        }
        None => None,
    };
    let hello = Hello {
        args,
        cwd,
        stdin,
        deadline_ms,
        submission: submission.clone(),
        launch: launch.clone(),
        claude_code_session,
        caller,
        origin_host: crate::config::hostname().to_string(),
    };
    // From here the command may have started there.
    let watching = matches!(
        cli.command,
        Some(Command::Ps { watch: true, .. } | Command::Transcript { watch: true, .. })
    );
    let (observed, writer) =
        observe(to_far, from_far, rest, &hello, signals, deadline, watching).await;
    end_ssh(&mut child).await;
    let lookup = lookup(cli, host, launch.as_ref());
    Ok(match observed {
        Observed::ReaderGone => CommandExit::Success,
        Observed::Ended(exit) => {
            // Everything that arrived reaches stdout before the status,
            // unless a signal says to stop waiting for a stalled reader.
            tokio::select! {
                _ = tokio::task::spawn_blocking(move || writer.join()) => {}
                Some(_) = signals.recv() => {}
            }
            ended(&exit, host, launch.is_some(), &lookup)
        }
        Observed::Lost(why) => {
            if launch.is_some() {
                errln!(
                    "error: {why}. How the command ended on {host} is unknown, and it may still \
                     be running there.\n  Look it up with `{lookup}`: that record is this \
                     submission's when it shows submission {submission}."
                );
                outln!("note: wait for confirmed teardown before acting on the remote output");
                CommandExit::LeftRunning
            } else {
                errln!("error: {why}; what it printed may be incomplete.");
                CommandExit::Failed
            }
        }
    })
}

/// The status of a command whose `Exit` arrived.
fn ended(exit: &Exit, host: &str, launch: bool, lookup: &str) -> CommandExit {
    let mut status = CommandExit::from_code(exit.code);
    if !exit.complete {
        errln!("warning: what the command printed on {host} reached here incomplete");
        if status == CommandExit::Success {
            status = CommandExit::Failed;
        }
    }
    // A launch is over only on a seal that certifies it, of a record that is
    // this submission's; a record shown to be another's means this one
    // started nothing there.
    if launch && exit.admitted != Some(false) && exit.settled != Some(true) {
        errln!(
            "warning: on {host}, what this command started could not be confirmed over; it \
             may still be running. Check `{lookup}`."
        );
        if matches!(status, CommandExit::AuthRefused | CommandExit::QuotaRefused) {
            outln!("note: wait for confirmed teardown before following the refusal advice above");
        }
        return CommandExit::LeftRunning;
    }
    status
}

/// The command that looks the launch up on `host`, from where this one ran.
fn lookup(cli: &Cli, host: &str, launch: Option<&LaunchName>) -> String {
    let project = cli
        .project
        .as_deref()
        .map(|p| format!(" -C {p}"))
        .unwrap_or_default();
    format!(
        "hrafnar -H {host}{project} sessions --launch {}",
        launch.map_or("ID", |l| l.id.as_str())
    )
}

/// The agent that sent this launch, as this host's hook store knows it:
/// under the run that relayed this command when it was relayed, else under
/// the Claude Code session it was typed in. Only a supplied id can have
/// been seen by a hook.
fn resolve_caller(
    launch: Option<&LaunchName>,
    session: Option<&str>,
) -> Option<crate::callers::Caller> {
    let launch = launch.filter(|l| l.supplied)?;
    let parent = crate::broker::relay_context().parent_run.as_ref();
    let scope = match (parent, session) {
        (Some(run), _) => crate::callers::Scope::Run { run: run.as_str() },
        (None, Some(session)) => crate::callers::Scope::Root { session },
        (None, None) => return None,
    };
    crate::callers::hold(crate::data::DataDir::process(), &launch.id)
        .and_then(|held| held.caller(scope))
}

async fn end_ssh(child: &mut tokio::process::Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(SSH_EXIT_WAIT, child.wait()).await;
}

fn passed_before_sending() -> CommandExit {
    errln!("error: the deadline passed before the command was sent. Nothing was started.");
    CommandExit::DeadlinePassed
}

async fn expired(deadline: Option<Deadline>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d.at()).await,
        None => std::future::pending().await,
    }
}

/// Stdin, read in full on a thread a stop can abandon; `None` for a terminal
/// or nothing at all.
async fn read_stdin() -> anyhow::Result<Option<String>> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return Ok(None);
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || {
            let _ = tx.send(crate::input::read_capped(std::io::stdin()));
        })?;
    rx.await?
}

enum Greeted {
    /// The greeting line, and whatever came after it, which is frames.
    Build {
        line: String,
        rest: Vec<u8>,
    },
    Missing,
    /// The stream ended without one, or said too much before it.
    Nothing,
}

/// Read up to the greeting, skipping what a login script printed before it.
async fn greeting(from: &mut tokio::process::ChildStdout) -> std::io::Result<Greeted> {
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        // Every complete line so far: the greeting is a line of its own.
        let mut start = 0;
        while let Some(end) = seen[start..].iter().position(|b| *b == b'\n') {
            let line = String::from_utf8_lossy(&seen[start..start + end]).into_owned();
            let after = start + end + 1;
            if line == MISSING {
                return Ok(Greeted::Missing);
            }
            if line.starts_with(&format!("{GREETING} ")) {
                return Ok(Greeted::Build {
                    line,
                    rest: seen[after..].to_vec(),
                });
            }
            start = after;
        }
        if seen.len() > GREETING_LIMIT {
            return Ok(Greeted::Nothing);
        }
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return Ok(Greeted::Nothing);
        }
        seen.extend_from_slice(&buf[..n]);
    }
}

enum Observed {
    /// A watch has no more local reader. Closing ssh stops the far view.
    ReaderGone,
    Ended(Exit),
    /// The link ended, or was given up, before the `Exit`.
    Lost(String),
}

enum FromFar {
    Exit(Exit),
    Heard,
    Ended(String),
}

/// Send `hello`, then relay the command's output and signals until its
/// `Exit`, or until the link is lost. Also hands back the local stdout
/// writer, which may still be delivering.
async fn observe(
    mut to_far: tokio::process::ChildStdin,
    from_far: tokio::process::ChildStdout,
    rest: Vec<u8>,
    hello: &Hello,
    signals: &mut tokio::sync::mpsc::UnboundedReceiver<i32>,
    deadline: Option<Deadline>,
    watching: bool,
) -> (Observed, std::thread::JoinHandle<()>) {
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel::<FromFar>();
    // One writer to ssh, so a write blocked on a stalled link holds up
    // nothing else here; a failed write is the link's end.
    let (outgoing, mut queue) = tokio::sync::mpsc::unbounded_channel::<Frame>();
    let _ = outgoing.send(Frame::json(Kind::Hello, hello));
    {
        let events = events.clone();
        tokio::spawn(async move {
            while let Some(frame) = queue.recv().await {
                if to_far.write_all(&frame.encode()).await.is_err() || to_far.flush().await.is_err()
                {
                    let _ = events.send(FromFar::Ended("the link failed".into()));
                    return;
                }
            }
        });
    }
    // Local stdout is written by a thread of its own: a reader that stops
    // reading holds back the far command, through ssh, but never this loop's
    // heartbeats and signals.
    let (stdout_tx, mut stdout_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    let writer = std::thread::spawn(move || {
        while let Some(bytes) = stdout_rx.blocking_recv() {
            crate::out::stdout_bytes(&bytes);
        }
    });
    // While delivering to a slow local reader, nothing is read from the far
    // side, and its silence is this side's, not the link's.
    let delivering = Arc::new(AtomicBool::new(false));
    let mut stream = std::io::Cursor::new(rest).chain(from_far);
    let reading = {
        let delivering = Arc::clone(&delivering);
        async move {
            let mut carry = Vec::new();
            loop {
                let frame = match read_frame(&mut stream).await {
                    Ok(Some(frame)) => frame,
                    Ok(None) => {
                        let _ = events.send(FromFar::Ended("the link closed".into()));
                        return;
                    }
                    Err(e) => {
                        let _ = events.send(FromFar::Ended(format!("the link failed: {e}")));
                        return;
                    }
                };
                let _ = events.send(FromFar::Heard);
                match frame.kind {
                    Kind::Stdout => {
                        delivering.store(true, Ordering::SeqCst);
                        let _ = stdout_tx.send(frame.payload).await;
                        delivering.store(false, Ordering::SeqCst);
                        // The wait was this side's: the link starts its
                        // silence again from now.
                        let _ = events.send(FromFar::Heard);
                    }
                    Kind::Stderr => {
                        carry.extend_from_slice(&frame.payload);
                        let whole = whole_utf8(&carry);
                        crate::out::post_bytes(&carry[..whole]);
                        carry.drain(..whole);
                    }
                    Kind::Exit => {
                        if !carry.is_empty() {
                            crate::out::post_bytes(&carry);
                        }
                        drop(stdout_tx);
                        let _ = events.send(match frame.decode::<Exit>() {
                            Ok(exit) => FromFar::Exit(exit),
                            Err(e) => FromFar::Ended(format!("{e}")),
                        });
                        return;
                    }
                    _ => {}
                }
            }
        }
    };
    let reader = tokio::spawn(reading);

    let mut heard = tokio::time::Instant::now();
    let mut beat = tokio::time::interval(HEARTBEAT);
    let mut check_reader = tokio::time::interval(crate::timings::WATCH_INTERVAL);
    let mut seq = 0u32;
    let mut first: Option<i32> = None;
    let mut forced: Option<tokio::time::Instant> = None;
    let force_wait = crate::contained::Settings::default().terminate_bound()
        + crate::timings::SEAL_WRITE
        + crate::timings::STDERR_WAIT
        + CALLER_SILENCE;
    let backstop = deadline.map(|d| {
        d.at() + crate::timings::DEADLINE_SETTLE + CALLER_SILENCE + 2 * crate::timings::SEAL_WRITE
    });
    let outcome = loop {
        let silence_ends = heard + CALLER_SILENCE;
        tokio::select! {
            event = inbox.recv() => match event {
                Some(FromFar::Heard) => heard = tokio::time::Instant::now(),
                Some(FromFar::Exit(exit)) if exit.submission == hello.submission => {
                    break Observed::Ended(exit);
                }
                Some(FromFar::Exit(_)) => break Observed::Lost("the far end answered for another request".into()),
                Some(FromFar::Ended(why)) => break Observed::Lost(why),
                None => break Observed::Lost("the link closed".into()),
            },
            Some(signal) = signals.recv() => {
                seq += 1;
                if seq > 2 {
                    break Observed::Lost(format!(
                        "gave up on signal {}",
                        crate::exit::CommandExit::Signalled(first.unwrap_or(signal)).code()
                    ));
                }
                first.get_or_insert(signal);
                let _ = outgoing.send(Frame::json(Kind::Signal, &super::Signal { seq, signal }));
                if seq == 2 {
                    forced = Some(tokio::time::Instant::now() + force_wait);
                }
            }
            _ = check_reader.tick(), if watching => {
                // Only this end can see a dashboard close its pipe.
                match crate::out::reader_still_connected(Duration::ZERO) {
                    Ok(true) => {}
                    Ok(false) => break Observed::ReaderGone,
                    Err(e) => break Observed::Lost(format!("checking stdout: {e}")),
                }
            }
            _ = beat.tick() => {
                let _ = outgoing.send(Frame::new(Kind::ClientHeartbeat, Vec::new()));
            }
            () = tokio::time::sleep_until(silence_ends) => {
                if delivering.load(Ordering::SeqCst) {
                    heard = tokio::time::Instant::now();
                } else {
                    break Observed::Lost(format!(
                        "nothing was heard from the far end for {}s",
                        CALLER_SILENCE.as_secs()
                    ));
                }
            }
            () = until(forced) => break Observed::Lost("its forced exit was not confirmed in time".into()),
            () = until(backstop) => break Observed::Lost("it did not end by its deadline".into()),
        }
    };
    reader.abort();
    (outcome, writer)
}

async fn until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// How much of `bytes` is whole UTF-8: a character cut at a frame boundary
/// waits for the rest in the next frame.
fn whole_utf8(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        // Not UTF-8 at all: passed on as it is, lossily.
        Err(_) => bytes.len(),
    }
}

async fn read_frame(
    from: &mut (impl tokio::io::AsyncRead + Unpin),
) -> std::io::Result<Option<Frame>> {
    let mut head = [0u8; 5];
    let mut got = 0;
    while got < head.len() {
        match from.read(&mut head[got..]).await? {
            0 if got == 0 => return Ok(None),
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => got += n,
        }
    }
    let mut encoded = head.to_vec();
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > super::MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "a frame longer than any side sends",
        ));
    }
    let mut payload = vec![0u8; len];
    from.read_exact(&mut payload).await?;
    encoded.extend_from_slice(&payload);
    Frame::read_from(&mut encoded.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stripped(args: &[&str]) -> anyhow::Result<Vec<String>> {
        crate::cli::strip_host(args.iter().map(std::ffi::OsString::from))
    }

    /// The scanner removes exactly the `-H` clap read: what is left parses to
    /// the same command with no host.
    #[test]
    fn what_the_scanner_leaves_is_what_clap_read_without_the_host() {
        use crate::cli::Cli;
        for args in [
            &["-H", "bygg", "-p", "review", "--label", "k=v"][..],
            &["--host=bygg", "message", "ID", "--launch-id", "x"],
            &["-C", "bz", "-Hbygg", "sessions"],
            &["-Hbygg", "man", "--", "-H"],
        ] {
            let mut argv = vec!["hrafnar"];
            argv.extend_from_slice(args);
            let full = Cli::try_parse_checked(&argv).expect("parses");
            assert_eq!(full.host.as_deref(), Some("bygg"), "{args:?}");
            let mut rest = vec!["hrafnar".to_owned()];
            rest.extend(stripped(args).expect("stripped"));
            let again = Cli::try_parse_checked(&rest).expect("parses again");
            assert_eq!(again.host, None, "{args:?}");
            assert_eq!(again.project, full.project, "{args:?}");
            assert_eq!(again.labels, full.labels, "{args:?}");
        }
    }

    #[test]
    fn the_host_option_is_removed_in_every_spelling() {
        for args in [
            &["-H", "bygg", "-p", "review"][..],
            &["-Hbygg", "-p", "review"],
            &["--host", "bygg", "-p", "review"],
            &["--host=bygg", "-p", "review"],
            &["-p", "review", "-H", "bygg"],
        ] {
            assert_eq!(
                stripped(args).expect("stripped"),
                ["-p", "review"],
                "{args:?}"
            );
        }
        assert_eq!(
            stripped(&["-H", "b", "message", "ID"]).expect("stripped"),
            ["message", "ID"]
        );
    }

    /// An option's value is never taken for `-H`, and nothing after `--` is
    /// looked at.
    #[test]
    fn a_value_or_a_positional_after_dashes_is_kept() {
        assert_eq!(
            stripped(&["-H", "b", "--label", "-Hx"]).expect("stripped"),
            ["--label", "-Hx"]
        );
        assert_eq!(
            stripped(&["-H", "b", "man", "--", "-H"]).expect("stripped"),
            ["man", "--", "-H"]
        );
        assert!(stripped(&["-p", "review"]).is_err());
        assert!(stripped(&["-H", "a", "-H", "b"]).is_err());
    }

    #[test]
    fn a_character_cut_at_a_frame_boundary_waits_for_the_rest() {
        let text = "caf\u{e9}".as_bytes();
        assert_eq!(whole_utf8(&text[..4]), 3);
        assert_eq!(whole_utf8(text), text.len());
    }

    fn exit(code: i32, settled: Option<bool>, admitted: Option<bool>, complete: bool) -> Exit {
        Exit {
            code,
            settled,
            admitted,
            complete,
            submission: "n".into(),
        }
    }

    /// A launch is over only on positive evidence: a certifying seal of this
    /// submission's record. Unreadable evidence is not that.
    #[test]
    fn a_launch_needs_its_seal_to_be_over() {
        let lookup = "hrafnar -H h sessions --launch x";
        assert_eq!(
            ended(&exit(0, Some(true), Some(true), true), "h", true, lookup),
            CommandExit::Success
        );
        for (settled, admitted) in [(Some(false), Some(true)), (None, None), (None, Some(true))] {
            assert_eq!(
                ended(&exit(0, settled, admitted, true), "h", true, lookup),
                CommandExit::LeftRunning,
                "{settled:?} {admitted:?}"
            );
        }
        assert_eq!(
            ended(&exit(8, None, Some(true), true), "h", true, lookup),
            CommandExit::LeftRunning,
        );
        assert_eq!(
            ended(&exit(9, Some(true), Some(true), true), "h", true, lookup),
            CommandExit::QuotaRefused,
        );
        // Another submission's record: this one started nothing there.
        assert_eq!(
            ended(&exit(1, Some(false), Some(false), true), "h", true, lookup),
            CommandExit::Failed
        );
        // Output lost on the way fails what would have succeeded.
        assert_eq!(
            ended(&exit(0, None, None, false), "h", false, lookup),
            CommandExit::Failed
        );
    }
}
