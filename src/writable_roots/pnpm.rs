//! What a sandboxed pnpm needs beyond a writable store: the store it would
//! use outside, and the directory it locks in.
//!
//! **Store.** With no `storeDir` set, pnpm tests whether a file in the project
//! can be hard linked into its home, the parent of the store, and picks another
//! store when it cannot. In a sandbox it never can: that parent is read-only,
//! and granting it would not help, since each writable root is a mount of its
//! own and a hard link does not cross mounts. The store then lands inside the
//! project. Any explicit `storeDir` skips the test, so the run is given one, at
//! the lowest level that takes one: pnpm's global `config.yaml`. A project's
//! `pnpm-workspace.yaml`, a `pnpm_config_*` variable and the command line all
//! still win, so a session can hold projects on different stores.
//! `PNPM_CONFIG_HOME` (pnpm 12) moves that file and `auth.ini` and nothing
//! else; an older pnpm ignores it and behaves as if nothing were set.
//!
//! An operator who has a global `config.yaml` keeps it. It is never merged into
//! a generated one, because it can hold registry tokens.
//!
//! **Lock.** Every store operation, whichever store it is on, locks in
//! `pnpm-store-operation-locks-UID` under `$XDG_RUNTIME_DIR`, or under `/tmp`
//! when that variable names no directory pnpm accepts. Exactly that directory
//! is granted. The runtime directory is login-dependent, which is why nothing
//! else is derived from it, but here pnpm itself derives the path from the
//! environment the run gets, so following the same variable is what makes the
//! run lock where a pnpm in that environment does. `XDG_RUNTIME_DIR` is never
//! unset for the run: it would then lock the same store somewhere else.

use std::path::{Path, PathBuf};

use super::Host;
use super::host::EntryKind;

const LOCK_DIRECTORY: &str = "pnpm-store-operation-locks";

/// The operator's global `config.yaml`, as far as the store is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Global {
    Absent,
    Store(PathBuf),
    /// It is there and names no store.
    NoStore,
    /// It is there and what it says about the store is not known.
    Unknown(String),
}

/// The store a pnpm with no setting of its own project uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Store {
    /// Set by the operator, in the environment or the global config.
    Explicit(PathBuf),
    /// pnpm's default. `home` when no variable chose any part of it.
    Default { path: PathBuf, home: bool },
    /// Set to something that cannot be resolved here.
    Unusable(String),
}

/// Where a pnpm in this environment takes its lock.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Lock {
    Runtime(PathBuf),
    Tmp(PathBuf),
    /// pnpm refuses the entry in the lock directory's place.
    Refused(PathBuf),
}

/// What the project's pnpm needs, found whether or not roots are derived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Needs {
    store: Store,
    global: Global,
    config_dir: Option<PathBuf>,
    lock: Lock,
}

fn config_dir(host: &impl Host) -> Option<PathBuf> {
    let set = |key: &str| host.var(key).map(PathBuf::from);
    set("PNPM_CONFIG_HOME")
        .or_else(|| set("XDG_CONFIG_HOME").map(|base| base.join("pnpm")))
        .or_else(|| set("HOME").map(|home| home.join(".config/pnpm")))
        .filter(|dir| dir.is_absolute())
}

/// The top-level `storeDir` of a block-style YAML mapping, which is how pnpm
/// writes the file. Anything this cannot read plainly is an error, never a
/// guess: `Ok(None)` is the claim that no store is set.
fn yaml_store_dir(text: &str) -> Result<Option<String>, String> {
    let mut lines = text.lines().map(str::trim_end).peekable();
    while let Some(line) = lines.next() {
        if line.starts_with('{') || line.starts_with('"') || line.starts_with('\'') {
            return Err("it is not written as plain `key: value` lines".into());
        }
        let Some(rest) = line.strip_prefix("storeDir") else {
            continue;
        };
        let Some(value) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let value = value.trim();
        let plain = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..]
                .split_once(quote)
                .filter(|(_, tail)| {
                    let tail = tail.trim_start();
                    tail.is_empty() || tail.starts_with('#')
                })
                .map(|(inner, _)| inner)
                .filter(|inner| !inner.contains('\\')),
            Some('|' | '>' | '&' | '*' | '!' | '[' | '{' | '#') | None => None,
            Some(_) => Some(value.split(" #").next().unwrap_or(value).trim_end()),
        };
        // An indented line after it continues the value.
        while lines.peek().is_some_and(|next| next.is_empty()) {
            lines.next();
        }
        let continued = lines
            .peek()
            .is_some_and(|next| next.starts_with([' ', '\t']) && !next.trim().starts_with('#'));
        return match plain {
            Some(plain) if !plain.is_empty() && !continued => Ok(Some(plain.to_string())),
            _ => Err(format!("its storeDir is not a plain path: {value}")),
        };
    }
    Ok(None)
}

fn global(dir: Option<&Path>, host: &impl Host) -> Global {
    let Some(file) = dir.map(|dir| dir.join("config.yaml")) else {
        return Global::Absent;
    };
    if host.entry_kind(&file) == EntryKind::Missing {
        return Global::Absent;
    }
    let Some(text) = host.read_to_string(&file) else {
        return Global::Unknown("it cannot be read".into());
    };
    let raw = match yaml_store_dir(&text) {
        Ok(Some(raw)) => raw,
        Ok(None) => return Global::NoStore,
        Err(why) => return Global::Unknown(why),
    };
    // pnpm expands `${VAR}` here and takes `~` literally.
    let expanded = if raw.starts_with('~') {
        None
    } else {
        crate::project::expand_path(&raw, &|key| host.var(key)).ok()
    };
    match expanded.map(PathBuf::from).filter(|p| p.is_absolute()) {
        Some(path) => Global::Store(path),
        None => Global::Unknown(format!("its storeDir is not an absolute path: {raw}")),
    }
}

/// The store, in pnpm's own order below a project's setting: the environment,
/// the global config, then the default.
pub(super) fn store(host: &impl Host) -> Store {
    store_with(&global(config_dir(host).as_deref(), host), host)
}

fn store_with(global: &Global, host: &impl Host) -> Store {
    for key in ["pnpm_config_store_dir", "PNPM_CONFIG_STORE_DIR"] {
        let Some(value) = host.var(key) else {
            continue;
        };
        // pnpm expands a leading `~/` in a variable.
        let path = match (value.strip_prefix("~/"), host.var("HOME")) {
            (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
            _ => PathBuf::from(&value),
        };
        return if path.is_absolute() {
            Store::Explicit(path)
        } else {
            Store::Unusable(format!("${key} is set but not an absolute path"))
        };
    }
    if let Global::Store(path) = global {
        return Store::Explicit(path.clone());
    }
    let absolute = |key: &str| {
        host.var(key)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    // `$PNPM_HOME/store`, not the whole pnpm home, which also holds globally
    // installed binaries.
    if let Some(home) = host.var("PNPM_HOME").map(PathBuf::from) {
        return if home.is_absolute() {
            Store::Default {
                path: home.join("store"),
                home: false,
            }
        } else {
            Store::Unusable("$PNPM_HOME is set but not an absolute path".into())
        };
    }
    if let Some(data) = absolute("XDG_DATA_HOME") {
        return Store::Default {
            path: data.join("pnpm/store"),
            home: false,
        };
    }
    match absolute("HOME") {
        Some(home) => Store::Default {
            path: home.join(".local/share/pnpm/store"),
            home: true,
        },
        None => Store::Unusable("no home directory is set".into()),
    }
}

/// pnpm's rule (`secure_user_lock_dir`): the runtime directory counts when it
/// is an absolute path to a directory this user owns, can write and search,
/// and nobody else can write. The lock directory itself must be a real
/// directory of this user's; pnpm refuses a symlink there.
fn lock(host: &impl Host) -> Lock {
    let name = format!("{LOCK_DIRECTORY}-{}", host.euid());
    let runtime = host
        .var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .filter(|dir| {
            host.own_dir_mode(dir)
                .is_some_and(|mode| mode & 0o300 == 0o300 && mode & 0o022 == 0)
        });
    let Some(runtime) = runtime else {
        return Lock::Tmp(Path::new("/tmp").join(name));
    };
    let dir = runtime.join(name);
    match host.entry_kind(&dir) {
        EntryKind::Missing => Lock::Runtime(dir),
        EntryKind::Dir if host.own_dir_mode(&dir).is_some() => Lock::Runtime(dir),
        _ => Lock::Refused(dir),
    }
}

impl Needs {
    pub fn discover(host: &impl Host) -> Self {
        let config_dir = config_dir(host);
        let global = global(config_dir.as_deref(), host);
        Self {
            store: store_with(&global, host),
            global,
            config_dir,
            lock: lock(host),
        }
    }

    /// The lock directory to grant, created as pnpm creates it when missing,
    /// since a sandbox cannot grant what does not exist. `None` when pnpm locks
    /// under `/tmp`, or when it would refuse the directory.
    pub fn lock_grant(&self) -> Option<String> {
        use std::os::unix::fs::DirBuilderExt;
        let Lock::Runtime(dir) = &self.lock else {
            return None;
        };
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                errln!(
                    "warning: pnpm: cannot create its lock directory {}: {e}",
                    dir.display()
                );
                return None;
            }
        }
        std::fs::canonicalize(dir).ok()?.to_str().map(str::to_owned)
    }

    /// Compare these needs with the roots a run ends up with. Returns the
    /// problems to report, and the store to name in a generated config when
    /// the run should get one.
    ///
    /// `writable` answers for the final set, after any override, recorded
    /// profile or adapter preparation. `tmp` is whether the harness leaves
    /// `/tmp` writable.
    pub fn settle(
        &self,
        writable: impl Fn(&Path) -> bool,
        tmp: bool,
    ) -> (Vec<String>, Option<&Path>) {
        let mut problems = Vec::new();
        match &self.lock {
            Lock::Runtime(dir) if !writable(dir) => problems.push(format!(
                "pnpm install will fail: its lock directory {} is not writable in this run",
                dir.display()
            )),
            Lock::Tmp(dir) if !tmp && !writable(dir) => problems.push(format!(
                "pnpm install will fail: its lock directory {} is not writable in this run",
                dir.display()
            )),
            Lock::Refused(dir) => problems.push(format!(
                "pnpm install will fail: {} is not a directory you own",
                dir.display()
            )),
            Lock::Runtime(_) | Lock::Tmp(_) => {}
        }
        let (path, default) = match &self.store {
            Store::Explicit(path) => (path, false),
            Store::Default { path, .. } => (path, true),
            // Reported where the store's root is derived.
            Store::Unusable(_) => return (problems, None),
        };
        if !writable(path) {
            problems.push(format!(
                "pnpm's store {} is not writable in this run",
                path.display()
            ));
            return (problems, None);
        }
        if !default {
            return (problems, None);
        }
        let file = self
            .config_dir
            .as_ref()
            .map(|dir| dir.join("config.yaml").display().to_string())
            .unwrap_or_default();
        match &self.global {
            Global::Absent => return (problems, Some(path)),
            Global::NoStore => problems.push(format!(
                "pnpm may put a store inside the project. To prevent it, add this line to {file}: \
                 storeDir: {}",
                path.display()
            )),
            Global::Unknown(why) => problems.push(format!(
                "pnpm may put a store inside the project: cannot tell which store {file} sets, {why}"
            )),
            Global::Store(_) => {}
        }
        (problems, None)
    }

    /// Write the generated config directory for one invocation.
    pub fn config_home(&self, store: &Path, at: PathBuf) -> std::io::Result<ConfigHome> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&at)?;
        let home = ConfigHome(at);
        // A JSON string is a YAML double-quoted one.
        let value = serde_json::to_string(&store.to_string_lossy())?;
        std::fs::write(home.0.join("config.yaml"), format!("storeDir: {value}\n"))?;
        // Always linked: pnpm accepts a dangling link, and a login made while
        // the run is live is then seen, as it would be without the redirect.
        if let Some(dir) = &self.config_dir {
            std::os::unix::fs::symlink(dir.join("auth.ini"), home.0.join("auth.ini"))?;
        }
        Ok(home)
    }
}

/// One invocation's generated `PNPM_CONFIG_HOME`, removed with it. Never shared
/// between runs: a config command in one would change the store under another.
pub struct ConfigHome(PathBuf);

impl ConfigHome {
    pub const VAR: &'static str = "PNPM_CONFIG_HOME";

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Leave the directory behind, for a run whose end was not confirmed:
    /// something of it may still be running and read it.
    pub fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for ConfigHome {
    fn drop(&mut self) {
        // Removes the `auth.ini` link, never what it points at.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writable_roots::test_host::FakeHost;

    const CONFIG: &str = "/home/dev/.config/pnpm/config.yaml";
    const STORE: &str = "/home/dev/.local/share/pnpm/store";
    const LOCKS: &str = "/run/user/1000/pnpm-store-operation-locks-1000";

    fn host() -> FakeHost {
        FakeHost::new().var("HOME", "/home/dev")
    }

    fn with_runtime(mode: u32) -> FakeHost {
        host()
            .var("XDG_RUNTIME_DIR", "/run/user/1000")
            .owned("/run/user/1000", mode)
    }

    fn settle(host: &FakeHost, roots: &[&str], tmp: bool) -> (Vec<String>, Option<PathBuf>) {
        let needs = Needs::discover(host);
        let (problems, store) = needs.settle(|p| roots.iter().any(|root| p.starts_with(root)), tmp);
        (problems, store.map(Path::to_path_buf))
    }

    #[test]
    fn a_default_store_with_no_global_config_is_supplied() {
        assert_eq!(
            settle(&host(), &[STORE], true),
            (Vec::new(), Some(PathBuf::from(STORE)))
        );
    }

    #[test]
    fn an_explicit_store_is_granted_and_never_replaced() {
        let env = host().var("pnpm_config_store_dir", "/srv/store");
        assert_eq!(store(&env), Store::Explicit("/srv/store".into()));
        assert_eq!(settle(&env, &["/srv/store"], true), (Vec::new(), None));

        let file = host().file(CONFIG, "# mine\nstoreDir: '/srv/b' # note\n");
        assert_eq!(store(&file), Store::Explicit("/srv/b".into()));
        let both = file.var("pnpm_config_store_dir", "~/c");
        assert_eq!(
            store(&both),
            Store::Explicit("/home/dev/c".into()),
            "the environment ranks above the global config"
        );
    }

    /// The operator's file is left alone, and the line to add is spelled out.
    #[test]
    fn a_global_config_without_a_store_is_reported_not_replaced() {
        let (problems, supplied) = settle(
            &host().file(CONFIG, "fetchRetries: 3\nnested:\n  storeDir: /no\n"),
            &[STORE],
            true,
        );
        assert_eq!(supplied, None);
        assert!(
            problems[0].ends_with(&format!("storeDir: {STORE}")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_global_config_that_cannot_be_read_plainly_is_not_guessed_at() {
        for text in [
            "{storeDir: /srv/a}",
            "storeDir: |\n  /srv/a",
            "storeDir: /srv/a\n  b",
            "storeDir: /srv/a\n\n  b",
            "storeDir: ~/a",
            "storeDir: ./a",
            "storeDir: ${NOPE}/a",
            "storeDir:",
        ] {
            let (problems, supplied) = settle(&host().file(CONFIG, text), &[STORE], true);
            assert_eq!(supplied, None, "{text}");
            assert!(problems[0].contains("cannot tell"), "{text}: {problems:?}");
        }
    }

    #[test]
    fn the_operators_own_config_home_is_where_the_global_config_is_looked_for() {
        let host = host()
            .var("PNPM_CONFIG_HOME", "/srv/pnpm-config")
            .file("/srv/pnpm-config/config.yaml", "storeDir: ${HOME}/s\n");
        assert_eq!(store(&host), Store::Explicit("/home/dev/s".into()));
    }

    #[test]
    fn nothing_is_supplied_for_a_store_the_run_cannot_write() {
        let (problems, supplied) = settle(&host(), &[], true);
        assert_eq!(supplied, None);
        assert!(problems[0].contains(STORE), "{problems:?}");
    }

    #[test]
    fn the_lock_follows_pnpms_rule_for_the_runtime_directory() {
        assert_eq!(lock(&with_runtime(0o700)), Lock::Runtime(LOCKS.into()));
        let tmp = Lock::Tmp("/tmp/pnpm-store-operation-locks-1000".into());
        assert_eq!(lock(&host()), tmp, "unset");
        assert_eq!(lock(&with_runtime(0o777)), tmp, "others can write");
        assert_eq!(lock(&with_runtime(0o500)), tmp, "not writable");
        assert_eq!(
            lock(&host().var("XDG_RUNTIME_DIR", "/run/user/1000")),
            tmp,
            "another user's"
        );
        assert_eq!(
            lock(&with_runtime(0o700).link(LOCKS, "/srv/elsewhere")),
            Lock::Refused(LOCKS.into())
        );
    }

    /// The lock is needed whatever the store, so it is reported on its own.
    #[test]
    fn a_missing_lock_is_reported_apart_from_the_store() {
        let (problems, supplied) = settle(&with_runtime(0o700), &[STORE], true);
        assert!(problems[0].contains(LOCKS), "{problems:?}");
        assert!(supplied.is_some());
        let (problems, _) = settle(&host(), &[STORE], false);
        assert!(problems[0].contains("/tmp/pnpm-store"), "{problems:?}");
        let (problems, _) = settle(&host(), &[STORE, "/tmp"], false);
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn the_generated_home_names_the_store_and_goes_with_the_run() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let mut needs = Needs::discover(&host());
        needs.config_dir = Some(base.join("real"));
        std::fs::create_dir_all(base.join("real")).expect("real");
        std::fs::write(base.join("real/auth.ini"), "token").expect("auth");
        let home = needs
            .config_home(Path::new("/srv/a \"b\""), base.join("run"))
            .expect("home");
        let read = |name: &str| std::fs::read_to_string(home.path().join(name)).expect(name);
        assert_eq!(read("config.yaml"), "storeDir: \"/srv/a \\\"b\\\"\"\n");
        assert_eq!(read("auth.ini"), "token");
        drop(home);
        assert!(!base.join("run").exists());
        assert!(base.join("real/auth.ini").exists(), "the target stays");
    }
}
