//! What a brokered run executes outside any sandbox, and with what.
//!
//! A brokered run is launched host-side on behalf of a session that can
//! write some directories. Everything that runs before codex builds its
//! sandbox - codex itself, the `git` its rollout recorder runs, the `bwrap`
//! it probes for, and hrafnar's own `git_watch` - must be out of that
//! session's reach, and out of the reach of every session above it. So:
//!
//! - codex is its native binary, a static ELF (no program interpreter, so no
//!   loader or library to swap), launched directly. The npm entry point is a
//!   node script that finds that binary through module resolution; a
//!   brokered launch skips it and takes the binary from one of the two
//!   places the npm package puts it, under the package root. That
//!   installation, as a unit, must lie outside the host view: the union of
//!   the write views of every run above the child.
//! - `PATH` keeps only directories that pass the secure-path test: the
//!   directory and every component on the way to it, symlinks followed, are
//!   root-owned and writable by neither group nor others. Every `git` and
//!   `bwrap` on that `PATH` must pass it too. Whatever codex looks up
//!   host-side then comes from a root-protected tree, whatever its lookup
//!   rules. The run's tools inherit that `PATH`, so a nested run has no
//!   user-installed binaries.
//! - `LD_*` and `NODE_*` are removed, and `TMPDIR` is the caller's own, so
//!   the child's implicit temp root is exactly its caller's.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::git_watch::Git;

/// How a brokered codex launch runs host-side.
#[derive(Clone, Debug)]
pub struct HostLaunch {
    pub program: PathBuf,
    /// Overrides for the harness environment: `None` removes the variable.
    pub env: Vec<(OsString, Option<OsString>)>,
    pub git: Git,
}

/// The helpers codex and hrafnar look up by name before any sandbox exists.
const HELPERS: &[&str] = &["git", "bwrap"];

/// Root-owned and writable by neither group nor others. A symlink's own
/// mode means nothing; its owner and its target do.
fn protected(meta: &std::fs::Metadata) -> bool {
    meta.uid() == 0 && (meta.file_type().is_symlink() || meta.mode() & 0o022 == 0)
}

/// Whether every directory and symlink traversed reaching `path` is
/// protected, following each symlink to check what it names too.
pub fn secure(path: &Path) -> bool {
    secure_from(path, 0)
}

fn secure_from(path: &Path, hops: u8) -> bool {
    if !path.is_absolute() || hops > 16 {
        return false;
    }
    let mut current = PathBuf::from("/");
    if !std::fs::symlink_metadata(&current).is_ok_and(|m| protected(&m)) {
        return false;
    }
    for component in path.components().skip(1) {
        match component {
            Component::CurDir => continue,
            // `current` is always a resolved directory, so its parent is too.
            Component::ParentDir => {
                current.pop();
                continue;
            }
            Component::Normal(name) => {
                let next = current.join(name);
                let Ok(meta) = std::fs::symlink_metadata(&next) else {
                    return false;
                };
                if !protected(&meta) {
                    return false;
                }
                if meta.file_type().is_symlink() {
                    let Ok(target) = std::fs::read_link(&next) else {
                        return false;
                    };
                    let target = current.join(target);
                    if !secure_from(&target, hops + 1) {
                        return false;
                    }
                    let Ok(resolved) = std::fs::canonicalize(&target) else {
                        return false;
                    };
                    current = resolved;
                } else {
                    current = next;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// The `PATH` entries a brokered run keeps, canonical, in order.
fn trusted_path(path: &std::ffi::OsStr) -> Vec<PathBuf> {
    let mut kept: Vec<PathBuf> = Vec::new();
    for entry in std::env::split_paths(path) {
        if !entry.is_absolute() || !secure(&entry) {
            continue;
        }
        let Ok(canonical) = std::fs::canonicalize(&entry) else {
            continue;
        };
        if !kept.contains(&canonical) {
            kept.push(canonical);
        }
    }
    kept
}

/// Every helper on `path` must be protected all the way, whichever match a
/// lookup selects. Returns the first `git`, if any.
fn check_helpers(path: &[PathBuf]) -> Result<Option<PathBuf>, String> {
    let mut git = None;
    for dir in path {
        for name in HELPERS {
            let candidate = dir.join(name);
            if std::fs::symlink_metadata(&candidate).is_err() {
                continue;
            }
            if !secure(&candidate) {
                return Err(format!(
                    "{} is not protected from the sessions above the nested run",
                    candidate.display()
                ));
            }
            if *name == "git" && git.is_none() {
                git = std::fs::canonicalize(&candidate).ok();
            }
        }
    }
    Ok(git)
}

/// Whether `path` is a 64-bit little-endian ELF with no program interpreter.
pub fn is_static_elf(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let u16_at = |at: usize| {
        bytes
            .get(at..at + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u64_at = |at: usize| {
        bytes
            .get(at..at + 8)
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .map(u64::from_le_bytes)
    };
    // Magic, ELFCLASS64, ELFDATA2LSB.
    if bytes.get(..6) != Some(&[0x7f, b'E', b'L', b'F', 2, 1][..]) {
        return false;
    }
    let (Some(phoff), Some(phentsize), Some(phnum)) = (u64_at(0x20), u16_at(0x36), u16_at(0x38))
    else {
        return false;
    };
    let Ok(phoff) = usize::try_from(phoff) else {
        return false;
    };
    const PT_INTERP: u32 = 3;
    (0..usize::from(phnum)).all(|i| {
        let at = phoff + i * usize::from(phentsize);
        bytes
            .get(at..at + 4)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map(u32::from_le_bytes)
            .is_some_and(|kind| kind != PT_INTERP)
    })
}

/// The npm platform package and target for this machine.
fn platform() -> Option<(&'static str, &'static str)> {
    match std::env::consts::ARCH {
        "x86_64" => Some(("codex-linux-x64", "x86_64-unknown-linux-musl")),
        "aarch64" => Some(("codex-linux-arm64", "aarch64-unknown-linux-musl")),
        _ => None,
    }
}

/// A native codex binary, the directory holding everything it comes with,
/// and whether it was reached through the npm entry point.
struct Native {
    binary: PathBuf,
    unit: PathBuf,
    npm: bool,
}

/// `program` found on `PATH`, skipping every directory a run above the
/// child can write: a caller must not be able to put its own `codex` first.
fn find(program: &str, host_view: &[PathBuf]) -> Result<PathBuf, String> {
    if program.contains('/') {
        return Ok(PathBuf::from(program));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .filter(|dir| {
            let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            !host_view
                .iter()
                .any(|v| dir.starts_with(v) || v.starts_with(&dir))
        })
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| format!("cannot find {program} outside what a session above can write"))
}

/// The native codex binary behind `program`.
fn native_codex(program: &Path) -> Result<Native, String> {
    let canonical = std::fs::canonicalize(program)
        .map_err(|e| format!("cannot resolve {}: {e}", program.display()))?;
    if is_static_elf(&canonical) {
        let unit = canonical
            .parent()
            .map(Path::to_path_buf)
            .ok_or("codex has no directory")?;
        return Ok(Native {
            binary: canonical,
            unit,
            npm: false,
        });
    }
    // The npm entry point: ROOT/bin/codex.js beside ROOT/package.json.
    let root = canonical
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or("codex is neither a static binary nor the npm package")?;
    if canonical != root.join("bin").join("codex.js") || !root.join("package.json").is_file() {
        return Err(format!(
            "{} is neither a static codex binary nor the npm package's entry point",
            canonical.display()
        ));
    }
    let (package, triple) = platform().ok_or("no codex platform package for this machine")?;
    for candidate in [
        root.join("node_modules")
            .join("@openai")
            .join(package)
            .join("vendor")
            .join(triple)
            .join("bin")
            .join("codex"),
        root.join("vendor").join(triple).join("bin").join("codex"),
    ] {
        let Ok(binary) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if !binary.starts_with(&root) {
            return Err(format!("{} leaves the codex package", candidate.display()));
        }
        if !is_static_elf(&binary) {
            return Err(format!("{} is not a static binary", binary.display()));
        }
        return Ok(Native {
            binary,
            unit: root,
            npm: true,
        });
    }
    Err(format!(
        "the codex package at {} has no native binary for this machine",
        root.display()
    ))
}

/// Plan the host side of a brokered codex launch, or say why it cannot be
/// trusted. `program` is the codex command as configured, `host_view` every
/// path a run above the child can write, `tmpdir` the caller's.
pub fn plan(
    program: &str,
    host_view: &[PathBuf],
    tmpdir: Option<&Path>,
) -> Result<HostLaunch, String> {
    let Native { binary, unit, npm } = native_codex(&find(program, host_view)?)?;
    if let Some(view) = host_view
        .iter()
        .find(|v| unit.starts_with(v) || v.starts_with(&unit))
    {
        return Err(format!(
            "the codex installation at {} overlaps {}, which a run above it can write",
            unit.display(),
            view.display()
        ));
    }
    let path = trusted_path(&std::env::var_os("PATH").unwrap_or_default());
    let git = check_helpers(&path)?;
    let joined = std::env::join_paths(&path).map_err(|e| e.to_string())?;
    let mut env: Vec<(OsString, Option<OsString>)> = vec![("PATH".into(), Some(joined.clone()))];
    if let Some(tmpdir) = tmpdir {
        env.push(("TMPDIR".into(), Some(tmpdir.as_os_str().to_owned())));
    }
    for (key, _) in std::env::vars_os() {
        let text = key.to_string_lossy();
        if text.starts_with("LD_") || text.starts_with("NODE_") {
            env.push((key, None));
        }
    }
    // What the npm entry point would have set before exec'ing the binary.
    if npm {
        for key in [
            "CODEX_MANAGED_BY_BUN",
            "CODEX_MANAGED_BY_PNPM",
            "CODEX_MANAGED_BY_VITE_PLUS",
        ] {
            env.push((key.into(), None));
        }
        env.push(("CODEX_MANAGED_BY_NPM".into(), Some("1".into())));
        env.push((
            "CODEX_MANAGED_PACKAGE_ROOT".into(),
            Some(unit.as_os_str().to_owned()),
        ));
    }
    Ok(HostLaunch {
        program: binary,
        env,
        git: Git {
            program: git.map_or_else(|| "git".into(), PathBuf::into_os_string),
            path: Some(joined),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_directories_are_secure_and_home_is_not() {
        assert!(secure(Path::new("/usr/bin")));
        if let Some(home) = std::env::var_os("HOME") {
            assert!(!secure(Path::new(&home)));
        }
        assert!(!secure(Path::new("relative")));
    }

    /// A directory the user owns is never trusted host-side, however it is
    /// reached.
    #[test]
    fn a_user_owned_directory_is_not_secure() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(format!("host-{}", &crate::ids::generate_uuid()[..8]));
        std::fs::create_dir_all(&dir).expect("scratch");
        assert!(!secure(&dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn untrusted_path_entries_are_dropped() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
        let path = std::env::join_paths([
            PathBuf::from("/usr/bin"),
            PathBuf::from(&home).join(".cargo/bin"),
            PathBuf::from("relative/bin"),
        ])
        .expect("joined");
        let kept = trusted_path(&path);
        assert!(kept.iter().all(|p| secure(p)), "{kept:?}");
        assert!(!kept.iter().any(|p| p.starts_with(&home)), "{kept:?}");
    }

    #[test]
    fn a_dynamic_binary_is_not_static() {
        // The test binary itself is dynamically linked against the system
        // loader on this platform.
        let me = std::env::current_exe().expect("own exe");
        assert!(!is_static_elf(&me));
        assert!(!is_static_elf(Path::new("/nonexistent")));
    }
}
