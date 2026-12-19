//! Shared Linux process identity and pidfd primitives. Membership of a
//! keeper tree and ownership of an interrupt target remain caller policies.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// How a reaped process ended, decoded once from its raw wait status. The
/// keeper's wire keeps the raw `i32` (a keeper can be a different build than
/// the `hrafnar` reading it, when the binary is replaced mid-run, and the raw
/// status is the most stable encoding); this is what `hrafnar` reasons over.
/// Forensics only: no runner classifies a turn by it, since opencode exits 130
/// on a clean SIGINT and maki 0 on a failed turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    /// Never ran, could not be reaped, or the keeper's report did not arrive.
    #[default]
    Unknown,
}

impl Exit {
    pub fn from_wait_status(raw: i32) -> Self {
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::ExitStatus::from_raw(raw);
        match (status.code(), status.signal()) {
            (Some(code), _) => Self::Code(code),
            (None, Some(sig)) => Self::Signal(sig),
            (None, None) => Self::Unknown,
        }
    }

    pub fn code(self) -> Option<i32> {
        match self {
            Self::Code(code) => Some(code),
            _ => None,
        }
    }

    pub fn success(self) -> bool {
        self == Self::Code(0)
    }

    pub fn is_signal(self) -> bool {
        matches!(self, Self::Signal(_))
    }

    /// The signal's name as the logs have always spelled it (`SIGINT`,
    /// `SIGKILL`, `SIGTERM`, else `signal N`).
    pub fn signal_name(self) -> Option<String> {
        match self {
            Self::Signal(sig) => Some(match sig {
                libc::SIGINT => "SIGINT".to_string(),
                libc::SIGKILL => "SIGKILL".to_string(),
                libc::SIGTERM => "SIGTERM".to_string(),
                other => format!("signal {other}"),
            }),
            _ => None,
        }
    }
}

/// Set each of `signals` back to its default action. `exec` keeps a signal
/// ignored, so one the process that started `hrafnar` ignored stays ignored
/// in everything below it until someone does this. One that cannot be set
/// (SIGKILL, SIGSTOP, the two glibc reserves) is skipped.
///
/// Async-signal-safe: a forked child may call it before its exec.
pub fn default_actions(signals: impl IntoIterator<Item = libc::c_int>) {
    for signal in signals {
        // SAFETY: installs no handler; only the action changes.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
}

/// Undo what whoever started this `hrafnar` left set that it cannot work
/// under. With SIGCHLD ignored the kernel reaps children itself, so no exit
/// status could be read; a blocked SIGINT or SIGTERM would never reach the
/// signal supervisor, which installs handlers but unblocks nothing (SIGHUP
/// likewise, which it takes as a SIGTERM unless ignored). Any other
/// ignored signal is kept: `nohup hrafnar` means it. Called before there is a
/// second thread, so every thread inherits the mask.
pub fn own_signals() {
    default_actions([libc::SIGCHLD]);
    // SAFETY: fills a set we own, then changes this thread's mask.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGCHLD] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

/// Whether `signal` is set to be ignored. A closed terminal's SIGHUP is a
/// stop like SIGTERM, but `nohup hrafnar` ignores it on purpose, and a
/// handler installed over that would undo what `nohup` was asked for.
pub fn ignored(signal: libc::c_int) -> bool {
    // SAFETY: a null new action only reads the current one into `old`.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut old) == 0
            && old.sa_sigaction == libc::SIG_IGN
    }
}

fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// The executable a keeper would exec for `program` in `cwd` under `path_env`
/// (the child's PATH; `/bin:/usr/bin` when it has none). One lookup for the
/// keeper and for `hrafnar message`'s check before it interrupts a turn, so
/// the check cannot pass a launch the keeper then refuses.
pub fn resolve_program(
    program: &std::ffi::OsStr,
    cwd: &std::path::Path,
    path_env: Option<&std::ffi::OsStr>,
) -> Result<std::path::PathBuf, String> {
    let as_path = std::path::Path::new(program);
    if program.as_encoded_bytes().contains(&b'/') {
        return Ok(if as_path.is_absolute() {
            as_path.to_path_buf()
        } else {
            cwd.join(as_path)
        });
    }
    let path = path_env.unwrap_or(std::ffi::OsStr::new("/bin:/usr/bin"));
    // which expands a leading ~ using the caller's home. Exec PATH has no
    // tilde expansion: make even empty and ~ components absolute under the
    // child cwd before asking its executable checker.
    let paths = std::env::join_paths(std::env::split_paths(path).map(|part| cwd.join(part)))
        .map_err(|e| e.to_string())?;
    which::which_in(program, Some(paths), cwd)
        .map_err(|e| format!("{}: {e}", program.to_string_lossy()))
}

pub fn pidfd_open(pid: u32) -> std::io::Result<OwnedFd> {
    let pid = libc::pid_t::try_from(pid).map_err(std::io::Error::other)?;
    // SAFETY: plain syscall; the returned descriptor is ours to own.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(last_error());
    }
    let fd = RawFd::try_from(fd).map_err(std::io::Error::other)?;
    // SAFETY: a fresh descriptor nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Whether the process behind `pidfd` has exited (its pidfd is readable). For
/// a multithreaded process that is when its last thread has exited, unlike its
/// leader's `/proc` state.
pub fn pidfd_exited(pidfd: &OwnedFd) -> bool {
    let mut pfd = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd we own, no timeout.
    let ret = unsafe { libc::poll(&mut pfd, 1, 0) };
    ret > 0 && pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
}

pub fn pidfd_signal(pidfd: &OwnedFd, sig: libc::c_int) -> std::io::Result<()> {
    // SAFETY: plain syscall on a pidfd we own; no siginfo.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if ret < 0 { Err(last_error()) } else { Ok(()) }
}

/// `pid`'s parent and start time, from `/proc/<pid>/stat`. `comm` may hold
/// spaces and parentheses, so fields are read after the last `)`: state is
/// field 3, ppid 4, starttime 22.
pub fn stat_ppid_start(pid: u32) -> Option<(u32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let ppid = fields.get(1)?.parse().ok()?;
    let start = fields.get(19)?.parse().ok()?;
    Some((ppid, start))
}

/// Compatibility observation predicate: true includes unknown observation,
/// because a permission/resource failure must not erase a live marker. Signals
/// require ProcessIdentity::pin instead. A zombie leader with other live threads
/// is not gone until its pidfd reports exit.
pub fn identity_alive(pid: u32, start: Option<u64>) -> bool {
    ProcessIdentity::recorded(pid, start).is_some_and(|identity| !identity.is_gone())
}

/// Process observation is separate from signalling authority. Unknown must
/// preserve markers and keep receipt waits alive, never authorize a signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    Alive,
    Gone,
    Unknown,
}

/// A process table identity, never a process-group selector. Historical starts
/// may be absent; such evidence proves only current existence, not non-reuse.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProcessIdentity {
    #[serde(deserialize_with = "deserialize_pid")]
    pid: std::num::NonZeroU32,
    start: Option<u64>,
}
fn deserialize_pid<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<std::num::NonZeroU32, D::Error> {
    let pid = <u32 as serde::Deserialize>::deserialize(d)?;
    checked_pid(pid)
        .ok_or_else(|| serde::de::Error::custom("process pid must be positive and fit pid_t"))
}
fn checked_pid(pid: u32) -> Option<std::num::NonZeroU32> {
    i32::try_from(pid).ok()?;
    std::num::NonZeroU32::new(pid)
}
impl ProcessIdentity {
    pub fn recorded(pid: u32, start: Option<u64>) -> Option<Self> {
        Some(Self {
            pid: checked_pid(pid)?,
            start,
        })
    }
    pub fn observe(pid: u32) -> Option<Self> {
        Self::recorded(pid, stat_ppid_start(pid).map(|(_, s)| s))
    }
    pub fn pid(self) -> u32 {
        self.pid.get()
    }
    pub fn presence(self) -> Presence {
        let fd = match pidfd_open(self.pid()) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Presence::Gone,
            Err(_) => return Presence::Unknown,
        };
        if pidfd_exited(&fd) {
            return Presence::Gone;
        }
        if let Some(expected) = self.start {
            let Some((_, start)) = stat_ppid_start(self.pid()) else {
                return if pidfd_exited(&fd) {
                    Presence::Gone
                } else {
                    Presence::Unknown
                };
            };
            if start != expected {
                return Presence::Gone;
            }
        }
        if pidfd_exited(&fd) {
            Presence::Gone
        } else {
            Presence::Alive
        }
    }
    pub fn is_gone(self) -> bool {
        self.presence() == Presence::Gone
    }
    /// Open first, verify the recorded start, then verify non-exit. The fd pins
    /// signalling authority; keeper membership/parentage remain caller policy.
    pub fn pin(self) -> std::io::Result<PinnedProcess> {
        let expected = self
            .start
            .ok_or_else(|| std::io::Error::other("recorded process start is unknown"))?;
        let fd = pidfd_open(self.pid())?;
        let (parent, start) = stat_ppid_start(self.pid())
            .ok_or_else(|| std::io::Error::other("process disappeared"))?;
        if expected != start || pidfd_exited(&fd) {
            return Err(std::io::Error::other("process identity changed or exited"));
        }
        Ok(PinnedProcess {
            identity: self,
            fd,
            parent,
        })
    }
}
pub struct PinnedProcess {
    identity: ProcessIdentity,
    fd: OwnedFd,
    parent: u32,
}
impl PinnedProcess {
    pub fn is_keeper_of(&self, owner: ProcessIdentity) -> bool {
        let pid = i32::try_from(self.identity.pid()).expect("validated positive pid");
        // SAFETY: reads process group membership, no memory access.
        let Ok(owner_pin) = owner.pin() else {
            return false;
        };
        self.parent == owner.pid()
            && unsafe { libc::getpgid(pid) } == pid
            && !pidfd_exited(&self.fd)
            && !pidfd_exited(&owner_pin.fd)
    }
    pub fn signal(&self, signal: libc::c_int) -> std::io::Result<()> {
        pidfd_signal(&self.fd, signal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_knows_its_parent_and_start_time() {
        // SAFETY: getppid has no failure mode.
        let parent = u32::try_from(unsafe { libc::getppid() }).expect("pid fits");
        let (ppid, start) = stat_ppid_start(std::process::id()).expect("own stat");
        assert_eq!(ppid, parent);
        assert!(start > 0);
    }

    #[test]
    fn recorded_identity_checks_start_time_and_legacy_existence() {
        let pid = std::process::id();
        let (_, start) = stat_ppid_start(pid).expect("own stat");
        assert!(identity_alive(pid, Some(start)));
        assert!(!identity_alive(pid, Some(start + 1)));
        assert!(identity_alive(pid, None));
        assert!(!identity_alive(u32::MAX, None));
    }

    #[test]
    fn unknown_starts_are_observation_only_and_zero_never_names_a_process() {
        let identity = ProcessIdentity::recorded(std::process::id(), None).expect("identity");
        assert_eq!(identity.presence(), Presence::Alive);
        assert!(
            identity.pin().is_err(),
            "existence is not signalling authority"
        );
        assert!(ProcessIdentity::recorded(0, None).is_none());
        assert!(ProcessIdentity::recorded(u32::MAX, None).is_none());
        assert!(
            serde_json::from_value::<ProcessIdentity>(serde_json::json!({"pid": 0, "start": null}))
                .is_err()
        );
    }

    #[test]
    fn wait_statuses_decode_into_one_exit() {
        assert_eq!(Exit::from_wait_status(7 << 8), Exit::Code(7));
        assert_eq!(
            Exit::from_wait_status(libc::SIGTERM),
            Exit::Signal(libc::SIGTERM)
        );
        assert_eq!(
            Exit::Signal(libc::SIGKILL).signal_name().as_deref(),
            Some("SIGKILL")
        );
        assert_eq!(Exit::Signal(6).signal_name().as_deref(), Some("signal 6"));
        assert!(Exit::Code(0).success() && !Exit::Unknown.success());
    }

    #[test]
    fn a_live_process_has_an_unexited_pidfd() {
        let fd = pidfd_open(std::process::id()).expect("own pidfd");
        assert!(!pidfd_exited(&fd));
    }
}
