//! The claude auth retry through the real command: a fresh run whose claude
//! login is refused before any work is relaunched as a new session with a
//! token from `claude_token_command`. Run as a child process, because what is
//! tested is the launch as a whole (its host launch lock, the retry's own
//! take of that lock, and that it prints nothing about the recovery) in a
//! home, config, data directory, temp directory and launch lock of its own.

#[path = "support/version.rs"]
mod version;

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> std::path::PathBuf {
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    loop {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("claude-auth-retry-{}-{id}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("scratch dir: {err}"),
        }
    }
}

/// A claude that refuses its own login before any work, and answers once it
/// is given a token. Each start appends which credential it ran on to
/// `$HOME/claude-starts.log`.
const STUB: &str = r#"#!/bin/sh
cat > /dev/null
if [ -n "$CLAUDE_CODE_OAUTH_TOKEN" ]; then cred=token; else cred=login; fi
echo "$cred" >> "$HOME/claude-starts.log"
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
if [ -n "$CLAUDE_CODE_OAUTH_TOKEN" ]; then
  printf '%s\n' "{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"RECOVERED\"}"
else
  printf '%s\n' '{"type":"assistant","error":"authentication_failed","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"Failed to authenticate"}]}}'
  printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"terminal_reason\":\"api_error\",\"result\":\"Failed to authenticate: OAuth session expired and could not be refreshed\",\"session_id\":\"$SID\"}"
fi
"#;

/// The token command leaves a daemon behind on both paths that run it: the
/// fresh run's retry, and the message that then continues the session. Each
/// gets its token, ends the daemon and settles its launch.
#[test]
fn the_token_command_leaves_nothing_behind_a_retry_or_a_message() {
    let root = scratch();
    for dir in ["home", "config/hrafnar", "bin", "project", "tmp", "daemons"] {
        std::fs::create_dir_all(root.join(dir)).expect("scratch dir");
    }
    let command = root.join("token.sh");
    let daemons = root.join("daemons");
    std::fs::write(
        &command,
        format!(
            "pid=\"{}/$$\"\n\
             setsid sh -c 'echo $$ > \"$0\"; exec sleep 300' \"$pid\" >/dev/null 2>&1 &\n\
             while [ ! -s \"$pid\" ]; do sleep 0.01; done\n\
             echo 'asking for the token' >&2\n\
             echo sk-ant-oat01-0123456789abcdefghijklmnop\n",
            daemons.display()
        ),
    )
    .expect("token command");
    std::fs::write(
        root.join("config/hrafnar/config.toml"),
        format!(
            "[_defaults]\nprofile = \"p\"\nclaude_token_command = \"sh {}\"\n\
             [profiles.p]\nclaude = {{ model = \"opus\" }}\n",
            command.display()
        ),
    )
    .expect("global config");
    std::fs::write(root.join("project/.hrafnar.toml"), "").expect("project config");
    let stub = root.join("bin/claude");
    let script = version::answering(hrafnar::harness::Harness::Claude, STUB);
    std::fs::write(&stub, script).expect("stub");
    let mut perms = std::fs::metadata(&stub).expect("stub").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod");
    let path = format!(
        "{}:{}",
        root.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let hrafnar = |args: &[&str]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hrafnar"))
            .args(args)
            .current_dir(root.join("project"))
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("TMPDIR", root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, root.join("launch.lock"))
            .env("PATH", &path)
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("HRAFNAR_BROKER")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hrafnar runs");
        use std::io::Write;
        let _ = child.stdin.take().expect("stdin").write_all(b"go on");
        let out = child.wait_with_output().expect("hrafnar exits");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let settled = |launch: &str| {
        let (_, stdout, _) = hrafnar(&["sessions", "--launch", launch, "--json"]);
        let view: serde_json::Value = serde_json::from_str(&stdout).expect("json");
        view["end"]["settled"] == true && view["complete"] == true
    };
    let (ok, stdout, stderr) = hrafnar(&["--launch-id", "fresh"]);
    assert!(ok && stdout.contains("RECOVERED"), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("asking for the token"),
        "the command speaks on hrafnar's own stderr: {stderr}"
    );
    let sid = stdout
        .lines()
        .find_map(|line| line.strip_prefix("session: "))
        .expect("a session")
        .to_owned();
    let (ok, stdout, stderr) = hrafnar(&["message", &sid, "--launch-id", "follow"]);
    assert!(ok && stdout.contains("RECOVERED"), "{stdout}\n{stderr}");
    assert!(settled("fresh") && settled("follow"));
    let started: Vec<String> = std::fs::read_dir(&daemons)
        .expect("daemons")
        .map(|entry| std::fs::read_to_string(entry.expect("entry").path()).expect("pid"))
        .collect();
    assert_eq!(started.len(), 2, "{started:?}");
    for pid in &started {
        assert!(
            !std::path::Path::new("/proc").join(pid.trim()).exists(),
            "daemon {pid} outlived the command that started it"
        );
    }

    // With the command gone from the config, the session cannot be continued
    // on its token: a dry run says so, and the real message refuses.
    std::fs::write(
        root.join("config/hrafnar/config.toml"),
        "[_defaults]\nprofile = \"p\"\n[profiles.p]\nclaude = { model = \"opus\" }\n",
    )
    .expect("global config");
    for (args, ok_expected, tail) in [
        (
            vec!["message", "--dry-run", &sid],
            true,
            "The real command would be refused.",
        ),
        (
            vec!["message", &sid],
            false,
            "Nothing was interrupted or sent.",
        ),
    ] {
        let (ok, stdout, stderr) = hrafnar(&args);
        assert_eq!(ok, ok_expected, "{args:?}: {stdout}\n{stderr}");
        assert!(
            stderr.contains("the global config does not set") && stderr.contains(tail),
            "{args:?}: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A replacement that dies before claude prints anything never entered
/// claude, so the first attempt's refusal is the result: exit 8, the seal
/// naming the first attempt, and the recovery journaled with its intent and
/// its outcome.
#[test]
fn a_replacement_that_never_reached_claude_leaves_the_refusal_selected() {
    let root = scratch();
    for dir in ["home", "config/hrafnar", "bin", "project", "tmp"] {
        std::fs::create_dir_all(root.join(dir)).expect("scratch dir");
    }
    std::fs::write(
        root.join("config/hrafnar/config.toml"),
        "[_defaults]\nprofile = \"p\"\n\
         claude_token_command = \"printf sk-ant-oat01-0123456789abcdefghijklmnop\"\n\
         [profiles.p]\nclaude = { model = \"opus\" }\n",
    )
    .expect("global config");
    std::fs::write(root.join("project/.hrafnar.toml"), "").expect("project config");
    // On the token, it dies before its first event, as a wrapper failing
    // before it ever execs claude would.
    let dying = STUB.replacen(
        "cat > /dev/null\n",
        "cat > /dev/null\nif [ -n \"$CLAUDE_CODE_OAUTH_TOKEN\" ]; then
  if [ -e \"$HOME/stall-replacement\" ]; then exec sleep 15; fi
  echo 'wrapper broke' >&2
  exit 3
fi\n",
        1,
    );
    let stub = root.join("bin/claude");
    std::fs::write(
        &stub,
        version::answering(hrafnar::harness::Harness::Claude, &dying),
    )
    .expect("stub");
    let mut perms = std::fs::metadata(&stub).expect("stub").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod");
    let path = format!(
        "{}:{}",
        root.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let hrafnar = |args: &[&str]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hrafnar"))
            .args(args)
            .current_dir(root.join("project"))
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("TMPDIR", root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, root.join("launch.lock"))
            .env("PATH", &path)
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("HRAFNAR_BROKER")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hrafnar runs");
        use std::io::Write;
        let _ = child.stdin.take().expect("stdin").write_all(b"go on");
        let out = child.wait_with_output().expect("hrafnar exits");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (code, stdout, stderr) = hrafnar(&["--launch-id", "refused"]);
    assert_eq!(
        code,
        Some(8),
        "the first refusal's status\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("never reached claude"),
        "the replacement's fate is said: {stdout}"
    );
    let (_, stdout, _) = hrafnar(&["sessions", "--launch", "refused", "--json"]);
    let view: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    let attempts = view["attempts"].as_array().expect("attempts");
    assert_eq!(attempts.len(), 2, "{view}");
    assert_eq!(attempts[0]["blocked"]["kind"], "auth", "{view}");
    assert_eq!(attempts[0]["auth_inputs"], serde_json::json!([]), "{view}");
    assert_eq!(
        view["recovery"][0]["outcome"]["entry"], "uncertain",
        "{view}"
    );
    assert_eq!(view["end"]["selected"], attempts[0]["run_id"], "{view}");
    assert_eq!(view["end"]["exit_code"], 8, "{view}");
    let first = attempts[0]["run_id"].as_str().expect("run id");
    let (_, run, _) = hrafnar(&["sessions", "--run", first, "--json"]);
    let run: serde_json::Value = serde_json::from_str(&run).expect("audit-only run");
    assert_eq!(run["blocked"]["kind"], "auth", "{run}");
    assert_eq!(run["auth_inputs"], serde_json::json!([]), "{run}");
    assert!(run.get("credential").is_none(), "{run}");
    let replacement = attempts[1]["run_id"].as_str().expect("replacement id");
    let (_, run, _) = hrafnar(&["sessions", "--run", replacement, "--json"]);
    let run: serde_json::Value = serde_json::from_str(&run).expect("replacement run");
    assert_eq!(run["credential"], "token_command", "{run}");
    let (_, launch, _) = hrafnar(&["sessions", "--launch", "refused"]);
    assert!(launch.contains(&format!("selected: {first}")), "{launch}");
    assert!(launch.contains("settlement: confirmed"), "{launch}");
    assert!(
        launch.contains("entry: uncertain; possible execution"),
        "{launch}"
    );
    // Every invocation projection keeps the three credential-input states
    // even when the latest row carries a refusal.
    let session_id = "aa3879b2-f8fa-4567-9fa0-94dd1b4dcf99";
    let mut sidecar = String::new();
    for (n, inputs) in [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!([])),
    ]
    .into_iter()
    .enumerate()
    {
        let mut row = serde_json::json!({
            "timestamp": format!("2026-12-19T18:00:0{n}Z"),
            "project": root.join("project"),
            "hostname": "fixture",
            "audit_id": "fixture",
            "provider": "claude",
            "archetype": "",
            "session_id": session_id,
            "kind": if n == 0 { "run" } else { "resume" },
            "run_id": format!("fixture-{n}"),
            "operator_prompt": "",
            "assembled_prompt": "",
            "response": null,
            "error": null,
            "hrafnar_version": "fixture",
        });
        if let Some(inputs) = inputs {
            row["auth_inputs"] = inputs;
        }
        if n == 2 {
            row["blocked"] = serde_json::json!({"kind":"quota","text":"limit"});
        }
        sidecar.push_str(&row.to_string());
        sidecar.push('\n');
    }
    std::fs::write(root.join("data/hrafnar/sessions.jsonl"), sidecar).expect("session rows");
    let (_, stdout, _) = hrafnar(&["sessions", session_id, "--json"]);
    let session: serde_json::Value = serde_json::from_str(&stdout).expect("session");
    assert_eq!(session["blocked"]["kind"], "quota", "{session}");
    assert_eq!(session["auth_inputs"], serde_json::json!([]), "{session}");
    let invocations = session["invocations"].as_array().expect("invocations");
    assert_eq!(invocations.len(), 3, "{session}");
    assert!(invocations[0].get("auth_inputs").is_none(), "{session}");
    assert_eq!(
        invocations[1].get("auth_inputs"),
        Some(&serde_json::Value::Null),
        "{session}"
    );
    assert_eq!(
        invocations[2]["auth_inputs"],
        serde_json::json!([]),
        "{session}"
    );
    let (_, stdout, _) = hrafnar(&["sessions", session_id]);
    assert!(stdout.contains("blocked: quota"), "{stdout}");
    assert!(
        stdout.contains("no tracked credential variables supplied"),
        "{stdout}"
    );

    let journal = std::fs::read_to_string(root.join("data/hrafnar/launches/journal/refused.jsonl"))
        .expect("journal");
    let events: Vec<serde_json::Value> = journal
        .lines()
        .map(|line| serde_json::from_str(line).expect("line"))
        .collect();
    let intent = events
        .iter()
        .position(|e| e["event"] == "recovery_intent")
        .expect("intent journaled");
    let replacement = events
        .iter()
        .position(|e| e["event"] == "attempt" && e["predecessor"] == attempts[0]["run_id"])
        .expect("replacement admitted");
    assert!(intent < replacement, "intent before admission: {journal}");
    let outcome = events
        .iter()
        .find(|e| e["event"] == "recovery_outcome")
        .expect("outcome journaled");
    assert_eq!(outcome["entry"], "uncertain", "{journal}");
    assert_eq!(outcome["selected"], false, "{journal}");
    assert_eq!(outcome["replacement"], attempts[1]["run_id"], "{journal}");
    std::fs::write(root.join("home/stall-replacement"), "").expect("stall replacement");
    let (code, stdout, stderr) = hrafnar(&["--launch-id", "deadline", "--deadline-secs", "2"]);
    assert_eq!(code, Some(7), "{stdout}\n{stderr}");
    let (_, stdout, _) = hrafnar(&["sessions", "--launch", "deadline", "--json"]);
    let deadline: serde_json::Value = serde_json::from_str(&stdout).expect("deadline launch");
    assert_eq!(
        deadline["end"]["selected"], deadline["attempts"][0]["run_id"],
        "{deadline}"
    );
    assert_eq!(deadline["end"]["exit_code"], 7, "{deadline}");
    assert_eq!(
        deadline["recovery"][0]["outcome"]["entry"], "uncertain",
        "{deadline}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_claude_auth_retry_does_not_wait_on_its_own_launch_lock() {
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
        "[_defaults]\nprofile = \"p\"\n\
         claude_token_command = \"printf sk-ant-oat01-0123456789abcdefghijklmnop\"\n\
         [profiles.p]\nclaude = { model = \"opus\" }\n",
    )
    .expect("global config");
    std::fs::write(project.join(".hrafnar.toml"), "").expect("project config");
    let stub = bin.join("claude");
    let starts = home.join("claude-starts.log");
    let script = version::answering(hrafnar::harness::Harness::Claude, STUB);
    std::fs::write(&stub, script).expect("stub");
    let mut perms = std::fs::metadata(&stub).expect("stub").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod");

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let started = std::time::Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hrafnar"))
        .args(["--harness", "claude"])
        .current_dir(&project)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("TMPDIR", &tmp)
        .env(hrafnar::lock::TEST_PATH_ENV, root.join("launch.lock"))
        .env("PATH", path)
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
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("RECOVERED"),
        "the replacement answered\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&starts).unwrap_or_default(),
        "login\ntoken\n",
        "claude's own login is tried first, then the token\nstderr: {stderr}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "the retry waited out its own launch spacing: {elapsed:?}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("Waiting for the hrafnar launch lock"),
        "no other launch held the lock, so nothing was waited on: {stderr}"
    );
    for said in [
        "routine",
        "recovery",
        "replacement",
        "refused",
        "claude_token_command",
        "authenticate",
        "ended the turn without a final answer",
    ] {
        assert!(
            !stderr.contains(said),
            "a recovered login failure prints nothing about the recovery, found {said:?}: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(root);
}
