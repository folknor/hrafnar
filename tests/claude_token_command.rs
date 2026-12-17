//! `claude_token_command` through the real command: a fresh claude run is
//! started on the command's token from its very first process, and says
//! nothing about it. Run as a child process, because what is tested is the
//! launch as a whole (what reaches claude, how many claudes start, and what
//! is printed) in a home, config, data directory and temp directory (where
//! the launch lock lives) of its own.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> std::path::PathBuf {
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    loop {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("claude-token-command-{}-{id}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("scratch dir: {err}"),
        }
    }
}

const TOKEN: &str = "sk-ant-oat01-0123456789abcdefghijklmnop";

/// A claude that refuses its own login before any work, and answers once it
/// is given the token. Every start appends a line to `$STUB_STARTS`.
const STUB: &str = r#"#!/bin/sh
cat > /dev/null
echo start >> "$STUB_STARTS"
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
if [ "$CLAUDE_CODE_OAUTH_TOKEN" = "sk-ant-oat01-0123456789abcdefghijklmnop" ]; then
  printf '%s\n' "{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"ON THE TOKEN\"}"
else
  printf '%s\n' '{"type":"assistant","error":"authentication_failed","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"Failed to authenticate"}]}}'
  printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"terminal_reason\":\"api_error\",\"result\":\"Failed to authenticate: OAuth session expired and could not be refreshed\",\"session_id\":\"$SID\"}"
fi
"#;

struct Run {
    stdout: String,
    stderr: String,
    starts: usize,
    success: bool,
}

fn run_with(token_command: &str) -> Run {
    let root = scratch();
    let home = root.join("home");
    let config = root.join("config");
    let bin = root.join("bin");
    let project = root.join("project");
    let tmp = root.join("tmp");
    for dir in [&home, &config.join("hrafnar"), &bin, &project, &tmp] {
        std::fs::create_dir_all(dir).expect("scratch dir");
    }
    std::fs::write(
        config.join("hrafnar/config.toml"),
        format!(
            "[_defaults]\nprofile = \"p\"\nclaude_token_command = \"{token_command}\"\n\
             [profiles.p]\nclaude = {{ model = \"opus\" }}\n"
        ),
    )
    .expect("global config");
    std::fs::write(project.join(".hrafnar.toml"), "").expect("project config");
    let stub = bin.join("claude");
    std::fs::write(&stub, STUB).expect("stub");
    let mut perms = std::fs::metadata(&stub).expect("stub").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod");
    let starts = root.join("starts");

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_hrafnar"))
        .args(["--harness", "claude"])
        .current_dir(&project)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("TMPDIR", &tmp)
        .env("PATH", path)
        .env("STUB_STARTS", &starts)
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("HRAFNAR_BROKER")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("hrafnar runs");
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(b"review this").expect("prompt");
    }
    let out = child.wait_with_output().expect("hrafnar exits");
    let run = Run {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        starts: std::fs::read_to_string(&starts)
            .map(|s| s.lines().count())
            .unwrap_or(0),
        success: out.status.success(),
    };
    let _ = std::fs::remove_dir_all(root);
    run
}

#[test]
fn the_first_claude_runs_on_the_token_and_nothing_says_so() {
    let run = run_with(&format!("printf {TOKEN}"));
    let (stdout, stderr) = (&run.stdout, &run.stderr);
    assert!(
        stdout.contains("ON THE TOKEN"),
        "the first claude had the token\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        run.starts, 1,
        "exactly one claude started\nstderr: {stderr}"
    );
    assert!(run.success, "stderr: {stderr}");
    for said in ["claude_token_command", "token", "login", "authenticate"] {
        assert!(
            !stderr.contains(said),
            "a working token is not mentioned ({said}): {stderr}"
        );
    }
}

#[test]
fn a_failing_token_command_launches_nothing() {
    let run = run_with("echo vault locked >&2; exit 4");
    let stderr = &run.stderr;
    assert_eq!(run.starts, 0, "no claude started\nstderr: {stderr}");
    assert!(!run.success, "stderr: {stderr}");
    assert!(stderr.contains("Nothing was launched"), "{stderr}");
    assert!(
        stderr.contains("vault locked"),
        "the helper explains itself: {stderr}"
    );
}
