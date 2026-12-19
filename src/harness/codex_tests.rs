//! Unit tests of codex harness behavior.

fn test_lease() -> super::super::Lease {
    let owner = super::super::Lease::learned(
        super::super::Harness::Codex,
        std::path::Path::new("/nonexistent"),
        &crate::data::DataDir::unavailable(),
        &crate::sessions::handoff::RunId::default(),
        None,
        None,
    );
    super::super::Lease::clone(&owner)
}

/// Feed exec JSON lines to a fresh evidence reader started at `start`, and
/// say what it stamped.
fn evidence_of(start: u64, lines: &[&str]) -> Option<u64> {
    use super::super::stream::Observer;
    let lease = test_lease();
    let evidence = super::CodexEvidence::new(start);
    let mut observer = super::CodexObserver {
        lease,
        scanning: false,
        evidence: evidence.clone(),
        progress: std::sync::Arc::default(),
        usage: std::sync::Arc::default(),
        start: std::sync::Arc::default(),
    };
    for line in lines {
        observer.line(line.as_bytes());
    }
    evidence.stamp.at()
}

#[test]
fn only_what_the_model_produced_is_codex_model_evidence() {
    let now = super::super::now_epoch_secs();
    // Administrative events and a bare turn.completed prove nothing: a
    // blocked prompt-submit hook completes a turn with no sampling.
    assert_eq!(
        evidence_of(
            1,
            &[
                r#"{"type":"thread.started","thread_id":"t"}"#,
                r#"{"type":"turn.started"}"#,
                r#"{"type":"item.completed","item":{"id":"e","type":"error","message":"x"}}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":9}}"#,
            ]
        ),
        None
    );
    // A tool-call-only round counts when the call starts.
    let stamped = evidence_of(
        1,
        &[r#"{"type":"item.started","item":{"id":"c","type":"command_execution"}}"#],
    )
    .expect("a model tool call is evidence");
    assert!(stamped >= now, "stamped on receipt");
    // Messages and reasoning count on arrival.
    for kind in ["agent_message", "reasoning"] {
        let line = format!(r#"{{"type":"item.completed","item":{{"id":"m","type":"{kind}"}}}}"#);
        assert!(evidence_of(1, &[&line]).is_some_and(|t| t >= now), "{kind}");
    }
    // An item type nobody checked counts for nothing.
    assert_eq!(
        evidence_of(
            1,
            &[r#"{"type":"item.started","item":{"id":"x","type":"future_thing"}}"#]
        ),
        None
    );
    // A patch is a tool item: its completion without a seen start counts at
    // the invocation's start, not when the patch finished.
    assert_eq!(
        evidence_of(
            7,
            &[r#"{"type":"item.completed","item":{"id":"p","type":"file_change"}}"#]
        ),
        Some(7)
    );
    // A tool item's completion comes when the tool ends, not when the model
    // spoke: with its start seen it adds nothing, and with its start missed
    // it counts only at the invocation's start.
    assert_eq!(
        evidence_of(
            7,
            &[r#"{"type":"item.completed","item":{"id":"todo","type":"todo_list"}}"#]
        ),
        Some(7)
    );
}

/// A search that could not finish may have missed the live rollout, so the
/// one it saw is the attempt's only if the attempt made it grow.
#[test]
fn an_unsure_rollout_is_sealed_only_if_it_grew() {
    use crate::transcript::Located;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-scratch")
        .join(crate::ids::generate_uuid());
    std::fs::create_dir_all(&dir).expect("scratch");
    let path = dir.join("rollout.jsonl");
    std::fs::write(&path, "{}\n").expect("rollout");
    let opening = super::super::span::Opening::existing(&path).expect("opening");
    let unsure = || Located::Incomplete {
        seen: Some(path.clone()),
        failures: vec!["denied".into()],
    };
    let sealed = super::seal_rollout(&opening, Located::Found(path.clone()));
    assert!(sealed.is_ok_and(|s| s.own().is_empty()));
    assert!(super::seal_rollout(&opening, unsure()).is_err());
    std::fs::write(&path, "{}\n{\"own\":1}\n").expect("grow");
    let sealed = super::seal_rollout(&opening, unsure());
    assert!(sealed.is_ok_and(|s| s.own() == b"{\"own\":1}\n"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every level but `read-only` selects the sandbox the plain way.
#[test]
fn a_writable_level_is_passed_as_the_sandbox_flag() {
    assert_eq!(
        super::codex_sandbox_args("workspace-write"),
        vec!["--sandbox".to_string(), "workspace-write".to_string()]
    );
    assert_eq!(
        super::codex_sandbox_args("danger-full-access"),
        vec!["--sandbox".to_string(), "danger-full-access".to_string()]
    );
}

/// An unrecognised level is passed through verbatim rather than rejected:
/// grok resolves custom profile names, and the harness validates its own
/// vocabulary with a better error than we could write.
#[test]
fn an_unknown_level_is_passed_through_as_a_sandbox_flag() {
    assert_eq!(
        super::codex_sandbox_args("custom-profile"),
        vec!["--sandbox".to_string(), "custom-profile".to_string()]
    );
}

/// `read-only` must NOT pass `--sandbox`: a `sandbox_mode` override makes
/// `resolve_permission_config_syntax` return `Legacy`, which renders the
/// `[permissions]` profile inert and silently drops the network grant.
#[test]
fn read_only_selects_a_permissions_profile_instead_of_the_sandbox_flag() {
    let args = super::codex_sandbox_args("read-only");
    assert!(
        !args.iter().any(|a| a == "--sandbox"),
        "--sandbox would force the legacy pipeline and void the profile: {args:?}"
    );
    assert!(
        args.iter()
            .any(|a| a == r#"permissions.hrafnar-read-only.extends=":read-only""#)
    );
    assert!(
        args.iter()
            .any(|a| a == "permissions.hrafnar-read-only.network.enabled=true")
    );
    assert!(
        args.iter()
            .any(|a| a == r#"default_permissions="hrafnar-read-only""#)
    );
}

/// The profile must extend the built-in `:read-only`, since that is what
/// carries the filesystem restriction the level advertises. Defining the
/// profile without a parent would grant network over an unrestricted
/// filesystem.
#[test]
fn the_read_only_profile_extends_the_builtin_read_only_filesystem() {
    let args = super::codex_sandbox_args("read-only");
    let extends = args
        .iter()
        .find(|a| a.contains(".extends="))
        .expect("profile must declare a parent");
    assert!(
        extends.ends_with(r#"=":read-only""#),
        "expected the built-in read-only parent, got {extends}"
    );
}
