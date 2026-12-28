//! The host-wide launch lock. It spaces out launches across every `hrafnar` on
//! the host and is released once a command's launches have fired, never held
//! for a whole run, so one wedged run cannot freeze the host's `hrafnar`
//! traffic.

use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::supervisor::Lifecycle;

/// Where the lock is, for every launch on the host. Spelled out, not
/// `std::env::temp_dir()`: that follows `TMPDIR`, and two processes with
/// different values would take different locks and not be spaced at all. Not
/// the data directory either: that follows the environment too, is each
/// user's own, and one that cannot be written must not stop every launch.
const PATH: &str = "/tmp/hrafnar.lock";

/// Test seam: a lock file of their own for tests that run the built binary,
/// which would otherwise be spaced against each other and the operator's real
/// launches. Not a setting: anything that sets it leaves the host's spacing.
pub const TEST_PATH_ENV: &str = "HRAFNAR_TEST_LAUNCH_LOCK";

fn path_from(test: Option<std::ffi::OsString>) -> PathBuf {
    test.filter(|p| !p.is_empty())
        .map_or_else(|| PathBuf::from(PATH), PathBuf::from)
}

/// The hold on the launch lock. Dropping it releases the lock.
pub struct HostLock(#[allow(dead_code)] File);

impl HostLock {
    /// Take the lock, waiting for it if another launch holds it. `None` when
    /// `lifecycle` was told to stop first: the wait ends at once, and nothing
    /// is held.
    ///
    /// It belongs to the open file, so a process that takes it again without
    /// dropping its first hold waits on itself.
    pub async fn take(lifecycle: &Lifecycle) -> Result<Option<Self>> {
        Self::take_at(&path_from(std::env::var_os(TEST_PATH_ENV)), lifecycle).await
    }

    async fn take_at(path: &Path, lifecycle: &Lifecycle) -> Result<Option<Self>> {
        if lifecycle.stop_requested() {
            return Ok(None);
        }
        if let Some(lock) = Self::try_take(path)? {
            return Ok(Some(lock));
        }
        // Another hrafnar is starting a harness, or in the spacing after it
        // started one. Said as observed, and nothing more: the holder is not
        // known, and several can come and go.
        errln!(
            "Waiting for the hrafnar launch lock (hrafnar launches on this host take it in turn, \
             each holding it for up to {}s after starting its harness, or its own \
             --launch-spacing-secs)...",
            crate::timings::LAUNCH_SPACING.as_secs()
        );
        let start = std::time::Instant::now();
        let mut stop = lifecycle.subscribe();
        let stopped = async move {
            let _ = stop.wait_for(|s| *s).await;
        };
        tokio::pin!(stopped);
        // Polled, since a blocking `flock` cannot be given up.
        loop {
            tokio::select! {
                biased;
                () = &mut stopped => return Ok(None),
                () = tokio::time::sleep(crate::timings::LAUNCH_LOCK_POLL) => {}
            }
            if let Some(lock) = Self::try_take(path)? {
                errln!(
                    "Acquired the hrafnar launch lock after waiting {:.1}s",
                    start.elapsed().as_secs_f64()
                );
                return Ok(Some(lock));
            }
        }
    }

    /// Try once. `None` when the lock is held, or when what was locked is no
    /// longer the file at `path`: something cleaning the directory removed it
    /// in between, and a lock on it excludes nobody.
    fn try_take(path: &Path) -> Result<Option<Self>> {
        let failed = || format!("failed to take the launch lock {}", path.display());
        let file = open(path).with_context(failed)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e).with_context(failed),
        }
        let held = file.metadata().with_context(failed)?;
        match std::fs::symlink_metadata(path) {
            Ok(there) if (there.dev(), there.ino()) == (held.dev(), held.ino()) => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(failed),
        }
        // Locking leaves the file's times alone, and cleaners remove what has
        // not been touched for days, which would split the lock under its
        // holder. Best effort: another user's file refuses it.
        // SAFETY: a descriptor we own; a null `times` means now.
        unsafe { libc::futimens(file.as_raw_fd(), std::ptr::null()) };
        Ok(Some(Self(file)))
    }
}

/// Open the lock file, creating it if there is none. It is in a directory
/// every user shares, so:
/// - it is opened for reading, all `flock` needs: the file may belong to
///   another user, or `/tmp` be read-only in the caller's sandbox;
/// - an existing file is never opened with `O_CREAT`, which Linux refuses for
///   another user's file there (`fs.protected_regular`);
/// - a symlink is refused, and so is anything but a regular file.
fn open(path: &Path) -> Result<File> {
    // Each turn that fails means someone removed the file in between.
    for _ in 0..10 {
        match OpenOptions::new()
            .read(true)
            // Nonblocking, so opening a FIFO returns to be refused.
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => {
                if !file.metadata()?.is_file() {
                    bail!("not a regular file");
                }
                return Ok(file);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => create(path)?,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("it keeps disappearing")
}

/// Create the lock file, unless someone else just did. Made under another
/// name and linked into place, so it is never seen before every user can
/// read it, whatever the umask.
fn create(path: &Path) -> Result<()> {
    struct Remove(PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let id = crate::ids::try_generate_short_id()?;
    let staged = path.with_extension(format!("lock.{}.{id}", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)?;
    let staged = Remove(staged);
    file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
    match std::fs::hard_link(&staged.0, path) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path for one test's lock file, in a directory of its own.
    fn scratch() -> PathBuf {
        let id = crate::ids::try_generate_short_id().expect("id");
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(format!("lock-{id}"));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir.join("hrafnar.lock")
    }

    fn clean(path: &Path) {
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn the_path_is_fixed_unless_a_test_names_one() {
        assert_eq!(path_from(None), Path::new("/tmp/hrafnar.lock"));
        assert_eq!(path_from(Some("".into())), Path::new("/tmp/hrafnar.lock"));
        assert_eq!(path_from(Some("/t/l".into())), Path::new("/t/l"));
    }

    #[test]
    fn it_is_held_once_and_released_on_drop() {
        let path = scratch();
        let held = HostLock::try_take(&path).expect("take").expect("free");
        assert!(HostLock::try_take(&path).expect("take").is_none());
        drop(held);
        assert!(HostLock::try_take(&path).expect("take").is_some());
        let mode = std::fs::metadata(&path).expect("file").permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "any user can open it");
        let left = std::fs::read_dir(path.parent().expect("parent")).expect("dir");
        assert_eq!(left.count(), 1, "the staged file is gone");
        clean(&path);
    }

    #[test]
    fn a_lock_file_that_cannot_be_written_still_locks() {
        let path = scratch();
        std::fs::write(&path, "").expect("file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).expect("chmod");
        assert!(HostLock::try_take(&path).expect("take").is_some());
        clean(&path);
    }

    #[test]
    fn what_is_not_a_regular_file_is_refused() {
        let path = scratch();
        std::fs::create_dir(&path).expect("dir");
        assert!(HostLock::try_take(&path).is_err());
        std::fs::remove_dir(&path).expect("rmdir");
        std::os::unix::fs::symlink(path.with_extension("target"), &path).expect("symlink");
        assert!(HostLock::try_take(&path).is_err());
        clean(&path);
    }

    #[tokio::test]
    async fn a_stop_ends_the_wait_while_the_lock_is_held() {
        let path = scratch();
        let held = HostLock::try_take(&path).expect("take").expect("free");
        let lifecycle = Lifecycle::default();
        let waiter = tokio::spawn({
            let (path, lifecycle) = (path.clone(), lifecycle.clone());
            async move { HostLock::take_at(&path, &lifecycle).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        lifecycle.request_stop();
        let taken = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the wait ended")
            .expect("no panic");
        assert!(taken.expect("no error").is_none());
        drop(held);
        // And it takes nothing once stopped, free or not.
        let after = HostLock::take_at(&path, &lifecycle).await;
        assert!(after.expect("no error").is_none());
        clean(&path);
    }

    #[tokio::test]
    async fn a_waiter_follows_the_file_at_the_path() {
        let path = scratch();
        let _held = HostLock::try_take(&path).expect("take").expect("free");
        let waiter = tokio::spawn({
            let path = path.clone();
            async move { HostLock::take_at(&path, &Lifecycle::default()).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        std::fs::remove_file(&path).expect("remove");
        let taken = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("not parked on the removed file")
            .expect("no panic");
        assert!(taken.expect("no error").is_some());
        clean(&path);
    }
}
