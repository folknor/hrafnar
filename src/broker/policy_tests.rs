use super::*;

#[allow(clippy::needless_pass_by_value)]
fn codex(level: SandboxLevel) -> Permissions {
    Permissions::profile(Harness::Codex, Some(&level))
}

fn workspace() -> PathBuf {
    PathBuf::from("/home/dev/project")
}

fn facts<'a>(
    permissions: &'a Permissions,
    roots: &'a [String],
    ws: &'a Path,
    config: &'a [String],
    env_keys: &'a [String],
) -> LaunchFacts<'a> {
    LaunchFacts {
        permissions,
        roots,
        workspace: ws,
        config,
        env_keys,
        tmpdir: None,
    }
}

fn strings(paths: &[&str]) -> Vec<String> {
    paths.iter().map(ToString::to_string).collect()
}

fn outer(level: SandboxLevel, roots: &[&str]) -> Delegation {
    let roots = strings(roots);
    let ws = workspace();
    Delegation::for_run(&facts(&codex(level), &roots, &ws, &[], &[]), &[]).expect("delegable")
}

fn admit(outer: &Delegation, level: SandboxLevel, roots: &[&str]) -> Result<(), String> {
    let roots = strings(roots);
    let ws = workspace();
    let permissions = codex(level);
    outer.admit(&facts(&permissions, &roots, &ws, &[], &[]))
}

#[test]
fn representable_runs_get_a_delegation_and_others_do_not() {
    let ws = workspace();
    for level in [SandboxLevel::ReadOnly, SandboxLevel::WorkspaceWrite] {
        assert!(Delegation::for_run(&facts(&codex(level), &[], &ws, &[], &[]), &[]).is_ok());
    }
    for level in [
        SandboxLevel::DangerFullAccess,
        SandboxLevel::Custom("mine".into()),
    ] {
        assert!(Delegation::for_run(&facts(&codex(level), &[], &ws, &[], &[]), &[]).is_err());
    }
    let grok = Permissions::profile(Harness::Grok, None);
    assert!(Delegation::for_run(&facts(&grok, &[], &ws, &[], &[]), &[]).is_err());
    let claude = Permissions::profile(Harness::Claude, None);
    let caller = Delegation::for_run(&facts(&claude, &[], &ws, &[], &[]), &[]).expect("claude");
    assert_eq!(caller.ceiling, Ceiling::Unsandboxed);
}

/// A raw override can move the sandbox, the network or the endpoint, so a
/// run carrying one has no ceiling hrafnar can state.
#[test]
fn a_permission_bearing_raw_config_key_blocks_delegation() {
    let ws = workspace();
    let config = vec!["sandbox_workspace_write.network_access=true".to_string()];
    let permissions = codex(SandboxLevel::ReadOnly);
    let err = Delegation::for_run(&facts(&permissions, &[], &ws, &config, &[]), &[])
        .expect_err("not delegable");
    assert!(
        err.contains("sandbox_workspace_write.network_access"),
        "{err}"
    );
    let model = vec!["model = \"x\"".to_string()];
    assert!(Delegation::for_run(&facts(&permissions, &[], &ws, &model, &[]), &[]).is_ok());
}

#[test]
fn a_child_may_match_but_not_exceed_its_callers_level() {
    let ro = outer(SandboxLevel::ReadOnly, &[]);
    assert!(admit(&ro, SandboxLevel::ReadOnly, &[]).is_ok());
    assert!(admit(&ro, SandboxLevel::WorkspaceWrite, &[]).is_err());
    let ww = outer(SandboxLevel::WorkspaceWrite, &[]);
    assert!(admit(&ww, SandboxLevel::ReadOnly, &[]).is_ok());
    assert!(admit(&ww, SandboxLevel::WorkspaceWrite, &[]).is_ok());
    assert!(admit(&ww, SandboxLevel::DangerFullAccess, &[]).is_err());
}

/// The workspace-edit attack: the session rewrites `.hrafnar.toml` so the
/// child's profile names a root the caller never had. The child's effective
/// roots are checked, so the edit buys nothing.
#[test]
fn a_child_root_the_caller_lacks_is_refused() {
    let ww = outer(SandboxLevel::WorkspaceWrite, &["/home/dev/.brokkr"]);
    assert!(admit(&ww, SandboxLevel::WorkspaceWrite, &["/home/dev/.brokkr"]).is_ok());
    assert!(admit(&ww, SandboxLevel::WorkspaceWrite, &["/home/dev/.ssh"]).is_err());
}

/// Roots are clamped, not refused: the project `.git` (inside the
/// workspace) and a root nested in another root are dropped, because the
/// caller can change what their path components name.
#[test]
fn clamping_drops_workspace_nested_and_foreign_roots() {
    let ww = outer(
        SandboxLevel::WorkspaceWrite,
        &[
            "/home/dev/.cargo",
            "/home/dev/.cargo/target",
            "/home/dev/project/.git",
            "/home/dev/.brokkr",
        ],
    );
    let child = strings(&[
        "/home/dev/.cargo",
        "/home/dev/.cargo/target",
        "/home/dev/project/.git",
        "/home/dev/.brokkr",
        "/srv/elsewhere",
    ]);
    let (kept, dropped) = ww.clamp_roots(&child);
    assert_eq!(kept, ["/home/dev/.cargo", "/home/dev/.brokkr"]);
    assert_eq!(
        dropped,
        [
            "/home/dev/.cargo/target",
            "/home/dev/project/.git",
            "/srv/elsewhere"
        ]
    );
}

#[test]
fn an_unsandboxed_caller_keeps_the_childs_roots_but_still_gets_only_codex() {
    let ws = workspace();
    let claude = Permissions::profile(Harness::Claude, None);
    let caller = Delegation::for_run(&facts(&claude, &[], &ws, &[], &[]), &[]).expect("delegable");
    let roots = vec!["/srv/x".to_string()];
    assert_eq!(caller.clamp_roots(&roots).0, roots);
    assert!(admit(&caller, SandboxLevel::WorkspaceWrite, &["/srv/x"]).is_ok());
    assert!(
        caller.admit(&facts(&claude, &[], &ws, &[], &[])).is_err(),
        "a nested claude run has no sandbox to clamp"
    );
}

#[test]
fn a_child_must_stay_in_the_callers_project_without_profile_env() {
    let ro = outer(SandboxLevel::ReadOnly, &[]);
    let permissions = codex(SandboxLevel::ReadOnly);
    let other = PathBuf::from("/home/dev/other");
    assert!(
        ro.admit(&facts(&permissions, &[], &other, &[], &[]))
            .is_err()
    );
    let ws = workspace();
    let env = vec!["LD_PRELOAD".to_string()];
    let err = ro
        .admit(&facts(&permissions, &[], &ws, &[], &env))
        .expect_err("env refused");
    assert!(err.contains("LD_PRELOAD"), "{err}");
}

/// A project under a root a run above can write has components that run
/// could replace, so no child launches there.
#[test]
fn a_project_inside_a_write_view_above_is_refused() {
    let ws = PathBuf::from("/tmp/scratch/project");
    let permissions = codex(SandboxLevel::ReadOnly);
    let caller =
        Delegation::for_run(&facts(&permissions, &[], &ws, &[], &[]), &[]).expect("delegable");
    let err = caller
        .admit(&facts(&permissions, &[], &ws, &[], &[]))
        .expect_err("inside /tmp");
    assert!(err.contains("/tmp"), "{err}");
}

/// The host view accumulates down the chain: a child keeps everything its
/// callers could write, even what its direct caller was not granted.
#[test]
fn the_host_view_is_the_union_of_every_run_above() {
    let grandparent = outer(SandboxLevel::WorkspaceWrite, &["/home/dev/.cargo"]);
    let ws = workspace();
    let permissions = codex(SandboxLevel::ReadOnly);
    let tmp = PathBuf::from("/srv/tmp");
    let parent = Delegation::for_run(
        &LaunchFacts {
            tmpdir: Some(&tmp),
            ..facts(&permissions, &[], &ws, &[], &[])
        },
        &grandparent.host_view,
    )
    .expect("delegable");
    for path in ["/home/dev/.cargo", "/srv/tmp", "/tmp", "/home/dev/project"] {
        assert!(
            parent.host_view.contains(&PathBuf::from(path)),
            "{path} missing from {:?}",
            parent.host_view
        );
    }
    assert_eq!(parent.tmpdir.as_deref(), Some(tmp.as_path()));
}
