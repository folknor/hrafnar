//! The harness version check through the real commands: a run and a message
//! refused on it start, interrupt and take nothing and record why; a run that
//! was admitted goes on whatever its harness becomes; and the same record
//! stands on the row, in the launch view and in `hrafnar list --json`. Run as
//! child processes in a home, config, data and temp directory of their own.

#[path = "support/version.rs"]
mod version;

use hrafnar::harness::Harness;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

/// A claude whose `--version` is the file `version` beside its directory and
/// which logs every other start to `starts`. A fresh turn told to wait runs
/// until SIGINT; any other turn answers with its prompt.
const STUB: &str = r#"#!/bin/sh
ROOT="$(dirname "$0")/.."
if [ "$1" = --version ]; then
  if [ -e "$ROOT/hold" ]; then
    setsid sh -c 'echo $$ > "$0"; while :; do sleep 0.2; done' "$ROOT/daemon" >/dev/null 2>&1 &
    while :; do sleep 0.05; done
  fi
  cat "$ROOT/version"
  exit 0
fi
echo started >> "$ROOT/starts"
SID=""
RESUME=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ]; then SID="$a"; fi
  if [ "$prev" = "--resume" ]; then SID="$a"; RESUME=1; fi
  prev="$a"
done
PROMPT=$(cat)
if [ "$PROMPT" = wait ]; then
  trap 'printf "%s\n" "{\"type\":\"result\",\"is_error\":true,\"session_id\":\"$SID\",\"num_turns\":1,\"subtype\":\"error_during_execution\",\"terminal_reason\":\"aborted_tools\"}"; exit 0' INT
fi
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\",\"claude_code_version\":\"2.1.999\"}"
if [ "$PROMPT" = wait ]; then while :; do sleep 0.05; done; fi
printf '%s\n' "{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"GOT $PROMPT\"}"
"#;

struct Env {
    root: PathBuf,
}

impl Env {
    /// A scratch tree whose claude prints `version`.
    fn new(version: &str) -> Self {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("harness-version-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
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
        std::fs::write(&stub, STUB).expect("stub");
        let mut perms = std::fs::metadata(&stub).expect("stub").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&stub, perms).expect("chmod");
        let env = Self { root };
        env.set_version(version);
        env
    }

    fn supported() -> Self {
        Self::new(&version::supported(Harness::Claude))
    }

    fn set_version(&self, version: &str) {
        std::fs::write(
            self.root.join("version"),
            version::line(Harness::Claude, version) + "\n",
        )
        .expect("version");
    }

    fn spawn(&self, args: &[&str], stdin: &[u8]) -> std::process::Child {
        use std::io::Write;
        let mut child = Command::new(env!("CARGO_BIN_EXE_hrafnar"))
            .args(args)
            .current_dir(self.root.join("project"))
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("TMPDIR", self.root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, self.root.join("launch.lock"))
            // Only the stub and the system's own tools, so `list` asks none
            // of this host's harnesses.
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("HRAFNAR_BROKER")
            .env_remove("HRAFNAR_CONFIG_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hrafnar runs");
        let mut pipe = child.stdin.take().expect("stdin");
        // A command that reads no stdin may be gone already.
        let _ = pipe.write_all(stdin);
        child
    }

    fn hrafnar(&self, args: &[&str], stdin: &[u8]) -> Output {
        self.spawn(args, stdin)
            .wait_with_output()
            .expect("hrafnar exits")
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let out = self.hrafnar(args, b"");
        assert!(out.status.success(), "{args:?}: {out:?}");
        serde_json::from_slice(&out.stdout).expect("json")
    }

    fn launch(&self, id: &str) -> serde_json::Value {
        self.json(&["sessions", "--launch", id, "--json"])
    }

    fn starts(&self) -> usize {
        std::fs::read_to_string(self.root.join("starts"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    /// The session of the claude turn in flight, once it can be interrupted.
    fn signalable(&self) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(m) = hrafnar::inflight::read_live(Some(&self.root.join("data")))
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

    /// Every file under `dir` of the scratch tree.
    fn files(&self, dir: &str) -> std::collections::BTreeSet<PathBuf> {
        fn walk(dir: &std::path::Path, out: &mut std::collections::BTreeSet<PathBuf>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if entry.path().is_dir() {
                    walk(&entry.path(), out);
                } else {
                    out.insert(entry.path());
                }
            }
        }
        let mut out = std::collections::BTreeSet::new();
        walk(&self.root.join(dir), &mut out);
        out
    }

    /// Where a message for the run in flight, and a request to interrupt it,
    /// would be.
    fn inflight_files(&self) -> std::collections::BTreeSet<PathBuf> {
        self.files("data/hrafnar/inflight")
    }

    /// Whether anything hrafnar recorded holds `needle`.
    fn recorded(&self, needle: &str) -> bool {
        self.files("data").into_iter().any(|file| {
            let bytes = std::fs::read(file).unwrap_or_default();
            String::from_utf8_lossy(&bytes).contains(needle)
        })
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_run_on_a_refused_version_starts_no_harness_and_records_why() {
    let bounds = Harness::Claude.version_bounds();
    let too_new = bounds.refused_from.expect("claude has one").to_string();
    for (found, reason, verdict) in [
        (
            version::too_old(Harness::Claude),
            "harness_version_below_minimum",
            "below_minimum",
        ),
        (
            too_new,
            "harness_version_not_yet_supported",
            "not_yet_supported",
        ),
    ] {
        let env = Env::new(&found);
        let out = env.hrafnar(&["--launch-id", "job"], b"the task");
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        for said in [
            format!("claude {found}"),
            bounds.minimum.to_string(),
            "Nothing was launched.".to_owned(),
        ] {
            assert!(stderr.contains(&said), "{said}: {stderr}");
        }
        assert_eq!(env.starts(), 0, "no harness started");
        let launch = env.launch("job");
        let refusal = &launch["end"]["refusal"];
        assert_eq!(refusal["reason"], reason);
        assert_eq!(refusal["harness_version"]["harness"], "claude");
        assert_eq!(refusal["harness_version"]["version"], found.as_str());
        assert_eq!(refusal["harness_version"]["verdict"], verdict);
        assert_eq!(launch["end"]["exit_code"], 1);
        assert_eq!(launch["complete"], true, "its probe is over: {launch}");
        assert_eq!(launch["attempts"], serde_json::json!([]));
        // A dry run only warns.
        let dry = env.hrafnar(&["--dry-run"], b"the task");
        assert!(dry.status.success());
        assert!(text(&dry.stderr).contains("warning: claude"), "{dry:?}");
        assert_eq!(text(&dry.stdout).trim(), "the task");
    }
}

#[test]
fn a_version_that_cannot_be_told_is_refused_as_unavailable() {
    let env = Env::supported();
    std::fs::write(env.root.join("version"), "door code 4711\n").expect("garbage");
    let out = env.hrafnar(&["--launch-id", "job"], b"the task");
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Run `claude --version` yourself"),
        "{stderr}"
    );
    assert_eq!(env.starts(), 0);
    let refusal = &env.launch("job")["end"]["refusal"];
    assert_eq!(refusal["reason"], "harness_version_unavailable");
    assert_eq!(refusal["harness_version"]["cause"], "malformed_output");
    assert!(
        stderr.contains("claude --version printed: door code 4711"),
        "the operator sees what it printed: {stderr}"
    );
    // Searched by its words: records hold pids and ids, any of which can
    // contain the digits.
    assert!(!env.recorded("door code"), "and no record holds it");
    assert!(env.recorded("malformed_output"), "the search reads records");
}

/// hrafnar is told to stop while the probe hangs: the launch ends with no
/// refusal and no attempt, settled, and what the probe started is gone.
#[test]
fn a_stop_during_the_version_check_ends_the_launch_and_the_probe() {
    let env = Env::supported();
    std::fs::write(env.root.join("hold"), "").expect("hold");
    let child = env.spawn(&["--launch-id", "job"], b"the task");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let daemon: i32 = loop {
        if let Some(pid) = std::fs::read_to_string(env.root.join("daemon"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            break pid;
        }
        assert!(std::time::Instant::now() < deadline, "the probe never ran");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let hrafnar = i32::try_from(child.id()).expect("pid");
    // SAFETY: our own unreaped child.
    unsafe { libc::kill(hrafnar, libc::SIGTERM) };
    let out = child.wait_with_output().expect("hrafnar exits");
    assert!(!out.status.success(), "{out:?}");
    // SAFETY: signal 0 delivers nothing.
    let alive = unsafe { libc::kill(daemon, 0) == 0 };
    assert!(!alive, "the keeper reaped what the probe started");
    assert_eq!(env.starts(), 0);
    let launch = env.launch("job");
    assert_eq!(launch["end"]["settled"], true, "{launch}");
    assert_eq!(launch["end"]["refusal"], serde_json::Value::Null);
    assert_eq!(launch["attempts"], serde_json::json!([]));
    assert_eq!(launch["complete"], true);
}

/// The run looks for its harness where the harness will be started from:
/// on the PATH its profile gives it. The listing is of this process's own.
#[test]
fn a_harness_only_on_the_profiles_path_is_found_checked_and_run() {
    let env = Env::supported();
    std::fs::rename(env.root.join("bin"), env.root.join("elsewhere")).expect("move");
    std::fs::write(
        env.root.join("config/hrafnar/config.toml"),
        format!(
            "[_defaults]\nprofile = \"p\"\nprefer = [\"claude\", \"codex\"]\n\
             [profiles.p]\ncodex = {{}}\n\
             claude = {{ env = {{ PATH = \"{}:/usr/bin:/bin\" }} }}\n",
            env.root.join("elsewhere").display()
        ),
    )
    .expect("config");
    let dry = env.hrafnar(&["--dry-run"], b"hello");
    let stderr = text(&dry.stderr);
    assert!(
        stderr.contains("harness: claude") && !stderr.contains("warning"),
        "{stderr}"
    );
    let out = env.hrafnar(&[], b"hello");
    assert!(
        out.status.success() && text(&out.stdout).contains("GOT hello"),
        "{out:?}"
    );
    let list = env.json(&["list", "--json"]);
    assert_eq!(list["harnesses"][0]["harness"], "claude");
    assert_eq!(list["harnesses"][0]["installed"], false);
}

/// A message refused on the version leaves the turn in flight and its
/// mailbox alone. The run in flight was admitted before the harness changed,
/// so it still takes a message that asks only for it, and answers it.
#[test]
fn a_changed_version_refuses_the_sender_and_never_the_run_in_flight() {
    let env = Env::supported();
    let owner = env.spawn(&["--launch-id", "owner"], b"wait");
    let sid = env.signalable();
    env.set_version(&version::too_old(Harness::Claude));

    let before = env.inflight_files();
    assert!(!before.is_empty(), "the turn's marker is up");
    let refused = env.hrafnar(&["message", &sid, "--launch-id", "late"], b"first");
    let stderr = text(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Nothing was interrupted or sent."),
        "{stderr}"
    );
    assert_eq!(env.inflight_files(), before, "nothing published or asked");
    assert_eq!(env.signalable(), sid, "the turn goes on");
    let late = env.launch("late");
    assert_eq!(
        late["end"]["refusal"]["reason"],
        "harness_version_below_minimum"
    );
    assert_eq!(late["interrupted"], serde_json::json!([]));

    let sent = env.hrafnar(&["message", &sid, "--no-continue"], b"second");
    assert!(
        sent.status.success() && text(&sent.stdout).contains("delivered"),
        "{sent:?}"
    );
    let ran = owner.wait_with_output().expect("run exits");
    let stdout = text(&ran.stdout);
    assert!(
        ran.status.success() && stdout.contains("GOT second"),
        "{stdout}\n{}",
        text(&ran.stderr)
    );
    // Both turns carry the check the run was admitted on.
    let attempts = env.launch("owner")["attempts"].clone();
    assert_eq!(attempts.as_array().expect("attempts").len(), 2);
    for attempt in attempts.as_array().expect("attempts") {
        assert_eq!(
            attempt["harness_version"]["version"],
            version::supported(Harness::Claude).as_str()
        );
    }
}

#[test]
fn the_same_check_is_on_the_row_the_launch_view_and_the_listing() {
    let env = Env::supported();
    let out = env.hrafnar(&["--launch-id", "job"], b"hello");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let log = std::fs::read_to_string(env.root.join("data/hrafnar/sessions.jsonl")).expect("log");
    let row: serde_json::Value =
        serde_json::from_str(log.lines().next().expect("a row")).expect("json");
    let check = &row["harness_version"];
    assert_eq!(
        check["version"],
        version::supported(Harness::Claude).as_str()
    );
    assert_eq!(check["verdict"], "supported");
    assert_eq!(row["reported_version"], "2.1.999", "claude's own word");
    let launch = env.launch("job");
    assert_eq!(&launch["attempts"][0]["harness_version"], check);
    assert_eq!(launch["attempts"][0]["reported_version"], "2.1.999");
    let invocations = env.json(&["sessions", "--json"]);
    assert_eq!(&invocations["invocations"][0]["harness_version"], check);

    let list = env.json(&["list", "--json"]);
    let claude = list["harnesses"]
        .as_array()
        .expect("harnesses")
        .iter()
        .find(|h| h["harness"] == "claude")
        .expect("claude");
    assert_eq!(claude["installed"], true);
    // The same record but for when it was made.
    let mut listed = claude["version"].clone();
    listed["checked_epoch"] = check["checked_epoch"].clone();
    assert_eq!(&listed, check);
    assert_eq!(list["default_profile"], "p");
    env.set_version(&version::too_old(Harness::Claude));
    let shown = text(&env.hrafnar(&["list"], b"").stdout);
    assert!(shown.contains("NOT SUPPORTED"), "{shown}");
    assert_eq!(env.starts(), 1, "only the run started a harness");
}
