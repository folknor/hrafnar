//! `hrafnar ps` end to end: a real run held mid-turn by a stub claude is
//! listed in flight with its launch, labels, harness and profile, and is gone
//! from the listing once it ends. `hrafnar transcript --watch` follows such a
//! run here too. Run as child processes in a home, config, data and temp
//! directory of their own.

#[path = "support/version.rs"]
mod version;

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> std::path::PathBuf {
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    loop {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("ps-{}-{id}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("scratch dir: {err}"),
        }
    }
}

/// A claude that reports its session, then holds the turn until `release`
/// appears beside its own directory.
const STUB: &str = r#"#!/bin/sh
cat > /dev/null
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
while [ ! -e "$(dirname "$0")/../release" ]; do sleep 0.05; done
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
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("HRAFNAR_BROKER")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn ps(&self, args: &[&str]) -> (serde_json::Value, String) {
        let mut all = vec!["ps"];
        all.extend_from_slice(args);
        let out = self.command(&all).output().expect("ps runs");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{:?}\n{stderr}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if args.contains(&"--json") {
            (serde_json::from_str(&stdout).expect("json"), stderr)
        } else {
            (serde_json::Value::String(stdout), stderr)
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::write(self.root.join("release"), "");
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_run_in_flight_is_listed_with_its_launch_and_gone_once_it_ends() {
    let env = Env::new();
    let (idle, _) = env.ps(&["--json"]);
    assert_eq!(idle["launches"], serde_json::json!([]));
    assert_eq!(idle["unreadable"], serde_json::json!([]));
    let (text, stderr) = env.ps(&[]);
    assert_eq!(text, "", "{stderr}");
    assert!(
        stderr.contains("nothing is running on this host"),
        "{stderr}"
    );

    let mut run = env
        .command(&[
            "--harness",
            "claude",
            "--launch-id",
            "busy",
            "--label",
            "item=86",
        ])
        .env("CLAUDE_CODE_SESSION_ID", "orch")
        .stdin(Stdio::piped())
        .spawn()
        .expect("run starts");
    {
        use std::io::Write;
        let mut stdin = run.stdin.take().expect("stdin");
        stdin.write_all(b"hold on").expect("prompt");
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let listing = loop {
        let (listing, _) = env.ps(&["--json"]);
        if listing["launches"][0]["state"] == "in_flight" {
            break listing;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never listed in flight: {listing:#}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let launch = &listing["launches"][0];
    assert_eq!(launch["launch"], "busy");
    assert_eq!(launch["verb"], "run");
    assert_eq!(launch["labels"]["item"], "86");
    assert_eq!(launch["harness"], "claude");
    assert_eq!(launch["profile"]["table"], "[profiles.p.claude]");
    assert_eq!(launch["owner"], "alive");
    let project = std::fs::canonicalize(&env.project).expect("project");
    assert_eq!(launch["project"], project.to_string_lossy().as_ref());
    let session = launch["runs"][0]["session"]
        .as_str()
        .expect("a session")
        .to_owned();
    assert_eq!(launch["runs"][0]["state"], "in_flight");
    assert_eq!(listing["runs_without_launch"], serde_json::json!([]));

    let (text, _) = env.ps(&[]);
    let text = text.as_str().expect("text").to_owned();
    assert!(
        text.contains("[in flight] busy / run / claude / [profiles.p.claude]"),
        "{text}"
    );
    assert!(text.contains(&format!("session: {session}")), "{text}");
    assert!(text.contains("labels:  item=86"), "{text}");

    let (selected, _) = env.ps(&["--json", "--label", "item=7"]);
    assert_eq!(selected["launches"], serde_json::json!([]));
    assert_eq!(selected["selected"]["item"], "7");

    assert!(text.contains("claude code session: orch"), "{text}");

    let elsewhere = env.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("other project");
    std::fs::write(elsewhere.join(".hrafnar.toml"), "").expect("project config");
    for (args, listed) in [
        (["-C", "."], 1),
        (["-C", "../elsewhere"], 0),
        (["--claude-session", "orch"], 1),
        (["--claude-session", "other"], 0),
    ] {
        let (selected, _) = env.ps(&["--json", args[0], args[1]]);
        let launches = selected["launches"].as_array().expect("launches");
        assert_eq!(launches.len(), listed, "{args:?}: {selected:#}");
    }
    let (_, stderr) = env.ps(&["--claude-session", "other"]);
    assert!(stderr.contains("matches the selection"), "{stderr}");

    // An unregistered name is an error, never an empty listing.
    let unknown = env
        .command(&["ps", "-C", "elsewhere"])
        .output()
        .expect("ps");
    assert!(!unknown.status.success());

    // A second run waits behind the host launch lock the first holds: no
    // attempt and no session yet, but its project and selection are known.
    let mut queued = env
        .command(&["--harness", "claude", "--launch-id", "queued"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("queued run starts");
    {
        use std::io::Write;
        let mut stdin = queued.stdin.take().expect("stdin");
        stdin.write_all(b"me too").expect("prompt");
    }
    let waiting = loop {
        let (listing, _) = env.ps(&["--json"]);
        let found = listing["launches"]
            .as_array()
            .expect("launches")
            .iter()
            .find(|l| l["launch"] == "queued" && !l["project"].is_null())
            .cloned();
        if let Some(found) = found {
            break found;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never listed queued: {listing:#}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(waiting["state"], "no_turn");
    assert_eq!(waiting["harness"], "claude");
    assert_eq!(waiting["profile"]["table"], "[profiles.p.claude]");
    assert_eq!(waiting["attempts"], serde_json::json!([]));
    assert_eq!(waiting["runs"], serde_json::json!([]));

    std::fs::write(env.root.join("release"), "").expect("release");
    for child in [run, queued] {
        let out = child.wait_with_output().expect("run ends");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let (after, _) = env.ps(&["--json"]);
    assert_eq!(after["launches"], serde_json::json!([]), "{after:#}");
    assert_eq!(after["runs_without_launch"], serde_json::json!([]));
}

/// Started before claude has written anything, a transcript watch waits for
/// the file, follows it past the end of the run, resumes from a continuation
/// and ends with its reader.
#[test]
fn a_transcript_watch_follows_a_run_from_before_its_first_record() {
    use std::io::{BufRead, BufReader, Write};

    let env = Env::new();
    let mut run = env
        .command(&["--harness", "claude", "--launch-id", "busy"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("run");
    run.stdin
        .take()
        .expect("stdin")
        .write_all(b"hold on")
        .expect("prompt");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let session = loop {
        let (listing, _) = env.ps(&["--json"]);
        if let Some(session) = listing["launches"][0]["runs"][0]["session"].as_str() {
            break session.to_owned();
        }
        assert!(std::time::Instant::now() < deadline, "{listing:#}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    let start = |more: &[&str]| {
        let mut args = vec!["transcript", session.as_str(), "--json", "--watch"];
        args.extend_from_slice(more);
        env.command(&args).spawn().expect("watch")
    };
    let page = |line: Option<std::io::Result<String>>| -> serde_json::Value {
        serde_json::from_str(&line.expect("a line").expect("read")).expect("one object per line")
    };
    let mut watch = start(&[]);
    let mut lines = BufReader::new(watch.stdout.take().expect("stdout")).lines();
    let mut said = String::new();
    BufReader::new(watch.stderr.take().expect("stderr"))
        .read_line(&mut said)
        .expect("stderr");
    assert!(said.contains("waiting for it"), "{said}");

    let dir = env.root.join("home/.claude/projects/-p");
    std::fs::create_dir_all(&dir).expect("claude project");
    let mut file = std::fs::File::create(dir.join(format!("{session}.jsonl"))).expect("file");
    let mut say = |role: &str, text: &str| {
        writeln!(
            file,
            r#"{{"type":"{role}","message":{{"role":"{role}","content":"{text}"}}}}"#
        )
        .expect("record");
    };
    say("user", "hold on");
    let mut first = page(lines.next());
    // The file may have been seen before its first record.
    if first["total"] == 0 {
        first = page(lines.next());
    }
    assert_eq!(first["entries"][0]["text"], "hold on");
    say("assistant", "holding");
    let second = page(lines.next());
    assert_eq!(second["entries"].as_array().expect("entries").len(), 1);
    assert_eq!(second["entries"][0]["n"], 1);
    assert_eq!(second["entries"][0]["text"], "holding");

    std::fs::write(env.root.join("release"), "").expect("release");
    assert!(run.wait().expect("run ends").success());
    say("user", "and after");
    // The recorded run can bring a line of its own.
    while page(lines.next())["entries"][0]["text"] != "and after" {}
    assert!(watch.try_wait().expect("status").is_none());
    drop(lines);
    assert!(watch.wait().expect("watch ends").success());

    let token = first["continuation"].as_str().expect("token");
    let mut resumed = start(&["--expect", token]);
    let mut lines = BufReader::new(resumed.stdout.take().expect("stdout")).lines();
    let rest = page(lines.next());
    assert_eq!(rest["from"], 1);
    assert_eq!(rest["entries"].as_array().expect("entries").len(), 2);
    drop(lines);
    assert!(resumed.wait().expect("watch ends").success());
}

#[test]
fn watch_requires_json() {
    let out = Env::new().command(&["ps", "--watch"]).output().expect("ps");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--json"));
}

#[test]
fn watch_streams_changed_snapshots_and_stops_when_the_idle_reader_leaves() {
    use std::io::{BufRead, BufReader, Write};

    let env = Env::new();
    let args = ["--json", "--label", "item=86"];
    let (idle, _) = env.ps(&args);
    let mut watch = env
        .command(&["ps", "--watch", "--json", "--label", "item=86"])
        .spawn()
        .expect("watch");
    let mut lines = BufReader::new(watch.stdout.take().expect("stdout")).lines();
    let mut previous = None;
    let mut next = || {
        let line = lines.next().expect("snapshot").expect("read");
        let current: serde_json::Value = serde_json::from_str(&line).expect("one object per line");
        assert_ne!(previous.as_ref(), Some(&current), "duplicate snapshot");
        previous = Some(current.clone());
        current
    };
    assert_eq!(next(), idle);
    // Leave the view unchanged across a refresh before admitting the run.
    std::thread::sleep(2 * hrafnar::timings::WATCH_INTERVAL);
    // Hold the same launch in two observable states.
    let lock = std::fs::File::create(env.root.join("launch.lock")).expect("lock file");
    lock.lock().expect("hold launch lock");
    let mut run = env
        .command(&[
            "--harness",
            "claude",
            "--launch-id",
            "busy",
            "--label",
            "item=86",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .expect("run");
    run.stdin
        .take()
        .expect("stdin")
        .write_all(b"hold on")
        .expect("prompt");
    let queued = next();
    assert_eq!(queued["launches"][0]["launch"], "busy");
    assert_eq!(queued["launches"][0]["state"], "no_turn");
    drop(lock);
    loop {
        let listing = next();
        if listing["launches"][0]["state"] == "in_flight" {
            assert_eq!(listing, env.ps(&args).0);
            break;
        }
    }
    std::fs::write(env.root.join("release"), "").expect("release");
    assert!(run.wait().expect("run ends").success());
    while next() != idle {}
    assert!(watch.try_wait().expect("watch status").is_none());
    drop(lines);
    assert!(watch.wait().expect("watch ends").success());
}
