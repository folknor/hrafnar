//! `hrafnar message` to a run in flight, through the real commands: the run
//! that owns the session takes the message and continues the session itself,
//! in its own environment, and the sender returns once it has. Run as child
//! processes, because what is tested is two launches meeting on one session,
//! each with its own environment, in a home, config, data and temp directory
//! of their own.

#[path = "support/version.rs"]
mod version;

use hrafnar::harness::Harness;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> std::path::PathBuf {
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    loop {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        // Leave room for the broker socket even with long PIDs and a
        // two-digit fixture index in the full suite.
        let dir = base.join(format!("msg-{}-{id}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("scratch dir: {err}"),
        }
    }
}

/// A claude whose fresh turn runs until SIGINT, ending it as claude does, and
/// whose resumed turn answers with the prompt it got and the `MARK` in its
/// environment. Every turn it starts adds a line to `$HOME/turns`.
const STUB: &str = r#"#!/bin/sh
echo turn >> "$HOME/turns"
echo "$HRAFNAR_WORKER_RUN" >> "$HOME/worker-runs"
SID=""
RESUME=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ]; then SID="$a"; fi
  if [ "$prev" = "--resume" ]; then SID="$a"; RESUME=1; fi
  prev="$a"
done
PROMPT=$(cat)
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
refuse() {
    printf '%s\n' '{"type":"assistant","error":"authentication_failed","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"Failed to authenticate"}]}}'
    printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"terminal_reason\":\"api_error\",\"result\":\"Failed to authenticate: OAuth session expired and could not be refreshed\",\"session_id\":\"$SID\"}"
    exit 0
}
if [ "$MARK" = "fallback" ] && [ -z "$CLAUDE_CODE_OAUTH_TOKEN" ]; then
  refuse
fi
if [ "$MARK" = "auth-refusal" ]; then
  trap refuse INT
elif [ -n "$RESUME" ] || [ "$MARK" = "seed" ]; then
  printf '%s\n' "{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"GOT $PROMPT FROM $MARK\"}"
  exit 0
fi
if [ "$MARK" = "in-stop-hook" ]; then
    cut_short() {
        printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"\",\"stop_reason\":\"end_turn\",\"terminal_reason\":\"stop_hook_prevented\"}"
        exit 0
    }
    trap cut_short INT
    printf '%s\n' '{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","model":"m","content":[{"type":"text","text":"THE REVIEW"}]}}'
    while :; do sleep 0.05; done
fi
if [ "$MARK" = "missing-hook" ]; then
    for arg in "$@"; do
        if [ "$arg" = "--settings" ]; then exit 2; fi
    done
    "$FINISH_BIN" finish 2>"$HOME/finish-error"
    echo "$?" > "$HOME/finish-result"
    printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"$SID\",\"result\":\"done\"}"
    exit 0
fi
if [ "$MARK" = "finish-holder" ]; then
    request_finish() {
        "$FINISH_BIN" finish
        echo "$?" > "$HOME/finish-result"
    }
    trap 'request_finish; printf "%s\n" "{\"type\":\"result\",\"is_error\":true,\"session_id\":\"$SID\",\"terminal_reason\":\"aborted_tools\"}"; exit 0' INT
    while [ ! -f "$HOME/finish-now" ]; do sleep 0.02; done
    request_finish
    while [ ! -f "$HOME/finish-end" ]; do sleep 0.02; done
    if [ "$("$FINISH_BIN" hook claude-posttoolbatch --run "$HRAFNAR_WORKER_RUN" --data "$XDG_DATA_HOME")" = '{"continue":false}' ]; then
        printf '%s\n' "{\"type\":\"result\",\"is_error\":true,\"session_id\":\"$SID\",\"terminal_reason\":\"hook_stopped\"}"
        exit 0
    fi
    exit 1
fi
if [ "$MARK" != "auth-refusal" ]; then
trap 'printf "%s\n" "{\"type\":\"result\",\"is_error\":true,\"session_id\":\"$SID\",\"num_turns\":1,\"subtype\":\"error_during_execution\",\"terminal_reason\":\"aborted_tools\"}"; exit 0' INT
fi
while :; do sleep 0.05; done
"#;

struct Env {
    binary: std::path::PathBuf,
    root: std::path::PathBuf,
    project: std::path::PathBuf,
    path: String,
}

impl Env {
    fn new() -> Self {
        let root = scratch();
        let project = root.join("project");
        for dir in [
            root.join("home"),
            root.join("config/hrafnar"),
            root.join("bin"),
            project.clone(),
            root.join("tmp"),
        ] {
            std::fs::create_dir_all(dir).expect("scratch dir");
        }
        std::fs::write(
            root.join("config/hrafnar/config.toml"),
            "[_defaults]\nprofile = \"p\"\n[profiles.p]\nclaude = { model = \"opus\" }\n",
        )
        .expect("global config");
        std::fs::write(project.join(".hrafnar.toml"), "").expect("project config");
        let stub = root.join("bin/claude");
        std::fs::write(&stub, version::answering(Harness::Claude, STUB)).expect("stub");
        let mut perms = std::fs::metadata(&stub).expect("stub").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&stub, perms).expect("chmod");
        let path = format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Self {
            binary: env!("CARGO_BIN_EXE_hrafnar").into(),
            root,
            project,
            path,
        }
    }

    fn spawn(&self, args: &[&str], mark: &str, stdin: &[u8]) -> std::process::Child {
        self.spawn_with(args, mark, stdin, &[])
    }

    fn spawn_with(
        &self,
        args: &[&str],
        mark: &str,
        stdin: &[u8],
        vars: &[(&str, &str)],
    ) -> std::process::Child {
        let mut child = Command::new(&self.binary)
            .args(args)
            .current_dir(&self.project)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .envs(vars.iter().copied())
            .env("TMPDIR", self.root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, self.root.join("launch.lock"))
            .env("PATH", &self.path)
            .env("MARK", mark)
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
            let mut pipe = child.stdin.take().expect("stdin");
            pipe.write_all(stdin).expect("stdin");
        }
        child
    }

    /// The session of the claude turn in flight, once it can be interrupted.
    fn signalable(&self) -> String {
        let data = self.root.join("data");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(m) = hrafnar::inflight::read_live(Some(&data))
                .into_iter()
                .find(|m| m.signal_ready)
            {
                return m.session_id.clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the run never became interruptible"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
}

#[test]
fn audit_only_auth_refusals_reach_waiting_senders_and_interrupt() {
    for kind in ["message", "no-continue", "launch", "interrupt"] {
        let env = Env::new();
        let seed = env
            .spawn(&["--harness", "claude"], "seed", b"seed")
            .wait_with_output()
            .expect("seed exits");
        assert!(seed.status.success());
        let seed_stdout = String::from_utf8(seed.stdout).expect("seed stdout");
        let sid = seed_stdout
            .lines()
            .find_map(|line| line.strip_prefix("session: "))
            .expect("seed session");
        let owner = env.spawn(
            &["message", "--launch-id", "refusing-owner", sid],
            "auth-refusal",
            b"refuse this turn",
        );
        assert_eq!(env.signalable(), sid);
        let data_root = env.root.join("data");
        let marker = hrafnar::inflight::live_marker(sid, Some(&data_root)).expect("live marker");
        let args = match kind {
            "message" => vec!["message", sid],
            "no-continue" => vec!["message", "--no-continue", sid],
            "launch" => vec!["message", "--launch", "refusing-owner"],
            "interrupt" => vec!["interrupt", sid],
            _ => unreachable!(),
        };
        let sender = env
            .spawn(&args, "sender", b"must stay unsent")
            .wait_with_output()
            .expect("sender exits");
        let ran = owner.wait_with_output().expect("owner exits");
        let sender_stdout = String::from_utf8_lossy(&sender.stdout);
        let sender_stderr = String::from_utf8_lossy(&sender.stderr);
        assert!(
            sender_stdout.contains("the provider refused sign-in"),
            "{kind}: {sender_stdout} {sender_stderr}"
        );
        let data = hrafnar::data::DataDir::at(&data_root);
        let run_id = marker.run_id.clone().try_into().expect("run id");
        let handoff = hrafnar::sessions::handoff::read(&data, &run_id)
            .expect("read handoff")
            .expect("handoff");
        assert_eq!(handoff.final_run.as_ref(), Some(&run_id));
        assert_eq!(handoff.final_session.as_deref(), Some(sid));
        assert!(handoff.audit_only && !handoff.sidecar_written);
        if kind == "interrupt" {
            assert_eq!(sender.status.code(), Some(0));
            assert!(
                sender_stdout.contains("the turn was interrupted")
                    || sender_stdout.contains("before the interrupt took effect"),
                "{sender_stdout}"
            );
        } else {
            let expected = if handoff.interrupted { 5 } else { 4 };
            assert_eq!(
                sender.status.code(),
                Some(expected),
                "{kind}: {sender_stdout}"
            );
            assert!(sender_stdout.contains("not delivered:"));
        }
        assert!(
            matches!(ran.status.code(), Some(1 | 8)),
            "owner: {} {}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );

        let id = "refusing-owner".to_owned().try_into().expect("launch id");
        let seal = hrafnar::launches::read_seal(&data, &id)
            .expect("read seal")
            .expect("seal");
        assert_eq!(seal.selected.as_deref(), Some(marker.run_id.as_str()));
        assert!(
            hrafnar::launches::read_closure(&data, &id)
                .expect("closure check")
                .is_none()
        );
        let turns = std::fs::read_to_string(env.root.join("home/turns")).expect("turn log");
        assert_eq!(turns.lines().count(), 2, "{kind}");
        let _ = std::fs::remove_dir_all(&env.root);
    }
}

#[test]
fn a_successful_token_fallback_can_take_a_queued_message() {
    let env = Env::new();
    std::fs::write(
        env.root.join("config/hrafnar/config.toml"),
        "[_defaults]\nprofile = \"p\"\nclaude_token_command = \"echo sk-ant-oat01-0123456789abcdefghijklmnop\"\n[profiles.p]\nclaude = { model = \"opus\" }\n",
    )
    .expect("token command config");
    let owner = env.spawn(
        &["--harness", "claude", "--launch-id", "fallback-owner"],
        "fallback",
        b"first prompt",
    );
    // The init from the first attempt can be visible before the replacement
    // starts. Its successor carries the first attempt as predecessor.
    let data_root = env.root.join("data");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if hrafnar::inflight::read_live(Some(&data_root))
            .iter()
            .any(|m| m.signal_ready && m.predecessor.is_some())
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "replacement did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let sent = env
        .spawn(
            &["message", "--launch", "fallback-owner"],
            "sender",
            b"queued after fallback",
        )
        .wait_with_output()
        .expect("sender exits");
    assert!(sent.status.success(), "{sent:?}");
    let ran = owner.wait_with_output().expect("owner exits");
    assert!(ran.status.success(), "{ran:?}");
    assert!(
        String::from_utf8_lossy(&ran.stdout).contains("GOT queued after fallback FROM fallback")
    );
    let _ = std::fs::remove_dir_all(&env.root);
}

#[test]
fn a_message_to_a_run_in_flight_is_continued_by_that_run_in_its_environment() {
    let env = Env::new();
    let owner = env.spawn(&["--harness", "claude"], "owner", b"the task");
    let sid = env.signalable();
    // A run in flight that can take it: a handing-over dry run previews the
    // message and exits 0.
    let previewed = env
        .spawn(
            &["message", "--no-continue", "--dry-run", &sid],
            "sender",
            b"the follow-up",
        )
        .wait_with_output()
        .expect("dry run exits");
    assert_eq!(
        previewed.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&previewed.stderr)
    );
    assert!(String::from_utf8_lossy(&previewed.stdout).contains("the follow-up"));
    let sender = env.spawn(&["message", &sid], "sender", b"the follow-up");

    let sent = sender.wait_with_output().expect("message exits");
    let sent_out = String::from_utf8_lossy(&sent.stdout);
    let sent_err = String::from_utf8_lossy(&sent.stderr);
    assert!(
        sent.status.success() && sent_out.contains("delivered"),
        "the sender returns once the run took the message\nstdout: {sent_out}\nstderr: {sent_err}"
    );
    assert!(
        !sent_out.contains("GOT"),
        "the sender ran no turn: {sent_out}"
    );

    let ran = owner.wait_with_output().expect("run exits");
    let ran_out = String::from_utf8_lossy(&ran.stdout);
    let ran_err = String::from_utf8_lossy(&ran.stderr);
    assert!(
        ran.status.success(),
        "the run answered the message, so it did not fail\nstdout: {ran_out}\nstderr: {ran_err}"
    );
    assert!(
        ran_out.contains("GOT the follow-up FROM owner"),
        "the run continued the session with the message, in its own environment\n\
         stdout: {ran_out}\nstderr: {ran_err}"
    );
    assert!(
        ran_out.contains("continued by a message"),
        "the answer says what it answers: {ran_out}"
    );
    let _ = std::fs::remove_dir_all(&env.root);
}

/// Tools outside hrafnar tell a worker from the operator's own session by
/// this variable (`broker::WORKER_ENV`), on a resume as on a fresh run.
#[test]
fn every_turn_has_its_run_id_in_the_worker_variable() {
    let env = Env::new();
    std::fs::write(
        env.root.join("config/hrafnar/config.toml"),
        "[_defaults]\nprofile = \"p\"\n[profiles.p]\n\
         claude = { model = \"opus\", env = { HRAFNAR_WORKER_RUN = \"\" } }\n",
    )
    .expect("config");
    let fresh = env
        .spawn(&["--harness", "claude"], "seed", b"the task")
        .wait_with_output()
        .expect("run exits");
    assert!(fresh.status.success(), "{fresh:?}");
    let out = String::from_utf8(fresh.stdout).expect("stdout");
    let sid = out
        .lines()
        .find_map(|line| line.strip_prefix("session: "))
        .expect("session");
    let resumed = env
        .spawn(&["message", sid], "seed", b"more")
        .wait_with_output()
        .expect("message exits");
    assert!(resumed.status.success(), "{resumed:?}");
    let data = hrafnar::data::DataDir::at(env.root.join("data"));
    let recorded: Vec<String> = hrafnar::sessions::read_all_in(&data)
        .iter()
        .map(|row| row.run_id.clone().expect("run id"))
        .collect();
    let seen = std::fs::read_to_string(env.root.join("home/worker-runs")).expect("stub log");
    assert_eq!(seen.lines().collect::<Vec<_>>(), recorded);
    assert_eq!(recorded.len(), 2);
    let _ = std::fs::remove_dir_all(&env.root);
}

/// A turn that had answered and sat in a Stop hook: the message moves its
/// caller past that answer, so both sides are told where it is.
#[test]
fn a_message_to_an_answered_turn_says_where_its_answer_is() {
    for by_launch in [false, true] {
        let env = Env::new();
        let owner = env.spawn(
            &["--harness", "claude", "--launch-id", "hooked"],
            "in-stop-hook",
            b"the task",
        );
        let sid = env.signalable();
        let marker = hrafnar::inflight::live_marker(&sid, Some(&env.root.join("data")))
            .expect("live marker");
        let listed = env
            .spawn(&["ps", "--json"], "sender", b"")
            .wait_with_output()
            .expect("ps exits");
        let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("json");
        assert!(
            listed["launches"][0]["runs"][0]["last_output_epoch"].is_u64(),
            "{listed}"
        );
        let args = if by_launch {
            vec!["message", "--launch", "hooked"]
        } else {
            vec!["message", &sid]
        };
        let sent = env
            .spawn(&args, "sender", b"the follow-up")
            .wait_with_output()
            .expect("message exits");
        let ran = owner.wait_with_output().expect("run exits");
        let pointer = format!("hrafnar sessions --run {}", marker.run_id);
        let sent_err = String::from_utf8_lossy(&sent.stderr);
        assert!(sent.status.success(), "{sent_err}");
        assert!(sent_err.contains(&pointer), "{by_launch}: {sent_err}");
        let ran_out = String::from_utf8_lossy(&ran.stdout);
        let ran_err = String::from_utf8_lossy(&ran.stderr);
        assert!(ran.status.success(), "{ran_out}\n{ran_err}");
        assert!(ran_out.contains("GOT the follow-up"), "{ran_out}");
        assert!(ran_out.contains(&pointer), "{ran_out}");
        assert!(ran_err.contains(&pointer), "{ran_err}");
        let kept = env
            .spawn(&["sessions", "--run", &marker.run_id], "sender", b"")
            .wait_with_output()
            .expect("sessions exits");
        let kept = String::from_utf8_lossy(&kept.stdout);
        assert!(kept.contains("THE REVIEW"), "it is there: {kept}");
        let _ = std::fs::remove_dir_all(&env.root);
    }
}

#[test]
fn a_deadline_that_cuts_a_stop_hook_short_exits_with_the_answer() {
    let env = Env::new();
    let ran = env
        .spawn(
            &["--harness", "claude", "--deadline-secs", "2"],
            "in-stop-hook",
            b"the task",
        )
        .wait_with_output()
        .expect("run exits");
    let out = String::from_utf8_lossy(&ran.stdout);
    assert_eq!(ran.status.code(), Some(0), "{out}");
    for expected in ["THE REVIEW", "captured: true", "hrafnar's deadline of 2s"] {
        assert!(out.contains(expected), "{expected:?} in {out}");
    }
    let _ = std::fs::remove_dir_all(&env.root);
}

#[test]
fn a_message_from_another_maki_state_directory_spares_the_turn() {
    let env = Env::new();
    std::fs::write(
        env.root.join("config/hrafnar/config.toml"),
        "[_defaults]\nprofile = \"p\"\n[profiles.p]\nmaki = { model = \"openrouter/qwen\" }\n",
    )
    .expect("maki config");
    let stub = env.root.join("bin/maki");
    let script = r#"#!/bin/sh
while [ "$#" -gt 1 ]; do
    case "$1" in --session-id|--resume) SID="$2"; break ;; esac
    shift
done
cat >/dev/null
trap 'printf "%s\n" "{\"type\":\"result\",\"is_error\":true,\"session_id\":\"$SID\",\"subtype\":\"error\",\"stop_reason\":\"cancelled\"}"; exit 130' INT
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
while :; do sleep 0.05; done
"#;
    std::fs::write(&stub, version::answering(Harness::Maki, script)).expect("stub");
    std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("chmod");
    let owner = env.spawn(&["--harness", "maki"], "owner", b"task");
    let sid = env.signalable();
    let refuse = || {
        let sent = env
            .spawn_with(
                &["message", &sid],
                "sender",
                b"follow-up",
                &[("XDG_STATE_HOME", "relative")],
            )
            .wait_with_output()
            .expect("message exits");
        let err = String::from_utf8_lossy(&sent.stderr);
        assert_eq!(sent.status.code(), Some(1), "{err}");
        assert!(
            err.contains("XDG_STATE_HOME")
                && err.contains("/state/maki/sessions")
                && err.contains("/home/.local/state/maki/sessions"),
            "{err}"
        );
    };
    refuse(); // Only the marker can supply the directory.
    assert_eq!(env.signalable(), sid);
    let stopped = env
        .spawn(&["interrupt", &sid], "sender", b"")
        .wait_with_output()
        .expect("interrupt exits");
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    owner.wait_with_output().expect("run exits");
    refuse(); // Only the row can supply it now.
    let _ = std::fs::remove_dir_all(&env.root);
}

/// What a message would continue with comes from every row of the session, so
/// one that cannot be read refuses it while the turn still runs.
#[test]
fn an_unreadable_row_refuses_a_message_before_the_turn_is_interrupted() {
    let env = Env::new();
    let owner = env.spawn(&["--harness", "claude"], "owner", b"the task");
    let sid = env.signalable();
    let log = env.root.join("data/hrafnar/sessions.jsonl");
    std::fs::write(&log, format!("{{\"session_id\":\"{sid}\"}}\n")).expect("damaged row");

    for args in [vec!["message", &sid], vec!["message", "--dry-run", &sid]] {
        let sent = env
            .spawn(&args, "sender", b"the follow-up")
            .wait_with_output()
            .expect("message exits");
        let err = String::from_utf8_lossy(&sent.stderr);
        assert_eq!(sent.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains("line 1 of") && err.contains("Nothing was interrupted or sent."),
            "{args:?}: {err}"
        );
    }
    assert_eq!(env.signalable(), sid, "the turn still runs");

    // With the line deleted, as the refusal says, the same message goes out.
    std::fs::remove_file(&log).expect("repaired");
    let sent = env
        .spawn(&["message", &sid], "sender", b"the follow-up")
        .wait_with_output()
        .expect("message exits");
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stderr)
    );
    let ran = owner.wait_with_output().expect("run exits");
    let ran_out = String::from_utf8_lossy(&ran.stdout);
    assert!(
        ran_out.contains("GOT the follow-up FROM owner"),
        "{ran_out}"
    );

    // Recorded and idle, with one more row that cannot be read: not continued
    // from the rest, while `--no-continue` gets as far as finding no run.
    let rows = std::fs::read_to_string(&log).expect("log");
    std::fs::write(&log, format!("{rows}{{\"session_id\":\"{sid}\"}}\n")).expect("damaged row");
    for (args, code) in [
        (vec!["message", &sid], 1),
        (vec!["message", "--no-continue", &sid], 4),
        (vec!["message", "--no-continue", "--dry-run", &sid], 4),
    ] {
        let sent = env
            .spawn(&args, "sender", b"more")
            .wait_with_output()
            .expect("message exits");
        let err = String::from_utf8_lossy(&sent.stderr);
        assert_eq!(sent.status.code(), Some(code), "{args:?}: {err}");
    }
    let _ = std::fs::remove_dir_all(&env.root);
}

/// A harness this host cannot find refuses a message before the turn is
/// interrupted, and a dry run of it says so rather than previewing a message
/// the real one would refuse.
#[test]
fn a_missing_harness_is_named_by_a_messages_dry_run_and_refused_by_the_real_one() {
    let env = Env::new();
    let owner = env.spawn(&["--harness", "claude"], "owner", b"the task");
    let sid = env.signalable();
    let stub = env.root.join("bin/claude");
    let hidden = env.root.join("claude.hidden");
    std::fs::rename(&stub, &hidden).expect("hide the harness");
    // Only the stub's directory, so a claude installed on the host is not found.
    let narrow = Env {
        binary: env.binary.clone(),
        root: env.root.clone(),
        project: env.project.clone(),
        path: env.root.join("bin").display().to_string(),
    };
    for (args, code, tail) in [
        (
            vec!["message", "--dry-run", &sid],
            0,
            "The real command would be refused.",
        ),
        (vec!["message", &sid], 1, "Nothing was interrupted or sent."),
    ] {
        let sent = narrow
            .spawn(&args, "sender", b"the follow-up")
            .wait_with_output()
            .expect("message exits");
        let err = String::from_utf8_lossy(&sent.stderr);
        assert_eq!(sent.status.code(), Some(code), "{args:?}: {err}");
        assert!(
            err.contains("'claude' cannot be launched from") && err.contains(tail),
            "{args:?}: {err}"
        );
    }
    assert_eq!(env.signalable(), sid, "the turn still runs");

    std::fs::rename(&hidden, &stub).expect("restore the harness");
    let sent = env
        .spawn(&["message", &sid], "sender", b"the follow-up")
        .wait_with_output()
        .expect("message exits");
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stderr)
    );
    let _ = owner.wait_with_output();
    let _ = std::fs::remove_dir_all(&env.root);
}

/// A claude session's claudemd files are read again for every message, so one
/// gone missing refuses the message, and a dry run warns that it would.
#[test]
fn a_missing_claudemd_file_is_named_by_a_messages_dry_run_and_refused_by_the_real_one() {
    let env = Env::new();
    std::fs::write(
        env.root.join("config/hrafnar/config.toml"),
        "[_defaults]\nprofile = \"p\"\n[profiles.p]\n\
         claude = { model = \"opus\", claudemd = [\"RULES.md\"] }\n",
    )
    .expect("global config");
    let rules = env.project.join("RULES.md");
    std::fs::write(&rules, "rules\n").expect("rules");
    let owner = env.spawn(&["--harness", "claude"], "owner", b"the task");
    let sid = env.signalable();
    let ended = env
        .spawn(&["interrupt", &sid], "sender", b"")
        .wait_with_output()
        .expect("interrupt exits");
    assert!(
        ended.status.success(),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
    let _ = owner.wait_with_output();
    std::fs::remove_file(&rules).expect("rules gone");

    // A fresh run reads them too, before it launches: its dry run warns.
    let previewed = env
        .spawn(&["--harness", "claude", "--dry-run"], "sender", b"a task")
        .wait_with_output()
        .expect("dry run exits");
    let err = String::from_utf8_lossy(&previewed.stderr);
    assert_eq!(previewed.status.code(), Some(0), "{err}");
    assert!(
        err.contains("claudemd file") && err.contains("A real run would be refused."),
        "{err}"
    );
    // And the real run refuses before claude starts a turn or a row is
    // written for it.
    let lines = |path: std::path::PathBuf| {
        std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
    };
    let turns = env.root.join("home/turns");
    let rows = env.root.join("data/hrafnar/sessions.jsonl");
    let (turns_before, rows_before) = (lines(turns.clone()), lines(rows.clone()));
    let refused = env
        .spawn(&["--harness", "claude"], "sender", b"a task")
        .wait_with_output()
        .expect("run exits");
    let err = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{err}");
    assert!(err.contains("claudemd file"), "{err}");
    assert_eq!(lines(turns), turns_before, "no turn started: {err}");
    assert_eq!(lines(rows), rows_before, "no row recorded: {err}");

    for (args, code, tail) in [
        (
            vec!["message", "--dry-run", &sid],
            0,
            "The real command would be refused.",
        ),
        (vec!["message", &sid], 1, "Nothing was interrupted or sent."),
    ] {
        let sent = env
            .spawn(&args, "sender", b"the follow-up")
            .wait_with_output()
            .expect("message exits");
        let err = String::from_utf8_lossy(&sent.stderr);
        assert_eq!(sent.status.code(), Some(code), "{args:?}: {err}");
        assert!(
            err.contains("claudemd file") && err.contains(tail),
            "{args:?}: {err}"
        );
    }
    let _ = std::fs::remove_dir_all(&env.root);
}

#[test]
fn a_message_to_a_launch_reaches_its_run_and_is_refused_once_it_has_ended() {
    let env = Env::new();
    // Before the launch exists: not yet, since an id about to be admitted
    // looks the same.
    let early = env
        .spawn(&["message", "--launch", "job-a"], "sender", b"too early")
        .wait_with_output()
        .expect("message exits");
    assert_eq!(
        early.status.code(),
        Some(6),
        "stdout: {}",
        String::from_utf8_lossy(&early.stdout)
    );

    let owner = env.spawn(
        &["--harness", "claude", "--launch-id", "job-a"],
        "owner",
        b"the task",
    );
    env.signalable();
    let sent = env
        .spawn(
            &["message", "--launch", "job-a"],
            "sender",
            b"the follow-up",
        )
        .wait_with_output()
        .expect("message exits");
    let sent_out = String::from_utf8_lossy(&sent.stdout);
    assert!(
        sent.status.success() && sent_out.contains("delivered"),
        "the launch's run took it\nstdout: {sent_out}\nstderr: {}",
        String::from_utf8_lossy(&sent.stderr)
    );
    let ran = owner.wait_with_output().expect("run exits");
    let ran_out = String::from_utf8_lossy(&ran.stdout);
    assert!(
        ran_out.contains("GOT the follow-up FROM owner"),
        "the run continued with the message in its own environment: {ran_out}"
    );

    // Sealed: never, and no session is continued by the sender.
    let late = env
        .spawn(&["message", "--launch", "job-a"], "sender", b"too late")
        .wait_with_output()
        .expect("message exits");
    let late_out = String::from_utf8_lossy(&late.stdout);
    assert_eq!(late.status.code(), Some(4), "stdout: {late_out}");
    assert!(late_out.contains("has ended"), "{late_out}");
    assert!(
        !late_out.contains("GOT"),
        "the sender ran no turn: {late_out}"
    );
    let _ = std::fs::remove_dir_all(&env.root);
}

/// The refusals a turn in flight gets before anything is interrupted, by the
/// session and by the launch, real and previewed: a run the sender itself runs
/// under, a harness that cannot be interrupted, an owner older than the
/// mailbox. The latter two are planted by rewriting the live run's marker,
/// which its owner does not write again until the turn ends.
#[test]
fn a_turn_in_flight_refuses_a_message_alike_whether_sent_or_previewed() {
    let env = Env::new();
    let grok = env.root.join("bin/grok");
    std::fs::write(
        &grok,
        version::answering(Harness::Grok, "#!/bin/sh\nexit 0\n"),
    )
    .expect("stub");
    let mut perms = std::fs::metadata(&grok).expect("stub").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&grok, perms).expect("chmod");
    let owner = env.spawn(
        &["--harness", "claude", "--launch-id", "job-b"],
        "owner",
        b"the task",
    );
    let sid = env.signalable();
    let run = |args: &[&str], vars: &[(&str, &str)]| {
        let out = env
            .spawn_with(args, "sender", b"the follow-up", vars)
            .wait_with_output()
            .expect("message exits");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.code(), text)
    };
    let every = [
        vec!["message", sid.as_str()],
        vec!["message", "--dry-run", sid.as_str()],
        vec!["message", "--no-continue", sid.as_str()],
        vec!["message", "--no-continue", "--dry-run", sid.as_str()],
        vec!["message", "--launch", "job-b"],
        vec!["message", "--launch", "job-b", "--dry-run"],
    ];

    // Sent from inside the launch it addresses: refused, never waited on.
    for args in &every {
        let (code, text) = run(args, &[("HRAFNAR_ANCESTOR_LAUNCHES", "job-b")]);
        assert_eq!(code, Some(1), "{args:?}: {text}");
        assert!(
            text.contains("its turn is the one running this command"),
            "{args:?}: {text}"
        );
    }
    assert_eq!(env.signalable(), sid, "the turn still runs");

    let dir = env.root.join("data/hrafnar/inflight");
    let marker = std::fs::read_dir(&dir)
        .expect("inflight dir")
        .map(|e| e.expect("entry").path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("{sid}.")) && n.ends_with(".json"))
        })
        .expect("the run's marker");
    let original = std::fs::read_to_string(&marker).expect("marker");
    let plant = |edit: &dyn Fn(&mut serde_json::Map<String, serde_json::Value>)| {
        let mut json: serde_json::Value = serde_json::from_str(&original).expect("marker json");
        edit(json.as_object_mut().expect("marker object"));
        std::fs::write(&marker, json.to_string()).expect("planted marker");
    };

    // A harness that cannot be interrupted, in one wording everywhere: a
    // continuing send refuses, its preview warns, a handing-over send is not
    // delivered. The credential goes with the harness, as a grok run has none.
    plant(&|m| {
        m.insert("provider".into(), "grok".into());
        m.remove("credential");
    });
    for (args, code) in every.iter().zip([1, 0, 4, 4, 4, 4]) {
        let (got, text) = run(args, &[]);
        assert_eq!(got, Some(code), "{args:?}: {text}");
        assert!(
            text.contains("the turn in flight runs on grok, which cannot be interrupted"),
            "{args:?}: {text}"
        );
    }

    // An owner older than the mailbox is never handed a message.
    plant(&|m| {
        m.insert("mailbox".into(), 0.into());
    });
    for args in &every[2..] {
        let (code, text) = run(args, &[]);
        assert_eq!(code, Some(4), "{args:?}: {text}");
        assert!(
            text.contains("cannot confirm taking a message"),
            "{args:?}: {text}"
        );
    }

    std::fs::write(&marker, &original).expect("restored marker");
    assert_eq!(env.signalable(), sid, "the turn still runs");
    let ended = env
        .spawn(&["interrupt", &sid], "sender", b"")
        .wait_with_output()
        .expect("interrupt exits");
    assert!(
        ended.status.success(),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
    let _ = owner.wait_with_output();
    let _ = std::fs::remove_dir_all(&env.root);
}

#[test]
fn a_closed_launch_refuses_messages_while_its_turn_is_in_flight() {
    use hrafnar::launches::{Closure, Declines};

    let env = Env::new();
    let owner = env.spawn(
        &["--harness", "claude", "--launch-id", "closed-owner"],
        "owner",
        b"the task",
    );
    let sid = env.signalable();
    let data = env.root.join("data");
    let live_turn = || {
        hrafnar::inflight::read_live(Some(&data))
            .into_iter()
            .find(|marker| marker.session_id == sid && marker.signal_ready)
            .expect("the original turn still runs")
    };
    let run_id = live_turn().run_id.clone();
    let inflight = data.join("hrafnar/inflight");
    let closure = data.join("hrafnar/launches/ids/closed-owner.closed");

    // Publish the owner's closure directly to exercise the sender's refusal
    // with a stable live turn, independent of stop timing or the message cap.
    for (declines, reason) in [
        (Declines::Stopping, "launch closed-owner is stopping"),
        (
            Declines::Cap,
            "launch closed-owner has taken as many messages as one launch takes",
        ),
    ] {
        let record = Closure { declines, epoch: 0 };
        std::fs::write(&closure, serde_json::to_vec(&record).expect("closure json"))
            .expect("plant closure");
        for selector in [
            ["--no-continue", sid.as_str()],
            ["--launch", "closed-owner"],
        ] {
            for dry_run in [false, true] {
                let mut args = vec!["message"];
                args.extend(selector);
                if dry_run {
                    args.push("--dry-run");
                }
                let out = env
                    .spawn(&args, "sender", b"the follow-up")
                    .wait_with_output()
                    .expect("message exits");
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert_eq!(out.status.code(), Some(4), "{args:?}: {stdout}{stderr}");
                assert!(stdout.contains(reason), "{args:?}: {stdout}{stderr}");
                assert_eq!(live_turn().run_id, run_id);
                assert!(!inflight.join(format!("{sid}.{run_id}.mailbox")).exists());
                assert!(!inflight.join(format!("{sid}.{run_id}.accepted")).exists());
                assert!(!inflight.join(format!("{sid}.interrupt")).exists());
            }
        }
    }

    let ended = env
        .spawn(&["interrupt", &sid], "sender", b"")
        .wait_with_output()
        .expect("interrupt exits");
    assert!(
        ended.status.success(),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
    let _ = owner.wait_with_output();
    let _ = std::fs::remove_dir_all(&env.root);
}

#[test]
fn finish_refuses_a_claude_worker_without_hook_settings() {
    use std::os::unix::ffi::OsStrExt;

    // current_exe resolves the symlink. Its target cannot be encoded in
    // Claude's JSON settings, even though argv and the project are UTF-8.
    let mut env = Env::new();
    let target = env.root.join(std::ffi::OsStr::from_bytes(b"hrafnar-\xff"));
    std::fs::copy(&env.binary, &target).expect("copy executable");
    env.binary = env.root.join("hrafnar");
    std::os::unix::fs::symlink(target, &env.binary).expect("link executable");
    let output = env
        .spawn_with(
            &["--harness", "claude", "--launch-id", "holder"],
            "missing-hook",
            b"the task",
            &[("FINISH_BIN", env!("CARGO_BIN_EXE_hrafnar"))],
        )
        .wait_with_output()
        .expect("worker exits");
    assert!(output.status.success(), "{output:?}");
    let result =
        std::fs::read_to_string(env.root.join("home/finish-result")).expect("finish attempted");
    assert_eq!(result.trim(), "1");
    let error = std::fs::read_to_string(env.root.join("home/finish-error")).expect("finish error");
    assert!(error.contains("with a finish hook"), "{error}");
    let _ = std::fs::remove_dir_all(&env.root);
}

#[test]
fn a_published_sender_races_a_brokered_finish() {
    for finish_first in [true, false] {
        let env = Env::new();
        let owner = env.spawn_with(
            &["--harness", "claude", "--launch-id", "holder"],
            "finish-holder",
            b"the task",
            &[("FINISH_BIN", env!("CARGO_BIN_EXE_hrafnar"))],
        );
        let sid = env.signalable();
        let data = env.root.join("data");
        let inflight = data.join("hrafnar/inflight");
        let run = hrafnar::inflight::read_live(Some(&data))
            .into_iter()
            .find(|marker| marker.session_id == sid)
            .expect("holder in flight")
            .run_id
            .clone();
        let marker = inflight.join(format!("{sid}.{run}.json"));
        let original = std::fs::read(&marker).expect("live marker");
        let mut waiting: serde_json::Value =
            serde_json::from_slice(&original).expect("marker JSON");
        waiting["signal_ready"] = false.into();
        let update = |bytes: &[u8]| {
            let temp = env.root.join("test-marker");
            std::fs::write(&temp, bytes).expect("write marker");
            std::fs::rename(temp, &marker).expect("install marker");
        };
        update(&serde_json::to_vec(&waiting).expect("paused marker"));

        // The sender can publish but cannot pin a signalable keeper yet.
        let sender = env.spawn(
            &["message", "--launch", "holder", "--launch-id", "sender"],
            "sender",
            b"handoff",
        );
        let slot = inflight.join(format!("{sid}.{run}.mailbox"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let sender_journal = data.join("hrafnar/launches/journal/sender.jsonl");
        while !slot.exists()
            || !std::fs::read_to_string(&sender_journal)
                .is_ok_and(|journal| journal.contains("\"interrupting\""))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "sender did not publish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        if finish_first {
            std::fs::write(env.root.join("home/finish-now"), "").expect("call finish");
            let closed = data.join("hrafnar/launches/ids/holder.closed");
            while !closed.exists() {
                assert!(std::time::Instant::now() < deadline, "finish did not close");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            update(&original);
            for args in [
                vec!["message", "--launch", "holder"],
                vec!["message", sid.as_str()],
            ] {
                let later = env
                    .spawn(&args, "sender", b"late")
                    .wait_with_output()
                    .expect("later sender exits");
                assert_eq!(
                    later.status.code(),
                    Some(4),
                    "{args:?}: {}",
                    String::from_utf8_lossy(&later.stderr)
                );
            }
            std::fs::write(env.root.join("home/finish-end"), "").expect("finish tool batch");
        } else {
            // Let the sender commit. The holder attempts finish from the
            // fixture's interrupt handler, before it returns its result.
            update(&original);
        }
        let sender = sender.wait_with_output().expect("sender exits");
        let owner = owner.wait_with_output().expect("holder exits");
        let stdout = String::from_utf8_lossy(&owner.stdout);
        let stderr = String::from_utf8_lossy(&owner.stderr);
        assert!(owner.status.success(), "{stdout}{stderr}");
        let result =
            std::fs::read_to_string(env.root.join("home/finish-result")).expect("finish attempted");
        assert_eq!(result.trim(), if finish_first { "0" } else { "1" });
        assert_eq!(
            sender.status.code(),
            Some(if finish_first { 4 } else { 0 }),
            "{}{}",
            String::from_utf8_lossy(&sender.stdout),
            String::from_utf8_lossy(&sender.stderr)
        );
        if finish_first {
            assert!(stdout.contains("self finished: true"), "{stdout}");
            assert!(!stdout.contains("GOT handoff"), "{stdout}");
        } else {
            assert!(
                stdout.contains("GOT handoff FROM finish-holder"),
                "{stdout}"
            );
        }
        let _ = std::fs::remove_dir_all(&env.root);
    }
}
