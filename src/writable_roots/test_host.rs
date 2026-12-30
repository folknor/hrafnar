use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use super::Host;
use super::host::EntryKind;

pub(super) struct FakeHost {
    vars: HashMap<String, String>,
    links: HashMap<PathBuf, PathBuf>,
    canon: HashMap<PathBuf, PathBuf>,
    files: HashMap<PathBuf, String>,
    dirs: Vec<PathBuf>,
    owned: HashMap<PathBuf, u32>,
    missing: Vec<PathBuf>,
    markers: Result<Vec<PathBuf>, String>,
}

impl FakeHost {
    pub(super) fn new() -> Self {
        Self {
            vars: HashMap::new(),
            links: HashMap::new(),
            canon: HashMap::new(),
            files: HashMap::new(),
            dirs: Vec::new(),
            owned: HashMap::new(),
            missing: Vec::new(),
            markers: Ok(Vec::new()),
        }
    }
    /// What the project scan lists, relative to the project root.
    pub(super) fn listed(mut self, rel: &[&str]) -> Self {
        self.markers = Ok(rel.iter().map(PathBuf::from).collect());
        self
    }
    pub(super) fn scan_fails(mut self, error: &str) -> Self {
        self.markers = Err(error.to_string());
        self
    }
    /// A path that does not exist, nor does anything below it, so it cannot
    /// be canonicalized: the case a build cache not yet created is in.
    pub(super) fn missing(mut self, at: &str) -> Self {
        self.missing.push(PathBuf::from(at));
        self
    }
    pub(super) fn file(mut self, at: &str, contents: &str) -> Self {
        self.files.insert(PathBuf::from(at), contents.to_string());
        self
    }
    pub(super) fn dir(mut self, at: &str) -> Self {
        self.dirs.push(PathBuf::from(at));
        self
    }
    /// A directory of this user's (uid 1000), with its permission bits.
    pub(super) fn owned(mut self, at: &str, mode: u32) -> Self {
        self.owned.insert(PathBuf::from(at), mode);
        self
    }
    pub(super) fn var(mut self, key: &str, value: &str) -> Self {
        self.vars.insert(key.to_string(), value.to_string());
        self
    }
    pub(super) fn link(mut self, at: &str, to: &str) -> Self {
        self.links.insert(PathBuf::from(at), PathBuf::from(to));
        self
    }
    /// Model a path that *resolves* somewhere other than it is spelled:
    /// the case a purely lexical filter cannot see.
    pub(super) fn resolves(mut self, path: &str, to: &str) -> Self {
        self.canon.insert(PathBuf::from(path), PathBuf::from(to));
        self
    }
}

impl Host for FakeHost {
    fn var(&self, key: &str) -> Option<String> {
        self.vars.get(key).cloned()
    }
    fn euid(&self) -> u32 {
        1000
    }
    fn own_dir_mode(&self, path: &Path) -> Option<u32> {
        self.owned.get(path).copied()
    }
    fn read_link(&self, path: &Path) -> Option<PathBuf> {
        self.links.get(path).cloned()
    }
    /// Unmapped paths model an existing path with no symlink components.
    /// Normalize dot components; paths whose symlink resolution matters use
    /// `resolves` to provide the destination explicitly.
    fn canonicalize(&self, path: &Path) -> Option<PathBuf> {
        if self.missing.iter().any(|m| path.starts_with(m)) {
            return None;
        }
        Some(
            self.canon
                .get(path)
                .cloned()
                .unwrap_or_else(|| lexical_normalize(path)),
        )
    }
    fn read_to_string(&self, path: &Path) -> Option<String> {
        self.files.get(path).cloned()
    }
    fn is_dir(&self, path: &Path) -> bool {
        self.dirs.iter().any(|d| d == path)
    }
    /// Mapped entries answer for themselves; an unmapped path is a directory
    /// when something mapped lies below it, else missing.
    fn entry_kind(&self, path: &Path) -> EntryKind {
        if self.missing.iter().any(|m| path.starts_with(m)) {
            EntryKind::Missing
        } else if self.links.contains_key(path) {
            EntryKind::Symlink
        } else if self.files.contains_key(path) {
            EntryKind::File
        } else if self.dirs.iter().any(|d| d == path)
            || self
                .files
                .keys()
                .chain(self.dirs.iter())
                .any(|p| p.starts_with(path))
        {
            EntryKind::Dir
        } else {
            EntryKind::Missing
        }
    }
    fn find_markers(&self, _root: &Path, _names: &[&str]) -> Result<Vec<PathBuf>, String> {
        self.markers.clone()
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let previous_is_normal = matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                );
                if previous_is_normal {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub(super) fn cwd() -> PathBuf {
    PathBuf::from("/home/dev/project")
}
