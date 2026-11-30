use super::*;

fn seqpacket_pair() -> (OwnedFd, OwnedFd) {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: socketpair fills both descriptors, which we then own.
    let ret = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    assert_eq!(ret, 0, "socketpair: {}", io::Error::last_os_error());
    // SAFETY: fresh descriptors from socketpair.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

fn send(fd: &OwnedFd, bytes: &[u8]) {
    // SAFETY: send from a live slice.
    let n = unsafe { libc::send(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), 0) };
    assert_eq!(usize::try_from(n).ok(), Some(bytes.len()));
}

fn own_pid() -> u32 {
    std::process::id()
}

/// The basic contract: a packet arrives whole with the sender's pidfd.
#[test]
fn a_packet_carries_its_senders_pidfd() {
    let (server, client) = seqpacket_pair();
    pass_pidfds(server.as_raw_fd()).expect("SO_PASSPIDFD");
    send(&client, b"hello");
    let packet = recv_packet(server.as_raw_fd(), 64).expect("packet");
    assert_eq!(packet.bytes, b"hello");
    assert_eq!(pidfd_pid(&packet.sender), Some(own_pid()));
}

/// Without SO_PASSPIDFD there is nothing to authenticate, so the packet is
/// refused rather than attributed to anyone.
#[test]
fn a_packet_without_credentials_is_refused() {
    let (server, client) = seqpacket_pair();
    send(&client, b"hello");
    assert!(matches!(
        recv_packet(server.as_raw_fd(), 64),
        Err(RecvError::NoCredentials)
    ));
}

/// A packet larger than the buffer lost bytes; acting on the remainder would
/// act on a different request.
#[test]
fn a_truncated_packet_is_refused() {
    let (server, client) = seqpacket_pair();
    pass_pidfds(server.as_raw_fd()).expect("SO_PASSPIDFD");
    send(&client, &[b'x'; 100]);
    assert!(matches!(
        recv_packet(server.as_raw_fd(), 10),
        Err(RecvError::Truncated)
    ));
}

#[test]
fn a_closed_peer_reads_as_closed() {
    let (server, client) = seqpacket_pair();
    pass_pidfds(server.as_raw_fd()).expect("SO_PASSPIDFD");
    drop(client);
    assert!(matches!(
        recv_packet(server.as_raw_fd(), 64),
        Err(RecvError::Closed)
    ));
}

/// The transfer case: a process that did not connect sends on an inherited
/// connected socket. The credential names the sender, not the connector, so
/// a handed-over socket carries no authority of its own.
#[test]
fn a_packet_sent_by_a_forked_child_names_the_child() {
    let (server, client) = seqpacket_pair();
    pass_pidfds(server.as_raw_fd()).expect("SO_PASSPIDFD");
    // SAFETY: the child only calls async-signal-safe send and _exit.
    let child = unsafe { libc::fork() };
    assert!(child >= 0, "fork failed");
    if child == 0 {
        let bytes = b"from the child";
        // SAFETY: async-signal-safe calls only.
        unsafe {
            libc::send(client.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), 0);
            libc::_exit(0);
        }
    }
    let packet = recv_packet(server.as_raw_fd(), 64).expect("packet");
    let child = u32::try_from(child).expect("child pid");
    // The child may already have exited; then its pidfd reads as reaped or
    // zombie. While unreaped it still names the child's pid.
    assert_eq!(pidfd_pid(&packet.sender), Some(child));
    assert_ne!(Some(own_pid()), pidfd_pid(&packet.sender));
    let mut status = 0;
    // SAFETY: reap our own child.
    unsafe { libc::waitpid(i32::try_from(child).expect("pid"), &raw mut status, 0) };
}

/// Descriptors smuggled with SCM_RIGHTS are closed, not kept, and do not
/// displace the sender's pidfd.
#[test]
fn passed_descriptors_are_closed_and_the_pidfd_still_arrives() {
    let (server, client) = seqpacket_pair();
    pass_pidfds(server.as_raw_fd()).expect("SO_PASSPIDFD");
    let (planted, _keep) = seqpacket_pair();
    let bytes = b"with a planted fd";
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    let mut control = [0u64; 4];
    // SAFETY: building one SCM_RIGHTS cmsg in a local, aligned buffer.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(4) as usize;
        let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(4) as usize;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), planted.as_raw_fd());
        let n = libc::sendmsg(client.as_raw_fd(), &raw const msg, 0);
        assert!(n > 0, "sendmsg: {}", io::Error::last_os_error());
    }
    let packet = recv_packet(server.as_raw_fd(), 64).expect("packet");
    assert_eq!(packet.bytes, bytes);
    assert_eq!(pidfd_pid(&packet.sender), Some(own_pid()));
}

/// The walk ends at the first registered keeper above the sender. Here the
/// test process stands in for a sandboxed caller and its parent for the
/// keeper.
fn keeper_at<K: Copy>(at: u32, keeper: K) -> impl Fn(u32) -> Step<K> {
    move |pid| {
        if pid == at {
            Step::Keeper(keeper)
        } else {
            Step::Climb
        }
    }
}

#[test]
fn the_walk_finds_the_registered_ancestor() {
    let (parent, _) = stat_ppid_start(own_pid()).expect("own stat");
    let sender = pidfd_open(own_pid()).expect("own pidfd");
    let found = walk_to_keeper(sender, keeper_at(parent, "keeper"));
    assert_eq!(found, Ok("keeper"));
}

/// A boundary stops the walk even with a registered keeper above it: a
/// closed run's tree must not climb into anything wider.
#[test]
fn a_boundary_stops_the_walk_before_a_keeper_above_it() {
    let (parent, _) = stat_ppid_start(own_pid()).expect("own stat");
    let Some((grandparent, _)) = stat_ppid_start(parent) else {
        return;
    };
    let sender = pidfd_open(own_pid()).expect("own pidfd");
    let found = walk_to_keeper(sender, |pid| {
        if pid == parent {
            Step::Refuse("closed")
        } else if pid == grandparent {
            Step::Keeper(())
        } else {
            Step::Climb
        }
    });
    assert_eq!(found, Err("closed"));
}

/// A grandparent works the same way: the walk climbs through pinned hops.
#[test]
fn the_walk_climbs_more_than_one_hop() {
    let (parent, _) = stat_ppid_start(own_pid()).expect("own stat");
    let Some((grandparent, _)) = stat_ppid_start(parent) else {
        return;
    };
    if grandparent <= 1 {
        return;
    }
    let sender = pidfd_open(own_pid()).expect("own pidfd");
    let found = walk_to_keeper(sender, keeper_at(grandparent, 7));
    assert_eq!(found, Ok(7));
}

/// A sender with no registered keeper above it belongs to no run here.
#[test]
fn a_sender_under_no_keeper_is_refused() {
    let sender = pidfd_open(own_pid()).expect("own pidfd");
    assert!(walk_to_keeper(sender, |_| Step::<()>::Climb).is_err());
}

/// A sender that has exited and been reaped cannot be placed in any tree.
#[test]
fn a_reaped_sender_is_refused() {
    // SAFETY: the child only calls _exit.
    let child = unsafe { libc::fork() };
    assert!(child >= 0, "fork failed");
    if child == 0 {
        // SAFETY: async-signal-safe.
        unsafe { libc::_exit(0) };
    }
    let pidfd = pidfd_open(u32::try_from(child).expect("pid")).expect("child pidfd");
    let mut status = 0;
    // SAFETY: reap our own child.
    unsafe { libc::waitpid(child, &raw mut status, 0) };
    assert_eq!(pidfd_pid(&pidfd), None);
    assert!(walk_to_keeper(pidfd, |_| Step::Keeper(())).is_err());
}
