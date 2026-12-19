//! A profile with `nested = "required"`: its runs and every message to its
//! session start the broker that serves nested `hrafnar` calls, or refuse
//! before the harness starts; a profile without it warns and runs on. Run as
//! child processes, the real command end to end, in a home, config, data and
//! temp directory of its own.

#[path = "support/version.rs"]
mod version;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> PathBuf {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    loop {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("nested-required-{}-{id}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("scratch dir: {err}"),
        }
    }
}

/// A claude that answers, and appends whether it was given a live broker
/// socket to `seen`. A resumed turn that finds `nest` removes it and runs
/// one nested `hrafnar` launch before answering.
fn stub(seen: &Path, nest: &Path) -> String {
    format!(
        r#"#!/bin/sh
cat > /dev/null
if [ -n "$HRAFNAR_BROKER" ] && [ -S "$HRAFNAR_BROKER" ]; then
  echo broker >> '{seen}'
else
  echo none >> '{seen}'
fi
SID=""
RESUMED=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  if [ "$prev" = "--resume" ]; then RESUMED=1; fi
  prev="$a"
done
if [ -n "$RESUMED" ] && [ -f '{nest}' ]; then
  rm -f '{nest}'
  echo child | '{hrafnar}' -p opt --harness claude > /dev/null 2>&1
fi
printf '%s\n' "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}}"
printf '%s\n' "{{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"DONE\"}}"
"#,
        seen = seen.display(),
        nest = nest.display(),
        hrafnar = env!("CARGO_BIN_EXE_hrafnar"),
    )
}

struct Env {
    root: PathBuf,
    data: PathBuf,
    project: PathBuf,
    path: String,
    seen: PathBuf,
}

impl Env {
    /// A scratch tree whose global config defines `req` (nested required)
    /// and `opt` (the default), both on claude, with its data base at
    /// `data` under the scratch root.
    fn new(data: &str) -> Self {
        let root = scratch();
        for dir in ["home", "config/hrafnar", "bin", "project", "tmp"] {
            std::fs::create_dir_all(root.join(dir)).expect("scratch dir");
        }
        std::fs::write(
            root.join("config/hrafnar/config.toml"),
            "[profiles.req]\nnested = \"required\"\nclaude = {}\n\
             [profiles.opt]\nclaude = {}\n",
        )
        .expect("global config");
        let project = root.join("project");
        std::fs::write(project.join(".hrafnar.toml"), "").expect("project config");
        let seen = root.join("seen");
        let nest = root.join("nest");
        let claude = root.join("bin/claude");
        let script = version::answering(hrafnar::harness::Harness::Claude, &stub(&seen, &nest));
        std::fs::write(&claude, script).expect("stub");
        let mut perms = std::fs::metadata(&claude).expect("stub").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&claude, perms).expect("chmod");
        Env {
            path: format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
            data: root.join(data),
            root,
            project,
            seen,
        }
    }

    fn hrafnar(&self, args: &[&str]) -> std::process::Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hrafnar"))
            .args(args)
            .current_dir(&self.project)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("TMPDIR", self.root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, self.root.join("launch.lock"))
            .env("PATH", &self.path)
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
            stdin.write_all(b"go on").expect("prompt");
        }
        child.wait_with_output().expect("hrafnar exits")
    }

    /// The `end` of launch `id`, as `sessions --launch --json` reports it.
    fn end_of(&self, id: &str) -> serde_json::Value {
        let out = self.hrafnar(&["sessions", "--launch", id, "--json"]);
        assert!(out.status.success(), "{}", text(&out));
        let view: serde_json::Value = serde_json::from_slice(&out.stdout).expect("launch json");
        view["end"].clone()
    }

    /// What the stub saw, one line per time it ran.
    fn seen(&self) -> Vec<String> {
        std::fs::read_to_string(&self.seen)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn sessions(&self) -> String {
        std::fs::read_to_string(self.data.join("hrafnar/sessions.jsonl")).unwrap_or_default()
    }

    /// Every session row, in the order written.
    fn rows(&self) -> Vec<serde_json::Value> {
        self.sessions()
            .lines()
            .map(|l| serde_json::from_str(l).expect("a session row"))
            .collect()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(out: &std::process::Output) -> String {
    format!(
        "status: {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn session_of(out: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    stdout
        .lines()
        .chain(stderr.lines())
        .find_map(|l| l.strip_prefix("session: "))
        .unwrap_or_else(|| panic!("a session id\n{}", text(out)))
        .trim()
        .to_owned()
}

/// A data base so deep that no broker socket under it fits a Unix socket
/// address, though every file hrafnar keeps there still can.
fn overlong() -> String {
    format!("data/{}", "d".repeat(120))
}

#[test]
fn a_required_run_whose_broker_cannot_start_never_starts_its_harness() {
    let env = Env::new(&overlong());
    // A dry run starts the broker to know, and warns that the real run
    // would be refused.
    let previewed = env.hrafnar(&["-p", "req", "--harness", "claude", "--dry-run"]);
    assert_eq!(previewed.status.code(), Some(0), "{}", text(&previewed));
    let stderr = String::from_utf8_lossy(&previewed.stderr);
    assert!(
        stderr.contains("nested = \"required\"") && stderr.contains("A real run would be refused."),
        "{}",
        text(&previewed)
    );
    let out = env.hrafnar(&[
        "-p",
        "req",
        "--harness",
        "claude",
        "--launch-id",
        "refused-run",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nested = \"required\""), "{}", text(&out));
    assert!(stderr.contains("socket path too long"), "{}", text(&out));
    assert!(env.seen().is_empty(), "the harness never started");
    // The reason a caller can read without the prose.
    let end = env.end_of("refused-run");
    assert_eq!(end["exit_code"], 1, "{end}");
    assert_eq!(
        end["refusal"],
        serde_json::json!({
            "reason": "required_nested_broker_unavailable",
            "detail": "socket_path_too_long",
        }),
        "{end}"
    );
}

#[test]
fn an_optional_run_whose_broker_cannot_start_warns_and_runs() {
    let env = Env::new(&overlong());
    let out = env.hrafnar(&["-p", "opt", "--harness", "claude"]);
    assert!(out.status.success(), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning: nested hrafnar calls unavailable for this run"),
        "{}",
        text(&out)
    );
    assert_eq!(env.seen(), ["none"]);
}

#[test]
fn a_required_session_keeps_its_broker_on_every_message_or_refuses() {
    let env = Env::new("data");
    let fresh = env.hrafnar(&["-p", "req", "--harness", "claude"]);
    assert!(fresh.status.success(), "{}", text(&fresh));
    let session = session_of(&fresh);
    assert!(
        env.sessions().contains("\"nested_required\":true"),
        "the row records the requirement\n{}",
        env.sessions()
    );

    // A message carries no profile: the requirement comes from the row, and
    // the resume's own row carries it on.
    let message = env.hrafnar(&["message", &session]);
    assert!(message.status.success(), "{}", text(&message));
    assert_eq!(env.seen(), ["broker", "broker"]);
    let rows = env.rows();
    assert_eq!(rows.len(), 2, "{}", env.sessions());
    assert_eq!(rows[1]["session_id"], session.as_str());
    assert_eq!(rows[1]["nested_required"], true, "{}", env.sessions());

    // A broker directory that cannot be created: the message refuses
    // before it resumes, and the harness does not run again.
    let broker = env.data.join("hrafnar/broker");
    std::fs::remove_dir_all(&broker).expect("broker dir from the runs");
    std::fs::write(&broker, "").expect("a file in its place");
    // A dry run starts the broker to know, and warns that the real
    // message would be refused.
    let previewed = env.hrafnar(&["message", "--dry-run", &session]);
    assert_eq!(previewed.status.code(), Some(0), "{}", text(&previewed));
    let stderr = String::from_utf8_lossy(&previewed.stderr);
    assert!(
        stderr.contains("nested = \"required\"")
            && stderr.contains("The real command would be refused."),
        "{}",
        text(&previewed)
    );
    let refused = env.hrafnar(&["message", "--launch-id", "refused-message", &session]);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    // Typed through the message path's rewording, with no detail: this
    // failure is not one the refusal classifies.
    assert_eq!(
        env.end_of("refused-message")["refusal"],
        serde_json::json!({"reason": "required_nested_broker_unavailable"}),
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("nested = \"required\""),
        "{}",
        text(&refused)
    );
    assert!(stderr.contains("Nothing was sent"), "{}", text(&refused));
    assert_eq!(
        env.seen(),
        ["broker", "broker"],
        "the harness never resumed"
    );
}

/// The relationship the requirement exists to keep: a launch the session
/// makes through its broker records the session's run as its parent, and
/// records none of the requirement, which belongs to the outer profile. In
/// a resumed turn, whose message releases the host launch lock once the
/// harness has started, so the nested launch is not held up behind it.
#[test]
fn a_nested_launch_from_a_required_session_records_its_parent() {
    let env = Env::new("data");
    let fresh = env.hrafnar(&["-p", "req", "--harness", "claude"]);
    assert!(fresh.status.success(), "{}", text(&fresh));
    let session = session_of(&fresh);
    std::fs::write(env.root.join("nest"), "").expect("nest trigger");
    let message = env.hrafnar(&["message", &session]);
    assert!(message.status.success(), "{}", text(&message));
    assert!(!env.root.join("nest").exists(), "the resumed turn nested");

    let rows = env.rows();
    let outer = rows
        .iter()
        .rev()
        .find(|r| r["session_id"] == session.as_str())
        .expect("the resume's row");
    let child = rows
        .iter()
        .find(|r| r["session_id"] != session.as_str())
        .unwrap_or_else(|| panic!("the nested launch's row\n{}", env.sessions()));
    assert!(outer["run_id"].is_string(), "{outer}");
    assert_eq!(child["parent_run"], outer["run_id"], "{}", env.sessions());
    assert!(child.get("nested_required").is_none(), "{child}");
}

#[test]
fn an_optional_session_records_no_requirement() {
    let env = Env::new("data");
    let fresh = env.hrafnar(&["-p", "opt", "--harness", "claude"]);
    assert!(fresh.status.success(), "{}", text(&fresh));
    assert_eq!(
        env.seen(),
        ["broker"],
        "a broker is still served when it can be"
    );
    assert!(
        !env.sessions().contains("nested_required"),
        "{}",
        env.sessions()
    );
}
