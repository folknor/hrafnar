//! A token claude inherited from `hrafnar`'s environment is removed from what
//! a claude run prints and records, whatever claude or a wrapper around it
//! echoes, and the recorded `claudemd` paths are in the JSON views. Run as
//! child processes, since what is tested is everything that leaves the
//! command: its output, its data directory and the later `sessions` views.

#[path = "support/version.rs"]
mod version;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const TOKEN: &str = "sk-ant-oat01-made-up-0123456789abcdefghijklmnop";
const KEY: &str = "sk-ant-api03-made-up-0123456789abcdefghijklmnop";

/// Echoes its token in every place the adapter reads text from. With
/// `die` in the prompt it exits before `init`, the token on stderr split by a
/// terminal escape; with `cut`, after a JSON line that spells its first
/// letter as an escape.
const STUB: &str = r#"#!/bin/sh
prompt=$(cat)
T="$CLAUDE_CODE_OAUTH_TOKEN"
rest="${T#s}"
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
case "$prompt" in
  *die*) printf 'cannot use s\033[31m%s\033[0m or %s\n' "$rest" "$ANTHROPIC_API_KEY" >&2; exit 1 ;;
  *cut*) printf '{"type":"note","text":"\\u0073%s"}\n' "$rest"; exit 1 ;;
esac
printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}"
printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"ANSWER $T and \\u0073$rest with $ANTHROPIC_API_KEY\",\"permission_denials\":[{\"tool_name\":\"Bash\",\"tool_use_id\":\"t1\",\"tool_input\":{\"command\":\"echo $T\"}}]}"
"#;

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("claude-token-redaction-{}", std::process::id()));
        for dir in ["home", "config/hrafnar", "bin", "project", "tmp"] {
            std::fs::create_dir_all(root.join(dir)).expect("scratch dir");
        }
        std::fs::write(
            root.join("config/hrafnar/config.toml"),
            "[_defaults]\nprofile = \"p\"\n\
             [profiles.p]\nclaude = { model = \"opus\", claudemd = [\"RULES.md\"] }\n",
        )
        .expect("global config");
        std::fs::write(root.join("project/.hrafnar.toml"), "").expect("project config");
        std::fs::write(root.join("project/RULES.md"), "be brief\n").expect("rules");
        let stub = root.join("bin/claude");
        let script = version::answering(hrafnar::harness::Harness::Claude, STUB);
        std::fs::write(&stub, script).expect("stub");
        let mut perms = std::fs::metadata(&stub).expect("stub").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&stub, perms).expect("chmod");
        Self { root }
    }

    fn hrafnar(&self, args: &[&str], prompt: &str) -> Output {
        use std::io::Write;
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        // A launch lock of its own, so runs here are not spaced apart.
        let tmp = self.root.join("tmp").join(args.join("_").replace('/', "_"));
        std::fs::create_dir_all(&tmp).expect("tmp");
        let mut child = Command::new(env!("CARGO_BIN_EXE_hrafnar"))
            .args(args)
            .current_dir(self.root.join("project"))
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("TMPDIR", &tmp)
            .env(hrafnar::lock::TEST_PATH_ENV, tmp.join("launch.lock"))
            .env("PATH", path)
            .env("CLAUDE_CODE_OAUTH_TOKEN", TOKEN)
            .env("ANTHROPIC_API_KEY", KEY)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("HRAFNAR_BROKER")
            .env_remove("HRAFNAR_CONFIG_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hrafnar runs");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(prompt.as_bytes()).expect("prompt");
        drop(stdin);
        child.wait_with_output().expect("hrafnar exits")
    }
}

/// Whether `bytes` hold the token or the key, as it is or in the spelling
/// that stood in the stub's output.
fn holds_token(bytes: &[u8]) -> bool {
    [TOKEN, KEY].iter().any(|secret| {
        let tail = &secret.as_bytes()[1..];
        bytes.windows(tail.len()).any(|w| w == tail)
    })
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("record directory") {
        let entry = entry.expect("record entry");
        let path = entry.path();
        let kind = entry.file_type().expect("record type");
        if kind.is_dir() {
            files_under(&path, out);
        } else if kind.is_file() {
            out.push(path);
        }
    }
}

#[test]
fn an_inherited_token_leaves_no_trace_and_claudemd_is_in_the_json_views() {
    let fixture = Fixture::new();
    let run = |id: &str, prompt: &str| {
        let out = fixture.hrafnar(&["--harness", "claude", "--launch-id", id], prompt);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        );
        assert!(
            !holds_token(&out.stdout) && !holds_token(&out.stderr),
            "{id}\nstdout: {stdout}\nstderr: {stderr}"
        );
        (out.status.success(), format!("{stdout}{stderr}"))
    };
    let (ok, shown) = run("answered", "review");
    assert!(ok, "{shown}");
    assert!(
        shown.contains(
            "ANSWER <redacted claude token> and <redacted claude token> with \
             <redacted anthropic api key>"
        ),
        "{shown}"
    );
    assert!(
        shown.contains("Bash (echo <redacted claude token>)"),
        "{shown}"
    );
    for (id, prompt) in [("died", "die"), ("cut-off", "cut")] {
        let (ok, shown) = run(id, prompt);
        assert!(!ok, "{shown}");
        assert!(shown.contains("<redacted claude token>"), "{id}: {shown}");
    }

    let mut files = Vec::new();
    files_under(&fixture.root.join("data"), &mut files);
    let state = fixture.root.join("state");
    if state.exists() {
        files_under(&state, &mut files);
    }
    assert!(
        files.iter().any(|f| f.ends_with("audit.jsonl")),
        "the runs were recorded: {files:?}"
    );
    for file in &files {
        let bytes = std::fs::read(file).expect("record");
        assert!(!holds_token(&bytes), "{}", file.display());
    }
    // Every attempt records which tracked variables it was given and from
    // where, by name only.
    let audit = files
        .iter()
        .filter(|f| f.ends_with("audit.jsonl"))
        .map(|f| std::fs::read_to_string(f).expect("audit"))
        .collect::<String>();
    let inputs = r#""auth_inputs":[{"var":"CLAUDE_CODE_OAUTH_TOKEN","origin":"ambient"},{"var":"ANTHROPIC_API_KEY","origin":"ambient"}]"#;
    assert_eq!(audit.lines().count(), 3, "{audit}");
    assert!(audit.lines().all(|line| line.contains(inputs)), "{audit}");

    let view = |args: &[&str]| -> serde_json::Value {
        let out = fixture.hrafnar(args, "");
        assert!(
            !holds_token(&out.stdout) && !holds_token(&out.stderr),
            "{args:?}"
        );
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stderr));
        })
    };
    let launch = view(&["sessions", "--launch", "answered", "--json"]);
    let listed = view(&["sessions", "--json"]);
    let session = launch["attempts"][0]["session"].as_str().expect("session");
    let shown = view(&["sessions", session, "--json"]);
    let run_id = launch["attempts"][0]["run_id"].as_str().expect("run id");
    let one = view(&["sessions", "--run", run_id, "--json"]);
    for (name, paths) in [
        ("launch", &launch["attempts"][0]["claudemd"]),
        ("listing", &listed["invocations"][0]["claudemd"]),
        ("session", &shown["invocations"][0]["claudemd"]),
        ("run", &one["claudemd"]),
    ] {
        let paths = paths
            .as_array()
            .unwrap_or_else(|| panic!("{name}: {paths}"));
        assert_eq!(paths.len(), 1, "{name}");
        assert!(
            paths[0]
                .as_str()
                .is_some_and(|p| p.ends_with("/project/RULES.md")),
            "{name}: {paths:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&fixture.root);
}
