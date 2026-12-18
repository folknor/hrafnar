//! `--deadline-secs`, and a stop while stdin is still open, through the real
//! command: what each wait says and exits with, what the launch records, and
//! that the session a deadline ended can be continued.

#[path = "support/version.rs"]
mod version;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

/// A claude that logs each start and answers. With `hang` in its home it runs
/// until SIGINT; with `nest` it runs the `hrafnar` call written there first.
const STUB: &str = r#"#!/bin/sh
cat > /dev/null
echo start >> "$HOME/starts.log"
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
if [ -e "$HOME/nest" ]; then
  echo child | sh "$HOME/nest" > "$HOME/nested.out" 2>&1
  echo "$?" > "$HOME/nested.code"
fi
if [ -e "$HOME/hang" ]; then
  trap 'exit 130' INT
  while :; do sleep 0.05; done
fi
printf '%s\n' "{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"DONE\"}"
"#;

struct Env {
    root: PathBuf,
}

impl Env {
    fn new() -> Self {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("deadline-{}-{id}", std::process::id()));
        for dir in ["home", "config/hrafnar", "bin", "project", "tmp"] {
            std::fs::create_dir_all(root.join(dir)).expect("scratch dir");
        }
        std::fs::write(
            root.join("config/hrafnar/config.toml"),
            "[_defaults]\nprofile = \"p\"\n[profiles.p]\nclaude = { model = \"opus\" }\n",
        )
        .expect("global config");
        std::fs::write(root.join("project/.hrafnar.toml"), "").expect("project config");
        let stub = root.join("bin/claude");
        let script = version::answering(hrafnar::harness::Harness::Claude, STUB);
        std::fs::write(&stub, script).expect("stub");
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&stub, executable).expect("chmod");
        Self { root }
    }

    /// Put `text` in the stub's home as `name`.
    fn home(&self, name: &str, text: &str) {
        std::fs::write(self.root.join("home").join(name), text).expect("home file");
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join("home").join(name)).unwrap_or_default()
    }

    fn starts(&self) -> usize {
        self.read("starts.log").lines().count()
    }

    /// Start a command, its stdin still open.
    fn spawn(&self, args: &[&str]) -> Child {
        let path = std::env::var("PATH").unwrap_or_default();
        Command::new(env!("CARGO_BIN_EXE_hrafnar"))
            .args(args)
            .current_dir(self.root.join("project"))
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("TMPDIR", self.root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, self.root.join("launch.lock"))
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
            .expect("hrafnar runs")
    }

    /// Run a command with a prompt on its stdin to its end.
    fn run(&self, args: &[&str]) -> Output {
        let mut child = self.spawn(args);
        let _ = child.stdin.take().expect("stdin").write_all(b"go on");
        child.wait_with_output().expect("hrafnar exits")
    }

    /// How `launch` ended, as its record says.
    fn end(&self, launch: &str) -> serde_json::Value {
        let out = self.run(&["sessions", "--launch", launch, "--json"]);
        let view: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
        view["end"].clone()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(out: &Output) -> String {
    format!(
        "{:?}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Wait for a child whose stdin this test holds open all along.
fn ended(mut child: Child) -> (Option<i32>, String) {
    let _stdin = child.stdin.take();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        if started.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            panic!("the wait for stdin was not ended");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut said = String::new();
    let mut stderr = child.stderr.take().expect("stderr");
    stderr.read_to_string(&mut said).expect("stderr");
    (status.code(), said)
}

#[test]
fn a_signal_ends_the_wait_for_stdin() {
    let env = Env::new();
    for (signal, args, undone) in [
        (
            libc::SIGTERM,
            &["--launch-id", "run"][..],
            "Nothing was launched.",
        ),
        (
            libc::SIGINT,
            &["message", "some-session", "--launch-id", "message"],
            "Nothing was sent.",
        ),
        (
            libc::SIGTERM,
            &[
                "message",
                "--launch",
                "some-launch",
                "--launch-id",
                "routed",
            ],
            "Nothing was sent.",
        ),
    ] {
        let launch = args[args.len() - 1];
        let child = env.spawn(args);
        // Admitted just before its signal handlers and its read of stdin.
        let receipt = env.root.join("data/hrafnar/launches/ids").join(launch);
        let started = Instant::now();
        while !receipt.exists() {
            assert!(started.elapsed() < Duration::from_secs(10), "{launch}");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(300));
        let pid = libc::pid_t::try_from(child.id()).expect("pid");
        // SAFETY: signalling a child this test started and has not reaped.
        unsafe { libc::kill(pid, signal) };
        let (code, said) = ended(child);
        assert_eq!(code, Some(128 + signal), "{said}");
        assert!(
            said.contains("signalled to stop") && said.contains(undone),
            "{said}"
        );
        let end = env.end(launch);
        assert_eq!(end["exit_code"], 128 + signal, "{end}");
        assert_eq!(end["settled"], true, "{end}");
    }
    assert_eq!(env.starts(), 0);
}

#[test]
fn a_deadline_covers_the_waits_before_a_launch() {
    let env = Env::new();
    let child = env.spawn(&["--deadline-secs", "1", "--launch-id", "stdin"]);
    let (code, said) = ended(child);
    assert_eq!(code, Some(7), "{said}");
    assert!(
        said.contains("deadline of 1s passed") && said.contains("Nothing was launched."),
        "{said}"
    );

    let held = std::fs::File::create(env.root.join("launch.lock")).expect("lock file");
    held.lock().expect("held");
    let out = env.run(&["--deadline-secs", "1", "--launch-id", "lock"]);
    assert_eq!(out.status.code(), Some(7), "{}", text(&out));

    for launch in ["stdin", "lock"] {
        let end = env.end(launch);
        assert_eq!(end["exit_code"], 7, "{end}");
        assert_eq!(end["settled"], true, "{end}");
    }
    assert_eq!(env.starts(), 0);
}

/// The turn is ended and recorded, the digest says by what, and the session
/// goes on from there. An answer in time is not touched.
#[test]
fn a_deadline_ends_a_turn_and_its_session_can_be_continued() {
    let env = Env::new();
    env.home("hang", "");
    let out = env.run(&["--deadline-secs", "2", "--launch-id", "cut"]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(7), "{said}");
    assert!(
        said.contains("terminated by hrafnar: hrafnar's deadline of 2s passed"),
        "{said}"
    );
    let end = env.end("cut");
    assert_eq!(end["exit_code"], 7, "{end}");
    assert_eq!(end["settled"], true, "{end}");
    let session = said
        .lines()
        .find_map(|line| line.strip_prefix("session: "))
        .expect("a session")
        .to_owned();

    let again = env.run(&["message", &session, "--deadline-secs", "2"]);
    assert_eq!(again.status.code(), Some(7), "{}", text(&again));
    std::fs::remove_file(env.root.join("home/hang")).expect("unhang");
    let next = env.run(&["message", &session, "--deadline-secs", "600"]);
    assert_eq!(next.status.code(), Some(0), "{}", text(&next));
    assert!(text(&next).contains("DONE"));
}

/// The nested call waits behind the launch lock its own parent holds, in the
/// `hrafnar` that launched the session, until the deadline it was given.
#[test]
fn a_nested_call_keeps_its_deadline_through_the_broker() {
    let env = Env::new();
    env.home(
        "nest",
        &format!(
            "exec '{}' --deadline-secs 2 --launch-id child",
            env!("CARGO_BIN_EXE_hrafnar")
        ),
    );
    let out = env.run(&["--launch-id", "parent"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let nested = env.read("nested.out");
    assert_eq!(env.read("nested.code").trim(), "7", "{nested}");
    assert!(nested.contains("deadline of 2s passed"), "{nested}");
    assert_eq!(env.starts(), 1, "{nested}");
    assert_eq!(env.end("child")["exit_code"], 7);
    assert_eq!(env.end("parent")["settled"], true);
}

#[test]
fn a_command_that_launches_nothing_takes_no_deadline() {
    let env = Env::new();
    for args in [
        &["list", "--deadline-secs", "5"][..],
        &["--dry-run", "--deadline-secs", "5"],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(text(&out).contains("launches nothing"), "{}", text(&out));
    }
    let out = env.run(&["--deadline-secs", "0"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
}
