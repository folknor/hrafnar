//! Permission intent and native launch policy. Config contains only hrafnar's
//! vocabulary; restoration is the only boundary that interprets native records.
//!
//! `Permissions::profile` resolves an omitted level (read-only) once, before
//! any runner sees a selector. `Permissions::restore` reads a sidecar row's
//! native record without translating it back through config vocabulary:
//!
//! - the native `provider_sandbox` field wins over an inconsistent normalized
//!   `sandbox` field, and grok rows without it carry native syntax in
//!   `sandbox`;
//! - a native custom name that happens to spell a hrafnar level is never
//!   translated;
//! - only restoration recognizes the generated `hrafnar-ws-*` profile shape and
//!   canonicalizes its recorded root set. A fresh custom name that looks
//!   generated stays an opaque custom name;
//! - a grok row with no selector restores as `InheritSaved`: no override is
//!   passed, grok uses the session's saved profile, and no level is recorded,
//!   because the permissions are unknown to hrafnar rather than known
//!   read-only. A codex row with no selector restores as read-only.
//!
//! Two projections leave this type and stay separate through preparation and
//! recording: `selector`/`native_to_record` (native launch syntax) and
//! `recorded_level` (hrafnar's vocabulary, for queries such as
//! `jq 'select(.sandbox=="workspace-write")'`). The profile name is never the
//! record of what a run could do, because what a run requested and what it
//! received differ.
//!
//! `PermissionPlan` holds one invocation's derived roots and effective grants.
//! The effective paths are the only grants execution and recording use,
//! so the values that widen a run are literally the ones recorded. Grok
//! preparation replaces the requested selector only after its profile setup
//! succeeds; a setup failure keeps the request for the failed launch record
//! without claiming a harness process ran.
use super::{Harness, grok};
use crate::config::SandboxLevel;
use crate::writable_roots::{self, GrantedRoot, RealHost, pnpm};
use std::path::Path;

/// The variables a run gets over hrafnar's own.
type LaunchEnv<'a> = Option<&'a std::collections::BTreeMap<String, String>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permissions(NativePermissions);

#[derive(Clone, Debug, PartialEq, Eq)]
enum NativePermissions {
    /// claude and maki run on their own permission configuration;
    /// `hrafnar` grants nothing and claims no filesystem enforcement for them.
    Claude,
    Maki,
    Agy(AgyPermissions),
    Codex(SandboxLevel),
    Grok(GrokPermissions),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GrokPermissions {
    ReadOnly,
    FullAccess,
    FreshWorkspace,
    RecordedProfile {
        name: grok::ProfileName,
        roots: grok::RootSet,
    },
    BuiltinWorkspace,
    Custom(String),
    InheritSaved,
}

/// The session settings `workspace-write` passes to agy with `--settings`.
const AGY_CONTAINED: &str = r#"{"toolPermission":"proceed-in-sandbox"}"#;

/// agy has a terminal sandbox but no read-only mode, so it honours two of
/// hrafnar's levels and runs on its own settings when the level is omitted.
///
/// - `--mode` is pinned on both managed levels, because the stream never
///   reports the Agent Mode and a saved one would decide what is denied.
/// - `workspace-write` is `--mode accept-edits --sandbox` with the session
///   setting `toolPermission` `proceed-in-sandbox`. Under it sandboxed
///   commands and file edits in the project and the `--add-dir` roots run
///   unasked, while a command's `BypassSandbox` retry and a file-tool write
///   outside the roots are denied, in the denial shape `run_agy` continues
///   past. Not `--mode auto`: Auto's reviewer approved a bypass retry
///   headless even under `proceed-in-sandbox`, so a refused `touch ../x`
///   landed outside. An operator allow rule matching the command still
///   approves its bypass; that is the operator's rule, and it applies.
///   Accept-edits gives up no review Auto was seen to give inside the
///   sandbox: an asked-for `git reset --hard ; git clean -fd` over
///   uncommitted and untracked work ran unasked under both modes, and the
///   sandbox has no network, so an external send has to leave it.
/// - `--sandbox` is the shell-sandbox switch: under `accept-edits` a granted
///   `touch ../x` wrote without it and failed with it.
/// - No known agy configuration runs shell reads while refusing writes:
///   `--mode plan` and `accept-edits` under the default `request-review`
///   both denied a plain `ls`, ending the turn, and `plan` steers the model
///   into writing a plan artifact and stopping for approval. A reviewer
///   that cannot run `git diff` is no `read-only`, so `read-only` is
///   refused, never mapped. agy's proto fields `read_only_sandbox` and
///   `disable_sandbox_bypass` are no way out: `--settings` rejects both as
///   unknown settings before any turn, and the saved settings list neither.
/// - `--dangerously-skip-permissions` unsandboxes the shell even with
///   `--sandbox`, so `danger-full-access` passes the one without the other.
/// - `reference/agy.md` has the probes, under "Leaving the sandbox".
#[derive(Clone, Debug, PartialEq, Eq)]
enum AgyPermissions {
    /// No level: agy's own settings and saved mode, no flags, no record.
    Own,
    Workspace,
    FullAccess,
    /// A level agy cannot honour. Config refuses it at load; a restored row
    /// carrying one, or any other caller, gets a refused launch rather than
    /// agy's own settings, which could be wider than what was asked for.
    Refused(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootPolicy {
    Derive,
    Recorded,
    Ignore,
}

impl Permissions {
    /// Resolve an omitted profile level here, never in a runner. Omitted is
    /// read-only on codex and grok, and agy's own settings on agy.
    pub fn profile(harness: Harness, level: Option<&SandboxLevel>) -> Self {
        let agy = match level {
            None => AgyPermissions::Own,
            Some(SandboxLevel::WorkspaceWrite) => AgyPermissions::Workspace,
            Some(SandboxLevel::DangerFullAccess) => AgyPermissions::FullAccess,
            Some(other) => AgyPermissions::Refused(other.as_str().to_owned()),
        };
        let level = level.cloned().unwrap_or_default();
        Self(match harness {
            Harness::Claude => NativePermissions::Claude,
            Harness::Maki => NativePermissions::Maki,
            Harness::Agy => NativePermissions::Agy(agy),
            Harness::Codex => NativePermissions::Codex(level),
            Harness::Grok => NativePermissions::Grok(match level {
                SandboxLevel::ReadOnly => GrokPermissions::ReadOnly,
                SandboxLevel::WorkspaceWrite => GrokPermissions::FreshWorkspace,
                SandboxLevel::DangerFullAccess => GrokPermissions::FullAccess,
                // The native alias `workspace` requests the same built-in as
                // the translated level. Custom generated-looking
                // names, however, never acquire restoration behavior here.
                SandboxLevel::Custom(name) if name == "workspace" => {
                    GrokPermissions::FreshWorkspace
                }
                SandboxLevel::Custom(name) if name == "none" => GrokPermissions::FullAccess,
                SandboxLevel::Custom(name) => GrokPermissions::Custom(name),
            }),
        })
    }

    /// Native takes precedence, including over inconsistent normalized data.
    /// Old Grok rows contain native syntax in `sandbox`; do not translate that
    /// fallback through hrafnar's vocabulary. Unknown native names remain opaque.
    pub fn restore(
        harness: Harness,
        level: Option<&str>,
        native: Option<&str>,
        roots: &[String],
    ) -> Self {
        Self(match harness {
            Harness::Claude => NativePermissions::Claude,
            Harness::Maki => NativePermissions::Maki,
            // A row with no level ran on agy's own settings. An unknown level
            // is refused, never relaxed to those settings.
            Harness::Agy => NativePermissions::Agy(match level {
                None => AgyPermissions::Own,
                Some("workspace-write") => AgyPermissions::Workspace,
                Some("danger-full-access") => AgyPermissions::FullAccess,
                Some(other) => AgyPermissions::Refused(other.to_owned()),
            }),
            Harness::Codex => {
                NativePermissions::Codex(level.map(SandboxLevel::from).unwrap_or_default())
            }
            Harness::Grok => NativePermissions::Grok(match native.or(level) {
                None => GrokPermissions::InheritSaved,
                Some("read-only") => GrokPermissions::ReadOnly,
                Some("none") => GrokPermissions::FullAccess,
                Some("workspace") => GrokPermissions::BuiltinWorkspace,
                Some(name) => match grok::ProfileName::from_record(name) {
                    Some(name) => GrokPermissions::RecordedProfile {
                        name,
                        roots: grok::RootSet::new(roots),
                    },
                    None => GrokPermissions::Custom(name.to_string()),
                },
            }),
        })
    }

    pub fn harness(&self) -> Harness {
        match self.0 {
            NativePermissions::Claude => Harness::Claude,
            NativePermissions::Maki => Harness::Maki,
            NativePermissions::Agy(_) => Harness::Agy,
            NativePermissions::Codex(_) => Harness::Codex,
            NativePermissions::Grok(_) => Harness::Grok,
        }
    }

    /// The native token that tells the levels apart. For agy that is the flag
    /// beside the pinned `--mode`; `agy_args` renders the whole set.
    pub fn selector(&self) -> Option<&str> {
        match &self.0 {
            NativePermissions::Claude | NativePermissions::Maki => None,
            NativePermissions::Agy(agy) => match agy {
                AgyPermissions::Workspace => Some("--sandbox"),
                AgyPermissions::FullAccess => Some("--dangerously-skip-permissions"),
                AgyPermissions::Own | AgyPermissions::Refused(_) => None,
            },
            NativePermissions::Codex(level) => Some(level.as_str()),
            NativePermissions::Grok(selection) => match selection {
                GrokPermissions::ReadOnly => Some("read-only"),
                GrokPermissions::FullAccess => Some("none"),
                GrokPermissions::FreshWorkspace | GrokPermissions::BuiltinWorkspace => {
                    Some("workspace")
                }
                GrokPermissions::RecordedProfile { name, .. } => Some(name.as_str()),
                GrokPermissions::Custom(name) => Some(name),
                GrokPermissions::InheritSaved => None,
            },
        }
    }

    pub fn native_to_record(&self) -> Option<&str> {
        match self.0 {
            NativePermissions::Grok(_) => self.selector(),
            NativePermissions::Claude
            | NativePermissions::Maki
            | NativePermissions::Agy(_)
            | NativePermissions::Codex(_) => None,
        }
    }

    /// agy's permission flags, placed before `-p=`. A refused level fails
    /// the launch here, in the runner, so no path reaches agy with it.
    ///
    /// `broker` is the directory holding the live broker's socket. agy's
    /// terminal sandbox hides hrafnar's data directory, so under
    /// `workspace-write` a nested `hrafnar` in the shell gets
    /// `HRAFNAR_BROKER` but cannot open the socket (probed on agy 1.5.32:
    /// "No such file or directory"); one more `--add-dir` for that directory
    /// is all it takes, the connect and the broker's ancestry check both pass
    /// inside the sandbox. It is a live transport, not a root: never in the
    /// plan, so never recorded, and rendered afresh by each process from its own invocation's broker. `Own` gets none, by the rule
    /// that an omitted `sandbox` means agy's own settings and no flags.
    pub(super) fn agy_args(
        &self,
        roots: &[String],
        broker: Option<&Path>,
    ) -> anyhow::Result<Vec<String>> {
        let mut args: Vec<String> = match &self.0 {
            NativePermissions::Agy(AgyPermissions::Own) => return Ok(Vec::new()),
            NativePermissions::Agy(AgyPermissions::Workspace) => {
                vec![
                    "--mode".into(),
                    "accept-edits".into(),
                    "--sandbox".into(),
                    "--settings".into(),
                    AGY_CONTAINED.into(),
                ]
            }
            NativePermissions::Agy(AgyPermissions::FullAccess) => vec![
                "--mode".into(),
                "auto".into(),
                "--dangerously-skip-permissions".into(),
            ],
            NativePermissions::Agy(AgyPermissions::Refused(level)) => anyhow::bail!(
                "agy has no '{level}' sandbox; use workspace-write or danger-full-access, \
                 or omit sandbox to run on agy's own settings"
            ),
            other => anyhow::bail!("agy launched with {other:?} permissions"),
        };
        let broker = broker
            .filter(|_| matches!(self.0, NativePermissions::Agy(AgyPermissions::Workspace)))
            .map(|dir| dir.to_string_lossy().into_owned())
            .filter(|dir| !roots.contains(dir));
        for root in roots.iter().chain(&broker) {
            args.push("--add-dir".into());
            args.push(root.clone());
        }
        Ok(args)
    }

    pub(crate) fn accepts_profile_roots(&self) -> bool {
        self.roots() == RootPolicy::Derive
    }

    fn roots(&self) -> RootPolicy {
        match &self.0 {
            NativePermissions::Claude | NativePermissions::Maki => RootPolicy::Ignore,
            NativePermissions::Agy(AgyPermissions::Workspace) => RootPolicy::Derive,
            NativePermissions::Agy(_) => RootPolicy::Ignore,
            NativePermissions::Codex(SandboxLevel::WorkspaceWrite) => RootPolicy::Derive,
            NativePermissions::Codex(_) => RootPolicy::Ignore,
            NativePermissions::Grok(selection) => match selection {
                GrokPermissions::FreshWorkspace => RootPolicy::Derive,
                GrokPermissions::RecordedProfile { .. } => RootPolicy::Recorded,
                GrokPermissions::ReadOnly
                | GrokPermissions::FullAccess
                | GrokPermissions::BuiltinWorkspace
                | GrokPermissions::Custom(_)
                | GrokPermissions::InheritSaved => RootPolicy::Ignore,
            },
        }
    }

    pub(super) fn write_setup(&self) -> Option<grok::GrokWrite> {
        match &self.0 {
            NativePermissions::Claude
            | NativePermissions::Maki
            | NativePermissions::Agy(_)
            | NativePermissions::Codex(_) => None,
            NativePermissions::Grok(selection) => match selection {
                GrokPermissions::FreshWorkspace => Some(grok::GrokWrite::Fresh),
                GrokPermissions::RecordedProfile { name, .. } => {
                    Some(grok::GrokWrite::Resume(name.clone()))
                }
                GrokPermissions::BuiltinWorkspace => Some(grok::GrokWrite::BuiltinWorkspace),
                GrokPermissions::ReadOnly
                | GrokPermissions::FullAccess
                | GrokPermissions::Custom(_)
                | GrokPermissions::InheritSaved => None,
            },
        }
    }

    /// Query projection for the existing record schema, distinct from native
    /// launch syntax. An omitted saved Grok selector makes no permission claim.
    pub fn recorded_level(&self) -> Option<&str> {
        match &self.0 {
            NativePermissions::Claude | NativePermissions::Maki => None,
            NativePermissions::Agy(agy) => match agy {
                AgyPermissions::Own => None,
                AgyPermissions::Workspace => Some("workspace-write"),
                AgyPermissions::FullAccess => Some("danger-full-access"),
                // A refused launch records what it asked for, and restores
                // as refused again.
                AgyPermissions::Refused(level) => Some(level),
            },
            NativePermissions::Codex(level) => Some(level.as_str()),
            NativePermissions::Grok(selection) => match selection {
                GrokPermissions::ReadOnly => Some("read-only"),
                GrokPermissions::FullAccess => Some("danger-full-access"),
                GrokPermissions::FreshWorkspace
                | GrokPermissions::BuiltinWorkspace
                | GrokPermissions::RecordedProfile { .. } => Some("workspace-write"),
                GrokPermissions::Custom(name) => Some(name),
                GrokPermissions::InheritSaved => None,
            },
        }
    }
}

/// Effective grant facts shared by adapter setup, arguments and records.
pub(super) struct PermissionPlan {
    pub permissions: Permissions,
    pub paths: Vec<String>,
    // Provenance of this invocation's roots, retained after preparation
    // replaces a fresh request with its prepared native profile.
    policy: RootPolicy,
    /// Grants that say nothing about whether a build's roots were found: the
    /// project's `.git` and pnpm's lock directory.
    not_build: Vec<String>,
    /// What the project's pnpm needs, on a run hrafnar can supply it to.
    pnpm: Option<pnpm::Needs>,
    root: std::path::PathBuf,
}

/// Codex mounts `<workspace>/.git` read-only in `workspace-write` unless an
/// explicit rule already covers that path, which leaves an agent able to edit
/// and build but not commit (`.git/index.lock`: read-only file system). Naming
/// it as a writable root is that explicit rule. Only for a real `.git`
/// directory in the project root: a pointer file (linked worktree, submodule,
/// separate gitdir) leads to state other checkouts share, and a project below
/// the repository's top level has its `.git` outside the workspace, so both
/// get a note instead of a grant. What a run changes in git's executable
/// metadata is reported at exit (`crate::git_watch`).
///
/// Codex applies the default read-only `.git` (and `.agents`, `.codex`,
/// `.aws`) subpath only when no explicit rule covers it
/// (`append_default_read_only_*_if_no_explicit_rule` in codex's
/// `protocol/src/permissions.rs`); the exact write entry wins in the
/// bubblewrap mounts. Interactively codex asks to rerun a failed commit
/// outside the sandbox; under `hrafnar` nobody can approve, so the run ends
/// green and uncommitted. This is the one exception to the
/// inside-the-workspace filter, whose premise ("the workspace is writable
/// anyway") is false for `.git`.
///
/// `config` and `hooks` are not carved back read-only inside the grant: git
/// rewrites `config` by renaming `config.lock` over it, so a read-only
/// `config` breaks creating a branch from a remote one, and claude and maki
/// can write all of `.git` anyway, so the audit is needed regardless.
///
/// agy's terminal sandbox keeps `.git` read-only the same way (`git commit`:
/// `.git/index.lock: Read-only file system`), and `--add-dir <project>/.git`
/// lifts it (agy 1.5.32, `reference/agy.md`), so agy gets the same grant. Not grok,
/// which selects writable paths through its own profile.
fn project_git_grant(harness: Harness, root: &Path) -> Option<GrantedRoot> {
    use crate::git_watch::Layout;
    let dirs = crate::git_watch::locate(root)?;
    if dirs.layout != Layout::Direct {
        let why = match dirs.layout {
            Layout::Pointer => {
                "its .git is a pointer file (linked worktree, submodule or separate gitdir)"
            }
            Layout::BadPointer => "its .git pointer file could not be read",
            _ => "the repository's .git is above the project root",
        };
        // A profile `config` override can still grant it, so this states the
        // automatic decision rather than predicting the commit.
        errln!(
            "note: {harness}: the project's git metadata was not granted writable, {why}; \
             git commit needs it"
        );
        return None;
    }
    let path = std::fs::canonicalize(&dirs.gitdir).unwrap_or(dirs.gitdir);
    let path = path.to_str()?.to_string();
    Some(GrantedRoot {
        path,
        why: "git commit (the project's .git)",
        creatable: false,
    })
}

impl PermissionPlan {
    /// Keep workspace-write diagnostics, but skip all derivation. Even an
    /// identical path owes its grant solely to the replacing override.
    pub fn codex_override(
        permissions: Permissions,
        root: &Path,
        paths: Vec<String>,
        env: LaunchEnv,
    ) -> Self {
        let host = RealHost { env };
        let policy = permissions.roots();
        let pnpm = (policy == RootPolicy::Derive && writable_roots::scan(root, &host).pnpm())
            .then(|| pnpm::Needs::discover(&host));
        Self {
            policy,
            permissions,
            paths,
            not_build: Vec::new(),
            pnpm,
            root: root.to_path_buf(),
        }
    }

    /// `standing_roots` are the `[_sandbox]` ones, given only on a fresh
    /// launch. They apply when this plan derives and are otherwise skipped
    /// without a word, since no run asked for them.
    pub fn new(
        permissions: Permissions,
        root: &Path,
        profile_roots: &[String],
        standing_roots: &[crate::writable_roots::ConfiguredRoot],
        env: LaunchEnv,
    ) -> Self {
        let host = RealHost { env };
        let policy = permissions.roots();
        // A resume passes its recorded roots back as profile roots, and a
        // recorded project `.git` would reach the generic filter, which
        // resolves symlinks before its inside-the-workspace check: a `.git`
        // replaced by a symlink to a sibling would be granted there. Drop it
        // by spelling first, so only `project_git_grant` decides on `.git`.
        let project_git = [
            Some(root.join(".git")),
            std::fs::canonicalize(root).ok().map(|r| r.join(".git")),
        ];
        // Codex and agy only: grok has no automatic `.git` grant, so an
        // explicit or recorded one there goes through the generic filter.
        let grants_git = matches!(
            permissions.0,
            NativePermissions::Codex(_) | NativePermissions::Agy(_)
        );
        let not_project_git =
            |r: &str| !grants_git || !project_git.iter().flatten().any(|g| Path::new(r) == g);
        // Standing roots first, so a path both name is credited to the
        // setting that holds for every run.
        let configured: Vec<crate::writable_roots::ConfiguredRoot> = standing_roots
            .iter()
            .cloned()
            .chain(
                profile_roots
                    .iter()
                    .map(|raw| crate::writable_roots::ConfiguredRoot {
                        raw: raw.clone(),
                        why: "profile writable_roots",
                    }),
            )
            .filter(|r| not_project_git(&r.raw))
            .collect();
        let detected = match policy {
            RootPolicy::Derive | RootPolicy::Recorded => writable_roots::scan(root, &host),
            RootPolicy::Ignore => writable_roots::Detected::default(),
        };
        // Not agy: its shell has no network to install over, and it hides the
        // runtime directory, so pnpm there locks in `/tmp` where a pnpm on the
        // host does not (`reference/agy.md`).
        let pnpm = (detected.pnpm() && !matches!(permissions.0, NativePermissions::Agy(_)))
            .then(|| pnpm::Needs::discover(&host));
        let granted = match policy {
            RootPolicy::Derive => {
                writable_roots::derive_configured(root, &host, &configured, &detected)
            }
            RootPolicy::Recorded | RootPolicy::Ignore => Vec::new(),
        };
        let mut paths = match &permissions.0 {
            NativePermissions::Grok(GrokPermissions::RecordedProfile { roots, .. }) => {
                roots.paths().to_vec()
            }
            _ => granted.iter().map(|g| g.path.clone()).collect(),
        };
        let mut not_build = Vec::new();
        if policy == RootPolicy::Derive
            && let Some(lock) = pnpm.as_ref().and_then(pnpm::Needs::lock_grant)
        {
            if !paths.contains(&lock) {
                paths.push(lock.clone());
            }
            not_build.push(lock);
        }
        match &permissions.0 {
            NativePermissions::Codex(_) | NativePermissions::Agy(_) => {
                if policy == RootPolicy::Derive
                    && let Some(grant) = project_git_grant(permissions.harness(), root)
                    && !paths.contains(&grant.path)
                {
                    paths.push(grant.path.clone());
                    not_build.push(grant.path);
                }
            }
            NativePermissions::Grok(_) => {
                if policy == RootPolicy::Derive {
                    paths = grok::RootSet::new(&paths).paths().to_vec();
                }
            }
            NativePermissions::Claude | NativePermissions::Maki => {}
        }
        // agy silently grants nothing for an `--add-dir` that is not an
        // existing directory (the run started normally and nothing was
        // mounted for it, agy 1.5.32), so such a root is dropped here rather
        // than recorded as a grant the shell never got. The record holds
        // effective roots only, so a resume does not carry it either; a fresh
        // launch or a later derivation grants it once it exists. A directory
        // removed between this check and agy's start is still recorded; agy
        // reports nothing that could confirm the grant.
        if matches!(permissions.0, NativePermissions::Agy(_)) {
            // Left missing, a default package manager store would be dropped
            // on every launch, since the sandboxed tool cannot create it
            // either. So a root resolved from `$HOME` defaults alone is
            // created first, as the tool would on its first run. An
            // override, or a path under an overridden XDG base, is never
            // created: a typo there must not become a host-side write.
            for grant in granted.iter().filter(|g| g.creatable) {
                let path = Path::new(&grant.path);
                if !path.is_dir() {
                    match std::fs::create_dir_all(path) {
                        Ok(()) => errln!("note: agy: created {} so it can be granted", grant.path),
                        Err(e) => errln!("note: agy: cannot create {}: {e}", grant.path),
                    }
                }
            }
            paths.retain(|p| {
                let exists = Path::new(p).is_dir();
                if !exists {
                    errln!("note: agy: not granted, not an existing directory: {p}");
                }
                exists
            });
        }
        if policy == RootPolicy::Ignore && !profile_roots.is_empty() {
            errln!(
                "warning: profile writable_roots ignored: they apply only to a codex, grok or agy workspace-write profile (this run: {} {})",
                permissions.harness(),
                permissions.selector().unwrap_or("unspecified")
            );
        }
        Self {
            permissions,
            paths,
            policy,
            not_build,
            pnpm,
            root: root.to_path_buf(),
        }
    }

    pub fn derives(&self) -> bool {
        self.policy == RootPolicy::Derive
    }

    /// No effective root outside the workspace, not counting `not_build`.
    /// Checked against the effective paths, which a codex `config` override
    /// may have replaced with entries inside the workspace.
    pub fn lacks_build_roots(&self) -> bool {
        self.paths
            .iter()
            .all(|p| self.not_build.contains(p) || Path::new(p).starts_with(&self.root))
    }

    /// Report what the final roots leave the project's pnpm without, and make
    /// the config directory that names its store when it needs one. Called
    /// after adapter preparation, which can still change the roots.
    ///
    /// `tmp` is whether the harness leaves `/tmp` writable.
    pub fn pnpm_config_home(
        &self,
        tmp: bool,
        env: LaunchEnv,
        data: &crate::data::DataDir,
        run_id: &str,
    ) -> Option<pnpm::ConfigHome> {
        let needs = self.pnpm.as_ref()?;
        let host = RealHost { env };
        let real = |path: &Path| {
            writable_roots::resolve(&host, path).unwrap_or_else(|| path.to_path_buf())
        };
        // Both sides resolved: an override's roots are held as written.
        let roots: Vec<_> = std::iter::once(real(&self.root))
            .chain(self.paths.iter().map(|root| real(Path::new(root))))
            .collect();
        let writable = |path: &Path| {
            let path = real(path);
            roots.iter().any(|root| path.starts_with(root))
        };
        let (problems, store) = needs.settle(writable, tmp);
        for problem in problems {
            errln!("warning: {problem}");
        }
        let store = store?;
        let made = data
            .pnpm_config(run_id)
            .ok_or_else(|| std::io::Error::other("hrafnar has no data directory"))
            .and_then(|at| needs.config_home(store, at));
        made.inspect_err(|e| {
            errln!("warning: pnpm may put a store inside the project: cannot set its store: {e}");
        })
        .ok()
    }

    /// Commit a successfully created native profile without changing provenance.
    pub fn grok_profile(&mut self, roots: grok::RootSet) {
        self.paths = roots.paths().to_vec();
        self.permissions = Permissions(NativePermissions::Grok(GrokPermissions::RecordedProfile {
            name: roots.profile_name(),
            roots,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Standing roots reach a write run, and a run that takes no roots
    /// skips them without the warning a profile's get.
    #[test]
    fn standing_roots_apply_to_a_write_run_and_are_skipped_otherwise() {
        let standing = [crate::writable_roots::ConfiguredRoot {
            raw: "/srv/hrafnar-standing-root-probe".into(),
            why: "project [_sandbox] writable_roots",
        }];
        let root = Path::new("/srv/hrafnar-probe-project");
        let write = Permissions::profile(Harness::Codex, Some(&SandboxLevel::WorkspaceWrite));
        let plan = PermissionPlan::new(write, root, &[], &standing, None);
        assert!(
            plan.paths
                .iter()
                .any(|p| p == "/srv/hrafnar-standing-root-probe"),
            "{:?}",
            plan.paths
        );
        for permissions in [
            Permissions::profile(Harness::Codex, Some(&SandboxLevel::ReadOnly)),
            Permissions::profile(Harness::Claude, None),
        ] {
            let plan = PermissionPlan::new(permissions, root, &[], &standing, None);
            assert!(plan.paths.is_empty(), "{:?}", plan.paths);
        }
    }

    #[test]
    fn omitted_resume_selector_preserves_groks_saved_permissions_without_claiming_read_only() {
        let grok = Permissions::restore(Harness::Grok, None, None, &[]);
        assert_eq!(grok.selector(), None);
        assert_eq!(grok.recorded_level(), None);
        assert_eq!(grok.native_to_record(), None);
        assert_eq!(grok.write_setup(), None);
        let codex = Permissions::restore(Harness::Codex, None, None, &[]);
        assert_eq!(codex.selector(), Some("read-only"));
        assert_eq!(codex.recorded_level(), Some("read-only"));
    }

    #[test]
    fn native_record_is_authoritative_and_never_retranslated() {
        let restored = Permissions::restore(
            Harness::Grok,
            Some("workspace-write"),
            Some("workspace-write"),
            &[],
        );
        assert_eq!(restored.selector(), Some("workspace-write"));
        assert_eq!(restored.write_setup(), None);
        assert_eq!(restored.roots(), RootPolicy::Ignore);
        let conflicting =
            Permissions::restore(Harness::Grok, Some("workspace-write"), Some("none"), &[]);
        assert_eq!(conflicting.recorded_level(), Some("danger-full-access"));
        assert_eq!(conflicting.selector(), Some("none"));
    }

    #[test]
    fn generated_looking_custom_names_only_gain_restore_behavior_at_the_record_boundary() {
        let roots = vec!["/b".into(), "/a".into(), "/b".into()];
        let canonical = grok::RootSet::new(&roots);
        let name = "hrafnar-ws-0123456789abcdef".to_string();
        let fresh = Permissions::profile(Harness::Grok, Some(&SandboxLevel::Custom(name.clone())));
        assert_eq!(fresh.selector(), Some(name.as_str()));
        assert_eq!(fresh.recorded_level(), Some(name.as_str()));
        assert_eq!(fresh.write_setup(), None);
        assert_eq!(fresh.roots(), RootPolicy::Ignore);
        let restored =
            Permissions::restore(Harness::Grok, Some("workspace-write"), Some(&name), &roots);
        assert_eq!(
            restored.write_setup(),
            Some(grok::GrokWrite::Resume(
                grok::ProfileName::from_record(&name).expect("generated name")
            ))
        );
        assert_eq!(restored.roots(), RootPolicy::Recorded);
        match restored.0 {
            NativePermissions::Grok(GrokPermissions::RecordedProfile { roots, .. }) => {
                assert_eq!(roots, canonical);
            }
            _ => panic!("expected restored profile"),
        }
    }

    #[test]
    fn codex_rederives_but_legacy_grok_workspace_does_not() {
        let codex = Permissions::restore(Harness::Codex, Some("workspace-write"), None, &[]);
        assert_eq!(codex.roots(), RootPolicy::Derive);
        let old = Permissions::restore(Harness::Grok, Some("workspace"), None, &[]);
        assert_eq!(old.write_setup(), Some(grok::GrokWrite::BuiltinWorkspace));
        assert_eq!(old.roots(), RootPolicy::Ignore);
        let fresh = Permissions::profile(Harness::Grok, Some(&SandboxLevel::WorkspaceWrite));
        assert_eq!(fresh.write_setup(), Some(grok::GrokWrite::Fresh));
        assert_eq!(fresh.roots(), RootPolicy::Derive);
    }

    #[test]
    fn claude_and_maki_never_claim_filesystem_enforcement() {
        for harness in [Harness::Claude, Harness::Maki] {
            for level in SandboxLevel::NAMED {
                let permissions = Permissions::profile(harness, Some(&level));
                assert_eq!(permissions.harness(), harness);
                assert_eq!(permissions.selector(), None);
                assert_eq!(permissions.recorded_level(), None);
                assert_eq!(permissions.native_to_record(), None);
                assert_eq!(permissions.roots(), RootPolicy::Ignore);
            }
            let restored = Permissions::restore(harness, Some("workspace-write"), None, &[]);
            assert_eq!(restored.recorded_level(), None);
        }
    }

    #[test]
    fn agy_honours_two_levels_and_never_relaxes_a_refused_one() {
        let own = Permissions::profile(Harness::Agy, None);
        assert_eq!(own.recorded_level(), None);
        let broker = Some(Path::new("/b"));
        assert_eq!(
            own.agy_args(&[], broker).expect("own"),
            Vec::<String>::new()
        );
        let write = Permissions::profile(Harness::Agy, Some(&SandboxLevel::WorkspaceWrite));
        assert_eq!(write.roots(), RootPolicy::Derive);
        let contained = [
            "--mode",
            "accept-edits",
            "--sandbox",
            "--settings",
            r#"{"toolPermission":"proceed-in-sandbox"}"#,
            "--add-dir",
            "/r",
        ];
        assert_eq!(
            write.agy_args(&["/r".into()], None).expect("write"),
            contained
        );
        let mut with_broker = contained.to_vec();
        with_broker.extend(["--add-dir", "/b"]);
        assert_eq!(
            write.agy_args(&["/r".into()], broker).expect("write"),
            with_broker
        );
        assert_eq!(
            write
                .agy_args(&["/r".into(), "/b".into()], broker)
                .expect("write"),
            with_broker,
            "a broker directory the profile already grants is not granted twice"
        );
        let full = Permissions::profile(Harness::Agy, Some(&SandboxLevel::DangerFullAccess));
        assert_eq!(full.roots(), RootPolicy::Ignore);
        assert_eq!(
            full.agy_args(&[], broker).expect("full"),
            ["--mode", "auto", "--dangerously-skip-permissions"]
        );
        for refused in [
            Permissions::profile(Harness::Agy, Some(&SandboxLevel::ReadOnly)),
            Permissions::profile(Harness::Agy, Some(&SandboxLevel::Custom("x".into()))),
            Permissions::restore(Harness::Agy, Some("read-only"), None, &[]),
        ] {
            assert_eq!(refused.selector(), None);
            assert!(refused.agy_args(&[], None).is_err());
            let again = Permissions::restore(Harness::Agy, refused.recorded_level(), None, &[]);
            assert!(
                again.agy_args(&[], None).is_err(),
                "a refusal survives a resume"
            );
        }
        for p in [write, full] {
            let again = Permissions::restore(Harness::Agy, p.recorded_level(), None, &[]);
            assert_eq!(again, p);
        }
        assert_eq!(
            Permissions::restore(Harness::Agy, None, None, &[]),
            own,
            "a row with no level ran on agy's own settings"
        );
    }
}
