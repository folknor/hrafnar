use super::*;
use crate::broker::client;
use crate::broker::wire::Hello;
use std::sync::atomic::AtomicBool;

fn scratch() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-scratch")
        .join(format!("broker-{}", &crate::ids::generate_uuid()[..8]))
}

fn hello() -> Hello {
    Hello {
        args: vec!["-p".into(), "review".into()],
        cwd: "/project".into(),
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

/// Send a request with `stdio` and wait for its status. The client's own
/// copies of `stdio` are closed once the request is sent, as a nested
/// `hrafnar` releases its stdin.
async fn ask_with(path: PathBuf, stdio: [OwnedFd; wire::STDIO]) -> anyhow::Result<i32> {
    use std::os::fd::AsFd;
    tokio::task::spawn_blocking(move || {
        let conn = client::request(
            &path,
            &hello(),
            [stdio[0].as_fd(), stdio[1].as_fd(), stdio[2].as_fd()],
        )?;
        drop(stdio);
        client::outcome(&conn)
    })
    .await
    .expect("client task")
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
    );
    (broker, root, admission, settlement)
}

/// Reads the caller's stdin and writes what arrived, with the arguments and
/// the caller's depth, to the caller's own stdout, as the relayed command
/// would.
fn echo() -> Executor {
    Arc::new(|request: Request, caller: Arc<Caller>, _scope: Lifecycle| {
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
    })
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
    let code = tokio::task::spawn_blocking(move || {
        use std::os::fd::AsFd;
        let stdio = [null(), stdout_w, null()];
        let conn = client::request(
            &path,
            &hello(),
            [stdio[0].as_fd(), stdio[1].as_fd(), stdio[2].as_fd()],
        )?;
        drop(stdio);
        // Only the broker can still hold the write end.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(drain(stdout_r)));
        let drained = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(
            drained.as_deref(),
            Ok(""),
            "the broker let go before replying"
        );
        client::outcome(&conn)
    })
    .await
    .expect("client task");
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
        client::outcome(&conn)
    })
    .await
    .expect("client task");
    assert_eq!(code.expect("answered"), 1);
    assert!(!ran.load(Ordering::SeqCst));
    broker.shutdown().await;
}

fn flagging(ran: &Arc<AtomicBool>) -> Executor {
    let flag = Arc::clone(ran);
    Arc::new(move |_r, _c, _s| {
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
    Arc::new(move |_r, _c, scope: Lifecycle| {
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
    broker.shutdown().await;
    assert!(stopped.load(Ordering::SeqCst));
    assert!(!root.stop_requested(), "only the run's own scope stopped");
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
