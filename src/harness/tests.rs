//! Unit tests of `invoke`'s pure parts: session-id selection, the writable-roots
//! override. Harness-specific tests live beside their runners. The tests that
//! run a real child process are in `tests/provider_runs.rs`, an integration test, because their keeper is the
//! built `hrafnar` binary (see `keeper`).

#[test]
fn a_resume_result_retains_the_session_id_known_to_its_caller() {
    assert_eq!(
        super::SessionStart::Resume(super::SessionId::parse("known-session").expect("test id"))
            .result_id(None),
        Some("known-session".to_string())
    );
    assert_eq!(
        super::SessionStart::Fresh {
            id: Some(super::SessionId::parse("requested-session").expect("test id"))
        }
        .result_id(Some("provider-session".to_string())),
        Some("provider-session".to_string())
    );
}

/// A profile `config` entry restating the writable-roots key wins over the
/// derived one, because codex takes the last `-c`. The sidecar has to follow
/// the run rather than the derivation, or it makes a confident false claim
/// about what a run could write.
#[test]
fn a_profile_config_override_of_writable_roots_is_what_gets_recorded() {
    let config = vec![r#"sandbox_workspace_write.writable_roots=["/secret"]"#.to_string()];
    assert_eq!(
        super::codex::config_writable_roots_override(&config),
        Some(vec!["/secret".to_string()])
    );
}

/// An explicit empty override is a real state (the profile narrowed the run
/// back to codex's defaults) and must not read as "no override".
#[test]
fn an_empty_writable_roots_override_is_recorded_as_empty_not_absent() {
    let config = vec!["sandbox_workspace_write.writable_roots=[]".to_string()];
    assert_eq!(
        super::codex::config_writable_roots_override(&config),
        Some(vec![])
    );
}

#[test]
fn unrelated_profile_config_entries_leave_the_derived_roots_recorded() {
    let config = vec![
        r#"model_provider="openai-http""#.to_string(),
        r#"sandbox_workspace_write.network_access=true"#.to_string(),
    ];
    assert_eq!(super::codex::config_writable_roots_override(&config), None);
}

#[test]
fn a_longer_config_key_does_not_hide_the_writable_roots_override() {
    let config = vec![
        r#"sandbox_workspace_write.writable_roots=["/first"]"#.to_string(),
        r#"sandbox_workspace_write.writable_roots_extra=["/ignored"]"#.to_string(),
    ];
    assert_eq!(
        super::codex::config_writable_roots_override(&config),
        Some(vec!["/first".to_string()])
    );
    assert_eq!(
        super::codex::config_writable_roots_override(&config[1..]),
        None,
        "a key that only shares the prefix is not the override"
    );
}

/// Codex takes the last `-c` for a repeated key, so the record must too.
#[test]
fn the_last_writable_roots_override_wins() {
    let config = vec![
        r#"sandbox_workspace_write.writable_roots=["/first"]"#.to_string(),
        r#"sandbox_workspace_write.writable_roots=["/second"]"#.to_string(),
    ];
    assert_eq!(
        super::codex::config_writable_roots_override(&config),
        Some(vec!["/second".to_string()])
    );
}

#[test]
fn persisted_sandbox_levels_normalize_known_grok_names() {
    for (native, level) in [
        ("workspace", "workspace-write"),
        ("hrafnar-ws-cbf29ce484222325", "workspace-write"),
        // Only the generated shape is ours; another prefixed name is native.
        ("hrafnar-ws-abc", "hrafnar-ws-abc"),
        ("none", "danger-full-access"),
        ("read-only", "read-only"),
        ("custom", "custom"),
    ] {
        assert_eq!(
            super::Permissions::restore(super::Harness::Grok, Some(native), None, &[])
                .recorded_level(),
            Some(level)
        );
        assert_eq!(
            super::Permissions::restore(super::Harness::Codex, Some(native), None, &[])
                .recorded_level(),
            Some(native)
        );
    }
    assert_eq!(
        super::Permissions::restore(super::Harness::Grok, None, None, &[]).recorded_level(),
        None
    );
}

#[test]
fn a_codex_override_replaces_standing_roots() {
    use super::*;
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut launch = LaunchSpec {
        harness: Harness::Codex,
        start: SessionStart::Fresh { id: None },
        settings: RunSettings::from_profile(Harness::Codex, None),
        prompt: "test".into(),
        root: root.clone(),
    };
    launch.settings.permissions = Permissions::profile(
        Harness::Codex,
        Some(&crate::config::SandboxLevel::WorkspaceWrite),
    );
    let standing = "/srv/hrafnar-standing-root-probe";
    launch
        .settings
        .standing_roots
        .push(crate::writable_roots::ConfiguredRoot {
            raw: standing.into(),
            why: "project [_sandbox] writable_roots",
        });
    let baseline = codex::prepare(&launch);
    assert!(baseline.paths.iter().any(|p| p == standing));
    for paths in [
        vec![standing.to_string(), "/raw-override".into()],
        Vec::new(),
    ] {
        launch.settings.config = vec![format!("sandbox_workspace_write.writable_roots={paths:?}")];
        let plan = codex::prepare(&launch);
        assert_eq!(plan.paths, paths);
        assert!(plan.derives());
        assert!(
            launch.settings.writable_roots.is_empty(),
            "raw effective paths never become requested roots"
        );
    }
}
