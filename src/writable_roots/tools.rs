//! The package managers whose per-user stores a build writes, as one keyed
//! map of data, and the one evaluator that resolves it.
//!
//! Each entry names a tool, the marker files that say a project uses it, and
//! the roots it writes outside the project. A root is an ordered list of
//! sources and the first that applies wins, which is how each tool itself
//! resolves its locations: its own override variable, then the XDG base it
//! documents, then the `$HOME` default. Adding or changing a tool is a table
//! edit, never new code, so the map can later be selected, allowed or denied
//! per key without touching the evaluator.
//!
//! A tool is granted only when its marker is a regular file anywhere in the
//! project: the motivating project keeps its `pnpm-lock.yaml` three
//! directories down, so a root-only check misses the case this exists for.
//! Detection reads environment variables and the project's file list. It never
//! runs a tool, and reads one config file, pnpm's global one, because what it
//! says decides whether pnpm is given a store (`pnpm`). A store moved by
//! `pnpm-workspace.yaml`, `.npmrc`, `go env -w` or similar, and
//! pnpm's store on another filesystem (`<mount>/.pnpm-store`), are left to a
//! declared root. Running a tool at launch would execute whatever `PATH`
//! finds, and `PATH` differs between logins.
//!
//! An override is honoured only when absolute. One that is set but relative
//! (`GOCACHE=off`, a project-relative `BUN_INSTALL_CACHE_DIR`) drops that
//! root with a warning instead of falling back to the default: the tool will
//! use the override, so granting the default would print a plausible grant
//! and leave the same failed install.
//!
//! Every root records whether it came from defaults alone. Only such a root
//! may be created by hrafnar for a harness that cannot grant a missing
//! directory (agy): creating an operator's override path, or one under an
//! overridden XDG base, would turn a typo into a host-side write.

use std::path::{Component, Path, PathBuf};

use super::Host;
use super::host::EntryKind;
use super::pnpm::Store;

/// Where a root's path comes from.
#[derive(Debug, Clone, Copy)]
pub(super) enum Source {
    /// A variable naming the path itself, or a base the suffix joins.
    Env(&'static str, &'static str),
    /// The first entry of a colon-separated path list, joined by the suffix.
    /// `GOPATH` is a list, and Go puts its module cache under the first.
    EnvListFirst(&'static str, &'static str),
    /// An XDG base directory joined by the suffix, falling back to its
    /// `$HOME` default. A relative XDG value is invalid per the spec and is
    /// treated as unset, as the tools themselves do.
    Xdg(Xdg, &'static str),
    /// `$HOME` joined by the suffix.
    Home(&'static str),
    /// pnpm's store, whose order also takes in its global config (`pnpm`).
    PnpmStore,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Xdg {
    Cache,
    Data,
    State,
}

impl Xdg {
    fn var(self) -> &'static str {
        match self {
            Xdg::Cache => "XDG_CACHE_HOME",
            Xdg::Data => "XDG_DATA_HOME",
            Xdg::State => "XDG_STATE_HOME",
        }
    }
    fn home_default(self) -> &'static str {
        match self {
            Xdg::Cache => ".cache",
            Xdg::Data => ".local/share",
            Xdg::State => ".local/state",
        }
    }
}

pub(super) struct ToolRoot {
    pub why: &'static str,
    pub sources: &'static [Source],
}

pub(super) struct Tool {
    pub key: &'static str,
    pub markers: &'static [&'static str],
    pub roots: &'static [ToolRoot],
}

use Source::{Env, EnvListFirst, Home, PnpmStore, Xdg as X};

/// The map. Defaults are each tool's documented Linux locations.
pub(super) const TOOLS: &[Tool] = &[
    Tool {
        key: "pnpm",
        markers: &["pnpm-lock.yaml", "pnpm-workspace.yaml"],
        roots: &[
            ToolRoot {
                why: "pnpm store",
                sources: &[PnpmStore],
            },
            ToolRoot {
                why: "pnpm metadata cache",
                sources: &[X(Xdg::Cache, "pnpm")],
            },
            ToolRoot {
                why: "pnpm state",
                sources: &[X(Xdg::State, "pnpm")],
            },
        ],
    },
    Tool {
        key: "npm",
        markers: &["package-lock.json", "npm-shrinkwrap.json"],
        roots: &[ToolRoot {
            why: "npm cache",
            sources: &[
                Env("npm_config_cache", ""),
                Env("NPM_CONFIG_CACHE", ""),
                Home(".npm"),
            ],
        }],
    },
    Tool {
        key: "bun",
        markers: &["bun.lock", "bun.lockb"],
        roots: &[ToolRoot {
            why: "bun install cache",
            sources: &[
                Env("BUN_INSTALL_CACHE_DIR", ""),
                Env("BUN_INSTALL", "install/cache"),
                Home(".bun/install/cache"),
            ],
        }],
    },
    Tool {
        key: "uv",
        markers: &["uv.lock"],
        roots: &[
            ToolRoot {
                why: "uv cache",
                sources: &[Env("UV_CACHE_DIR", ""), X(Xdg::Cache, "uv")],
            },
            ToolRoot {
                why: "uv managed Python installs",
                sources: &[Env("UV_PYTHON_INSTALL_DIR", ""), X(Xdg::Data, "uv/python")],
            },
        ],
    },
    // A heuristic: `requirements.txt` is an input format, which `uv pip`
    // also reads, and a pip project can have none.
    Tool {
        key: "pip",
        markers: &["requirements.txt"],
        roots: &[ToolRoot {
            why: "pip cache",
            sources: &[Env("PIP_CACHE_DIR", ""), X(Xdg::Cache, "pip")],
        }],
    },
    Tool {
        key: "go",
        markers: &["go.mod", "go.work"],
        roots: &[
            ToolRoot {
                why: "go module cache",
                sources: &[
                    Env("GOMODCACHE", ""),
                    EnvListFirst("GOPATH", "pkg/mod"),
                    Home("go/pkg/mod"),
                ],
            },
            ToolRoot {
                why: "go build cache",
                sources: &[Env("GOCACHE", ""), X(Xdg::Cache, "go-build")],
            },
        ],
    },
];

/// One resolved root.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Resolved {
    pub path: PathBuf,
    pub why: &'static str,
    /// Resolved from `$HOME` defaults alone, with no variable choosing it.
    pub default: bool,
}

/// Resolve one root: the first source that applies. `None` when no source
/// applies, or when an override is set but unusable.
fn resolve(key: &str, root: &ToolRoot, host: &impl Host) -> Option<Resolved> {
    let found = |path: PathBuf, default: bool| {
        Some(Resolved {
            path,
            why: root.why,
            default,
        })
    };
    for source in root.sources {
        match *source {
            Env(var, suffix) | EnvListFirst(var, suffix) => {
                let Some(value) = host.var(var) else {
                    continue;
                };
                let value = match source {
                    EnvListFirst(..) => value.split(':').next().unwrap_or("").to_string(),
                    _ => value,
                };
                let path = PathBuf::from(&value);
                if !path.is_absolute() {
                    errln!(
                        "warning: {key}: not granting the {}: ${var} is set but not an absolute path",
                        root.why
                    );
                    return None;
                }
                return found(join(path, suffix), false);
            }
            X(xdg, suffix) => {
                if let Some(base) = host
                    .var(xdg.var())
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                {
                    return found(join(base, suffix), false);
                }
                if let Some(home) = absolute_home(host) {
                    return found(join(home.join(xdg.home_default()), suffix), true);
                }
            }
            PnpmStore => match super::pnpm::store(host) {
                Store::Explicit(path) => return found(path, false),
                Store::Default { path, home } => return found(path, home),
                Store::Unusable(why) => {
                    errln!("warning: {key}: not granting the {}: {why}", root.why);
                    return None;
                }
            },
            Home(suffix) => {
                if let Some(home) = absolute_home(host) {
                    return found(join(home, suffix), true);
                }
            }
        }
    }
    None
}

fn absolute_home(host: &impl Host) -> Option<PathBuf> {
    host.var("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn join(base: PathBuf, suffix: &str) -> PathBuf {
    if suffix.is_empty() {
        base
    } else {
        base.join(suffix)
    }
}

/// Every marker name in the map, for one scan of the project.
fn all_markers() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = TOOLS
        .iter()
        .flat_map(|t| t.markers.iter().copied())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// `rel` names a regular file inside `root` reached through real
/// directories only. A listed path whose parent was replaced by a symlink
/// would otherwise detect a tool from another checkout.
fn is_marker(root: &Path, rel: &Path, host: &impl Host) -> bool {
    let components: Vec<_> = rel.components().collect();
    if components.is_empty()
        || components
            .iter()
            .any(|c| !matches!(c, Component::Normal(_)))
        || components.iter().any(|c| c.as_os_str() == "node_modules")
    {
        return false;
    }
    let mut at = root.to_path_buf();
    for (i, component) in components.iter().enumerate() {
        at.push(component.as_os_str());
        let want = if i + 1 == components.len() {
            EntryKind::File
        } else {
            EntryKind::Dir
        };
        if host.entry_kind(&at) != want {
            return false;
        }
    }
    true
}

/// The tools whose marker the project holds, in map order.
#[derive(Default)]
pub struct Detected(Vec<&'static Tool>);

impl Detected {
    pub fn pnpm(&self) -> bool {
        self.0.iter().any(|tool| tool.key == "pnpm")
    }
}

/// Look for every tool's markers. Apart from deriving their roots, because a
/// run whose roots are not derived still has to be told what they lack.
pub fn scan(root: &Path, host: &impl Host) -> Detected {
    let markers = all_markers();
    let listed = match host.find_markers(root, &markers) {
        Ok(listed) => listed,
        Err(error) => {
            errln!("warning: not granting package manager stores: {error}");
            return Detected::default();
        }
    };
    let present: Vec<&PathBuf> = listed
        .iter()
        .filter(|rel| is_marker(root, rel, host))
        .collect();
    let mut out = Vec::new();
    for tool in TOOLS {
        // The first marker in map order, then path order, so the same tree
        // always explains its grants the same way.
        let Some(marker) = tool.markers.iter().find_map(|name| {
            present
                .iter()
                .filter(|rel| rel.file_name().and_then(|n| n.to_str()) == Some(name))
                .min()
        }) else {
            continue;
        };
        errln!("note: {}: detected by {}", tool.key, marker.display());
        out.push(tool);
    }
    Detected(out)
}

/// The roots of the detected tools, in map order.
pub(super) fn roots(detected: &Detected, host: &impl Host) -> Vec<Resolved> {
    detected
        .0
        .iter()
        .flat_map(|tool| tool.roots.iter().map(|root| (tool.key, root)))
        .filter_map(|(key, root)| resolve(key, root, host))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writable_roots::test_host::{FakeHost, cwd};

    fn paths(host: &FakeHost) -> Vec<(String, bool)> {
        roots(&scan(&cwd(), host), host)
            .into_iter()
            .map(|r| (r.path.display().to_string(), r.default))
            .collect()
    }

    /// Every key is unique, so a later selection by key names one entry.
    #[test]
    fn the_map_keys_are_unique() {
        let mut keys: Vec<_> = TOOLS.iter().map(|t| t.key).collect();
        keys.sort_unstable();
        let before = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), before);
    }

    /// The motivating layout: the lockfile is nested, not at the root.
    #[test]
    fn a_nested_pnpm_lockfile_grants_pnpms_defaults() {
        let host = FakeHost::new()
            .var("HOME", "/home/dev")
            .file("/home/dev/project/bins/portal/app/pnpm-lock.yaml", "")
            .listed(&["bins/portal/app/pnpm-lock.yaml"]);
        assert_eq!(
            paths(&host),
            vec![
                ("/home/dev/.local/share/pnpm/store".to_string(), true),
                ("/home/dev/.cache/pnpm".to_string(), true),
                ("/home/dev/.local/state/pnpm".to_string(), true),
            ]
        );
    }

    #[test]
    fn a_project_without_markers_grants_no_tool() {
        let host = FakeHost::new().var("HOME", "/home/dev");
        assert!(paths(&host).is_empty());
    }

    /// `$PNPM_HOME/store` wins, and an XDG base set by the operator is an
    /// override, never a default hrafnar may create.
    #[test]
    fn overrides_win_and_are_not_defaults() {
        let host = FakeHost::new()
            .var("HOME", "/home/dev")
            .var("PNPM_HOME", "/srv/pnpm")
            .var("XDG_CACHE_HOME", "/srv/cache")
            .file("/home/dev/project/pnpm-lock.yaml", "")
            .listed(&["pnpm-lock.yaml"]);
        assert_eq!(
            paths(&host),
            vec![
                ("/srv/pnpm/store".to_string(), false),
                ("/srv/cache/pnpm".to_string(), false),
                ("/home/dev/.local/state/pnpm".to_string(), true),
            ]
        );
    }

    /// A relative override is what the tool will use, so the default must
    /// not be granted in its place.
    #[test]
    fn a_relative_override_drops_the_root_instead_of_falling_back() {
        let host = FakeHost::new()
            .var("HOME", "/home/dev")
            .var("GOCACHE", "off")
            .file("/home/dev/project/go.mod", "")
            .listed(&["go.mod"]);
        assert_eq!(
            paths(&host),
            vec![("/home/dev/go/pkg/mod".to_string(), true)]
        );
    }

    #[test]
    fn gopath_is_a_list_and_the_first_entry_holds_the_module_cache() {
        let host = FakeHost::new()
            .var("HOME", "/home/dev")
            .var("GOPATH", "/srv/go:/srv/other")
            .file("/home/dev/project/go.mod", "")
            .listed(&["go.mod"]);
        assert_eq!(paths(&host)[0], ("/srv/go/pkg/mod".to_string(), false));
    }

    /// A listed marker reached through a symlinked directory belongs to
    /// another checkout.
    #[test]
    fn a_marker_behind_a_symlinked_directory_is_ignored() {
        let host = FakeHost::new()
            .var("HOME", "/home/dev")
            .link("/home/dev/project/apps", "/home/dev/other/apps")
            .file("/home/dev/project/apps/pnpm-lock.yaml", "")
            .listed(&["apps/pnpm-lock.yaml"]);
        assert!(paths(&host).is_empty());
    }

    #[test]
    fn a_marker_that_is_a_directory_or_missing_is_ignored() {
        let host = FakeHost::new()
            .var("HOME", "/home/dev")
            .dir("/home/dev/project/go.mod")
            .listed(&["go.mod", "uv.lock"]);
        assert!(paths(&host).is_empty());
    }

    #[test]
    fn a_marker_under_node_modules_is_ignored() {
        let host = FakeHost::new()
            .var("HOME", "/home/dev")
            .file("/home/dev/project/node_modules/x/package-lock.json", "")
            .listed(&["node_modules/x/package-lock.json"]);
        assert!(paths(&host).is_empty());
    }

    /// An override naming another tool's default path must not strip the
    /// default's permission to be created.
    #[test]
    fn a_shared_path_stays_creatable_when_any_source_is_a_default() {
        let host = FakeHost::new()
            .var("HOME", "/home/dev")
            .var("npm_config_cache", "/home/dev/.bun/install/cache")
            .file("/home/dev/project/package-lock.json", "")
            .file("/home/dev/project/bun.lock", "")
            .listed(&["package-lock.json", "bun.lock"]);
        let grants = crate::writable_roots::derive(&cwd(), &host);
        let bun: Vec<_> = grants
            .iter()
            .filter(|g| g.path == "/home/dev/.bun/install/cache")
            .collect();
        assert_eq!(bun.len(), 1, "{grants:?}");
        assert!(bun[0].creatable, "{grants:?}");
    }

    /// A git listing that fails grants nothing rather than guessing.
    #[test]
    fn a_failed_scan_grants_no_tool() {
        let host = FakeHost::new()
            .var("HOME", "/home/dev")
            .scan_fails("git ls-files failed");
        assert!(paths(&host).is_empty());
    }
}
