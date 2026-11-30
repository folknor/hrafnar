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
//!   no sandbox from hrafnar, so their delegation is unsandboxed. Grok and
//!   every other codex level get none: their policy has no ceiling here.
//! - Children are codex, at a level no higher than the caller's, in the
//!   caller's project, with no profile env (it reaches the codex process
//!   itself, host-side) and only allowlisted raw config.
//! - A codex caller's child keeps only those writable roots that are entries
//!   of the caller's list, are outside the workspace, and lie inside no other
//!   writable root of the caller. Every component of what remains is then
//!   outside the caller's write view, so the caller cannot change what a root
//!   names between this check and codex resolving it.
//! - The codex installation the broker launches lies outside the caller's
//!   write view, checked as a unit with its package root.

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

/// A run's authority as a broker caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delegation {
    /// claude or maki: hrafnar enforces no sandbox on it, so its children
    /// are bounded only by the child rules.
    Unsandboxed { workspace: PathBuf },
    /// codex at a representable level, with the effective roots it got.
    Codex {
        level: Level,
        roots: Vec<String>,
        workspace: PathBuf,
    },
}

/// The facts of one launch the policy reads.
pub struct LaunchFacts<'a> {
    pub permissions: &'a Permissions,
    pub roots: &'a [String],
    pub workspace: &'a Path,
    pub config: &'a [String],
    pub env_keys: &'a [String],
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

impl Delegation {
    /// The delegation a run carries, or why it gets none.
    pub fn for_run(facts: &LaunchFacts) -> Result<Self, String> {
        let workspace = facts.workspace.to_path_buf();
        match facts.permissions.harness() {
            Harness::Claude | Harness::Maki => Ok(Self::Unsandboxed { workspace }),
            Harness::Grok => Err("grok runs cannot launch nested runs".into()),
            Harness::Codex => {
                let Some(level) = Level::of(facts.permissions) else {
                    return Err(format!(
                        "a codex run at sandbox `{}` cannot launch nested runs",
                        facts.permissions.recorded_level().unwrap_or("unknown")
                    ));
                };
                config_allowed(facts.config)?;
                Ok(Self::Codex {
                    level,
                    roots: facts.roots.to_vec(),
                    workspace,
                })
            }
        }
    }

    pub fn workspace(&self) -> &Path {
        match self {
            Self::Unsandboxed { workspace } | Self::Codex { workspace, .. } => workspace,
        }
    }

    /// Everything the caller can write: its roots, its workspace, and codex's
    /// implicit temp roots. Empty for an unsandboxed caller, which the checks
    /// below treat as unbounded rather than as writing nothing.
    fn write_view(&self, tmpdir: Option<&Path>) -> Vec<PathBuf> {
        match self {
            Self::Unsandboxed { .. } => Vec::new(),
            Self::Codex {
                roots, workspace, ..
            } => {
                let mut view: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
                view.push(workspace.clone());
                view.push(PathBuf::from("/tmp"));
                if let Some(tmp) = tmpdir {
                    view.push(tmp.to_path_buf());
                }
                view
            }
        }
    }

    /// The roots a child may keep: entries of the caller's list, outside the
    /// workspace, and inside no other root of the caller. The rest are
    /// dropped, never refused: a workspace-write child always derives the
    /// project's `.git`, which this drops.
    pub fn clamp_roots(&self, child: &[String]) -> (Vec<String>, Vec<String>) {
        let Self::Codex {
            roots, workspace, ..
        } = self
        else {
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
            roots.contains(path) && !p.starts_with(workspace) && !nested(p)
        })
    }

    /// Admit a child whose roots were already clamped, or say why not.
    pub fn admit(
        &self,
        child: &LaunchFacts,
        program: Option<&Path>,
        tmpdir: Option<&Path>,
    ) -> Result<(), String> {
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
        if child.workspace != self.workspace() {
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
        let Self::Codex {
            level: ceiling,
            roots,
            workspace,
        } = self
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
        let view = self.write_view(tmpdir);
        // The project's own components must be immutable to the caller, or
        // it could change what the child's workspace names.
        if let Some(root) = view
            .iter()
            .find(|v| *v != workspace && workspace.starts_with(v))
        {
            return Err(format!(
                "the project lies inside {}, which its caller can write",
                root.display()
            ));
        }
        if let Some(program) = program {
            let unit = package_root(program);
            if let Some(root) = view
                .iter()
                .find(|v| unit.starts_with(v) || v.starts_with(&unit))
            {
                return Err(format!(
                    "the codex installation at {} overlaps {}, which its caller can write",
                    unit.display(),
                    root.display()
                ));
            }
        }
        Ok(())
    }
}

/// The directory that holds everything an executable loads with it: the
/// nearest ancestor carrying a `package.json` (an npm install), else the
/// executable's own directory.
fn package_root(program: &Path) -> PathBuf {
    let dir = program.parent().unwrap_or(program);
    dir.ancestors()
        .find(|a| a.join("package.json").is_file())
        .unwrap_or(dir)
        .to_path_buf()
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
