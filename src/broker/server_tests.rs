use super::*;
use crate::broker::client;
use crate::broker::wire::Hello;
use std::sync::atomic::AtomicBool;

fn scratch() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-scratch")
        .join(format!("broker-{}", &crate::ids::generate_uuid()[..8]))
}

/// A socket bound at `path`, listening or not.
fn bound(path: &Path, listening: bool) -> OwnedFd {
    let fd = seqpacket(true).expect("socket");
    let (addr, len) = sockaddr(path).expect("addr");
    // SAFETY: addr is a valid sockaddr_un of length len.
    sys(unsafe { libc::bind(fd.as_raw_fd(), (&raw const addr).cast(), len) }).expect("bind");
    if listening {
        // SAFETY: listen on a bound socket we own.
        sys(unsafe { libc::listen(fd.as_raw_fd(), 1) }).expect("listen");
    }
    fd
}

/// A socket a forced exit left behind, its claim no longer held, is removed
/// with its claim by the next broker in the directory. One whose claim is
/// still held stays, even bound and not yet listening, with a pid that
/// names no process here (a broker in another pid namespace, between its
/// bind and its listen); so do a socket with no claim and a file that only
/// looks like a socket.
#[test]
fn a_claim_never_removes_a_socket_it_did_not_bind() {
    let dir = scratch();
    std::fs::create_dir_all(&dir).expect("scratch");
    let theirs = dir.join("1-taken.sock");
    std::fs::write(&theirs, "").expect("someone else's file");
    drop(Claim::take(&theirs).expect("claim"));
    assert!(theirs.exists(), "an unbound claim leaves the path alone");
    assert!(
        !theirs.with_extension("lock").exists(),
        "and removes itself"
    );
    let mut ours = Claim::take(&theirs).expect("claim");
    ours.bound = true;
    drop(ours);
    assert!(!theirs.exists(), "a bound claim removes its socket");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_abandoned_socket_is_swept() {
    let dir = scratch();
    std::fs::create_dir_all(&dir).expect("scratch");
    // Above any pid_max Linux allows, so they name no process.
    let dead = dir.join("999999999-deadbeef.sock");
    let held = dir.join("999999998-feedface.sock");
    let unclaimed = dir.join("999999997-0badf00d.sock");
    let lookalike = dir.join("999999996-c0ffee00.sock");
    // What a forced exit leaves: the lock went with the process, the
    // socket and its claim file stayed.
    drop(bound(&dead, true));
    std::fs::write(dead.with_extension("lock"), "").expect("claim file");
    let held_claim = Claim::take(&held).expect("claim");
    let _held = bound(&held, false);
    drop(bound(&unclaimed, false));
    std::fs::write(&lookalike, "").expect("file");
    std::fs::write(lookalike.with_extension("lock"), "").expect("file");
    // A forced exit between taking the claim and binding: a claim alone.
    let orphan = dir.join("999999995-aaaabbbb.lock");
    std::fs::write(&orphan, "").expect("orphan claim");
    sweep_dead(&dir);
    assert!(!orphan.exists(), "an abandoned claim alone is removed");
    assert!(
        lookalike.with_extension("lock").exists(),
        "a claim beside something that is not a socket is kept"
    );
    assert!(!dead.exists(), "an abandoned socket is removed");
    assert!(
        !dead.with_extension("lock").exists(),
        "and its claim with it"
    );
    assert!(held.exists(), "a held claim keeps its socket");
    assert!(unclaimed.exists(), "a socket with no claim is left alone");
    assert!(lookalike.exists(), "only sockets are swept");
    drop(held_claim);
    let _ = std::fs::remove_dir_all(&dir);
}

fn hello() -> Hello {
    Hello {
        args: vec!["-p".into(), "review".into()],
        cwd: "/project".into(),
        deadline: None,
    }
}

/// A pipe: (read end, write end), both close-on-exec.
fn pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills both descriptors, which we then own.
    let ret = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    assert_eq!(ret, 0, "pipe2: {}", io::Error::last_os_error());
    // SAFETY: fresh descriptors from pipe2.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

fn null() -> OwnedFd {
    std::fs::File::open("/dev/null").expect("/dev/null").into()
}

/// Everything readable from `fd` until every writer has closed it.
fn drain(fd: OwnedFd) -> String {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::from(fd)
        .read_to_string(&mut text)
        .expect("read");
    text
}

/// Run a request through the real client with `stdio`, passing on what
/// `signals` yields. The test's own copies of `stdio` are closed once the
/// request is sent, as a nested `hrafnar` releases its stdin, and then
/// `sent` runs.
async fn ask_full(
    path: PathBuf,
    stdio: [OwnedFd; wire::STDIO],
    mut signals: Signals,
    force_wait: Duration,
    sent: impl FnOnce() + Send + 'static,
) -> anyhow::Result<i32> {
    ask_until(path, stdio, &mut signals, force_wait, sent, None).await
}

async fn ask_until(
    path: PathBuf,
    stdio: [OwnedFd; wire::STDIO],
    signals: &mut Signals,
    force_wait: Duration,
    sent: impl FnOnce() + Send + 'static,
    limit: Option<client::Limit>,
) -> anyhow::Result<i32> {
    let raw = stdio.each_ref().map(AsRawFd::as_raw_fd);
    // SAFETY: the descriptors stay open until `sent` runs, and the client
    // uses the borrows only to send the hello, before that.
    let borrowed = unsafe { raw.map(|fd| std::os::fd::BorrowedFd::borrow_raw(fd)) };
    let mut held = Some(stdio);
    client::run(
        &path,
        &hello(),
        borrowed,
        signals,
        move || {
            drop(held.take());
            sent();
        },
        force_wait,
        limit,
    )
    .await
}

async fn ask_with(path: PathBuf, stdio: [OwnedFd; wire::STDIO]) -> anyhow::Result<i32> {
    let signals = tokio::sync::mpsc::unbounded_channel().1;
    ask_full(path, stdio, signals, Duration::from_secs(5), || {}).await
}

/// Read packets from a raw connection until its `Exit`.
fn blocking_exit(conn: &OwnedFd) -> i32 {
    let mut buf = vec![0u8; wire::MAX_PACKET];
    loop {
        // SAFETY: recv into a live buffer.
        let n = unsafe { libc::recv(conn.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        let n = usize::try_from(n).expect("recv");
        assert!(n > 0, "closed without an exit");
        if let wire::ServerPacket::Exit(code) = serde_json::from_slice(&buf[..n]).expect("packet") {
            return code;
        }
    }
}

/// The test process plays the sandboxed caller, so its parent plays the
/// keeper the caller registered under.
fn parent_pid() -> u32 {
    crate::process::stat_ppid_start(std::process::id())
        .expect("own stat")
        .0
}

/// A broker under a fresh root, and a caller registered as a top-level run.
fn start(exec: Executor, depth: u32) -> (Broker, Lifecycle, Admission, Settlement) {
    let root = Lifecycle::default();
    let broker = Broker::start(&scratch(), &root, exec).expect("broker");
    let (admission, settlement) = broker.handle().register(
        parent_pid(),
        depth,
        &crate::sessions::handoff::RunId::default(),
        None,
        &root,
        None,
    );
    (broker, root, admission, settlement)
}

/// Reads the caller's stdin and writes what arrived, with the arguments and
/// the caller's depth, to the caller's own stdout, as the relayed command
/// would.
fn echo() -> Executor {
    Arc::new(
        |request: Request, caller: Arc<Caller>, _scope: Lifecycle, _signals| {
            Box::pin(async move {
                use std::io::{Read, Write};
                let [stdin, stdout, _stderr] = request.stdio;
                let mut input = String::new();
                std::fs::File::from(stdin)
                    .read_to_string(&mut input)
                    .expect("stdin");
                let line = format!(
                    "{}|{input}|depth {}",
                    request.hello.args.join(" "),
                    caller.depth
                );
                std::fs::File::from(stdout)
                    .write_all(line.as_bytes())
                    .expect("stdout");
                Reply {
                    stderr: String::new(),
                    code: 7,
                }
            })
        },
    )
}

async fn ask(path: PathBuf) -> anyhow::Result<i32> {
    ask_with(path, [null(), null(), null()]).await
}

/// The command reads the caller's own stdin and writes to the caller's own
/// stdout; the caller's status is the command's.
#[tokio::test(flavor = "multi_thread")]
async fn a_registered_caller_is_served_on_its_own_stdio() {
    let (broker, _root, _admission, _settlement) = start(echo(), 1);
    let (stdin_r, stdin_w) = pipe();
    let (stdout_r, stdout_w) = pipe();
    {
        use std::io::Write;
        let mut stdin_w = std::fs::File::from(stdin_w);
        stdin_w.write_all(b"the prompt").expect("write");
    }
    let code = ask_with(
        broker.handle().path().to_path_buf(),
        [stdin_r, stdout_w, null()],
    )
    .await;
    assert_eq!(code.expect("served"), 7);
    // Every copy of the write end is closed: the client's, the broker's and
    // the command's, so the read ends.
    assert_eq!(drain(stdout_r), "-p review|the prompt|depth 1");
    assert!(broker.shutdown().await);
}

/// A refused request holds none of the caller's stdio while it replies:
/// the pipe ends while the connection is still open and the refusal still
/// unread, not when the connection closes.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_request_holds_none_of_its_callers_stdio() {
    let (broker, _root, _admission, _settlement) = start(echo(), MAX_DEPTH);
    let path = broker.handle().path().to_path_buf();
    let (stdout_r, stdout_w) = pipe();
    let signals = tokio::sync::mpsc::unbounded_channel().1;
    let code = ask_full(
        path,
        [null(), stdout_w, null()],
        signals,
        Duration::from_secs(5),
        move || {
            // Only the broker can still hold the write end, and the client
            // has not read the refusal yet.
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(drain(stdout_r)));
            let drained = rx.recv_timeout(Duration::from_secs(5));
            assert_eq!(
                drained.as_deref(),
                Ok(""),
                "the broker let go before replying"
            );
        },
    )
    .await;
    assert_eq!(code.expect("answered"), 1);
    broker.shutdown().await;
}

/// A hello that does not pass exactly stdin, stdout and stderr is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_hello_without_its_stdio_is_refused() {
    let ran = Arc::new(AtomicBool::new(false));
    let (broker, _root, _admission, _settlement) = start(flagging(&ran), 0);
    let path = broker.handle().path().to_path_buf();
    let code = tokio::task::spawn_blocking(move || {
        use std::os::fd::AsFd;
        let one = null();
        let conn = seqpacket(false)?;
        connect(&conn, &path)?;
        let packet = wire::encode(&ClientPacket::Hello(hello()));
        send_with_fds(&conn, &packet, &[one.as_fd()])?;
        anyhow::Ok(blocking_exit(&conn))
    })
    .await
    .expect("client task");
    assert_eq!(code.expect("answered"), 1);
    assert!(!ran.load(Ordering::SeqCst));
    broker.shutdown().await;
}

fn flagging(ran: &Arc<AtomicBool>) -> Executor {
    let flag = Arc::clone(ran);
    Arc::new(move |_r, _c, _s, _signals| {
        flag.store(true, Ordering::SeqCst);
        Box::pin(async { Reply::default() })
    })
}

/// No registered keeper above the sender: refused, nothing runs.
#[tokio::test(flavor = "multi_thread")]
async fn an_unregistered_sender_is_refused() {
    let ran = Arc::new(AtomicBool::new(false));
    let root = Lifecycle::default();
    let broker = Broker::start(&scratch(), &root, flagging(&ran)).expect("broker");
    let code = ask(broker.handle().path().to_path_buf()).await;
    assert_eq!(code.expect("answered"), 1);
    assert!(!ran.load(Ordering::SeqCst));
    broker.shutdown().await;
}

/// A run's admission ends when its harness exits; its tree is refused from
/// then on, even though its keeper may still be tearing down.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_admission_is_refused() {
    let ran = Arc::new(AtomicBool::new(false));
    let (broker, _root, admission, _settlement) = start(flagging(&ran), 0);
    drop(admission);
    let code = ask(broker.handle().path().to_path_buf()).await;
    assert_eq!(code.expect("answered"), 1);
    assert!(!ran.load(Ordering::SeqCst));
    broker.shutdown().await;
}

/// Closed by its settlement rather than by its harness exiting: the caller
/// is still registered for the walk, but its scope admits nothing, so the
/// request is refused at the gate and never reaches the executor.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_after_its_caller_closed_is_refused_at_the_gate() {
    let ran = Arc::new(AtomicBool::new(false));
    let (broker, _root, _admission, settlement) = start(flagging(&ran), 0);
    assert!(settlement.settle().await, "nothing to wait for");
    let code = ask(broker.handle().path().to_path_buf()).await;
    assert_eq!(code.expect("answered"), 1);
    assert!(!ran.load(Ordering::SeqCst));
    broker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nesting_past_the_depth_limit_is_refused() {
    let (broker, _root, _admission, _settlement) = start(echo(), MAX_DEPTH);
    let code = ask(broker.handle().path().to_path_buf()).await;
    assert_eq!(code.expect("answered"), 1);
    broker.shutdown().await;
}

/// An executor that waits until its scope is stopped, then reports that.
fn until_stopped(stopped: Arc<AtomicBool>, started: Arc<tokio::sync::Notify>) -> Executor {
    Arc::new(move |_r, _c, scope: Lifecycle, _signals| {
        let stopped = Arc::clone(&stopped);
        let started = Arc::clone(&started);
        Box::pin(async move {
            started.notify_one();
            let mut stop = scope.subscribe();
            let _ = stop.wait_for(|s| *s).await;
            stopped.store(true, Ordering::SeqCst);
            Reply::default()
        })
    })
}

/// The client killed mid-run: its socket closes and the broker stops that
/// run's scope, so the run ends its turn and is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_vanished_client_stops_its_run() {
    let stopped = Arc::new(AtomicBool::new(false));
    let started = Arc::new(tokio::sync::Notify::new());
    let (broker, root, _admission, _settlement) =
        start(until_stopped(Arc::clone(&stopped), Arc::clone(&started)), 0);
    let fd = seqpacket(false).expect("socket");
    connect(&fd, broker.handle().path()).expect("connect");
    {
        use std::os::fd::AsFd;
        let stdio = [null(), null(), null()];
        let packet = wire::encode(&ClientPacket::Hello(hello()));
        send_with_fds(
            &fd,
            &packet,
            &[stdio[0].as_fd(), stdio[1].as_fd(), stdio[2].as_fd()],
        )
        .expect("hello");
    }
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("run started");
    drop(fd);
    // Observed before shutdown, which would stop the run on its own.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !stopped.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the disconnect did not stop the run"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!root.stop_requested(), "only the run's own scope stopped");
    broker.shutdown().await;
}

/// What the command was passed, recorded until its scope stops; it ends on
/// its scope stopping, or with `answer` once it has been passed `answer_after`
/// signals.
fn recording(
    seen: Arc<Mutex<Vec<i32>>>,
    started: Arc<tokio::sync::Notify>,
    stopped: Arc<AtomicBool>,
    answer_after: usize,
    answer: i32,
) -> Executor {
    Arc::new(move |_r, _c, scope: Lifecycle, mut signals: Signals| {
        let (seen, started, stopped) = (
            Arc::clone(&seen),
            Arc::clone(&started),
            Arc::clone(&stopped),
        );
        Box::pin(async move {
            started.notify_one();
            let mut stop = scope.subscribe();
            loop {
                tokio::select! {
                    // Signals already passed on are taken before a stop, as
                    // the relay takes them.
                    biased;
                    Some(sig) = signals.recv() => {
                        let count = {
                            let mut seen = lock(&seen);
                            seen.push(sig);
                            seen.len()
                        };
                        if count == answer_after {
                            return Reply { stderr: String::new(), code: answer };
                        }
                    }
                    _ = stop.wait_for(|s| *s) => {
                        stopped.store(true, Ordering::SeqCst);
                        return Reply::default();
                    }
                }
            }
        })
    })
}

/// Waits, bounded, until `done` holds.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Both signals reach the command in order, and a command that answers
/// after the second has its own status returned, not one the client made up.
#[tokio::test(flavor = "multi_thread")]
async fn signals_are_passed_on_and_the_commands_status_returned() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let started = Arc::new(tokio::sync::Notify::new());
    let stopped = Arc::new(AtomicBool::new(false));
    let exec = recording(
        Arc::clone(&seen),
        Arc::clone(&started),
        Arc::clone(&stopped),
        2,
        42,
    );
    let (broker, _root, _admission, _settlement) = start(exec, 0);
    let (signals, received) = tokio::sync::mpsc::unbounded_channel();
    let client = tokio::spawn(ask_full(
        broker.handle().path().to_path_buf(),
        [null(), null(), null()],
        received,
        Duration::from_secs(60),
        || {},
    ));
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("run started");
    signals.send(libc::SIGINT).expect("client alive");
    signals.send(libc::SIGTERM).expect("client alive");
    let code = tokio::time::timeout(Duration::from_secs(10), client)
        .await
        .expect("answered in time")
        .expect("client")
        .expect("answered");
    assert_eq!(code, 42, "the command's own status");
    assert_eq!(*lock(&seen), vec![libc::SIGINT, libc::SIGTERM]);
    broker.shutdown().await;
}

/// After a second signal, a command that does not answer within the forced
/// exit's allowance is given up on with the first signal's status, and a
/// third signal gives up at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_signal_waits_only_so_long_and_a_third_not_at_all() {
    let force_wait = Duration::from_millis(300);
    for (count, at_least) in [(2, force_wait), (3, Duration::ZERO)] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(tokio::sync::Notify::new());
        let stopped = Arc::new(AtomicBool::new(false));
        // Never answers on a signal: only its scope ends it.
        let exec = recording(
            Arc::clone(&seen),
            Arc::clone(&started),
            Arc::clone(&stopped),
            usize::MAX,
            0,
        );
        let (broker, _root, _admission, _settlement) = start(exec, 0);
        let (signals, received) = tokio::sync::mpsc::unbounded_channel();
        let client = tokio::spawn(ask_full(
            broker.handle().path().to_path_buf(),
            [null(), null(), null()],
            received,
            // The third signal must not wait for this.
            if count == 3 {
                Duration::from_secs(60)
            } else {
                force_wait
            },
            || {},
        ));
        tokio::time::timeout(Duration::from_secs(10), started.notified())
            .await
            .expect("run started");
        let sent = tokio::time::Instant::now();
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGTERM]
            .into_iter()
            .take(count)
        {
            signals.send(sig).expect("client alive");
        }
        let code = tokio::time::timeout(Duration::from_secs(10), client)
            .await
            .expect("the client gave up in time")
            .expect("client")
            .expect("answered");
        assert!(
            sent.elapsed() >= at_least,
            "{count} signals waited {:?}",
            sent.elapsed()
        );
        assert_eq!(code, 128 + libc::SIGINT, "the first signal's status");
        // Both forwards went out before the client gave up, and its
        // disconnect, not shutdown, stopped the command.
        eventually("both signals reached the command", || {
            lock(&seen).len() >= 2
        })
        .await;
        eventually("the disconnect stopped the run", || {
            stopped.load(Ordering::SeqCst)
        })
        .await;
        broker.shutdown().await;
    }
}

/// A call past its deadline starts nothing. One whose command does not end by
/// the backstop is given up on as unconfirmed, or with the status of a signal
/// it passed on, and its disconnect stops the command.
#[tokio::test(flavor = "multi_thread")]
async fn a_deadline_bounds_the_call_before_and_after_its_request() {
    let now = tokio::time::Instant::now();
    let nobody = scratch();
    std::fs::create_dir_all(&nobody).expect("scratch");
    let full = nobody.join("full.sock");
    // Listening with a backlog of one that nothing takes from.
    let _listener = bound(&full, true);
    let _queued: Vec<OwnedFd> = std::iter::from_fn(|| {
        let fd = seqpacket(true).expect("socket");
        connect(&fd, &full).is_ok().then_some(fd)
    })
    .collect();
    let mut silent = tokio::sync::mpsc::unbounded_channel().1;
    let limit = client::Limit {
        at: now + Duration::from_millis(200),
        backstop: now + Duration::from_secs(60),
    };
    let stdio = || [null(), null(), null()];
    let wait = Duration::from_secs(60);
    let code = ask_until(full, stdio(), &mut silent, wait, || {}, Some(limit)).await;
    assert_eq!(code.expect("answered"), 7);

    for signal in [None, Some(libc::SIGINT)] {
        let stopped = Arc::new(AtomicBool::new(false));
        let started = Arc::new(tokio::sync::Notify::new());
        let exec = recording(
            Arc::default(),
            Arc::clone(&started),
            Arc::clone(&stopped),
            usize::MAX,
            0,
        );
        let (broker, _root, _admission, _settlement) = start(exec, 0);
        let (signals, mut received) = tokio::sync::mpsc::unbounded_channel();
        if let Some(sig) = signal {
            let started = Arc::clone(&started);
            let signals = signals.clone();
            tokio::spawn(async move {
                started.notified().await;
                signals.send(sig).expect("client alive");
            });
        }
        let at = tokio::time::Instant::now() + Duration::from_secs(1);
        let limit = client::Limit { at, backstop: at };
        let path = broker.handle().path().to_path_buf();
        let code = ask_until(path, stdio(), &mut received, wait, || {}, Some(limit)).await;
        let expected = signal.map_or(3, |sig| 128 + sig);
        assert_eq!(code.expect("answered"), expected);
        eventually("the disconnect stopped the run", || {
            stopped.load(Ordering::SeqCst)
        })
        .await;
        broker.shutdown().await;
    }
    let _ = std::fs::remove_dir_all(&nobody);
}

/// The invocation that registered a caller waits, through its settlement,
/// for a request that caller made to be recorded, and is told it settled.
#[tokio::test(flavor = "multi_thread")]
async fn a_settlement_waits_for_its_callers_requests() {
    let stopped = Arc::new(AtomicBool::new(false));
    let started = Arc::new(tokio::sync::Notify::new());
    let (broker, _root, admission, settlement) =
        start(until_stopped(Arc::clone(&stopped), Arc::clone(&started)), 0);
    let client = tokio::spawn(ask(broker.handle().path().to_path_buf()));
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("run started");
    // The caller's harness exits: its admission goes, which stops its
    // request; the settlement then sees it recorded.
    drop(admission);
    assert!(settlement.settle().await);
    assert!(stopped.load(Ordering::SeqCst));
    let _ = client.await;
    broker.shutdown().await;
}

/// Shutdown closes admission and stops every run in flight, and waits for
/// them to finish before returning.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_stops_runs_in_flight() {
    let stopped = Arc::new(AtomicBool::new(false));
    let started = Arc::new(tokio::sync::Notify::new());
    let (broker, _root, _admission, _settlement) =
        start(until_stopped(Arc::clone(&stopped), Arc::clone(&started)), 0);
    let path = broker.handle().path().to_path_buf();
    let client = tokio::spawn(ask(path.clone()));
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("run started");
    assert!(broker.shutdown().await);
    assert!(stopped.load(Ordering::SeqCst));
    assert!(!path.exists(), "the socket is removed");
    let _ = client.await;
}
