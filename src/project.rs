//! `-C <project>`: which project a command acts on, when that is not the one
//! the invoking directory is in.
//!
//! An orchestrating agent working in one checkout asks for a review of
//! another. The process never changes directory: harnesses and writable roots
//! already take the project root explicitly, so only config discovery has to
//! start somewhere else, and keeping cwd still leaves every relative path the
//! operator's environment holds (`XDG_DATA_HOME`, `TMPDIR`, `PATH`) meaning what
//! it meant before. Hence a `config::Selection` rather than a `chdir`.
//!
//! A selector is a **path** when it is spelled like one (`/...`, `./...`,
//! `../...`, `.`, `..`, `~` or `~/...`) and a **registered name** otherwise.
//! Other tilde-prefixed forms are sent to the path expander and rejected, not
//! looked up as names.
//! There is no fallback from one to the other: if a name that did not resolve
//! fell back to a directory of that name, registering a project would silently
//! retarget every command that had been spelling that directory, and a
//! registered checkout that went missing would quietly resolve to whatever sat
//! in the cwd under the same name.
//!
//! Names live in the global config, keyed by host because paths differ between
//! machines:
//!
//! ```toml
//! [_hosts.bygg.projects]
//! bz = "~/Programs/bz"
//! "folknor/piners" = "$HOME/src/piners"
//! ```
//!
//! A name matches a key ignoring ASCII case, then (the bz convention for
//! `owner/name`) the part after a key's last `/`; an ambiguous short name is an
//! error. A registered path is the project root exactly (`Selection::Exact`); a
//! path selector is discovered from, as the cwd always has been.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) mod registry;
pub use registry::check_name;

#[path = "path_expansion.rs"]
pub(crate) mod path_expansion;
pub(crate) use self::path_expansion::expand as expand_path;

/// A canonical-or-raw identity captured at one observation. This is neither
/// existence proof nor audit identity; message revalidation must observe again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRoot(PathBuf);

impl ProjectRoot {
    pub fn observe(path: &Path) -> Self {
        Self(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
    }

    pub(crate) fn from_config_path(path: &Path) -> crate::config::Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| crate::config::ConfigError::InvalidPath {
                path: path.to_path_buf(),
            })?;
        Ok(Self::observe(parent))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
    pub fn to_path_buf(&self) -> PathBuf {
        self.0.clone()
    }
}

#[derive(Debug)]
pub(crate) enum LookupError {
    Unknown {
        registered: Vec<String>,
    },
    Ambiguous {
        matches: Vec<String>,
    },
    Expand {
        raw: String,
        source: path_expansion::ExpandError,
    },
    NotAbsolute {
        raw: String,
    },
}

impl std::fmt::Display for LookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown { registered } => write!(
                f,
                "no project registered under that name on this host (registered: {})",
                if registered.is_empty() {
                    "none".to_string()
                } else {
                    registered.join(", ")
                }
            ),
            Self::Ambiguous { matches } => write!(
                f,
                "ambiguous: matches {}; use the full name",
                matches.join(", ")
            ),
            Self::Expand { raw, source } => write!(f, "registered path {raw}: {source}"),
            Self::NotAbsolute { raw } => write!(
                f,
                "registered path {raw} is not absolute; a registry entry cannot depend on the directory hrafnar was started from"
            ),
        }
    }
}

impl std::error::Error for LookupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Expand { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Whether `selector` is spelled as a path rather than a registered name.
fn is_path(selector: &str) -> bool {
    matches!(selector, "." | "..")
        // Route unsupported `~user` forms through the shared path expander so
        // they get the same grammar error as configured paths.
        || selector.starts_with('~')
        || ["/", "./", "../"]
            .iter()
            .any(|p| selector.starts_with(p))
}

/// The variable that pins every command to one config file.
///
/// Set, the file it names is the whole configuration: its directory is the
/// project, no other `.hrafnar.toml` is looked for, `-C` is refused, and the
/// global layer is not read, since a global profile under a name the file
/// does not use would otherwise be selectable with `-p`. It is the operator's
/// choice of what any `hrafnar` they start, and so anything those start, may
/// resolve: a relayed call runs in the environment of the `hrafnar` that
/// relays it (`app::brokered`), so it holds the same pin as every call up
/// the tree, as a call typed by hand there would. Selection and loading
/// only: what a run records, and where, is unchanged.
pub const PIN_ENV: &str = "HRAFNAR_CONFIG_FILE";

/// The pinned config file, if `PIN_ENV` is set.
pub fn pinned() -> Result<Option<PathBuf>> {
    pin_from(std::env::var_os(PIN_ENV))
}

/// An empty or relative value is an error rather than unset or resolved
/// against the cwd: either would quietly turn the pin into discovery.
fn pin_from(value: Option<std::ffi::OsString>) -> Result<Option<PathBuf>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        bail!("{PIN_ENV} must be an absolute path to a config file, not {path:?}");
    }
    if path.file_name().is_none() {
        bail!("{PIN_ENV} names {}, which is not a file", path.display());
    }
    Ok(Some(path))
}

/// Resolve `-C`. `None` is the invoking directory, as without the flag.
/// Under `PIN_ENV` the pinned file, and any `-C` is an error.
pub fn select(selector: Option<&str>) -> Result<Selection> {
    if let Some(file) = pinned()? {
        if let Some(selector) = selector {
            bail!(
                "-C {selector}: {PIN_ENV} pins this command to {}; no other project can be selected",
                file.display()
            );
        }
        return Ok(Selection::Pinned(file));
    }
    let Some(selector) = selector else {
        return Selection::cwd();
    };
    if is_path(selector) {
        let expanded =
            expand_path(selector, &env_var).map_err(|e| anyhow::anyhow!("-C {selector}: {e}"))?;
        let path = PathBuf::from(&expanded);
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map_err(|e| anyhow::anyhow!("failed to get current directory: {e}"))?
                .join(path)
        };
        if !path.is_dir() {
            bail!("-C {selector}: {} is not a directory", path.display());
        }
        return Ok(Selection::Discover(
            ProjectRoot::observe(&path).to_path_buf(),
        ));
    }
    let (registry, global) = crate::config::global_projects()?;
    let path = lookup(selector, &registry, &env_var).with_context(|| {
        let file = global
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "the global config".to_string());
        format!(
            "-C {selector}\n  \
             Projects are registered in {file} under [_hosts.{}.projects]; a path needs a \
             path spelling (./{selector}).",
            crate::config::toml_key(crate::config::hostname().as_str())
        )
    })?;
    if !path.is_dir() {
        bail!(
            "-C {selector}: registered as {}, which is not a directory on this host",
            path.display()
        );
    }
    Ok(Selection::Exact(ProjectRoot::observe(&path).to_path_buf()))
}

/// The registered path for `name`, expanded and checked to be absolute. Pure
/// over the registry and environment so every rule is tested.
fn lookup(
    name: &str,
    registry: &BTreeMap<String, String>,
    var: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<PathBuf, LookupError> {
    let exact: Vec<&String> = registry
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(name))
        .collect();
    let candidates = if exact.is_empty() {
        registry
            .keys()
            .filter(|k| {
                k.rsplit_once('/')
                    .is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(name))
            })
            .collect::<Vec<_>>()
    } else {
        exact
    };
    let key = match candidates.as_slice() {
        [one] => *one,
        [] => {
            return Err(LookupError::Unknown {
                registered: registry.keys().cloned().collect(),
            });
        }
        many => {
            return Err(LookupError::Ambiguous {
                matches: many.iter().map(|s| (*s).clone()).collect(),
            });
        }
    };
    let raw = &registry[key];
    let expanded = expand_path(raw, var).map_err(|source| LookupError::Expand {
        raw: raw.clone(),
        source,
    })?;
    let path = PathBuf::from(&expanded);
    if !path.is_absolute() {
        return Err(LookupError::NotAbsolute { raw: raw.clone() });
    }
    Ok(path)
}

fn env_var(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Whether a recorded project string names `root`. New rows record canonical
/// roots; older ones may carry a symlinked spelling, so a recorded path that
/// still exists is compared canonicalized, and one that is gone by its raw
/// string, so its rows stay listed under the identity they were filed with.
pub fn same_project(recorded: &str, root: &Path) -> bool {
    let rec = Path::new(recorded);
    // Historical raw equality is intentional; captured ProjectRoot equality
    // instead compares stable observations without doing filesystem IO.
    rec == root || ProjectRoot::observe(rec) == ProjectRoot::observe(root)
}

/// `same_project` against one root over many recorded strings, as a listing
/// filters a whole log: the root is observed once and each distinct recorded
/// string once, rather than both canonicalized again for every row. A log
/// names few projects and many rows, and each observation is filesystem IO,
/// slow on a dead mount. The answers hold for one command, not across a
/// change to the filesystem made while it runs.
pub struct ProjectMatch {
    root: PathBuf,
    observed: std::cell::OnceCell<ProjectRoot>,
    seen: std::cell::RefCell<std::collections::HashMap<String, bool>>,
}

impl ProjectMatch {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            observed: std::cell::OnceCell::new(),
            seen: std::cell::RefCell::default(),
        }
    }

    /// `same_project(recorded, root)`.
    pub fn holds(&self, recorded: &str) -> bool {
        let rec = Path::new(recorded);
        if rec == self.root {
            return true;
        }
        if let Some(known) = self.seen.borrow().get(recorded) {
            return *known;
        }
        let root = self
            .observed
            .get_or_init(|| ProjectRoot::observe(&self.root));
        let holds = ProjectRoot::observe(rec) == *root;
        self.seen.borrow_mut().insert(recorded.to_owned(), holds);
        holds
    }
}

/// Where to look for the project's `.hrafnar.toml`.
///
/// The two cases are kept apart because they permit different things, and a
/// bare directory would lose which one applies. `Discover` is the ambient
/// rule (walk up to the git root) for the invoking directory and for an
/// explicit `-C ./path`. `Exact` is a root that is already known to be the
/// project, a registered name or a session's recorded root: its config must sit
/// directly in it. Walking up from one would let a registered or recorded root
/// whose config had gone adopt an ancestor's: another project's audit id and
/// privacy setting. `Pinned` is the config file `PIN_ENV` names, read alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Discover(PathBuf),
    Exact(PathBuf),
    Pinned(PathBuf),
}

impl Selection {
    /// The invoking directory, walked up as `hrafnar` always has.
    pub fn cwd() -> Result<Self> {
        let dir = std::env::current_dir()
            .map_err(|e| anyhow::anyhow!("failed to get current directory: {e}"))?;
        Ok(Selection::Discover(dir))
    }

    /// The directory the selection starts from.
    pub fn dir(&self) -> &std::path::Path {
        match self {
            Selection::Discover(d) | Selection::Exact(d) => d,
            Selection::Pinned(file) => file.parent().unwrap_or(file),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn reg(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn env(k: &str) -> Option<String> {
        match k {
            "HOME" => Some("/home/u".to_string()),
            "SRC" => Some("/srv/src".to_string()),
            _ => None,
        }
    }

    #[test]
    fn path_spellings_bypass_the_registry() {
        for s in [".", "..", "~", "/abs", "./rel", "../up", "~/x"] {
            assert!(is_path(s), "{s}");
        }
        for s in ["bz", "folknor/piners", "a.b", ".hidden"] {
            assert!(!is_path(s), "{s}");
        }
    }

    #[test]
    fn names_match_exactly_then_by_short_name_ignoring_case() {
        let r = reg(&[("folknor/piners", "/p"), ("bz", "/b")]);
        assert_eq!(lookup("BZ", &r, &env).unwrap(), PathBuf::from("/b"));
        assert_eq!(
            lookup("Folknor/Piners", &r, &env).unwrap(),
            PathBuf::from("/p")
        );
        assert_eq!(lookup("piners", &r, &env).unwrap(), PathBuf::from("/p"));
    }

    #[test]
    fn an_ambiguous_short_name_is_an_error() {
        let r = reg(&[("a/tool", "/a"), ("b/tool", "/b")]);
        let e = lookup("tool", &r, &env).unwrap_err();
        assert!(e.to_string().contains("ambiguous"), "{e}");
        assert_eq!(lookup("a/tool", &r, &env).unwrap(), PathBuf::from("/a"));
    }

    #[test]
    fn an_unknown_name_lists_what_is_registered() {
        let r = reg(&[("bz", "/b")]);
        let e = lookup("nope", &r, &env).unwrap_err();
        assert!(e.to_string().contains("registered: bz"), "{e}");
    }

    #[test]
    fn registered_paths_expand_strictly() {
        let r = reg(&[
            ("a", "~/Programs/a"),
            ("b", "${SRC}/b"),
            ("c", "$UNSET/c"),
            ("d", "relative/d"),
            ("e", "~other/e"),
        ]);
        assert_eq!(
            lookup("a", &r, &env).unwrap(),
            PathBuf::from("/home/u/Programs/a")
        );
        assert_eq!(lookup("b", &r, &env).unwrap(), PathBuf::from("/srv/src/b"));
        assert!(
            lookup("c", &r, &env)
                .unwrap_err()
                .to_string()
                .contains("$UNSET")
        );
        assert!(
            lookup("d", &r, &env)
                .unwrap_err()
                .to_string()
                .contains("not absolute")
        );
        assert!(
            lookup("e", &r, &env)
                .unwrap_err()
                .to_string()
                .contains("only `~`")
        );
    }

    #[test]
    fn lookup_errors_keep_categories_and_sources_through_context() {
        use std::error::Error;
        let duplicate = reg(&[("A", "/a"), ("a", "/b")]);
        assert!(
            matches!(lookup("a", &duplicate, &env), Err(LookupError::Ambiguous { matches }) if matches == ["A", "a"])
        );
        assert!(
            matches!(lookup("missing", &duplicate, &env), Err(LookupError::Unknown { registered }) if registered.len() == 2)
        );
        let invalid = reg(&[("x", "$MISSING/x"), ("y", "relative")]);
        let error = lookup("x", &invalid, &env).expect_err("unset variable");
        assert!(error.source().is_some());
        let wrapped = anyhow::Error::new(error).context("selector guidance");
        assert!(matches!(
            wrapped.downcast_ref::<LookupError>(),
            Some(LookupError::Expand { .. })
        ));
        assert!(matches!(
            lookup("y", &invalid, &env),
            Err(LookupError::NotAbsolute { .. })
        ));
    }

    #[test]
    fn captured_roots_are_stable_but_new_observations_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(format!("project-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("one")).expect("one");
        std::fs::create_dir_all(base.join("two")).expect("two");
        symlink(base.join("one"), base.join("alias")).expect("alias");
        let before = ProjectRoot::observe(&base.join("alias"));
        assert_eq!(before, ProjectRoot::observe(&base.join("one")));
        assert!(same_project(
            base.join("alias").to_str().expect("utf8 fixture"),
            before.as_path()
        ));
        std::fs::remove_file(base.join("alias")).expect("unlink");
        symlink(base.join("two"), base.join("alias")).expect("retarget");
        assert_ne!(before, ProjectRoot::observe(&base.join("alias")));
        assert_eq!(before, ProjectRoot::observe(&base.join("one")));
        std::fs::remove_dir_all(&base).expect("cleanup");
        assert_eq!(ProjectRoot::observe(&base), ProjectRoot::observe(&base));
        assert_eq!(ProjectRoot::observe(&base).as_path(), base);
        assert!(matches!(
            ProjectRoot::from_config_path(Path::new("/")),
            Err(crate::config::ConfigError::InvalidPath { .. })
        ));
    }

    #[test]
    fn a_pin_must_be_an_absolute_file_path() {
        assert_eq!(pin_from(None).unwrap(), None);
        assert_eq!(
            pin_from(Some("/w/.hrafnar.toml".into())).unwrap(),
            Some(PathBuf::from("/w/.hrafnar.toml"))
        );
        for bad in ["", "rel/.hrafnar.toml", "/"] {
            assert!(pin_from(Some(bad.into())).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn registry_keys_must_be_names() {
        for bad in ["", "./x", "/x", "~x", "~", "x/", "a b"] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        for good in ["bz", "folknor/piners", ".hidden"] {
            assert!(check_name(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn a_vanished_recorded_project_keeps_its_raw_identity() {
        assert!(same_project("/no/such/dir", Path::new("/no/such/dir")));
        assert!(!same_project("/no/such/dir", Path::new("/no/such/other")));
    }

    #[test]
    fn a_project_match_answers_as_same_project_does() {
        use std::os::unix::fs::symlink;
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        std::fs::create_dir_all(base.join("one")).expect("one");
        std::fs::create_dir_all(base.join("two")).expect("two");
        symlink(base.join("one"), base.join("alias")).expect("alias");
        let root = base.join("one");
        let matcher = ProjectMatch::new(root.clone());
        let path = |name: &str| base.join(name).to_str().expect("utf8 fixture").to_owned();
        for recorded in [
            path("one"),
            path("alias"),
            path("two"),
            path("gone"),
            path("alias"),
        ] {
            assert_eq!(
                matcher.holds(&recorded),
                same_project(&recorded, &root),
                "{recorded}"
            );
        }
        std::fs::remove_dir_all(&base).expect("cleanup");
    }
}
