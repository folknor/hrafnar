//! `hrafnar man` must work when nothing else does: it is where an agent goes to
//! learn how to repair a broken config, so it is dispatched before the project,
//! the config, stdin or any harness is looked at. Run as a child process
//! because the property is about the real dispatch order in `main`.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);

/// Run from `/`, where no `.hrafnar.toml` is found walking up, so the no-project
/// condition holds wherever the build directory lives.
fn hrafnar(args: &[&str], xdg_config: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_hrafnar"))
        .args(args)
        .env("XDG_CONFIG_HOME", xdg_config)
        .env_remove("HRAFNAR_CONFIG_FILE")
        .env_remove("HRAFNAR_BROKER")
        .current_dir("/")
        .output()
        .expect("hrafnar runs")
}

fn broken_global_config() -> std::path::PathBuf {
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let dir = loop {
        let id = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("man-broken-config-{}-{id}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => break dir,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("scratch config dir: {err}"),
        }
    };
    std::fs::create_dir(dir.join("hrafnar")).expect("scratch config dir");
    std::fs::write(dir.join("hrafnar/config.toml"), "this is = = not toml [")
        .expect("broken config written");
    dir
}

#[test]
fn man_works_with_a_broken_global_config_and_no_project() {
    let dir = broken_global_config();
    // The broken config is real: a command that reads it fails.
    let list = hrafnar(&["list", "--all"], &dir);
    assert!(!list.status.success());
    assert!(String::from_utf8_lossy(&list.stderr).contains("failed to parse"));

    let index = hrafnar(&["man"], &dir);
    assert!(index.status.success(), "{index:?}");
    assert!(String::from_utf8_lossy(&index.stdout).contains("sandbox"));

    // Whole and raw: exactly the file, nothing added, nothing rendered.
    let topic = hrafnar(&["man", "config"], &dir);
    assert!(topic.status.success(), "{topic:?}");
    let source = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/docs/config.md"))
        .expect("docs/config.md");
    assert_eq!(topic.stdout, source);
}

#[test]
fn an_unknown_topic_fails_with_the_index_on_stderr_only() {
    let dir = broken_global_config();
    let index = hrafnar(&["man"], &dir).stdout;
    assert!(!index.is_empty());
    let out = hrafnar(&["man", "nope"], &dir);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "nothing on stdout: {out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(String::from_utf8_lossy(&index).as_ref()),
        "the whole index is on stderr: {err}"
    );
}

#[test]
fn man_refuses_project_selection_on_either_side() {
    let dir = broken_global_config();
    for args in [&["-C", "bz", "man"][..], &["man", "-C", "bz"]] {
        let out = hrafnar(args, &dir);
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        // The refusal itself, not a registry or config failure that happens
        // to fail the same way.
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("does not apply to `hrafnar man`"),
            "{args:?}: {err}"
        );
    }
}
