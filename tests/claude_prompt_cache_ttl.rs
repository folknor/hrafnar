//! A claude profile's `prompt_cache_ttl` and `context_window` reach claude on
//! the fresh run and on every `hrafnar message` to its session, over opposite
//! values in the environment `hrafnar` runs in: a message carries no profile
//! env, so the values travel on the session record. Run as child processes, the real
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
        let dir = base.join(format!("claude-cache-ttl-{}-{id}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("scratch dir: {err}"),
        }
    }
}

/// A claude that answers, and appends the TTL, the window and the two
/// switches it was given to `seen`.
fn stub(seen: &std::path::Path) -> String {
    format!(
        r#"#!/bin/sh
cat > /dev/null
printf '%s %s force=%s memory-off=%s\n' "${{CLAUDE_CODE_PROMPT_CACHE_TTL:-unset}}" "${{CLAUDE_CODE_AUTO_COMPACT_WINDOW:-unset}}" "${{FORCE_PROMPT_CACHING_5M:-unset}}" "${{CLAUDE_CODE_DISABLE_AUTO_MEMORY:-unset}}" >> '{}'
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
printf '%s\n' "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}}"
printf '%s\n' "{{\"type\":\"result\",\"is_error\":false,\"session_id\":\"$SID\",\"num_turns\":1,\"result\":\"DONE\"}}"
"#,
        seen.display()
    )
}

struct Env {
    root: std::path::PathBuf,
    project: std::path::PathBuf,
    path: String,
    /// The TTL in the environment, the opposite of the profile's.
    ambient_ttl: &'static str,
}

impl Env {
    fn hrafnar(&self, args: &[&str]) -> std::process::Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hrafnar"))
            .args(args)
            .current_dir(&self.project)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("TMPDIR", self.root.join("tmp"))
            .env(hrafnar::lock::TEST_PATH_ENV, self.root.join("launch.lock"))
            .env("PATH", &self.path)
            // The opposite of the profile's, which must not win.
            .env("CLAUDE_CODE_PROMPT_CACHE_TTL", self.ambient_ttl)
            .env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "1000000")
            .env("FORCE_PROMPT_CACHING_5M", "1")
            .env_remove("CLAUDE_CODE_DISABLE_AUTO_MEMORY")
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
}

#[test]
fn a_profiles_cache_ttl_and_context_window_reach_every_message_over_the_environment() {
    assert_every_turn_saw("5m", "1h", "", "5m 400000 force=1 memory-off=unset");
}

/// The inherited 5-minute force outranks the TTL in claude, so `1h` has to
/// switch it off; a `claudemd` list switches auto memory off.
#[test]
fn a_one_hour_ttl_beats_an_inherited_force_and_a_claudemd_list_stops_auto_memory() {
    assert_every_turn_saw(
        "1h",
        "5m",
        ", claudemd = []",
        "1h 400000 force=0 memory-off=1",
    );
}

/// Run a fresh session on an entry with `ttl` and `extra`, then two messages
/// to it, and compare what claude was given on each of the three.
fn assert_every_turn_saw(ttl: &str, ambient_ttl: &'static str, extra: &str, given: &str) {
    let root = scratch();
    for dir in ["home", "config/hrafnar", "bin", "project", "tmp"] {
        std::fs::create_dir_all(root.join(dir)).expect("scratch dir");
    }
    std::fs::write(
        root.join("config/hrafnar/config.toml"),
        format!(
            "[_defaults]\nprofile = \"p\"\n\
             [profiles.p]\nclaude = {{ model = \"sonnet\", prompt_cache_ttl = \"{ttl}\", \
             context_window = 400000{extra} }}\n"
        ),
    )
    .expect("global config");
    let project = root.join("project");
    std::fs::write(project.join(".hrafnar.toml"), "").expect("project config");
    let seen = root.join("seen");
    let claude = root.join("bin/claude");
    let script = version::answering(hrafnar::harness::Harness::Claude, &stub(&seen));
    std::fs::write(&claude, script).expect("stub");
    let mut perms = std::fs::metadata(&claude).expect("stub").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&claude, perms).expect("chmod");
    let env = Env {
        path: format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        ),
        root: root.clone(),
        project,
        ambient_ttl,
    };

    let fresh = env.hrafnar(&["--harness", "claude"]);
    let stdout = String::from_utf8_lossy(&fresh.stdout);
    let stderr = String::from_utf8_lossy(&fresh.stderr);
    let session = stdout
        .lines()
        .chain(stderr.lines())
        .find_map(|l| l.strip_prefix("session: "))
        .unwrap_or_else(|| panic!("a session id\nstdout: {stdout}\nstderr: {stderr}"))
        .trim()
        .to_owned();
    for _ in 0..2 {
        let message = env.hrafnar(&["message", &session]);
        let stderr = String::from_utf8_lossy(&message.stderr);
        assert!(
            message.status.success(),
            "message failed\nstdout: {}\nstderr: {stderr}",
            String::from_utf8_lossy(&message.stdout)
        );
        assert!(
            stderr.contains(&format!(
                "prompt cache ttl: {ttl} (inherited from the session record)"
            )),
            "{stderr}"
        );
        assert!(
            stderr.contains("context window: 400000 (inherited from the session record)"),
            "{stderr}"
        );
    }
    let seen = std::fs::read_to_string(&seen).expect("the stub ran");
    assert_eq!(
        seen.lines().collect::<Vec<_>>(),
        [given; 3],
        "the fresh run and both messages ran on the profile's TTL and window"
    );
    let _ = std::fs::remove_dir_all(root);
}
