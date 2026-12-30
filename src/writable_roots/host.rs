use std::path::{Path, PathBuf};

/// Environment and filesystem lookups, injected so the derivation is a pure
/// function under test: the real host's `CARGO_TARGET_DIR` and `target`
/// symlink must not decide whether the suite passes.
pub trait Host {
    fn var(&self, key: &str) -> Option<String>;
    /// The target of `path` if it is a symlink, resolved to an absolute path.
    fn read_link(&self, path: &Path) -> Option<PathBuf>;
    /// `path` with every symlink component resolved, or `None` if it does not
    /// exist. Used to check what a grant *reaches*, not merely what it spells.
    fn canonicalize(&self, path: &Path) -> Option<PathBuf>;
    /// The contents of a file, or `None` if it cannot be read.
    fn read_to_string(&self, path: &Path) -> Option<String>;
    fn is_dir(&self, path: &Path) -> bool;
    /// The homes no grant may contain: the one the run gets, and hrafnar's own
    /// where a profile's environment moves it.
    fn homes(&self) -> Vec<PathBuf> {
        self.var("HOME").map(PathBuf::from).into_iter().collect()
    }
    fn euid(&self) -> u32;
    /// The permission bits of the directory `path` leads to, when this user
    /// owns it.
    fn own_dir_mode(&self, path: &Path) -> Option<u32>;
    /// What `path` itself is, without following a final symlink.
    fn entry_kind(&self, path: &Path) -> EntryKind;
    /// Every file under `root` whose basename is one of `names`, relative to
    /// `root`. In a git checkout that is git's view of the working tree
    /// (tracked plus untracked-not-ignored), so ignored output never counts;
    /// outside one, a bounded walk. A git listing that fails is an error,
    /// never a silent switch to the walk and its different semantics.
    fn find_markers(&self, root: &Path, names: &[&str]) -> Result<Vec<PathBuf>, String>;
}

/// The kind of one directory entry, by `symlink_metadata`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
    Missing,
    /// It exists but could not be inspected (permissions, I/O).
    Unreadable,
}

/// How deep the walk of a project outside git descends.
const WALK_DEPTH: usize = 8;

/// How long the git listing may take before the launch gives up on it.
const GIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

fn in_git_checkout(root: &Path) -> bool {
    root.ancestors()
        .any(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok())
}

/// `git ls-files` from `root`, which prints paths relative to it and only
/// below it, also when `root` sits below the repository's top level.
fn git_markers(root: &Path, names: &[&str]) -> Result<Vec<PathBuf>, String> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    let mut command = std::process::Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args([
            "--no-pager",
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    // One pathspec per name and per nesting: `:(glob)**/NAME` matches at any
    // depth, including the root.
    for name in names {
        command.arg(format!(":(glob)**/{name}"));
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot run git ls-files: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("git stdout unavailable")?;
    let (sent, received) = std::sync::mpsc::channel();
    // Not joined: a wedged git must not hold the launch past the deadline.
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = sent.send(stdout.read_to_end(&mut out).map(|_| out));
    });
    // One deadline over both the output and the exit: a git that closes
    // stdout and then stalls must not hold the launch either.
    let started = std::time::Instant::now();
    let give_up = |mut child: std::process::Child| {
        let _ = child.kill();
        // Reaped off this thread, in case the kill does not take at once.
        std::thread::spawn(move || child.wait());
        Err("git ls-files did not finish".to_string())
    };
    let Ok(Ok(out)) = received.recv_timeout(GIT_DEADLINE) else {
        return give_up(child);
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < GIT_DEADLINE => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(None) => return give_up(child),
            Err(e) => return Err(format!("git ls-files: {e}")),
        }
    };
    if !status.success() {
        return Err(format!("git ls-files exited {status}"));
    }
    Ok(out
        .split(|b| *b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| PathBuf::from(std::ffi::OsStr::from_bytes(entry)))
        .collect())
}

/// A walk that never follows a symlink and skips dot directories,
/// `node_modules` and `target`.
fn walk_markers(root: &Path, names: &[&str]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![(PathBuf::new(), 0usize)];
    while let Some((rel, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(root.join(&rel)) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let Some(text) = name.to_str() else {
                continue;
            };
            if kind.is_dir() {
                let skip = text.starts_with('.') || text == "node_modules" || text == "target";
                if !skip && depth < WALK_DEPTH {
                    pending.push((rel.join(text), depth + 1));
                }
            } else if kind.is_file() && names.contains(&text) {
                found.push(rel.join(text));
            }
        }
    }
    found.sort();
    found
}

/// The real host, seen through the environment a run gets: hrafnar's own with
/// the profile's variables over it. The tools a run starts resolve their paths
/// from that one, so a grant derived from any other could miss them.
#[derive(Default)]
pub struct RealHost<'a> {
    pub env: Option<&'a std::collections::BTreeMap<String, String>>,
}

impl Host for RealHost<'_> {
    fn var(&self, key: &str) -> Option<String> {
        self.env
            .and_then(|env| env.get(key).cloned())
            .or_else(|| std::env::var(key).ok())
            .filter(|v| !v.is_empty())
    }

    fn homes(&self) -> Vec<PathBuf> {
        [self.var("HOME"), std::env::var("HOME").ok()]
            .into_iter()
            .flatten()
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .collect()
    }

    fn euid(&self) -> u32 {
        // SAFETY: no arguments, no failure, no memory touched.
        unsafe { libc::geteuid() }
    }

    fn own_dir_mode(&self, path: &Path) -> Option<u32> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        (meta.is_dir() && meta.uid() == self.euid()).then(|| meta.mode() & 0o7777)
    }

    fn read_link(&self, path: &Path) -> Option<PathBuf> {
        // `read_link` errors on a non-symlink, which is the common case and not
        // worth distinguishing: either way there is nothing to grant.
        let target = std::fs::read_link(path).ok()?;
        if target.is_absolute() {
            Some(target)
        } else {
            // A relative link resolves against the link's own directory.
            Some(path.parent()?.join(target))
        }
    }

    fn canonicalize(&self, path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok()
    }

    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn entry_kind(&self, path: &Path) -> EntryKind {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_symlink() => EntryKind::Symlink,
            Ok(meta) if meta.is_dir() => EntryKind::Dir,
            Ok(meta) if meta.is_file() => EntryKind::File,
            Ok(_) => EntryKind::Other,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => EntryKind::Missing,
            Err(_) => EntryKind::Unreadable,
        }
    }

    fn find_markers(&self, root: &Path, names: &[&str]) -> Result<Vec<PathBuf>, String> {
        if in_git_checkout(root) {
            git_markers(root, names)
        } else {
            Ok(walk_markers(root, names))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `RealHost` is the one implementation with logic of its own, and
    /// `FakeHost` cannot exercise it: an empty environment variable must read as
    /// unset, or an exported-but-blank `CARGO_TARGET_DIR` would reach the
    /// absolute-path guard as `""`.
    #[test]
    fn the_real_host_treats_an_empty_variable_as_unset() {
        // SAFETY: single-threaded test, and the variable is removed after.
        unsafe { std::env::set_var("HRAFNAR_EMPTY_PROBE", "") };
        assert_eq!(RealHost::default().var("HRAFNAR_EMPTY_PROBE"), None);
        unsafe { std::env::set_var("HRAFNAR_EMPTY_PROBE", "x") };
        assert_eq!(
            RealHost::default().var("HRAFNAR_EMPTY_PROBE").as_deref(),
            Some("x")
        );
        unsafe { std::env::remove_var("HRAFNAR_EMPTY_PROBE") };
    }

    /// A profile's variable reaches derivation, and moving `HOME` that way
    /// leaves the operator's own home protected too.
    #[test]
    fn a_profiles_environment_overlays_the_ambient_one() {
        let env = std::collections::BTreeMap::from([
            ("HOME".to_string(), "/srv/build-home".to_string()),
            ("PATH".to_string(), String::new()),
        ]);
        let host = RealHost { env: Some(&env) };
        assert_eq!(host.var("HOME").as_deref(), Some("/srv/build-home"));
        assert_eq!(host.var("PATH"), None, "an empty value is unset");
        let own = std::env::var("HOME").expect("HOME");
        assert_eq!(
            host.homes(),
            [PathBuf::from("/srv/build-home"), PathBuf::from(own)]
        );
    }

    fn scratch() -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    fn write(path: &Path) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, "").expect("write");
    }

    /// The pathspecs against real git: a root and a nested marker are found,
    /// untracked included, and an ignored one is not. Run from a project
    /// below the repository top, paths come back relative to the project.
    #[test]
    fn git_lists_nested_untracked_markers_and_skips_ignored_ones() {
        let repo = scratch();
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["init", "-q"])
            .status()
            .expect("git init");
        assert!(status.success());
        let project = repo.join("sub");
        write(&project.join("go.mod"));
        write(&project.join("bins/portal/app/pnpm-lock.yaml"));
        write(&project.join("gen/package-lock.json"));
        write(&repo.join("uv.lock"));
        std::fs::write(project.join(".gitignore"), "gen/\n").expect("ignore");
        let names = ["go.mod", "pnpm-lock.yaml", "package-lock.json", "uv.lock"];
        let mut found = RealHost::default()
            .find_markers(&project, &names)
            .expect("listing");
        found.sort();
        assert_eq!(
            found,
            vec![
                PathBuf::from("bins/portal/app/pnpm-lock.yaml"),
                PathBuf::from("go.mod"),
            ]
        );
    }

    /// Outside git, the walk finds nested markers and skips dot directories
    /// and `node_modules`.
    #[test]
    fn the_walk_outside_git_finds_nested_markers() {
        let dir = scratch();
        write(&dir.join("a/b/pnpm-lock.yaml"));
        write(&dir.join("node_modules/x/pnpm-lock.yaml"));
        write(&dir.join(".hidden/pnpm-lock.yaml"));
        assert_eq!(
            walk_markers(&dir, &["pnpm-lock.yaml"]),
            vec![PathBuf::from("a/b/pnpm-lock.yaml")]
        );
    }
}
