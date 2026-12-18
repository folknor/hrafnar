//! What reaches stdout is part of a command's status (`hrafnar::out`): a
//! reader that closed its pipe changes nothing and panics nothing, and a
//! stdout that fails outright fails a command that otherwise succeeded, with
//! the launch sealed at that same status. Run as child processes, the real
//! command end to end, in a home, config, data and temp directory of its own.

#[path = "support/version.rs"]
mod version;

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> std::path::PathBuf {
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    loop {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("stdout-delivery-{}-{id}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("scratch dir: {err}"),
        }
    }
}

/// A claude that answers.
const STUB: &str = r#"#!/bin/sh
cat > /dev/null
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
printf '%s\n' "{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"DONE\"}"
"#;

struct Env {
    root: std::path::PathBuf,
    project: std::path::PathBuf,
    path: String,
}

impl Env {
    fn new() -> Self {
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
        let claude = root.join("bin/claude");
        let script = version::answering(hrafnar::harness::Harness::Claude, STUB);
        std::fs::write(&claude, script).expect("stub");
        let mut perms = std::fs::metadata(&claude).expect("stub").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&claude, perms).expect("chmod");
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
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("HRAFNAR_BROKER")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Run with `stdout` as the command's stdout and "go on" as its stdin.
    fn run(&self, args: &[&str], stdout: Stdio) -> std::process::Output {
        let mut child = self
            .command(args)
            .stdout(stdout)
            .spawn()
            .expect("hrafnar runs");
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().expect("stdin");
            let _ = stdin.write_all(b"go on");
        }
        child.wait_with_output().expect("hrafnar exits")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A pipe whose reader is gone before the command starts, so the first write
/// fails however little it prints, never racing a reader like `| head` does.
fn closed_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    writer.into()
}

fn dev_full() -> Stdio {
    std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .expect("/dev/full")
        .into()
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_closed_pipe_is_a_clean_exit() {
    let env = Env::new();
    for args in [
        &["man"][..],
        &["man", "config"],
        &["list", "--all"],
        &["sessions"],
    ] {
        let out = env.run(args, closed_pipe());
        let stderr = stderr_of(&out);
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        assert!(out.status.success(), "{args:?}: {:?}\n{stderr}", out.status);
    }
}

#[test]
fn help_into_a_closed_pipe_is_a_clean_exit() {
    let env = Env::new();
    let out = env.run(&["--help"], closed_pipe());
    assert!(
        out.status.success(),
        "{:?}\n{}",
        out.status,
        stderr_of(&out)
    );
}

#[test]
fn a_failed_stdout_fails_the_command() {
    let env = Env::new();
    let out = env.run(&["man"], dev_full());
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("writing to stdout failed"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn help_into_a_failed_stdout_fails() {
    let env = Env::new();
    let out = env.run(&["--help"], dev_full());
    assert_eq!(out.status.code(), Some(1), "{}", stderr_of(&out));
}

/// The run answered and was recorded; only its output was lost. It exits 1,
/// and its launch is sealed 1, not the 0 the run alone would have earned.
#[test]
fn a_run_whose_answer_cannot_be_written_seals_as_failed() {
    let env = Env::new();
    let control = env.run(
        &["--harness", "claude", "--launch-id", "delivered"],
        Stdio::piped(),
    );
    assert!(
        control.status.success(),
        "the fixture run must succeed on its own\n{}",
        stderr_of(&control)
    );

    let out = env.run(&["--harness", "claude", "--launch-id", "lost"], dev_full());
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("writing to stdout failed"), "{stderr}");

    let view = env.run(&["sessions", "--launch", "lost"], Stdio::piped());
    let shown = String::from_utf8_lossy(&view.stdout);
    assert!(shown.contains("exit: 1"), "{shown}\n{}", stderr_of(&view));
}

/// A closed stderr must not panic a run that otherwise succeeds.
#[test]
fn a_closed_stderr_leaves_a_run_alone() {
    let env = Env::new();
    let mut child = env
        .command(&["--harness", "claude"])
        .stdout(Stdio::piped())
        .stderr(closed_pipe())
        .spawn()
        .expect("hrafnar runs");
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("stdin");
        let _ = stdin.write_all(b"go on");
    }
    let out = child.wait_with_output().expect("hrafnar exits");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{:?}\n{stdout}", out.status);
    assert!(stdout.contains("DONE"), "{stdout}");
}
