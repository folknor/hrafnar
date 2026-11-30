//! What a run may have the broker launch on its behalf.
//!
//! Every run that can call the broker carries a `Delegation`: its effective
//! policy, taken from the permission plan it actually launched with, never
//! from config. A brokered child is admitted only as a subset of its caller's
//! delegation, checked against the child's own effective plan inside
//! `harness::invoke`, after preparation and before anything launches. Config
//! is not the boundary: a sandboxed session can edit the project's
//! `.hrafnar.toml`, so whatever it resolves to, the child can have no more
//! than the caller.
//!
//! The policy is deliberately narrow:
//!
//! - Only a delegation that is fully representable is issued. A codex run
//!   qualifies when its sandbox is `read-only` or `workspace-write` and its
//!   raw `config` keys are all on `CONFIG_ALLOWED`; claude and maki run with
//!   no sandbox from hrafnar, so their ceiling is unsandboxed. Grok and every
//!   other codex level get none: their policy has no ceiling here.
//! - Children are codex, at a level no higher than the caller's, in the
//!   caller's project, with no profile env (it reaches the codex process
//!   itself, host-side) and only allowlisted raw config.
//! - A codex caller's child keeps only those writable roots that are entries
//!   of the caller's list, are outside the workspace, and lie inside no other
//!   writable root of the caller. Every component of what remains is then
//!   outside the caller's write view, so the caller cannot change what a root
//!   names between this check and codex resolving it.
//!
//! Two views are kept apart. The caller's write view bounds the child's
//! sandbox. The host view, the union of the write views of every run above
//! the child, bounds what is trusted host-side (`broker::host`): a grandchild
//! must not trust a directory its grandparent can write just because its
//! parent dropped the grant.

use std::path::{Path, PathBuf};

use crate::config::SandboxLevel;
use crate::harness::{Harness, Permissions};

/// Raw codex `config` keys that select a model or how it reports, and
/// nothing about what the run may touch or where it connects. Anything else
/// may move the sandbox, the network, approvals or the provider endpoint.
const CONFIG_ALLOWED: &[&str] = &[
    "model",
    "model_reasoning_effort",
    "model_reasoning_summary",
    "model_verbosity",
];

/// Codex sandbox levels a delegation can express, in increasing authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    ReadOnly,
    WorkspaceWrite,
}

impl Level {
    fn of(permissions: &Permissions) -> Option<Self> {
        if permissions.harness() != Harness::Codex {
            return None;
        }
        match permissions.recorded_level()? {
            "read-only" => Some(Self::ReadOnly),
            "workspace-write" => Some(Self::WorkspaceWrite),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => SandboxLevel::ReadOnly.as_str(),
            Self::WorkspaceWrite => SandboxLevel::WorkspaceWrite.as_str(),
        }
    }
}

/// What a caller's sandbox allows, and so what its children may get.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ceiling {
    /// claude or maki: hrafnar enforces no sandbox on it, so its children
    /// are bounded only by the child rules.
    Unsandboxed,
    /// codex at a representable level, with the effective roots it got.
    Codex { level: Level, roots: Vec<String> },
}

/// A run's authority as a broker caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delegation {
    pub ceiling: Ceiling,
    pub workspace: PathBuf,
    /// The `TMPDIR` the run's harness got: codex's implicit temp root, and
    /// the one a child gets, so their implicit roots are the same.
    pub tmpdir: Option<PathBuf>,
    /// Everything a run at or above this one can write.
    pub host_view: Vec<PathBuf>,
}

/// The facts of one launch the policy reads.
pub struct LaunchFacts<'a> {
    pub permissions: &'a Permissions,
    pub roots: &'a [String],
    pub workspace: &'a Path,
    pub config: &'a [String],
    pub env_keys: &'a [String],
    pub tmpdir: Option<&'a Path>,
}

fn config_key(entry: &str) -> &str {
    entry.split_once('=').map_or(entry, |(k, _)| k).trim()
}

fn config_allowed(config: &[String]) -> Result<(), String> {
    match config
        .iter()
        .map(|e| config_key(e))
        .find(|k| !CONFIG_ALLOWED.contains(k))
    {
        Some(key) => Err(format!(
            "its raw config sets `{key}`, which may change what a run can do; \
             only {} are delegable",
            CONFIG_ALLOWED.join(", ")
        )),
        None => Ok(()),
    }
}

/// A codex run's write view: its roots, its workspace, and the implicit
/// temp roots.
fn codex_view(roots: &[String], workspace: &Path, tmpdir: Option<&Path>) -> Vec<PathBuf> {
    let mut view: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
    view.push(workspace.to_path_buf());
    view.push(PathBuf::from("/tmp"));
    if let Some(tmp) = tmpdir {
        view.push(tmp.to_path_buf());
    }
    view
}

impl Delegation {
    /// The delegation a run carries, or why it gets none. `above` is the
    /// host view of the run that brokered this one, empty for a run the
    /// operator launched.
    pub fn for_run(facts: &LaunchFacts, above: &[PathBuf]) -> Result<Self, String> {
        let workspace = facts.workspace.to_path_buf();
        let tmpdir = facts.tmpdir.map(Path::to_path_buf);
        let mut host_view = above.to_vec();
        let ceiling = match facts.permissions.harness() {
            Harness::Claude | Harness::Maki => Ceiling::Unsandboxed,
            Harness::Grok => return Err("grok runs cannot launch nested runs".into()),
            Harness::Codex => {
                let Some(level) = Level::of(facts.permissions) else {
                    return Err(format!(
                        "a codex run at sandbox `{}` cannot launch nested runs",
                        facts.permissions.recorded_level().unwrap_or("unknown")
                    ));
                };
                config_allowed(facts.config)?;
                for path in codex_view(facts.roots, &workspace, facts.tmpdir) {
                    if !host_view.contains(&path) {
                        host_view.push(path);
                    }
                }
                Ceiling::Codex {
                    level,
                    roots: facts.roots.to_vec(),
                }
            }
        };
        Ok(Self {
            ceiling,
            workspace,
            tmpdir,
            host_view,
        })
    }

    /// The roots a child may keep: entries of the caller's list, outside the
    /// workspace, and inside no other root of the caller. The rest are
    /// dropped, never refused: a workspace-write child always derives the
    /// project's `.git`, which this drops.
    pub fn clamp_roots(&self, child: &[String]) -> (Vec<String>, Vec<String>) {
        let Ceiling::Codex { roots, .. } = &self.ceiling else {
            return (child.to_vec(), Vec::new());
        };
        let nested = |p: &Path| {
            roots
                .iter()
                .map(Path::new)
                .any(|other| other != p && p.starts_with(other))
        };
        child.iter().cloned().partition(|path| {
            let p = Path::new(path.as_str());
            roots.contains(path) && !p.starts_with(&self.workspace) && !nested(p)
        })
    }

    /// Admit a child whose roots were already clamped, or say why not.
    pub fn admit(&self, child: &LaunchFacts) -> Result<(), String> {
        if child.permissions.harness() != Harness::Codex {
            return Err(format!(
                "a nested run must be codex, whose sandbox hrafnar enforces (asked for {})",
                child.permissions.harness()
            ));
        }
        let Some(level) = Level::of(child.permissions) else {
            return Err(format!(
                "a nested codex run must be read-only or workspace-write (asked for {})",
                child.permissions.recorded_level().unwrap_or("unknown")
            ));
        };
        if child.workspace != self.workspace {
            return Err("a nested run must be in its caller's project".into());
        }
        config_allowed(child.config)?;
        if !child.env_keys.is_empty() {
            return Err(format!(
                "a nested run's profile may not set env ({}): it reaches the codex \
                 process itself, outside its sandbox",
                child.env_keys.join(", ")
            ));
        }
        // The project's own components must be immutable to every run
        // above, or one could change what the child's workspace names.
        if let Some(root) = self
            .host_view
            .iter()
            .find(|v| **v != self.workspace && self.workspace.starts_with(v))
        {
            return Err(format!(
                "the project lies inside {}, which a run above it can write",
                root.display()
            ));
        }
        let Ceiling::Codex {
            level: ceiling,
            roots,
        } = &self.ceiling
        else {
            return Ok(());
        };
        if level > *ceiling {
            return Err(format!(
                "a nested run may not exceed its caller's sandbox ({} above {})",
                level.as_str(),
                ceiling.as_str()
            ));
        }
        if let Some(extra) = child.roots.iter().find(|r| !roots.contains(r)) {
            return Err(format!(
                "a nested run may not be granted {extra}, which its caller lacks"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
