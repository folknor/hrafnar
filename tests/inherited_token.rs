//! Which harnesses get a `CLAUDE_CODE_OAUTH_TOKEN` that `hrafnar` inherited:
//! claude, and no other, on a run, a message, the version check and an
//! incident's replay command. A nested `hrafnar` still hands it to its claude.
//! Run as child processes, since what is tested is what a harness receives
//! through the keeper.

#[path = "support/codex.rs"]
mod fixtures;
#[path = "support/version.rs"]
mod version;

use hrafnar::harness::Harness;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

const TOKEN: &str = "sk-ant-oat01-made-up-0123456789abcdefghijklmnop";
const SESSION: &str = "019c0000-0000-7000-8000-000000000095";

/// Appends `codex check [TOKEN]` or `codex run [TOKEN]` to `seen`, `unset`
/// told apart from empty. `refuse` makes it fail the turn; a `nest` file makes
/// it remove that file and start a nested claude run.
const CODEX: &str = r#"#!/bin/sh
ROOT='@ROOT@'
T="${CLAUDE_CODE_OAUTH_TOKEN-unset}"
if [ "$1" = --version ]; then
  echo "codex check [$T]" >> "$ROOT/seen"
  echo '@VERSION@'
  exit 0
fi
cat > /dev/null
echo "codex run [$T]" >> "$ROOT/seen"
DIR="$ROOT/codex-home/sessions/2026/01/01"
mkdir -p "$DIR"
[ -s "$DIR/rollout-2026-01-01T00-00-00-@SESSION@.jsonl" ] ||
  echo '@METADATA@' > "$DIR/rollout-2026-01-01T00-00-00-@SESSION@.jsonl"
echo '{"type":"thread.started","thread_id":"@SESSION@"}'
if [ -e "$ROOT/refuse" ]; then
  echo '{"type":"turn.failed","error":{"message":"fixture refusal"}}'
  exit 1
fi
if [ -e "$ROOT/nest" ]; then
  rm "$ROOT/nest"
  echo child | '@HRAFNAR@' -p plain --harness claude > "$ROOT/nested.out" 2>&1
fi
OUT=""
prev=""
for a in "$@"; do
  if [ "$prev" = -o ]; then OUT="$a"; fi
  prev="$a"
done
echo DONE > "$OUT"
echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#;

const CLAUDE: &str = r#"#!/bin/sh
T="${CLAUDE_CODE_OAUTH_TOKEN-unset}"
if [ "$1" = --version ]; then
  echo "claude check [$T]" >> '@ROOT@/seen'
  echo '@VERSION@'
  exit 0
fi
cat > /dev/null
echo "claude run [$T]" >> '@ROOT@/seen'
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = --session-id ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
printf '%s\n' "{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"DONE\"}"
"#;

struct Env {
    root: PathBuf,
    data: PathBuf,
}

impl Env {
    /// A scratch tree with its data base at `data` under its root. Profile
    /// `plain` sets no environment, `given` a token of its own and `blank` an
    /// empty one.
    fn new(data: &str) -> Self {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("inherited-token-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "home",
            "config/hrafnar",
            "bin",
            "project",
            "tmp",
            "codex-home",
        ] {
            std::fs::create_dir_all(root.join(dir)).expect("scratch dir");
        }
        std::fs::write(
            root.join("config/hrafnar/config.toml"),
            "[profiles.plain]\ncodex = {}\nclaude = {}\n\
             [profiles.given]\ncodex = { env = { CLAUDE_CODE_OAUTH_TOKEN = \"from-the-profile\" } }\n\
             [profiles.blank]\ncodex = { env = { CLAUDE_CODE_OAUTH_TOKEN = \"\" } }\n",
        )
        .expect("global config");
        std::fs::write(root.join("project/.hrafnar.toml"), "").expect("project config");
        for (harness, script) in [(Harness::Codex, CODEX), (Harness::Claude, CLAUDE)] {
            let stub = root.join("bin").join(harness.binary());
            let script = script
                .replace("@ROOT@", &root.to_string_lossy())
                .replace(
                    "@VERSION@",
                    &version::line(harness, &version::supported(harness)),
                )
                .replace("@METADATA@", &fixtures::metadata(SESSION))
                .replace("@SESSION@", SESSION)
                .replace("@HRAFNAR@", env!("CARGO_BIN_EXE_hrafnar"));
            std::fs::write(&stub, script).expect("stub");
            let mut perms = std::fs::metadata(&stub).expect("stub").permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            std::fs::set_permissions(&stub, perms).expect("chmod");
        }
        Self {
            data: root.join(data),
            root,
        }
    }

    /// `program`, with the token in its environment.
    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(self.root.join("project"))
            .env("HOME", self.root.join("home"))
            .env("CODEX_HOME", self.root.join("codex-home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("TMPDIR", self.root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, self.root.join("launch.lock"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env("CLAUDE_CODE_OAUTH_TOKEN", TOKEN)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("HRAFNAR_BROKER")
            .env_remove("HRAFNAR_CONFIG_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn hrafnar(&self, args: &[&str]) -> Output {
        use std::io::Write;
        let mut child = self
            .command(env!("CARGO_BIN_EXE_hrafnar"))
            .args(args)
            .spawn()
            .expect("hrafnar runs");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(b"go on").expect("prompt");
        drop(stdin);
        child.wait_with_output().expect("hrafnar exits")
    }

    /// `hrafnar`, which must succeed.
    fn ok(&self, args: &[&str]) {
        let out = self.hrafnar(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    /// What the stubs saw since the last call.
    fn seen(&self) -> Vec<String> {
        let path = self.root.join("seen");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        text.lines().map(str::to_owned).collect()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn both(harness: &str, token: &str) -> [String; 2] {
    [
        format!("{harness} check [{token}]"),
        format!("{harness} run [{token}]"),
    ]
}

#[test]
fn an_inherited_token_reaches_claude_and_codex_gets_only_its_profiles() {
    let env = Env::new("data");
    env.ok(&["-p", "plain", "--harness", "claude"]);
    assert_eq!(env.seen(), both("claude", TOKEN));
    // Each in a tree of its own: the stub has one session id.
    for (profile, token) in [
        ("plain", "unset"),
        ("blank", ""),
        ("given", "from-the-profile"),
    ] {
        let env = Env::new("data");
        env.ok(&["-p", profile, "--harness", "codex"]);
        assert_eq!(env.seen(), both("codex", token), "{profile}");
        // A message carries no profile env, and the sender's token is
        // withheld.
        env.ok(&["message", SESSION]);
        assert_eq!(env.seen(), both("codex", "unset"), "{profile}");
    }
}

/// In a resumed turn, whose message lets go of the host launch lock once its
/// harness has started, so the nested run is not held up behind it.
#[test]
fn a_nested_claude_gets_the_token_through_the_broker_alone() {
    // A data base too deep for a broker socket to fit a Unix socket address.
    let overlong = format!("data/{}", "d".repeat(120));
    for (data, token) in [("data", TOKEN), (overlong.as_str(), "unset")] {
        let env = Env::new(data);
        env.ok(&["-p", "plain", "--harness", "codex"]);
        env.seen();
        std::fs::write(env.root.join("nest"), "").expect("nest trigger");
        env.ok(&["message", SESSION]);
        let expected = [both("codex", "unset"), both("claude", token)].concat();
        assert_eq!(
            env.seen(),
            expected,
            "{}",
            std::fs::read_to_string(env.root.join("nested.out")).unwrap_or_default()
        );
    }
}

#[test]
fn an_incidents_replay_withholds_the_token_too() {
    let env = Env::new("data");
    std::fs::write(env.root.join("refuse"), "").expect("refuse trigger");
    let out = env.hrafnar(&["-p", "plain", "--harness", "codex"]);
    assert!(!out.status.success(), "{out:?}");
    env.seen();
    let bundles: Vec<_> = std::fs::read_dir(env.data.join("hrafnar/incidents"))
        .expect("incidents")
        .map(|entry| entry.expect("entry").path())
        .collect();
    assert_eq!(bundles.len(), 1, "{bundles:?}");
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(bundles[0].join("meta.json")).expect("metadata"))
            .expect("json");
    assert_eq!(
        meta["removed_env"],
        serde_json::json!(["CLAUDE_CODE_OAUTH_TOKEN"])
    );
    let replay = meta["command"].as_str().expect("command");
    let out = env
        .command("/bin/sh")
        .current_dir(&env.root)
        .args([
            "-c",
            &format!("{replay}; echo \"after [$CLAUDE_CODE_OAUTH_TOKEN] $PWD\""),
        ])
        .output()
        .expect("replay runs");
    assert_eq!(env.seen(), ["codex run [unset]"], "{replay}\n{out:?}");
    let after = format!("after [{TOKEN}] {}", env.root.display());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(&after),
        "the shell it was pasted into is unchanged: {out:?}"
    );
}
