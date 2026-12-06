use super::*;
use crate::broker::client;
use crate::broker::wire::Hello;
use std::sync::atomic::AtomicBool;

fn scratch() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-scratch")
        .join(format!("broker-{}", &crate::ids::generate_uuid()[..8]))
}

fn hello(prompt: &str) -> Hello {
    Hello {
        args: vec!["-p".into(), "review".into()],
        cwd: "/project".into(),
        stdin: true,
        prompt_bytes: prompt.len(),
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
    );
    (broker, root, admission, settlement)
}

/// Echoes the request, so a test can see what arrived.
fn echo() -> Executor {
    Arc::new(
        |request: Request, caller: Arc<Caller>, _scope: Lifecycle, _o| {
            Box::pin(async move {
                Reply {
                    stdout: format!(
                        "{}|{}|depth {}",
                        request.hello.args.join(" "),
                        request.prompt,
                        caller.depth
                    ),
                    stderr: String::new(),
                    code: 0,
                }
            })
        },
    )
}

async fn ask(path: PathBuf, prompt: &'static str) -> anyhow::Result<i32> {
    tokio::task::spawn_blocking(move || client::run(&path, hello(prompt), prompt))
        .await
        .expect("client task")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registered_caller_is_served() {
    let (broker, _root, _admission, _settlement) = start(echo(), 1);
    let code = ask(broker.handle().path().to_path_buf(), "the prompt").await;
    assert_eq!(code.expect("served"), 0);
    assert!(broker.shutdown().await);
}

/// Output reaches the client while the request is still running, in the
/// order it was produced, and the reply's own output follows it before the
/// exit status.
#[tokio::test(flavor = "multi_thread")]
async fn output_streams_while_the_request_runs() {
    let release = Arc::new(tokio::sync::Notify::new());
    let hold = Arc::clone(&release);
    let exec: Executor = Arc::new(move |_r, _c, _s, output: Output| {
        let hold = Arc::clone(&hold);
        Box::pin(async move {
            let _ = output.send(ServerPacket::Stdout("one".into())).await;
            let _ = output.send(ServerPacket::Stderr("two".into())).await;
            let _ = output.send(ServerPacket::Stdout("three".into())).await;
            drop(output);
            hold.notified().await;
            Reply {
                stdout: String::new(),
                stderr: "tail".into(),
                code: 4,
            }
        })
    });
    let (broker, _root, _admission, _settlement) = start(exec, 0);
    let (go, ready) = std::sync::mpsc::channel();
    go.send(()).expect("ready");
    let (client, mut rx) = raw_client(broker.handle().path().to_path_buf(), ready);
    let mut early = Vec::new();
    for _ in 0..3 {
        early.push(rx.recv().await.expect("streamed packet"));
    }
    assert_eq!(
        early,
        vec![
            ServerPacket::Stdout("one".into()),
            ServerPacket::Stderr("two".into()),
            ServerPacket::Stdout("three".into()),
        ]
    );
    release.notify_one();
    assert_eq!(rx.recv().await, Some(ServerPacket::Stderr("tail".into())));
    assert_eq!(rx.recv().await, Some(ServerPacket::Exit(4)));
    client.await.expect("client");
    broker.shutdown().await;
}

/// A client speaking the wire directly, so a test sees each packet as it
/// arrives. It connects and sends its `Hello` at once, but reads nothing
/// until `ready` fires.
fn raw_client(
    path: PathBuf,
    ready: std::sync::mpsc::Receiver<()>,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::mpsc::UnboundedReceiver<ServerPacket>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let client = tokio::task::spawn_blocking(move || {
        let fd = seqpacket(false).expect("socket");
        connect(&fd, &path).expect("connect");
        send_raw(&fd, &wire::encode(&ClientPacket::Hello(hello("")))).expect("hello");
        ready.recv().expect("ready");
        let mut buf = vec![0u8; wire::MAX_PACKET];
        loop {
            // SAFETY: recv into a live buffer.
            let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            let n = usize::try_from(n).expect("recv");
            let packet: ServerPacket = serde_json::from_slice(&buf[..n]).expect("packet");
            let exit = matches!(packet, ServerPacket::Exit(_));
            tx.send(packet).expect("test alive");
            if exit {
                return;
            }
        }
    });
    (client, rx)
}

/// One packet's worth of numbered output, near the largest packet: a few
/// fill the socket buffer, so with a queue's worth sent the forwarder still
/// has sends pending when the request ends, while the request itself never
/// waits for room (the queue holds what the socket does not).
fn piece(i: usize) -> String {
    format!("{i:>6}:{}", "x".repeat(wire::MAX_PACKET - 1024))
}

/// A request that finishes while its client has not read any of its output
/// still delivers all of it, then the reply, then the exit status.
#[tokio::test(flavor = "multi_thread")]
async fn output_queued_when_the_request_ends_is_still_delivered() {
    let done = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&done);
    let exec: Executor = Arc::new(move |_r, _c, _s, output: Output| {
        let signal = Arc::clone(&signal);
        Box::pin(async move {
            for i in 0..OUTPUT_QUEUE {
                let _ = output.send(ServerPacket::Stdout(piece(i))).await;
            }
            signal.notify_one();
            Reply {
                stdout: String::new(),
                stderr: "tail".into(),
                code: 0,
            }
        })
    });
    let (broker, _root, _admission, _settlement) = start(exec, 0);
    let (go, ready) = std::sync::mpsc::channel();
    let (client, mut rx) = raw_client(broker.handle().path().to_path_buf(), ready);
    done.notified().await;
    go.send(()).expect("client alive");
    let expected: String = (0..OUTPUT_QUEUE).map(piece).collect();
    let mut text = String::new();
    let mut tail = false;
    loop {
        match rx.recv().await.expect("packet") {
            ServerPacket::Stdout(chunk) => text.push_str(&chunk),
            ServerPacket::Stderr(chunk) => {
                assert!(text == expected, "all output precedes the reply");
                assert_eq!(chunk, "tail");
                tail = true;
            }
            ServerPacket::Exit(code) => {
                assert_eq!(code, 0);
                break;
            }
        }
    }
    assert!(text == expected, "all output arrived");
    assert!(tail, "the reply's stderr arrived");
    client.await.expect("client");
    broker.shutdown().await;
}

/// A large prompt crosses many packets and arrives whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_prompt_arrives_whole() {
    let seen = Arc::new(Mutex::new(String::new()));
    let record = Arc::clone(&seen);
    let exec: Executor = Arc::new(move |request: Request, _c, _s, _o| {
        let record = Arc::clone(&record);
        Box::pin(async move {
            *lock(&record) = request.prompt;
            Reply::default()
        })
    });
    let (broker, _root, _admission, _settlement) = start(exec, 0);
    let prompt: &'static str = Box::leak("x\u{00e9}".repeat(100_000).into_boxed_str());
    ask(broker.handle().path().to_path_buf(), prompt)
        .await
        .expect("served");
    assert_eq!(lock(&seen).as_str(), prompt);
    broker.shutdown().await;
}

fn flagging(ran: &Arc<AtomicBool>) -> Executor {
    let flag = Arc::clone(ran);
    Arc::new(move |_r, _c, _s, _o| {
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
    let code = ask(broker.handle().path().to_path_buf(), "p").await;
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
    let code = ask(broker.handle().path().to_path_buf(), "p").await;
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
    let code = ask(broker.handle().path().to_path_buf(), "p").await;
    assert_eq!(code.expect("answered"), 1);
    assert!(!ran.load(Ordering::SeqCst));
    broker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nesting_past_the_depth_limit_is_refused() {
    let (broker, _root, _admission, _settlement) = start(echo(), MAX_DEPTH);
    let code = ask(broker.handle().path().to_path_buf(), "p").await;
    assert_eq!(code.expect("answered"), 1);
    broker.shutdown().await;
}

/// An executor that waits until its scope is stopped, then reports that.
fn until_stopped(stopped: Arc<AtomicBool>, started: Arc<tokio::sync::Notify>) -> Executor {
    Arc::new(move |_r, _c, scope: Lifecycle, _o| {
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
    send_raw(&fd, &wire::encode(&ClientPacket::Hello(hello("p")))).expect("hello");
    send_raw(&fd, &wire::encode(&ClientPacket::Prompt("p".into()))).expect("prompt");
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
    let client = tokio::spawn(ask(broker.handle().path().to_path_buf(), "p"));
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
    let client = tokio::spawn(ask(path.clone(), "p"));
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("run started");
    assert!(broker.shutdown().await);
    assert!(stopped.load(Ordering::SeqCst));
    assert!(!path.exists(), "the socket is removed");
    let _ = client.await;
}
