//! Who sent a broker packet, and which run it belongs to.
//!
//! The broker serves callers inside sandboxes that can reach its socket path,
//! so the path proves nothing. Every authority-bearing packet carries the
//! kernel's pidfd for the task that sent it (`SO_PASSPIDFD`, delivered as
//! `SCM_PIDFD`), attached at `sendmsg` time. A connected socket handed to
//! another process therefore speaks with the identity of whoever sends on
//! it, never of whoever connected; `SO_PEERCRED` and `SO_PEERPIDFD` name the
//! connector and are not used.
//!
//! The sender is then walked up its parent chain to a keeper this process
//! registered. A keeper is hrafnar's own child and is not reaped while
//! registered, so its pid cannot be reused: pid equality with a registered
//! keeper is identity. Every other hop is pinned by a pidfd, and each edge is
//! re-read after the parent is pinned, so a parent that exits mid-walk (whose
//! child is then reparented) is caught rather than trusted under a reused
//! pid. Keepers are subreapers, so an orphan stays under its run's keeper.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use crate::process::{pidfd_open, stat_ppid_start};

/// `SO_PASSPIDFD` and `SCM_PIDFD` from `asm-generic/socket.h` (Linux 6.5).
const SO_PASSPIDFD: libc::c_int = 76;
const SCM_PIDFD: libc::c_int = 4;

/// How far up the parent chain a sender may sit below its keeper. Far beyond
/// any real sandbox nesting; a bound so a pathological chain cannot hold the
/// broker.
const MAX_DEPTH: usize = 128;

/// Ask the kernel to attach the sender's pidfd to every packet received on
/// `fd`. Set before any packet can be queued, or an early packet arrives
/// without one and is refused.
pub fn pass_pidfds(fd: RawFd) -> io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: setsockopt with a pointer to a local int of the stated size.
    let ret = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            SO_PASSPIDFD,
            (&raw const on).cast(),
            socklen(size_of::<libc::c_int>()),
        )
    };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn socklen(n: usize) -> libc::socklen_t {
    libc::socklen_t::try_from(n).expect("a small struct size fits socklen_t")
}

/// One received packet, the pidfd of the task that sent it, and any
/// descriptors it passed (`SCM_RIGHTS`), owned so that whatever the
/// protocol does not take is closed when the packet drops.
pub struct Packet {
    pub bytes: Vec<u8>,
    pub sender: OwnedFd,
    pub fds: Vec<OwnedFd>,
}

/// Why a packet was not accepted. Every variant refuses the packet; the
/// connection may or may not continue, which is the caller's policy.
#[derive(Debug)]
pub enum RecvError {
    /// The peer closed the connection.
    Closed,
    /// Nothing queued on a non-blocking socket.
    WouldBlock,
    /// The packet was larger than the buffer, so part of it was discarded.
    Truncated,
    /// The kernel attached no sender pidfd, or its control data was cut.
    NoCredentials,
    Io(io::Error),
}

/// Receive one packet of at most `max` bytes. Every descriptor that arrived
/// is owned before any check can refuse the packet, so a refused one closes
/// them all; they are close-on-exec, so none leaks into a child by accident.
pub fn recv_packet(fd: RawFd, max: usize) -> Result<Packet, RecvError> {
    let mut buf = vec![0u8; max];
    // Room for the pidfd plus the stdio a request passes and more, aligned
    // for cmsghdr. A packet whose control data does not fit is refused.
    let mut control = [0u64; 32];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: zeroed msghdr is a valid empty header; fields set below.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = size_of_val(&control);
    // SAFETY: msg points at live buffers for the duration of the call.
    let n = unsafe { libc::recvmsg(fd, &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        let err = io::Error::last_os_error();
        return Err(if err.kind() == io::ErrorKind::WouldBlock {
            RecvError::WouldBlock
        } else {
            RecvError::Io(err)
        });
    }
    let (sender, fds) = take_control(&msg);
    if n == 0 {
        // A zero-length read is end of stream: the protocol never sends an
        // empty packet.
        return Err(RecvError::Closed);
    }
    if msg.msg_flags & libc::MSG_TRUNC != 0 {
        return Err(RecvError::Truncated);
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(RecvError::NoCredentials);
    }
    let Some(sender) = sender else {
        return Err(RecvError::NoCredentials);
    };
    buf.truncate(n.unsigned_abs());
    Ok(Packet {
        bytes: buf,
        sender,
        fds,
    })
}

/// The sender pidfd and the passed descriptors from a received header, every
/// one owned at once. A second pidfd is closed.
fn take_control(msg: &libc::msghdr) -> (Option<OwnedFd>, Vec<OwnedFd>) {
    let mut sender = None;
    let mut fds = Vec::new();
    // SAFETY: walking the control buffer recvmsg filled, with the libc
    // macros that bound every step by msg_controllen.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(msg);
        while !cmsg.is_null() {
            let header = &*cmsg;
            let data = libc::CMSG_DATA(cmsg);
            let payload = header.cmsg_len as usize - (data as usize - cmsg as usize);
            let count = payload / size_of::<RawFd>();
            if header.cmsg_level == libc::SOL_SOCKET
                && (header.cmsg_type == SCM_PIDFD || header.cmsg_type == libc::SCM_RIGHTS)
            {
                for i in 0..count {
                    let raw = std::ptr::read_unaligned(data.cast::<RawFd>().add(i));
                    let owned = OwnedFd::from_raw_fd(raw);
                    if header.cmsg_type == libc::SCM_RIGHTS {
                        fds.push(owned);
                    } else if sender.is_none() {
                        sender = Some(owned);
                    }
                    // A second pidfd drops, and closes, here.
                }
            }
            cmsg = libc::CMSG_NXTHDR(msg, cmsg);
        }
    }
    (sender, fds)
}

/// The pid a pidfd refers to, in this process's pid namespace, or `None` once
/// the process has exited and been reaped.
pub fn pidfd_pid(pidfd: &OwnedFd) -> Option<u32> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd())).ok()?;
    let line = info.lines().find_map(|l| l.strip_prefix("Pid:"))?;
    // `-1` once reaped, `0` when not visible from this namespace.
    let pid: i64 = line.trim().parse().ok()?;
    u32::try_from(pid).ok().filter(|&p| p > 0)
}

/// What the walk does at one parent pid.
pub enum Step<K> {
    /// A registered, unreaped keeper: the sender belongs to its run.
    Keeper(K),
    /// A boundary the sender may not climb past.
    Refuse(&'static str),
    /// Neither: keep climbing.
    Climb,
}

/// Walk `sender` up its parent chain until `classify` names a keeper or a
/// boundary. `classify` answers `Keeper` only for keepers that are
/// registered and not yet reaped, which is what makes a pid match an
/// identity. Any doubt refuses.
pub fn walk_to_keeper<K>(
    sender: OwnedFd,
    classify: impl Fn(u32) -> Step<K>,
) -> Result<K, &'static str> {
    let mut current = sender;
    for _ in 0..MAX_DEPTH {
        let Some(pid) = pidfd_pid(&current) else {
            return Err("the sender exited");
        };
        let Some((parent, _)) = stat_ppid_start(pid) else {
            return Err("the sender's parent could not be read");
        };
        // The /proc read named the pinned process only if the pidfd still
        // refers to that pid now.
        if pidfd_pid(&current) != Some(pid) {
            return Err("the sender exited during the check");
        }
        match classify(parent) {
            Step::Keeper(keeper) => {
                // Re-read the edge: had the parent exited, the process would
                // have been reparented and would now name a different parent.
                if stat_ppid_start(pid).map(|(p, _)| p) != Some(parent)
                    || pidfd_pid(&current) != Some(pid)
                {
                    return Err("the sender's parent changed during the check");
                }
                return Ok(keeper);
            }
            Step::Refuse(why) => return Err(why),
            Step::Climb => {}
        }
        if parent <= 1 {
            return Err("the sender does not belong to a run of this hrafnar");
        }
        let Ok(parent_fd) = pidfd_open(parent) else {
            return Err("the sender's parent exited during the check");
        };
        // Both ends pinned; the edge holds only if the child still names
        // this parent and both are still the processes first observed.
        if stat_ppid_start(pid).map(|(p, _)| p) != Some(parent)
            || pidfd_pid(&current) != Some(pid)
            || pidfd_pid(&parent_fd) != Some(parent)
        {
            return Err("the sender's parent changed during the check");
        }
        current = parent_fd;
    }
    Err("the sender is too deep below any run")
}

#[cfg(test)]
#[path = "peer_tests.rs"]
mod tests;
