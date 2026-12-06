//! The host-wide launch lock, `hrafnar.lock` in the temp directory. It spaces
//! out launches across every `hrafnar` on the host and is released once a
//! command's launches have fired, never held for a whole run, so one wedged
//! run cannot freeze the host's `hrafnar` traffic.

use anyhow::{Result, bail};
use std::fs::File;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;

/// Open (or create) the shared lock file safely. The lock lives on a shared,
/// world-writable path (`/tmp`), so:
/// - `O_NOFOLLOW` refuses to open through a symlink, defeating a planted-symlink
///   clobber that `File::create` (which follows symlinks and truncates) allowed;
/// - mode `0666` lets a second user open the pre-existing lock for the flock
///   (subject to umask), instead of failing on a first user's `0644`;
/// - no truncation - the file's contents are irrelevant to advisory locking, and
///   truncating would needlessly rewrite whatever is there.
pub fn open_lock_file(path: &Path) -> Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o666)
        .open(path)
        .map_err(|e| anyhow::anyhow!("failed to open lock file {}: {e}", path.display()))
}

/// Try once for the exclusive lock without waiting: `Ok(true)` when taken,
/// `Ok(false)` when another process holds it. For a waiter that has to stay
/// cancellable, which a blocking `flock` is not.
pub fn try_acquire(file: &File) -> Result<bool> {
    // SAFETY: flock on a descriptor we own.
    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        bail!("failed to acquire lock: {err}")
    }
}

/// Acquire an exclusive advisory lock on the given file.
/// If the lock is contested, prints a message and reports wait time.
/// Released when the file is dropped.
pub fn acquire_blocking(file: &File) -> Result<()> {
    // Try non-blocking first
    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret == 0 {
        return Ok(());
    }

    // Check if it's actually contention
    let err = std::io::Error::last_os_error();
    if err.kind() != std::io::ErrorKind::WouldBlock {
        bail!("failed to acquire lock: {err}");
    }

    // Held through another open of the lock file: another hrafnar starting a
    // harness, or in the spacing after it started one. Said as observed, and
    // nothing more: the holder is not known, and several can come and go.
    eprintln!(
        "Waiting for the hrafnar launch lock (hrafnar launches on this host take it in turn, \
         each holding it for up to {}s after starting its harness)...",
        crate::timings::LAUNCH_SPACING.as_secs()
    );
    let start = std::time::Instant::now();

    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if ret != 0 {
        bail!(
            "failed to acquire lock: {}",
            std::io::Error::last_os_error()
        );
    }

    let elapsed = start.elapsed();
    eprintln!(
        "Acquired the hrafnar launch lock after waiting {:.1}s",
        elapsed.as_secs_f64()
    );
    Ok(())
}
