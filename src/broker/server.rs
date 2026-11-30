//! The broker's listener, served by the outer hrafnar for as long as it runs.
//!
//! Callers register here by keeper pid (`Handle::register`) between the
//! keeper's spawn and its `go`, and leave the moment their harness exits:
//! a run that has stopped admits nothing, even while its keeper tears down,
//! and its entry is gone before the keeper is reaped, so a reused pid can
//! never match it.
//!
//! Each connection is authenticated packet by packet (`peer`). A request runs
//! in its own `Lifecycle` scope: the client disconnecting (its process killed,
//! or its whole session torn down) stops that scope alone, and the run ends
//! its turn and is recorded as an interrupted one would be. `shutdown` closes
//! admission, stops every scope, and waits for every request to settle before
//! the outer reports its own verdict.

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
use super::policy::Delegation;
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

/// A registered caller: the run a sender belongs to.
pub struct Caller {
    pub delegation: Arc<Delegation>,
    /// 0 for a run the operator launched, one more per brokered level.
    pub depth: u32,
}

pub type Executor = Arc<
    dyn Fn(Request, Arc<Caller>, Lifecycle) -> Pin<Box<dyn Future<Output = Reply> + Send>>
        + Send
        + Sync,
>;

struct Inner {
    path: PathBuf,
    own_pid: u32,
    runs: Mutex<HashMap<u32, Arc<Caller>>>,
    open: AtomicBool,
    pending: AtomicUsize,
    active: AtomicUsize,
    scopes: Mutex<Vec<Lifecycle>>,
}

/// What a run needs of the broker: where it listens, and registration.
#[derive(Clone)]
pub struct Handle(Arc<Inner>);

/// Held by a run while it may call the broker; dropping it closes the run's
/// admission.
pub struct Admission {
    inner: Arc<Inner>,
    pid: u32,
    caller: Arc<Caller>,
}

impl Drop for Admission {
    fn drop(&mut self) {
        let mut runs = lock(&self.inner.runs);
        if runs
            .get(&self.pid)
            .is_some_and(|c| Arc::ptr_eq(c, &self.caller))
        {
            runs.remove(&self.pid);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Handle {
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// Register the run whose keeper is `keeper_pid`. Call between the
    /// keeper's spawn and its `go`, so nothing the run starts can call before
    /// it is known.
    pub fn register(&self, keeper_pid: u32, caller: Caller) -> Admission {
        let caller = Arc::new(caller);
        lock(&self.0.runs).insert(keeper_pid, Arc::clone(&caller));
        Admission {
            inner: Arc::clone(&self.0),
            pid: keeper_pid,
            caller,
        }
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

    fn still_registered(&self, caller: &Arc<Caller>) -> bool {
        lock(&self.0.runs).values().any(|c| Arc::ptr_eq(c, caller))
    }
}

/// The listener and its connections.
pub struct Broker {
    handle: Handle,
    accept: tokio::task::JoinHandle<()>,
    conns: Arc<tokio::sync::Mutex<tokio::task::JoinSet<()>>>,
}

fn sys(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Register a socket with the reactor.
fn async_fd(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: the `OwnedFd` moves into the `AsyncFd` and is closed only when
    // it drops, so the descriptor stays open and names the same socket for
    // the `AsyncFd`'s whole life.
    unsafe { AsyncFd::register(fd) }.map_err(|e| io::Error::other(e.to_string()))
}

fn sockaddr(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: zeroed sockaddr_un is valid; the path is copied in below.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).map_err(io::Error::other)?;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::other(format!(
            "socket path too long: {}",
            path.display()
        )));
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

impl Broker {
    /// Listen in `dir`, created private if missing, serving requests through
    /// `exec` in scopes of `lifecycle`.
    pub fn start(dir: &Path, lifecycle: Lifecycle, exec: Executor) -> anyhow::Result<Broker> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let own_pid = std::process::id();
        let path = dir.join(format!(
            "{own_pid}-{}.sock",
            &crate::ids::generate_uuid()[..8]
        ));
        let listener = seqpacket(true)?;
        let (addr, len) = sockaddr(&path)?;
        // SAFETY: addr is a valid sockaddr_un of length len.
        sys(unsafe { libc::bind(listener.as_raw_fd(), (&raw const addr).cast(), len) })?;
        // Before listen: an accepted socket inherits it, so no packet can be
        // queued without its sender's pidfd.
        peer::pass_pidfds(listener.as_raw_fd())?;
        // SAFETY: listen on a bound socket we own.
        sys(unsafe { libc::listen(listener.as_raw_fd(), 16) })?;
        let listener = async_fd(listener)?;
        let handle = Handle(Arc::new(Inner {
            path,
            own_pid,
            runs: Mutex::new(HashMap::new()),
            open: AtomicBool::new(true),
            pending: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            scopes: Mutex::new(Vec::new()),
        }));
        let conns = Arc::new(tokio::sync::Mutex::new(tokio::task::JoinSet::new()));
        let accept = tokio::spawn(accept_loop(
            listener,
            handle.clone(),
            lifecycle,
            exec,
            Arc::clone(&conns),
        ));
        Ok(Broker {
            handle,
            accept,
            conns,
        })
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// Close admission, stop every request's scope, and wait for each to
    /// end its turn and be recorded. Then the socket goes away.
    pub async fn shutdown(self) {
        self.handle.0.open.store(false, Ordering::SeqCst);
        self.accept.abort();
        for scope in lock(&self.handle.0.scopes).iter() {
            scope.request_stop();
        }
        let mut conns = self.conns.lock().await;
        while conns.join_next().await.is_some() {}
        let _ = std::fs::remove_file(&self.handle.0.path);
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
    lifecycle: Lifecycle,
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
        if !handle.0.open.load(Ordering::SeqCst)
            || handle.0.pending.load(Ordering::SeqCst) >= MAX_PENDING
        {
            continue;
        }
        let Ok(conn) = async_fd(conn) else {
            continue;
        };
        let mut set = conns.lock().await;
        while set.try_join_next().is_some() {}
        set.spawn(serve(
            conn,
            handle.clone(),
            lifecycle.clone(),
            Arc::clone(&exec),
        ));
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
    let first = recv(conn).await.map_err(|e| format!("{e:?}"))?;
    let caller = authenticate(handle, first.sender).await?;
    let hello = match serde_json::from_slice(&first.bytes) {
        Ok(ClientPacket::Hello(hello)) => hello,
        _ => return Err("the request did not start with a hello".into()),
    };
    if hello.prompt_bytes > wire::MAX_PROMPT {
        return Err("the prompt is too large".into());
    }
    let mut prompt = String::with_capacity(hello.prompt_bytes);
    while prompt.len() < hello.prompt_bytes {
        let packet = recv(conn).await.map_err(|e| format!("{e:?}"))?;
        let sender = authenticate(handle, packet.sender).await?;
        if !Arc::ptr_eq(&sender, &caller) {
            return Err("a prompt chunk came from another run".into());
        }
        match serde_json::from_slice(&packet.bytes) {
            Ok(ClientPacket::Prompt(chunk)) => prompt.push_str(&chunk),
            _ => return Err("expected a prompt chunk".into()),
        }
    }
    if prompt.len() != hello.prompt_bytes {
        return Err("the prompt was longer than announced".into());
    }
    Ok((Request { hello, prompt }, caller))
}

/// Resolves once the client has gone: its socket closed or failed.
async fn closed(conn: &AsyncFd<OwnedFd>) {
    loop {
        match recv(conn).await {
            Ok(_) => {}
            Err(_) => return,
        }
    }
}

async fn reply(conn: &AsyncFd<OwnedFd>, reply: &Reply) {
    let sent = async {
        for packet in reply.packets() {
            if send(conn, &wire::encode(&packet)).await.is_err() {
                return;
            }
        }
        // Wait for the client to close first. Closing a Unix socket with
        // packets still unread resets the peer, which would turn a refusal
        // sent before the prompt was read into ECONNRESET at the client.
        closed(conn).await;
    };
    let _ = tokio::time::timeout(REPLY, sent).await;
}

async fn serve(conn: AsyncFd<OwnedFd>, handle: Handle, lifecycle: Lifecycle, exec: Executor) {
    let shaken = {
        let _pending = Count::take(&handle.0.pending);
        tokio::time::timeout(HANDSHAKE, handshake(&conn, &handle)).await
    };
    let (request, caller) = match shaken {
        Ok(Ok(admitted)) => admitted,
        Ok(Err(why)) => return reply(&conn, &Reply::refused(&why)).await,
        Err(_) => return reply(&conn, &Reply::refused("the request was not sent in time")).await,
    };
    // Rechecked at admission: the caller's run may have ended during the
    // handshake, and hrafnar may be shutting down.
    if !handle.0.open.load(Ordering::SeqCst) {
        return reply(&conn, &Reply::refused("hrafnar is shutting down")).await;
    }
    if !handle.still_registered(&caller) {
        return reply(&conn, &Reply::refused("the run that sent this has ended")).await;
    }
    if caller.depth >= MAX_DEPTH {
        return reply(
            &conn,
            &Reply::refused(&format!("nested runs may go {MAX_DEPTH} levels deep")),
        )
        .await;
    }
    let active = Count::take(&handle.0.active);
    if handle.0.active.load(Ordering::SeqCst) > MAX_ACTIVE {
        drop(active);
        return reply(
            &conn,
            &Reply::refused(&format!("{MAX_ACTIVE} nested runs are already running")),
        )
        .await;
    }
    // Checked and registered under the lock `shutdown` stops scopes under:
    // either this scope is listed before shutdown walks the list, or this
    // sees admission closed.
    let scope = {
        let mut scopes = lock(&handle.0.scopes);
        handle.0.open.load(Ordering::SeqCst).then(|| {
            let scope = lifecycle.scope();
            scopes.push(scope.clone());
            scope
        })
    };
    let Some(scope) = scope else {
        return reply(&conn, &Reply::refused("hrafnar is shutting down")).await;
    };
    let run = exec(request, caller, scope.clone());
    tokio::pin!(run);
    let mut stopped = false;
    let result = loop {
        tokio::select! {
            result = &mut run => break result,
            () = closed(&conn), if !stopped => {
                // The client is gone. End the turn so it is recorded, then
                // let the run finish; nothing waits for the reply.
                stopped = true;
                scope.request_stop();
            }
        }
    };
    lock(&handle.0.scopes).retain(|s| !s.same(&scope));
    drop(active);
    if !stopped {
        reply(&conn, &result).await;
    }
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
