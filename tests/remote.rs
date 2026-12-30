//! `hrafnar -H HOST`, end to end: the client, a stand-in ssh that runs the
//! far command here, `hrafnar __serve`, and the command it serves, all as
//! child processes in a home, config, data and temp directory of their own.

#[path = "support/version.rs"]
mod version;

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> std::path::PathBuf {
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    loop {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("remote-{}-{id}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("scratch dir: {err}"),
        }
    }
}

/// A claude that answers, or with `hang` in its home runs until SIGINT. It
/// notes whether it was told it runs in an ssh login.
const STUB: &str = r#"#!/bin/sh
cat > /dev/null
[ -n "$SSH_CONNECTION" ] && echo > "$HOME/saw-ssh"
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
if [ -e "$HOME/hang" ]; then
  trap 'exit 130' INT
  echo > "$HOME/hanging"
  while :; do sleep 0.05; done
fi
if [ -e "$HOME/refuse" ]; then
  printf '%s\n' '{"type":"assistant","error":"authentication_failed","message":{"content":[{"type":"text","text":"Failed to authenticate"}]}}'
  printf '%s\n' "{\"type\":\"result\",\"is_error\":true,\"terminal_reason\":\"api_error\",\"session_id\":\"$SID\",\"result\":\"Failed to authenticate\"}"
  exit 0
fi
printf '%s\n' "{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"DONE\"}"
"#;

/// An ssh that runs the far command on this host: it drops the options up
/// to `--`, notes the host and its own pid (which `exec` hands on to
/// `__serve`), prints login noise with no newline, as a careless login
/// script does, and runs the command.
const SSH: &str = r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then shift; break; fi
  shift
done
echo "$1" > "$HOME/ssh-host"
echo $$ > "$HOME/ssh-pid"
shift
export SSH_CONNECTION="10.0.0.1 1 10.0.0.2 22"
printf 'motd noise'
exec /bin/sh -c "$1"
"#;

/// Relay the greeting and output, then lose the Exit frame after the far
/// command has sealed. The caller cannot use the seal it has not seen.
const SSH_WITHOUT_EXIT: &str = r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then shift; break; fi
  shift
done
shift
exec python3 -c '
import subprocess
import sys

with subprocess.Popen(["/bin/sh", "-c", sys.argv[1]], stdout=subprocess.PIPE) as server:
    out = sys.stdout.buffer
    for line in server.stdout:
        out.write(line)
        out.flush()
        if line.startswith(b"hrafnar-serve "):
            break
    while head := server.stdout.read(5):
        payload = server.stdout.read(int.from_bytes(head[1:], "big"))
        if head[0] == 14:
            break
        out.write(head + payload)
        out.flush()
' "$1"
"#;

struct Env {
    root: std::path::PathBuf,
    project: std::path::PathBuf,
    path: String,
}

impl Env {
    fn new() -> Self {
        Self::with_ssh(SSH)
    }

    fn with_ssh(ssh: &str) -> Self {
        let root = scratch();
        for dir in ["home", "config/hrafnar", "bin", "project", "tmp"] {
            std::fs::create_dir_all(root.join(dir)).expect("scratch dir");
        }
        std::fs::write(
            root.join("config/hrafnar/config.toml"),
            "[_defaults]\nprofile = \"p\"\n[profiles.p]\nclaude = { model = \"sonnet\" }\n",
        )
        .expect("global config");
        let project = root.join("project");
        std::fs::write(project.join(".hrafnar.toml"), "").expect("project config");
        let executable = |name: &str, script: &str| {
            let path = root.join("bin").join(name);
            std::fs::write(&path, script).expect("script");
            let mut perms = std::fs::metadata(&path).expect("script").permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            std::fs::set_permissions(&path, perms).expect("chmod");
        };
        executable(
            "claude",
            &version::answering(hrafnar::harness::Harness::Claude, STUB),
        );
        executable("ssh", ssh);
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_hrafnar"), root.join("bin/hrafnar"))
            .expect("hrafnar on the far PATH");
        Self {
            path: format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
            root,
            project,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hrafnar"));
        cmd.args(args)
            .current_dir(&self.project)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("TMPDIR", self.root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, self.root.join("launch.lock"))
            .env("PATH", &self.path)
            .env("HRAFNAR_SSH", self.root.join("bin/ssh"))
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("HRAFNAR_BROKER")
            .env_remove("HRAFNAR_CONFIG_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Run with "go on" as stdin.
    fn run(&self, args: &[&str]) -> std::process::Output {
        let mut child = self.command(args).spawn().expect("hrafnar runs");
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().expect("stdin");
            let _ = stdin.write_all(b"go on");
        }
        child.wait_with_output().expect("hrafnar exits")
    }

    fn start(&self, args: &[&str]) -> std::process::Child {
        use std::io::Write;
        let mut child = self.command(args).spawn().expect("hrafnar runs");
        let mut stdin = child.stdin.take().expect("stdin");
        let _ = stdin.write_all(b"go on");
        child
    }

    /// The launch's receipt, wherever the data directory keeps it.
    fn receipt(&self, id: &str) -> Option<String> {
        find(&self.root.join("data"), id).and_then(|p| std::fs::read_to_string(p).ok())
    }

    /// Whether some file under the data directory holds `needle`.
    fn recorded(&self, needle: &str) -> bool {
        files(&self.root.join("data")).into_iter().any(|file| {
            String::from_utf8_lossy(&std::fs::read(file).unwrap_or_default()).contains(needle)
        })
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(files(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

fn find(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    files(dir)
        .into_iter()
        .find(|p| p.file_name().is_some_and(|n| n == name))
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !done() {
        assert!(started.elapsed().as_secs() < 15, "{what}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The run happens through the far end, prints its answer here, and is
/// recorded there with the submission that sent it and the host it came
/// from; the host operand reaches ssh as given, without `-H` in the command.
#[test]
fn a_run_on_another_host_answers_and_is_recorded_there() {
    let env = Env::new();
    let out = env.run(&["-H", "far", "--harness", "claude", "--launch-id", "remote1"]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{:?}\n{stderr}", out.status);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("DONE"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(env.root.join("home/ssh-host"))
            .expect("host")
            .trim(),
        "far"
    );
    let receipt = env.receipt("remote1").expect("recorded there");
    assert!(receipt.contains("\"submission\""), "{receipt}");
    assert!(receipt.contains("\"origin_host\""), "{receipt}");
    // And shown, so a caller that lost the link can match it.
    let view = env.run(&["sessions", "--launch", "remote1"]);
    let shown = String::from_utf8_lossy(&view.stdout);
    assert!(shown.contains("submission: "), "{shown}");
    assert!(shown.contains("submitted from: "), "{shown}");
    assert!(
        !stderr.contains("launch: "),
        "a supplied id is not announced: {stderr}"
    );
    // The harness runs as on that host's own session, not as an ssh login.
    assert!(!env.root.join("home/saw-ssh").exists(), "{stderr}");
}

/// A minted id is announced once, by the client, before anything is sent.
#[test]
fn a_minted_launch_id_is_announced_once() {
    let env = Env::new();
    let out = env.run(&["-H", "far", "--harness", "claude"]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{:?}\n{stderr}", out.status);
    assert_eq!(stderr.matches("launch: ").count(), 1, "{stderr}");
    let id = stderr
        .lines()
        .find_map(|l| l.strip_prefix("launch: "))
        .expect("announced");
    assert!(
        env.receipt(id.trim()).is_some(),
        "recorded under it: {stderr}"
    );
}

/// A command that is no launch runs there too, and its output comes back.
#[test]
fn a_listing_runs_there() {
    let env = Env::new();
    let out = env.run(&["-H", "far", "list"]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{:?}\n{stderr}", out.status);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("profiles"),
        "{stderr}"
    );
}

/// Another build answering is refused before anything is sent.
#[test]
fn another_build_is_refused_before_anything_is_sent() {
    let env = Env::with_ssh("#!/bin/sh\nprintf '\\nhrafnar-serve 0000 0000\\n'\nsleep 5\n");
    let out = env.run(&["-H", "far", "--harness", "claude", "--launch-id", "other"]);
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("another hrafnar build"), "{stderr}");
    assert!(env.receipt("other").is_none(), "nothing started");
}

/// ssh's own failure is told apart from a host that does not answer as
/// hrafnar does, and from one with no hrafnar.
#[test]
fn a_failed_connection_and_a_missing_hrafnar_are_named() {
    let unreachable = Env::with_ssh("#!/bin/sh\necho 'ssh: no route' >&2\nexit 255\n");
    let out = unreachable.run(&["-H", "far", "list"]);
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("could not reach far over ssh"), "{stderr}");

    let missing = Env::with_ssh("#!/bin/sh\nprintf '\\nhrafnar-serve-missing\\n'\nexit 127\n");
    let out = missing.run(&["-H", "far", "list"]);
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("has no hrafnar"), "{stderr}");
}

/// A signal to the client reaches the far command, which ends its turn and
/// records it, and the client reports the far status.
#[test]
fn a_signal_ends_the_far_turn_and_is_recorded_there() {
    let env = Env::new();
    std::fs::write(env.root.join("home/hang"), "").expect("hang");
    let child = env.start(&["-H", "far", "--harness", "claude", "--launch-id", "stopped"]);
    let hanging = env.root.join("home/hanging");
    eventually("the far turn is running", || hanging.exists());
    let pid = libc::pid_t::try_from(child.id()).expect("pid");
    // SAFETY: signalling a child this test started and has not reaped.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let out = child.wait_with_output().expect("exits");
    assert_eq!(out.status.code(), Some(143), "{}", stderr_of(&out));
    eventually("the far launch is sealed", || {
        find(&env.root.join("data"), "stopped.end").is_some()
    });
}

/// The link is lost mid-turn: the client says the outcome is unknown and
/// names the submission, and the far command, told by its lifeline, ends its
/// turn and records why.
#[test]
fn a_lost_link_is_an_unknown_outcome_and_stops_the_far_run() {
    let env = Env::new();
    std::fs::write(env.root.join("home/hang"), "").expect("hang");
    let child = env.start(&["-H", "far", "--harness", "claude", "--launch-id", "lost"]);
    let hanging = env.root.join("home/hanging");
    eventually("the far turn is running", || hanging.exists());
    let server: libc::pid_t = std::fs::read_to_string(env.root.join("home/ssh-pid"))
        .expect("pid")
        .trim()
        .parse()
        .expect("a pid");
    // SAFETY: killing the serving end this test's ssh started.
    unsafe { libc::kill(server, libc::SIGKILL) };
    let out = child.wait_with_output().expect("exits");
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("is unknown"), "{stderr}");
    assert!(stderr.contains("submission "), "{stderr}");
    eventually("the far turn records why it ended", || {
        env.recorded("hrafnar lost the host it was run from")
    });
    // The record the client named is this submission's.
    let nonce = stderr
        .split("submission ")
        .nth(1)
        .and_then(|rest| {
            rest.split(|c: char| !c.is_ascii_hexdigit() && c != '-')
                .next()
        })
        .expect("a nonce")
        .to_owned();
    eventually("the view shows it", || {
        let view = env.run(&["sessions", "--launch", "lost"]);
        String::from_utf8_lossy(&view.stdout).contains(&format!("submission: {nonce}"))
    });
}

#[test]
fn an_unconfirmed_remote_refusal_keeps_the_far_seal_and_conditions_advice() {
    let env = Env::with_ssh(SSH_WITHOUT_EXIT);
    std::fs::write(env.root.join("home/refuse"), "").expect("refuse");
    let out = env.run(&["-H", "far", "--harness", "claude", "--launch-id", "refused"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{stdout}\n{}", stderr_of(&out));
    assert!(stdout.contains("blocked: auth"), "{stdout}");
    assert!(stdout.contains("wait for confirmed teardown"), "{stdout}");

    let view = env.run(&["sessions", "--launch", "refused", "--json"]);
    let view: serde_json::Value = serde_json::from_slice(&view.stdout).expect("launch view");
    assert_eq!(view["end"]["exit_code"], 8, "{view}");
    assert_eq!(view["end"]["settled"], true, "{view}");
    assert_eq!(
        view["end"]["selected"], view["attempts"][0]["run_id"],
        "{view}"
    );
}

/// A hook answers for this host's Claude Code session alone.
#[test]
fn a_hook_is_refused_for_another_host() {
    let env = Env::new();
    let out = env.run(&["-H", "far", "hook", "claude-pretooluse"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr_of(&out));
    assert!(stderr_of(&out).contains("-H"), "{}", stderr_of(&out));
}

#[test]
fn a_remote_watch_ends_when_the_local_reader_leaves() {
    use std::io::{BufRead, BufReader};

    let env = Env::new();
    let session = "0b7a4c2e-1111-4222-8333-9444555566ee";
    let transcripts = env.root.join("home/.claude/projects/-p");
    std::fs::create_dir_all(&transcripts).expect("claude project");
    std::fs::write(transcripts.join(format!("{session}.jsonl")), "").expect("transcript");
    for (args, empty) in [
        (&["ps"][..], "launches"),
        (&["transcript", session][..], "entries"),
    ] {
        let mut watch = env.start(&[&["-H", "far"], args, &["--json", "--watch"]].concat());
        let mut reader = BufReader::new(watch.stdout.take().expect("stdout"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("first line");
        let first: serde_json::Value = serde_json::from_str(&line).expect("json");
        assert_eq!(first[empty], serde_json::json!([]));
        drop(reader);
        assert!(watch.wait().expect("watch ends").success());
    }
}
