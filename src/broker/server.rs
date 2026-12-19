//! The broker's listener, served by the outer hrafnar for as long as it runs.
//!
//! Callers register here by keeper pid (`Handle::register`) between the
//! keeper's spawn and its `go`, and leave the moment their harness exits:
//! a run that has stopped admits nothing, even while its keeper tears down,
//! and its entry is gone before the keeper is reaped, so a reused pid can
//! never match it.
//!
//! Admission is one gate, the `Lifecycle` scope tree. The broker owns a scope
//! under the command's root; each registered caller gets a scope under it (a
//! top-level run) or under the run's own request scope (a brokered run); each
//! request runs in a scope under its caller's. Closing any of them is one
//! locked transition that refuses spawn and keeper `go` for everything below:
//! a caller whose harness exits, a client that disconnects, a broker shutting
//! down. Each closure then interrupts the runs below it and, after a grace,
//! terminates their keepers.
//!
//! A request's drain permit is taken inside that same locked check and held
//! until its run is recorded, so `Settlement::settle` (awaited by the
//! invocation that registered the caller) never sees a caller empty while a
//! request it admitted is still running.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::unix::AsyncFd;

use super::peer::{self, Step};
use super::wire::{self, ClientPacket, Reply, Request};
use crate::supervisor::Lifecycle;

/// How deep brokered runs may nest below the operator's run.
pub const MAX_DEPTH: u32 = 4;
/// Brokered requests running at once in one outer hrafnar. Beyond it a
/// request is refused at once, never queued: a parent waiting on a queued
/// child could otherwise hold the slot its child needs.
const MAX_ACTIVE: usize = 8;
/// Connections still in their handshake at once.
const MAX_PENDING: usize = 16;
/// How long a client has to send its whole request.
const HANDSHAKE: Duration = Duration::from_secs(30);
/// How long a finished reply may take to reach a slow client.
const REPLY: Duration = Duration::from_secs(30);
/// How long a stopped run gets to end its turn and be recorded before its
/// keepers are terminated.
const GRACE: Duration = Duration::from_secs(30);
/// How long a settlement waits in all: the grace, then the teardown.
const SETTLE: Duration = Duration::from_secs(90);

/// Requests admitted for one caller and not yet settled.
#[derive(Default)]
struct Permits {
    count: AtomicUsize,
    settled: tokio::sync::Notify,
    /// A request of this caller ended without its process confirmed exited.
    /// Sticky: a drained count no longer proves nothing is left.
    unconfirmed: AtomicBool,
}

/// One admitted request, counted until dropped.
struct Permit(Arc<Permits>);

impl Drop for Permit {
    fn drop(&mut self) {
        // Dropped by a panic: the request's process was never seen to exit.
        // Marked before the count can reach zero, so no settlement reads
        // the drained count as settled.
        if std::thread::panicking() {
            self.0.unconfirmed.store(true, Ordering::SeqCst);
        }
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.settled.notify_waiters();
        }
    }
}

/// A registered caller: the run a sender belongs to.
pub struct Caller {
    /// 0 for a run the operator launched, one more per brokered level.
    pub depth: u32,
    /// The invocation that registered: the parent every command it relays
    /// records. Known at registration, before the harness can call.
    pub run_id: crate::sessions::handoff::RunId,
    /// The run this invocation recovers, if any: its handoff waits on this
    /// one, so it is part of the relayed command's lineage too.
    pub predecessor: Option<crate::sessions::handoff::RunId>,
    /// Its requests run under this scope; closing it closes them all.
    scope: Lifecycle,
    finish_data: Option<crate::data::DataDir>,
    permits: Arc<Permits>,
    /// The broker's own sticky flag (`Inner::unconfirmed`).
    broker_unconfirmed: Arc<AtomicBool>,
}

impl Caller {
    pub(crate) fn finish(&self) -> anyhow::Result<()> {
        let data = self.finish_data.as_ref().ok_or_else(|| {
            anyhow::anyhow!("finish requires a Claude Code invocation with a finish hook")
        })?;
        let launch = crate::launches::current()
            .ok_or_else(|| anyhow::anyhow!("this invocation has no launch"))?;
        let decision = crate::finish::Decision::lock(data, &self.run_id)?;
        anyhow::ensure!(!self.scope.stop_requested(), "this invocation is ending");
        decision.reserve(data, launch)
    }

    /// A request of this caller ended without its process confirmed exited:
    /// whatever it was may still admit nested launches, so neither this
    /// caller's settlement nor the broker's shutdown may claim it settled.
    pub fn exit_unconfirmed(&self) {
        self.permits.unconfirmed.store(true, Ordering::SeqCst);
        self.broker_unconfirmed.store(true, Ordering::SeqCst);
    }
}

/// Runs a request. The command writes to the caller's own stdio, passed in
/// the request; the `Reply` carries only what the broker has to add (a
/// relay failure) and the exit status. `Signals` yields each signal the
/// client passed on, for the command.
pub type Executor = Arc<
    dyn Fn(Request, Arc<Caller>, Lifecycle, Signals) -> Pin<Box<dyn Future<Output = Reply> + Send>>
        + Send
        + Sync,
>;

/// The signals a client passed on, in order.
pub type Signals = tokio::sync::mpsc::UnboundedReceiver<i32>;

/// The next signal the client passes on, or `None` once it has gone: its
/// socket closed or failed. Signal packets need no fresh walk to a keeper:
/// the connection's request was attributed by its hello, and a signal
/// reaches only the command that hello started.
async fn client_signal(conn: &AsyncFd<OwnedFd>) -> Option<i32> {
    loop {
        let packet = recv(conn).await.ok()?;
        if let Ok(ClientPacket::Signal(sig)) = serde_json::from_slice(&packet.bytes)
            && wire::FORWARDED.contains(&sig)
        {
            return Some(sig);
        }
    }
}

struct Inner {
    path: PathBuf,
    own_pid: u32,
    runs: Mutex<HashMap<u32, Arc<Caller>>>,
    /// The broker's own scope, under the command root.
    scope: Lifecycle,
    pending: AtomicUsize,
    active: AtomicUsize,
    /// Set on shutdown: transport I/O (handshakes, replies) stops at once.
    closing: tokio::sync::watch::Sender<bool>,
    /// Some request ended without its process confirmed exited, or its task
    /// panicked. Sticky for the broker's life.
    unconfirmed: Arc<AtomicBool>,
}

/// What a run needs of the broker: where it listens, and registration.
#[derive(Clone)]
pub struct Handle(Arc<Inner>);

/// Held by a run while it may call the broker. Dropping it removes the run
/// and closes its caller scope: nothing more is admitted below it.
pub struct Admission {
    inner: Arc<Inner>,
    pid: u32,
    caller: Arc<Caller>,
}

impl Drop for Admission {
    fn drop(&mut self) {
        {
            let mut runs = lock(&self.inner.runs);
            if runs
                .get(&self.pid)
                .is_some_and(|c| Arc::ptr_eq(c, &self.caller))
            {
                runs.remove(&self.pid);
            }
        }
        close(&self.caller.scope);
        if let Some(data) = &self.caller.finish_data {
            let _ = crate::finish::Decision::lock(data, &self.caller.run_id)
                .and_then(|decision| decision.ended());
        }
    }
}

/// What the invocation that registered a caller awaits before it returns:
/// every request that caller made, settled.
#[derive(Clone)]
pub struct Settlement(Arc<Caller>);

impl Settlement {
    /// Close the caller (if its harness has not already closed it) and wait
    /// until every request it made has been recorded, escalating as `close`
    /// does. False when they did not settle within the bound: something may
    /// still be running, which the invocation must report.
    pub async fn settle(&self) -> bool {
        close(&self.0.scope);
        let permits = &self.0.permits;
        let drained = async {
            loop {
                let notified = permits.settled.notified();
                if permits.count.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(SETTLE, drained).await.is_ok()
            && !permits.unconfirmed.load(Ordering::SeqCst)
    }

    /// Whether every request this caller made has settled positively, as it
    /// stands now. A drained count after an unconfirmed exit is not one.
    pub fn settled_now(&self) -> bool {
        let permits = &self.0.permits;
        permits.count.load(Ordering::SeqCst) == 0 && !permits.unconfirmed.load(Ordering::SeqCst)
    }
}

/// Close a scope and escalate: its runs are told to end their turns now,
/// and whatever is still running after the grace is terminated.
fn close(scope: &Lifecycle) {
    scope.request_stop();
    let scope = scope.clone();
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            tokio::time::sleep(GRACE).await;
            scope.terminate_scope();
        });
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Handle {
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// Register the run whose keeper is `keeper_pid`, running in
    /// `lifecycle`. Call between the keeper's spawn and its `go`, so nothing
    /// the run starts can call before it is known. The settlement is the
    /// invocation's to await.
    pub fn register(
        &self,
        keeper_pid: u32,
        depth: u32,
        run_id: &crate::sessions::handoff::RunId,
        predecessor: Option<&crate::sessions::handoff::RunId>,
        lifecycle: &Lifecycle,
        finish_data: Option<crate::data::DataDir>,
    ) -> (Admission, Settlement) {
        // A brokered run's requests nest under its own request scope, so
        // closing any ancestor closes them; a top-level run's sit under the
        // broker's scope, so shutdown closes them.
        let scope = if lifecycle.within(&self.0.scope) {
            lifecycle.scope()
        } else {
            self.0.scope.scope()
        };
        let caller = Arc::new(Caller {
            depth,
            run_id: run_id.clone(),
            predecessor: predecessor.cloned(),
            scope,
            finish_data,
            permits: Arc::new(Permits::default()),
            broker_unconfirmed: Arc::clone(&self.0.unconfirmed),
        });
        lock(&self.0.runs).insert(keeper_pid, Arc::clone(&caller));
        (
            Admission {
                inner: Arc::clone(&self.0),
                pid: keeper_pid,
                caller: Arc::clone(&caller),
            },
            Settlement(caller),
        )
    }

    /// Where the walk stops at one parent pid: a registered keeper, this
    /// process (the sender's chain reached hrafnar through an unregistered
    /// child of it, which is a closed run's keeper), or onwards.
    fn classify(&self, pid: u32) -> Step<Arc<Caller>> {
        if let Some(caller) = lock(&self.0.runs).get(&pid) {
            return Step::Keeper(Arc::clone(caller));
        }
        if pid == self.0.own_pid {
            return Step::Refuse("the run that sent this has ended");
        }
        Step::Climb
    }
}

/// The listener and its connections.
pub struct Broker {
    handle: Handle,
    accept: tokio::task::JoinHandle<()>,
    conns: Arc<tokio::sync::Mutex<tokio::task::JoinSet<()>>>,
    /// Dropped after `Broker`'s own drop has removed the socket.
    _claim: Claim,
}

fn sys(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Register a socket with the reactor.
pub(super) fn async_fd(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: the `OwnedFd` moves into the `AsyncFd` and is closed only when
    // it drops, so the descriptor stays open and names the same socket for
    // the `AsyncFd`'s whole life.
    unsafe { AsyncFd::register(fd) }.map_err(|e| io::Error::other(e.to_string()))
}

/// A socket path longer than `sun_path` holds. Typed, inside the
/// `io::Error` it travels in, so a broker that cannot start can say why
/// (`launches::RefusalDetail::SocketPathTooLong`).
#[derive(Debug)]
pub struct SocketPathTooLong(PathBuf);

impl std::fmt::Display for SocketPathTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "socket path too long: {}", self.0.display())
    }
}

impl std::error::Error for SocketPathTooLong {}

impl SocketPathTooLong {
    /// Whether `error`, anywhere in its chain, is this one.
    pub fn in_chain(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause.is::<Self>()
                || cause
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::get_ref)
                    .is_some_and(<dyn std::error::Error + Send + Sync>::is::<Self>)
        })
    }
}

fn sockaddr(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: zeroed sockaddr_un is valid; the path is copied in below.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).map_err(io::Error::other)?;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::other(SocketPathTooLong(path.to_path_buf())));
    }
    for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = libc::c_char::from_ne_bytes([*src]);
    }
    let len = size_of::<libc::sa_family_t>() + bytes.len() + 1;
    Ok((
        addr,
        libc::socklen_t::try_from(len).map_err(io::Error::other)?,
    ))
}

/// A fresh `SOCK_SEQPACKET` socket, close-on-exec, optionally non-blocking.
pub(super) fn seqpacket(nonblocking: bool) -> io::Result<OwnedFd> {
    let flags = libc::SOCK_SEQPACKET
        | libc::SOCK_CLOEXEC
        | if nonblocking { libc::SOCK_NONBLOCK } else { 0 };
    // SAFETY: plain socket call; the descriptor is ours to own.
    let fd = sys(unsafe { libc::socket(libc::AF_UNIX, flags, 0) })?;
    // SAFETY: a fresh descriptor nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(super) fn connect(fd: &OwnedFd, path: &Path) -> io::Result<()> {
    let (addr, len) = sockaddr(path)?;
    // SAFETY: addr is a valid sockaddr_un of length len.
    sys(unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), len) }).map(drop)
}

/// Send one packet, never raising SIGPIPE.
pub(super) fn send_raw(fd: &OwnedFd, bytes: &[u8]) -> io::Result<()> {
    // SAFETY: send from a live slice.
    let n = unsafe {
        libc::send(
            fd.as_raw_fd(),
            bytes.as_ptr().cast(),
            bytes.len(),
            libc::MSG_NOSIGNAL,
        )
    };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Send one packet passing `fds` with it (`SCM_RIGHTS`), never raising
/// SIGPIPE. The receiver gets its own copies; ours stay open.
pub(crate) fn send_with_fds(
    fd: &OwnedFd,
    bytes: &[u8],
    fds: &[std::os::fd::BorrowedFd<'_>],
) -> io::Result<()> {
    let raw: Vec<std::os::fd::RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    let payload = size_of_val(raw.as_slice());
    let payload_len = u32::try_from(payload).map_err(io::Error::other)?;
    // Aligned for cmsghdr, sized for the header and the descriptors.
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE(payload_len) } as usize;
    let mut control = vec![0u64; space.div_ceil(size_of::<u64>())];
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: zeroed msghdr is a valid empty header; fields set below.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if !raw.is_empty() {
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space;
        // SAFETY: the control buffer holds one header of CMSG_SPACE(payload)
        // bytes, aligned for cmsghdr; the descriptors are copied into it.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(payload_len) as usize;
            std::ptr::copy_nonoverlapping(
                raw.as_ptr(),
                libc::CMSG_DATA(cmsg).cast::<std::os::fd::RawFd>(),
                raw.len(),
            );
        }
    }
    // SAFETY: msg points at live buffers for the duration of the call.
    let n = unsafe { libc::sendmsg(fd.as_raw_fd(), &raw const msg, libc::MSG_NOSIGNAL) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// A broker's claim on its socket: `<socket>.lock` beside it, held with
/// `flock` from before the bind until the broker is gone. The kernel lets
/// go of it when its process dies, however it dies, so a claim nobody holds
/// is proof the socket is abandoned, in any pid namespace sharing the
/// directory, and at any point from the bind on (`sweep_dead`).
struct Claim {
    /// Holds the lock; closed when the claim drops.
    _file: std::fs::File,
    path: PathBuf,
    socket: PathBuf,
    /// Set once this broker has bound `socket`: until then the path is not
    /// its own, and whatever is there is left alone.
    bound: bool,
}

impl Claim {
    /// Create and lock the claim for `socket`. A sweep can take a claim in
    /// the moment between its creation and its lock and remove it, which
    /// would leave this one locking a file no path names; so the lock is
    /// checked to still be the file at the path, and taken again if not.
    fn take(socket: &Path) -> io::Result<Self> {
        let path = socket.with_extension("lock");
        loop {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            // SAFETY: flock on a descriptor we own.
            // On failure the claim is left for a later sweep: removing it
            // unlocked could pull it from under a sweep that holds it.
            sys(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) })?;
            if names(&path, &file) {
                return Ok(Self {
                    _file: file,
                    path,
                    socket: socket.to_path_buf(),
                    bound: false,
                });
            }
        }
    }
}

impl Drop for Claim {
    /// The socket first, the claim only once the socket is gone, so no
    /// socket is ever left without a claim beside it that a sweep can test.
    fn drop(&mut self) {
        if !self.bound || unlink_socket(&self.socket) {
            // Removed while still held, then let go as the descriptor closes.
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether `path` still names the file `file` has open.
fn names(path: &Path, file: &std::fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.metadata().is_ok_and(|held| {
        std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.dev() == held.dev() && m.ino() == held.ino())
    })
}

/// Remove `socket` if it is there; true once it is gone.
fn unlink_socket(socket: &Path) -> bool {
    match std::fs::remove_file(socket) {
        Ok(()) => true,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Remove what brokers in `dir` left behind. A broker removes its socket and
/// its claim when dropped, but a forced exit (`process::exit` on a second
/// stop signal) skips that, at any point from taking the claim on.
///
/// A claim (`<id>.lock`) is abandoned exactly when its lock can be taken;
/// then its socket, if any and if a Unix socket, is removed, and the claim
/// after it, only once the socket is gone, so no socket is ever left
/// without the claim that lets a later sweep test it. A socket with no
/// claim beside it is left alone. A claim taken in the moment between its
/// owner creating and locking it is removed before any socket exists, and
/// its owner, finding its lock no longer named, takes a new one before it
/// binds (`Claim::take`).
fn sweep_dead(dir: &Path) {
    use std::os::unix::fs::FileTypeExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let claim = entry.path();
        if claim.extension().is_none_or(|e| e != "lock")
            || !entry.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        let Ok(file) = std::fs::OpenOptions::new().write(true).open(&claim) else {
            continue;
        };
        // SAFETY: flock on a descriptor we own.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            continue;
        }
        // The lock is proof only for the file locked: if another sweep
        // removed it since it was opened, the path may now name a live
        // broker's new claim, which is not this one's to judge.
        if !names(&claim, &file) {
            continue;
        }
        let socket = claim.with_extension("sock");
        let gone = match std::fs::symlink_metadata(&socket) {
            Err(e) => e.kind() == io::ErrorKind::NotFound,
            Ok(meta) if meta.file_type().is_socket() => unlink_socket(&socket),
            // Not ours to remove: keep the claim, so nothing here changes.
            Ok(_) => false,
        };
        if gone {
            let _ = std::fs::remove_file(&claim);
        }
    }
}

/// A listening socket in `dir`, created private if missing, with its claim.
/// The socket path's length is checked before anything is created, so a
/// data directory too deep to serve from is refused without leaving a
/// `broker` directory behind. `sweep` clears dead brokers' leftovers first;
/// a probe (`Broker::probe`) skips it, since only a start needs the room.
fn listen(dir: &Path, sweep: bool) -> anyhow::Result<(AsyncFd<OwnedFd>, PathBuf, Claim)> {
    use std::os::unix::fs::DirBuilderExt;
    let path = dir.join(format!(
        "{}-{}.sock",
        std::process::id(),
        &crate::ids::generate_uuid()[..8]
    ));
    let (addr, len) = sockaddr(&path)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    if sweep {
        sweep_dead(dir);
    }
    let listener = seqpacket(true)?;
    // Before the bind: from the moment the socket has a name, its claim
    // tells a sweep it is live.
    let mut claim = Claim::take(&path)?;
    // SAFETY: addr is a valid sockaddr_un of length len.
    sys(unsafe { libc::bind(listener.as_raw_fd(), (&raw const addr).cast(), len) })?;
    // Bound, the socket is this broker's: a failure from here returns no
    // `Broker`, and the claim's drop removes the socket, then itself.
    claim.bound = true;
    let listening = (|| {
        // Before listen: an accepted socket inherits it, so no packet can
        // be queued without its sender's pidfd.
        peer::pass_pidfds(listener.as_raw_fd())?;
        // SAFETY: listen on a bound socket we own.
        sys(unsafe { libc::listen(listener.as_raw_fd(), 16) })?;
        async_fd(listener)
    })();
    Ok((listening?, path, claim))
}

impl Broker {
    /// Whether a broker could start in `dir`: everything `start` does up to
    /// listening, then let go at once, so a dry run answers for the real
    /// start. It serves nothing and sweeps nothing; it does create `dir`,
    /// since whether the directory can be made and bound in is the question.
    pub fn probe(dir: &Path) -> anyhow::Result<()> {
        listen(dir, false).map(drop)
    }

    /// Listen in `dir`, created private if missing, serving requests through
    /// `exec` in scopes under `lifecycle`.
    pub fn start(dir: &Path, lifecycle: &Lifecycle, exec: Executor) -> anyhow::Result<Broker> {
        let (listener, path, claim) = listen(dir, true)?;
        let own_pid = std::process::id();
        let handle = Handle(Arc::new(Inner {
            path,
            own_pid,
            runs: Mutex::new(HashMap::new()),
            scope: lifecycle.scope(),
            pending: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            closing: tokio::sync::watch::channel(false).0,
            unconfirmed: Arc::default(),
        }));
        let conns = Arc::new(tokio::sync::Mutex::new(tokio::task::JoinSet::new()));
        let accept = tokio::spawn(accept_loop(
            listener,
            handle.clone(),
            exec,
            Arc::clone(&conns),
        ));
        Ok(Broker {
            handle,
            accept,
            conns,
            _claim: claim,
        })
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// Close admission for everything brokered, in one transition, and wait
    /// (bounded) for what is running to end its turn and be recorded.
    /// True only when every request drained in time and each one's process
    /// was confirmed exited: then nothing relayed can still admit a launch.
    pub async fn shutdown(self) -> bool {
        close(&self.handle.0.scope);
        self.handle.0.closing.send_replace(true);
        self.accept.abort();
        let conns = Arc::clone(&self.conns);
        let unconfirmed = Arc::clone(&self.handle.0.unconfirmed);
        let drained = async move {
            let mut conns = conns.lock().await;
            while let Some(joined) = conns.join_next().await {
                if joined.is_err() {
                    unconfirmed.store(true, Ordering::SeqCst);
                }
            }
        };
        let drained = tokio::time::timeout(SETTLE, drained).await.is_ok();
        let _ = std::fs::remove_file(&self.handle.0.path);
        drained && !self.handle.0.unconfirmed.load(Ordering::SeqCst)
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.accept.abort();
        let _ = std::fs::remove_file(&self.handle.0.path);
    }
}

async fn accept_loop(
    listener: AsyncFd<OwnedFd>,
    handle: Handle,
    exec: Executor,
    conns: Arc<tokio::sync::Mutex<tokio::task::JoinSet<()>>>,
) {
    loop {
        let Ok(mut ready) = listener.readable().await else {
            return;
        };
        // SAFETY: accept4 on our listener; no peer address wanted.
        let fd = unsafe {
            libc::accept4(
                listener.get_ref().as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                ready.clear_ready();
            }
            continue;
        }
        // SAFETY: a fresh descriptor from accept4.
        let conn = unsafe { OwnedFd::from_raw_fd(fd) };
        if *handle.0.closing.borrow() || handle.0.pending.load(Ordering::SeqCst) >= MAX_PENDING {
            continue;
        }
        let Ok(conn) = async_fd(conn) else {
            continue;
        };
        let mut set = conns.lock().await;
        while let Some(joined) = set.try_join_next() {
            if joined.is_err() {
                handle.0.unconfirmed.store(true, Ordering::SeqCst);
            }
        }
        set.spawn(serve(conn, handle.clone(), Arc::clone(&exec)));
    }
}

async fn recv(conn: &AsyncFd<OwnedFd>) -> Result<peer::Packet, peer::RecvError> {
    loop {
        let mut ready = conn.readable().await.map_err(peer::RecvError::Io)?;
        match peer::recv_packet(conn.get_ref().as_raw_fd(), wire::MAX_PACKET) {
            Err(peer::RecvError::WouldBlock) => ready.clear_ready(),
            other => return other,
        }
    }
}

async fn send(conn: &AsyncFd<OwnedFd>, bytes: &[u8]) -> io::Result<()> {
    loop {
        let mut ready = conn.writable().await?;
        match send_raw(conn.get_ref(), bytes) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => ready.clear_ready(),
            other => return other,
        }
    }
}

/// The run a packet's sender belongs to.
async fn authenticate(handle: &Handle, sender: OwnedFd) -> Result<Arc<Caller>, String> {
    let handle = handle.clone();
    tokio::task::spawn_blocking(move || {
        peer::walk_to_keeper(sender, |pid| handle.classify(pid)).map_err(str::to_string)
    })
    .await
    .map_err(|e| format!("authentication failed: {e}"))?
}

/// Aborts its task when dropped.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Decrements a counter when dropped.
struct Count<'a>(&'a AtomicUsize);
impl<'a> Count<'a> {
    fn take(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}
impl Drop for Count<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Read and authenticate a whole request.
async fn handshake(
    conn: &AsyncFd<OwnedFd>,
    handle: &Handle,
) -> Result<(Request, Arc<Caller>), String> {
    // The descriptors the hello passed are owned by `packet` from here on, so
    // every refusal below closes them before the reply is sent.
    let packet = recv(conn).await.map_err(|e| format!("{e:?}"))?;
    let caller = authenticate(handle, packet.sender).await?;
    let hello = match serde_json::from_slice(&packet.bytes) {
        Ok(ClientPacket::Hello(hello)) => hello,
        _ => return Err("the request did not start with a hello".into()),
    };
    let Ok(stdio) = <[OwnedFd; wire::STDIO]>::try_from(packet.fds) else {
        return Err("the hello did not pass stdin, stdout and stderr".into());
    };
    Ok((Request { hello, stdio }, caller))
}

/// Resolves once the client has gone: its socket closed or failed.
async fn closed(conn: &AsyncFd<OwnedFd>) {
    while recv(conn).await.is_ok() {}
}

/// Resolves once the broker is shutting down.
async fn closing(handle: &Handle) {
    let mut closing = handle.0.closing.subscribe();
    let _ = closing.wait_for(|c| *c).await;
}

async fn reply(conn: &AsyncFd<OwnedFd>, handle: &Handle, reply: &Reply) {
    let sent = async {
        for packet in reply.packets() {
            if send(conn, &wire::encode(&packet)).await.is_err() {
                return;
            }
        }
        // Wait for the client to close first. Closing a Unix socket with
        // packets still unread resets the peer, which would turn a refusal
        // into ECONNRESET at the client.
        closed(conn).await;
    };
    tokio::select! {
        _ = tokio::time::timeout(REPLY, sent) => {}
        () = closing(handle) => {}
    }
}

async fn serve(conn: AsyncFd<OwnedFd>, handle: Handle, exec: Executor) {
    let shaken = {
        let _pending = Count::take(&handle.0.pending);
        tokio::select! {
            shaken = tokio::time::timeout(HANDSHAKE, handshake(&conn, &handle)) => shaken,
            () = closing(&handle) => return,
        }
    };
    let (request, caller) = match shaken {
        Ok(Ok(admitted)) => admitted,
        Ok(Err(why)) => return reply(&conn, &handle, &Reply::refused(&why)).await,
        Err(_) => {
            return reply(
                &conn,
                &handle,
                &Reply::refused("the request was not sent in time"),
            )
            .await;
        }
    };
    // A refused request drops the caller's stdio before replying, so the
    // broker never holds the caller's pipes while it waits on the client.
    if caller.depth >= MAX_DEPTH {
        drop(request);
        let why = format!("nested runs may go {MAX_DEPTH} levels deep");
        return reply(&conn, &handle, &Reply::refused(&why)).await;
    }
    let active = Count::take(&handle.0.active);
    if handle.0.active.load(Ordering::SeqCst) > MAX_ACTIVE {
        drop(active);
        drop(request);
        let why = format!("{MAX_ACTIVE} nested runs are already running");
        return reply(&conn, &handle, &Reply::refused(&why)).await;
    }
    // The request's scope, and its permit taken inside the locked check of
    // every scope above it: a caller that has ended, or a broker that is
    // shutting down, admits nothing, and one that ends after this point
    // still waits for this request to settle.
    let scope = caller.scope.scope();
    let permits = Arc::clone(&caller.permits);
    let Some(permit) = scope.admit(|| {
        permits.count.fetch_add(1, Ordering::SeqCst);
        Permit(Arc::clone(&permits))
    }) else {
        drop(request);
        return reply(
            &conn,
            &handle,
            &Reply::refused("the run that sent this has ended"),
        )
        .await;
    };
    // On a task of its own, so a panic in it is seen here, as an exit nobody
    // confirmed, rather than unwinding this task past its permit. Aborted
    // if this task is.
    let (signals, received) = tokio::sync::mpsc::unbounded_channel();
    let run = AbortOnDrop(tokio::spawn(exec(
        request,
        Arc::clone(&caller),
        scope.clone(),
        received,
    )));
    let run = async {
        let mut run = run;
        match (&mut run.0).await {
            Ok(reply) => reply,
            Err(_) => {
                caller.exit_unconfirmed();
                Reply::refused(
                    "the relayed command's task failed; its process may still be running",
                )
            }
        }
    };
    tokio::pin!(run);
    let mut gone = false;
    let result = loop {
        tokio::select! {
            result = &mut run => break result,
            signal = client_signal(&conn), if !gone => match signal {
                Some(sig) => {
                    let _ = signals.send(sig);
                }
                None => {
                    // The client is gone: end the turn so it is recorded,
                    // and let the run finish; nothing waits for the reply.
                    gone = true;
                    close(&scope);
                }
            },
        }
    };
    // Settled and recorded: release before any reply I/O, so a slow client
    // never holds its caller's settlement.
    drop(permit);
    drop(active);
    if !gone {
        reply(&conn, &handle, &result).await;
    }
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
