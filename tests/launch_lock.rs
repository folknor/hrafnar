//! A signal while a launch waits for the host launch lock, through the real
//! command: the wait ends at once, nothing is started, and the command says
//! so and exits with the signal's status, as its launch records. Each test
//! holds the lock file its commands use, so they wait until it lets go.

#[path = "support/version.rs"]
mod version;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

/// A claude that logs each start and answers; under `refuse`, it fails to log
/// in before any work, unless it is given a token.
const STUB: &str = r#"#!/bin/sh
cat > /dev/null
echo start >> "$HOME/starts.log"
if [ -e "$HOME/slow" ]; then sleep 6; fi
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
if [ -e "$HOME/refuse" ] && [ -z "$CLAUDE_CODE_OAUTH_TOKEN" ]; then
  printf '%s\n' '{"type":"assistant","error":"authentication_failed","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"Failed to authenticate"}]}}'
  printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"terminal_reason\":\"api_error\",\"result\":\"Failed to authenticate\",\"session_id\":\"$SID\"}"
else
  printf '%s\n' "{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"DONE\"}"
fi
"#;

struct Env {
    root: PathBuf,
}

/// A command waiting for the lock, with its stderr so far.
struct Waiting {
    child: Child,
    stderr: std::io::BufReader<std::process::ChildStderr>,
    said: String,
}

impl Env {
    fn new() -> Self {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("launch-lock-{}-{id}", std::process::id()));
        for dir in ["home", "config/hrafnar", "bin", "project", "tmp"] {
            std::fs::create_dir_all(root.join(dir)).expect("scratch dir");
        }
        let env = Self { root };
        // The token command puts the lock file the test holds in place, so
        // the auth retry that follows it has to wait.
        std::fs::write(
            env.root.join("config/hrafnar/config.toml"),
            format!(
                "[_defaults]\nprofile = \"p\"\nclaude_token_command = \"sh {}\"\n\
                 [profiles.p]\nclaude = {{ model = \"opus\" }}\n",
                env.root.join("token.sh").display()
            ),
        )
        .expect("global config");
        std::fs::write(
            env.root.join("token.sh"),
            format!(
                "mv '{}' '{}'\necho sk-ant-oat01-0123456789abcdefghijklmnop\n",
                env.root.join("held.lock").display(),
                env.lock().display()
            ),
        )
        .expect("token command");
        std::fs::write(env.root.join("project/.hrafnar.toml"), "").expect("project config");
        let stub = env.root.join("bin/claude");
        let script = version::answering(hrafnar::harness::Harness::Claude, STUB);
        std::fs::write(&stub, script).expect("stub");
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&stub, executable).expect("chmod");
        env
    }

    fn lock(&self) -> PathBuf {
        self.root.join("launch.lock")
    }

    fn starts(&self) -> usize {
        std::fs::read_to_string(self.root.join("home/starts.log"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn spawn(&self, args: &[&str]) -> Child {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut child = Command::new(env!("CARGO_BIN_EXE_hrafnar"))
            .args(args)
            .current_dir(self.root.join("project"))
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("TMPDIR", self.root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, self.lock())
            .env(
                "PATH",
                format!("{}:{path}", self.root.join("bin").display()),
            )
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("HRAFNAR_BROKER")
            .env_remove("HRAFNAR_CONFIG_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hrafnar runs");
        let _ = child.stdin.take().expect("stdin").write_all(b"go on");
        child
    }

    /// Start a command and return once it says it waits for the lock.
    fn waiting(&self, args: &[&str]) -> Waiting {
        let mut child = self.spawn(args);
        let mut stderr = std::io::BufReader::new(child.stderr.take().expect("stderr"));
        let mut said = String::new();
        while !said.contains("Waiting for the hrafnar launch lock") {
            let read = stderr.read_line(&mut said).expect("stderr");
            assert!(read > 0, "it never waited for the lock: {said}");
        }
        Waiting {
            child,
            stderr,
            said,
        }
    }

    /// How `launch` ended, as its record says.
    fn end(&self, launch: &str) -> serde_json::Value {
        let out = self
            .spawn(&["sessions", "--launch", launch, "--json"])
            .wait_with_output()
            .expect("sessions");
        let view: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
        view["end"].clone()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Waiting {
    /// Send `signal`, and return the exit status and all of stderr. Fails if
    /// the command does not end promptly.
    fn signalled(mut self, signal: i32) -> (Option<i32>, String) {
        let pid = libc::pid_t::try_from(self.child.id()).expect("pid");
        let sent = Instant::now();
        // SAFETY: signalling a child this test started and has not reaped.
        unsafe { libc::kill(pid, signal) };
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                break status;
            }
            if sent.elapsed() > Duration::from_secs(8) {
                let _ = self.child.kill();
                panic!("the signal did not end the wait");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        std::io::Read::read_to_string(&mut self.stderr, &mut self.said).expect("stderr");
        (status.code(), self.said)
    }
}

fn hold(path: &std::path::Path) -> std::fs::File {
    let file = std::fs::File::create(path).expect("lock file");
    file.lock().expect("held");
    file
}

/// Under the default spacing the second harness could not start until the
/// first run ended.
#[test]
fn a_run_with_no_spacing_lets_the_next_launch_while_it_runs() {
    let env = Env::new();
    std::fs::write(env.root.join("home/slow"), "").expect("slow");
    let started = |count: usize| {
        let since = Instant::now();
        while env.starts() < count {
            assert!(
                since.elapsed() < Duration::from_secs(8),
                "harness {count} never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let mut first = env.spawn(&["--launch-spacing-secs", "0"]);
    started(1);
    let second = env.spawn(&["--launch-spacing-secs", "0"]);
    started(2);
    assert!(
        first.try_wait().expect("wait").is_none(),
        "the second waited for the first run to end"
    );
    for run in [first, second] {
        let out = run.wait_with_output().expect("run ends");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn a_signal_ends_a_runs_wait_and_nothing_is_launched() {
    let env = Env::new();
    let _held = hold(&env.lock());
    for (signal, launch) in [(libc::SIGINT, "int"), (libc::SIGTERM, "term")] {
        let (code, said) = env.waiting(&["--launch-id", launch]).signalled(signal);
        assert_eq!(code, Some(128 + signal), "{said}");
        assert!(
            said.contains("signalled to stop") && said.contains("Nothing was launched."),
            "{said}"
        );
        let end = env.end(launch);
        assert_eq!(end["exit_code"], 128 + signal, "{end}");
        assert_eq!(end["settled"], true, "{end}");
    }
    assert_eq!(env.starts(), 0);
}

#[test]
fn a_signal_ends_a_messages_wait_and_the_session_stays_usable() {
    let env = Env::new();
    let ran = env.spawn(&[]).wait_with_output().expect("run ends");
    let stdout = String::from_utf8_lossy(&ran.stdout).into_owned();
    let sid = stdout
        .lines()
        .find_map(|line| line.strip_prefix("session: "))
        .expect("a session");

    let held = hold(&env.lock());
    let (code, said) = env
        .waiting(&["message", sid, "--launch-id", "stopped"])
        .signalled(libc::SIGINT);
    assert_eq!(code, Some(130), "{said}");
    assert!(said.contains("Nothing was sent."), "{said}");
    assert!(
        !said.contains("turn(s)"),
        "no turn was started, so none is ended: {said}"
    );
    assert_eq!(env.end("stopped")["settled"], true);
    assert_eq!(env.starts(), 1);

    drop(held);
    let next = env
        .spawn(&["message", sid])
        .wait_with_output()
        .expect("message ends");
    assert!(
        next.status.success(),
        "the stopped message left no claim: {}",
        String::from_utf8_lossy(&next.stderr)
    );
}

#[test]
fn a_signal_ends_the_auth_retrys_wait_and_no_second_claude_starts() {
    let env = Env::new();
    std::fs::write(env.root.join("home/refuse"), "").expect("refuse");
    let _held = hold(&env.root.join("held.lock"));
    let (code, said) = env
        .waiting(&["--launch-id", "retry"])
        .signalled(libc::SIGINT);
    assert_eq!(code, Some(130), "{said}");
    assert!(
        said.contains("hrafnar is stopping; not retrying."),
        "{said}"
    );
    assert_eq!(env.starts(), 1);
    assert_eq!(env.end("retry")["settled"], true);
}
