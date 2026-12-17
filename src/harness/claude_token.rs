//! A Claude OAuth token fetched by the operator's global
//! `[_defaults].claude_token_command`.
//!
//! Why it exists: an operator who authenticates claude by exporting
//! `CLAUDE_CODE_OAUTH_TOKEN` from a login shell has a claude that works from
//! any terminal, but Claude Code does not pass that variable to the shells it
//! runs. A `hrafnar` launched from inside a Claude Code session therefore
//! starts a claude with no token, which falls back to its saved login and, if
//! that is stale, fails after about 30s with "OAuth session expired and could
//! not be refreshed".
//!
//! With the command configured, the token is the credential: a fresh claude
//! run whose child has no token of its own fetches it before anything is
//! launched and starts its very first claude process on it, and a message to
//! a session created that way fetches it before anything is interrupted.
//! There is no attempt on claude's own login first. The key is read from the
//! global layer only, because a project file naming a command would run code
//! from any checkout.
//!
//! The token goes only into the environment of that claude process, after
//! the profile's `env`, and is never printed, recorded, or kept past the
//! `hrafnar` process: the adapter replaces it in claude's stdout and stderr
//! before either is interpreted. The helper is noninteractive and quiet on
//! success: its stderr is kept, as a short tail, only to explain a failure.

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The environment variable claude reads an OAuth token from.
pub const TOKEN_VAR: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// A session's credential source when it was created with a token from the
/// command: recorded on every row and marker of that session. Only the fact,
/// never the token. It is the session's, not an attempt's: fixed when the
/// session is created and carried by every continuation, whatever token that
/// continuation happened to run on, so no later observation can disagree.
pub const CREDENTIAL_TOKEN_COMMAND: &str = "token_command";

/// A claude marker's explicit "the session's own login": distinguishes a
/// marker that declares the default from one written before markers carried
/// the policy. Rows leave the field absent for it, as they always have.
pub const CREDENTIAL_LOGIN: &str = "login";

/// Long enough for a password manager to answer; a helper that waits for
/// input it can never get is killed past it.
const HELPER_DEADLINE: Duration = Duration::from_secs(60);

/// Shorter than any Claude OAuth token.
const MIN_TOKEN_LEN: usize = 32;

/// More than any token. Output past it is drained, so a chatty helper can
/// still exit, but the fetch fails: the kept prefix could be a cut token.
const STDOUT_CAP: usize = 4096;

/// How much of the helper's stderr a failure reports: its last lines, so a
/// long trace still ends on the reason.
const STDERR_TAIL_BYTES: usize = 2048;
const STDERR_TAIL_LINES: usize = 5;

/// How long a failure waits for the helper's stderr to be read to its end.
const STDERR_SETTLE: Duration = Duration::from_millis(500);

const POLL: Duration = Duration::from_millis(20);

/// A token. Its `Debug` never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub struct ClaudeToken(String);

impl ClaudeToken {
    pub(super) fn value(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ClaudeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClaudeToken(<redacted>)")
    }
}

/// Run `command` and return its token, or why there is none. Off the async
/// workers, and given up, with everything the command started killed, once
/// `lifecycle` is told to stop: a stop must not wait out a helper.
pub async fn fetch(
    command: &str,
    lifecycle: &crate::supervisor::Lifecycle,
) -> Result<ClaudeToken, String> {
    let command = command.to_owned();
    let lifecycle = lifecycle.clone();
    tokio::task::spawn_blocking(move || {
        run_helper(&command, &|| lifecycle.stop_requested(), HELPER_DEADLINE)
    })
    .await
    .unwrap_or_else(|e| Err(format!("claude_token_command task failed: {e}")))
}

/// `sh -c <command>` from `$HOME` (never the project, whose files the command
/// is not meant to see), stdin closed, in a process group of its own, which
/// this owns: whatever the command leaves behind is killed with it, on every
/// way out. Its stdout is the token, read to its end; its stderr is kept as
/// a tail for a failure to report.
///
/// Success is the shell exiting 0 with its stdout at end of file. Exit alone
/// is not enough: a background writer may not have finished the token yet.
/// The shell is watched without being reaped until the group is killed, so
/// its pid, the group's id, cannot have been reused by then. `stop` and the
/// deadline are checked throughout, before the spawn included; a process
/// holding only stderr open never delays a complete token.
fn run_helper(
    command: &str,
    stop: &dyn Fn() -> bool,
    budget: Duration,
) -> Result<ClaudeToken, String> {
    const STOPPED: &str = "hrafnar is stopping; claude_token_command was ended";
    let deadline = Instant::now() + budget;
    if stop() {
        return Err(STOPPED.into());
    }
    let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
    let mut child = std::os::unix::process::CommandExt::process_group(
        Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .current_dir(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
        0,
    )
    .spawn()
    .map_err(|e| format!("could not run claude_token_command: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let group = Group(Some(child));
    let (Some(mut stdout), Some(mut stderr)) = (stdout, stderr) else {
        return Err("claude_token_command output unavailable".into());
    };
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(read_capped(&mut stdout));
    });
    let tail = Arc::new(Mutex::new(Vec::new()));
    let (drained_tx, drained) = std::sync::mpsc::channel();
    {
        let tail = Arc::clone(&tail);
        std::thread::spawn(move || {
            drain_tail(&mut stderr, &tail);
            let _ = drained_tx.send(());
        });
    }
    // Every failure path has ended the group first, so stderr is at its end
    // unless something that escaped the group holds it.
    let fail = |why: String| explain(why, &tail, &drained);
    let mut exited: Option<bool> = None;
    let mut output: Option<std::io::Result<Captured>> = None;
    loop {
        // Before anything is accepted: a token that arrives after a stop
        // or past the deadline is not used.
        if stop() {
            let _ = group.kill();
            return Err(fail(STOPPED.into()));
        }
        if Instant::now() >= deadline {
            let _ = group.kill();
            let what = if exited.is_some() {
                "claude_token_command exited, but its output did not end"
            } else {
                "claude_token_command did not finish"
            };
            return Err(fail(format!("{what} in {}s", budget.as_secs())));
        }
        if exited.is_none() {
            exited = match group.exited() {
                Ok(exited) => exited,
                Err(e) => {
                    let _ = group.kill();
                    return Err(fail(format!("claude_token_command failed: {e}")));
                }
            };
        }
        if output.is_none() {
            output = match received.try_recv() {
                Ok(read) => Some(read),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(
                    std::io::Error::other("its reader ended without a result"),
                )),
            };
        }
        match (exited, &output) {
            // A failed command's output is not wanted; a successful one's is
            // complete only at end of file.
            (Some(false), _) | (Some(true), Some(_)) => break,
            _ => {}
        }
        std::thread::sleep(POLL);
    }
    let status = group.finish().map_err(fail)?;
    if !status.success() {
        return Err(fail(format!("claude_token_command exited with {status}")));
    }
    let captured = match output {
        Some(Ok(captured)) => captured,
        Some(Err(e)) => {
            return Err(fail(format!(
                "reading claude_token_command output failed: {e}"
            )));
        }
        None => unreachable!("a successful exit breaks only with its output read"),
    };
    if captured.overflowed {
        return Err(fail(format!(
            "claude_token_command printed more than {STDOUT_CAP} bytes, which is not a token"
        )));
    }
    parse_token(&captured.bytes).map_err(fail)
}

/// The helper's shell, leader of its own process group. Dropped before
/// `finish` (a stop, the deadline, an error), the group is killed and the
/// shell reaped on a thread of its own, so nothing it started outlives the
/// fetch and no zombie stays behind.
struct Group(Option<Child>);

impl Group {
    fn pgid(&self) -> Option<libc::pid_t> {
        self.0
            .as_ref()
            .and_then(|c| libc::pid_t::try_from(c.id()).ok())
    }

    /// Kill the whole group. Only while the leader is unreaped, so its pid
    /// still names this group.
    fn kill(&self) -> std::io::Result<()> {
        let Some(pgid) = self.pgid() else {
            return Ok(());
        };
        // SAFETY: signalling a group whose leader is our unreaped child.
        if unsafe { libc::killpg(pgid, libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ESRCH) => Ok(()),
            _ => Err(err),
        }
    }

    /// Whether the leader has exited, and if so whether with status 0,
    /// leaving it unreaped. An interrupted wait counts as not yet.
    fn exited(&self) -> std::io::Result<Option<bool>> {
        let Some(id) = self.0.as_ref().map(Child::id) else {
            return Ok(None);
        };
        let id = libc::id_t::try_from(id).map_err(std::io::Error::other)?;
        // SAFETY: zeroed siginfo is a valid out buffer for waitid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid on our own unreaped child into a live buffer.
        let ret = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if ret != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(err);
        }
        // WNOHANG succeeds with no event when the child is still running.
        // SAFETY: waitid filled `info` for a child event, or left it zeroed.
        if unsafe { info.si_pid() } == 0 {
            return Ok(None);
        }
        // SAFETY: as above; si_status is set for a child event.
        let status = unsafe { info.si_status() };
        Ok(Some(info.si_code == libc::CLD_EXITED && status == 0))
    }

    /// The leader has exited: kill what is left of its group, then reap it.
    fn finish(mut self) -> Result<ExitStatus, String> {
        let killed = self.kill();
        let mut child = self.0.take().expect("finish takes an unreaped leader");
        let status = child
            .wait()
            .map_err(|e| format!("claude_token_command failed: {e}"))?;
        killed.map_err(|e| format!("could not end what claude_token_command left running: {e}"))?;
        Ok(status)
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.kill();
        if let Some(mut child) = self.0.take() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

struct Captured {
    bytes: Vec<u8>,
    overflowed: bool,
}

/// Read `from` to its end, keeping at most `STDOUT_CAP` bytes.
fn read_capped(from: &mut impl Read) -> std::io::Result<Captured> {
    let mut bytes = Vec::new();
    let mut overflowed = false;
    let mut buf = [0u8; 4096];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let room = STDOUT_CAP.saturating_sub(bytes.len());
        bytes.extend_from_slice(&buf[..n.min(room)]);
        overflowed |= n > room;
    }
    Ok(Captured { bytes, overflowed })
}

/// Read `from` to its end, keeping its last `STDERR_TAIL_BYTES` in `tail`,
/// which a failure can read at any moment.
fn drain_tail(from: &mut impl Read, tail: &Mutex<Vec<u8>>) {
    let mut buf = [0u8; 1024];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let mut kept = tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        kept.extend_from_slice(&buf[..n]);
        let excess = kept.len().saturating_sub(STDERR_TAIL_BYTES);
        kept.drain(..excess);
    }
}

/// `why`, followed by the last lines the helper wrote to stderr, so the
/// helper can explain its own failure. Waits, briefly, for the reader to
/// reach the end of what is already in the pipe (`drained`): a helper that
/// wrote its reason and exited at once must not lose it to scheduling. A
/// process outside the group holding stderr open costs that wait, no more.
fn explain(why: String, tail: &Mutex<Vec<u8>>, drained: &std::sync::mpsc::Receiver<()>) -> String {
    let _ = drained.recv_timeout(STDERR_SETTLE);
    let kept = tail
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let text = String::from_utf8_lossy(&kept);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return why;
    }
    let shown = &lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..];
    let mut out = format!("{why}\n  claude_token_command said:");
    for line in shown {
        out.push_str("\n    ");
        out.push_str(line);
    }
    out
}

/// The command's stdout, trimmed. One line of printable text, or an error
/// that names the problem without echoing what was printed.
fn parse_token(out: &[u8]) -> Result<ClaudeToken, String> {
    let text = std::str::from_utf8(out)
        .map_err(|_| "claude_token_command printed something that is not text".to_string())?
        .trim();
    if text.is_empty() {
        return Err("claude_token_command printed nothing".into());
    }
    if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("claude_token_command printed more than one token".into());
    }
    // Claude OAuth tokens are ASCII. Requiring it also keeps redaction exact:
    // a command line cut mid-character would otherwise hide a token prefix
    // behind a replacement character.
    if !text.is_ascii() {
        return Err("claude_token_command printed non-ASCII text, which is not a token".into());
    }
    // Real tokens are long. A short value is almost certainly not one, and
    // scrubbing claude's output of it would corrupt ordinary words and fields.
    let chars = text.chars().count();
    if chars < MIN_TOKEN_LEN {
        return Err(format!(
            "claude_token_command printed {chars} characters, too short to be a token"
        ));
    }
    Ok(ClaudeToken(text.to_string()))
}

/// Whether the claude child would already have a token without the
/// command: inherited from this process, or set by the profile. The
/// command is not run then, and that token is the one claude is given.
pub fn env_has_token(profile_env: Option<&std::collections::BTreeMap<String, String>>) -> bool {
    let set = |v: &str| !v.trim().is_empty();
    match profile_env.and_then(|env| env.get(TOKEN_VAR)) {
        Some(value) => set(value),
        None => std::env::var(TOKEN_VAR).is_ok_and(|v| set(&v)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOK: &str = "tok-0123456789abcdefghijklmnopqrstuvwxyz";

    fn never() -> bool {
        false
    }

    #[test]
    fn a_token_is_trimmed_and_never_debug_printed() {
        let token = parse_token(b"  sk-ant-oat01-0123456789abcdefghijklmnop\n").expect("token");
        assert_eq!(token.value(), "sk-ant-oat01-0123456789abcdefghijklmnop");
        assert_eq!(format!("{token:?}"), "ClaudeToken(<redacted>)");
    }

    #[test]
    fn empty_multi_line_and_binary_output_are_refused_without_echo() {
        for out in [
            &b""[..],
            b"  \n",
            b"sekrit\nb",
            b"sekrit b",
            b"\xff\xfe",
            b"sekrit",
        ] {
            let err = parse_token(out).expect_err("refused");
            assert!(!err.contains("sekrit"), "{err}");
        }
    }

    #[test]
    fn the_helper_prints_a_token() {
        let token =
            run_helper(&format!("echo {TOK}"), &never, Duration::from_secs(10)).expect("token");
        assert_eq!(token.value(), TOK);
    }

    #[test]
    fn a_failing_helper_reports_its_status_and_its_stderr() {
        let err = run_helper("echo locked >&2; exit 3", &never, Duration::from_secs(10))
            .expect_err("failed");
        assert!(err.contains("exited"), "{err}");
        assert!(err.contains("locked"), "{err}");
    }

    #[test]
    fn a_token_is_whole_only_once_stdout_ends() {
        // The shell exits first; the background writer finishes the token.
        let cmd = format!("(printf {}; sleep 1; printf {}) &", &TOK[..20], &TOK[20..]);
        let token = run_helper(&cmd, &never, Duration::from_secs(10)).expect("token");
        assert_eq!(token.value(), TOK);
    }

    #[test]
    fn a_process_holding_only_stderr_does_not_delay_the_token() {
        let started = Instant::now();
        let token = run_helper(
            &format!("sleep 30 >/dev/null & echo {TOK}"),
            &never,
            Duration::from_secs(10),
        )
        .expect("token");
        assert_eq!(token.value(), TOK);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn stdout_held_open_past_the_deadline_fails() {
        let started = Instant::now();
        let err = run_helper(
            &format!("echo {TOK}; sleep 30 &"),
            &never,
            Duration::from_secs(1),
        )
        .expect_err("timed out");
        assert!(err.contains("did not end"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_stop_ends_the_helper() {
        let started = Instant::now();
        let stop = || started.elapsed() > Duration::from_millis(200);
        let err = run_helper("sleep 30", &stop, Duration::from_secs(10)).expect_err("stopped");
        assert!(err.contains("stopping"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn output_past_the_cap_is_not_a_token() {
        let err = run_helper(
            &format!("printf '%05000d' 0; echo {TOK}"),
            &never,
            Duration::from_secs(10),
        )
        .expect_err("overflow");
        assert!(err.contains("more than"), "{err}");
    }

    #[test]
    fn a_profile_token_counts_and_a_blank_one_does_not() {
        let mut env = std::collections::BTreeMap::new();
        env.insert(TOKEN_VAR.to_string(), "x".to_string());
        assert!(env_has_token(Some(&env)));
        env.insert(TOKEN_VAR.to_string(), " ".to_string());
        assert!(!env_has_token(Some(&env)));
    }
}
