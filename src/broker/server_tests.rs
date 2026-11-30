use super::*;
use crate::broker::client;
use crate::broker::policy::Delegation;
use crate::broker::wire::{Hello, Op};

fn scratch() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-scratch")
        .join(format!("broker-{}", &crate::ids::generate_uuid()[..8]))
}

fn hello(prompt: &str) -> Hello {
    Hello {
        op: Op::Launch,
        profile: Some("review".into()),
        harness: Some("codex".into()),
        archetype: None,
        prompt_bytes: prompt.len(),
    }
}

fn caller(depth: u32) -> Caller {
    Caller {
        delegation: Arc::new(Delegation::Unsandboxed {
            workspace: PathBuf::from("/project"),
        }),
        depth,
    }
}

/// The test process plays the sandboxed caller, so its parent plays the
/// keeper the caller registered under.
fn parent_pid() -> u32 {
    crate::process::stat_ppid_start(std::process::id())
        .expect("own stat")
        .0
}

/// Echoes the request, so a test can see what arrived.
fn echo() -> Executor {
    Arc::new(|request: Request, caller: Arc<Caller>, _scope: Lifecycle| {
        Box::pin(async move {
            Reply {
                stdout: format!(
                    "{}|{}|depth {}",
                    request.hello.profile.unwrap_or_default(),
                    request.prompt,
                    caller.depth
                ),
                stderr: String::new(),
                code: 0,
            }
        })
    })
}

async fn ask(path: PathBuf, prompt: &'static str) -> anyhow::Result<i32> {
    tokio::task::spawn_blocking(move || client::run(&path, hello(prompt), prompt))
        .await
        .expect("client task")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registered_caller_is_served() {
    let broker = Broker::start(&scratch(), Lifecycle::default(), echo()).expect("broker");
    let _admission = broker.handle().register(parent_pid(), caller(1));
    let code = ask(broker.handle().path().to_path_buf(), "the prompt").await;
    assert_eq!(code.expect("served"), 0);
    broker.shutdown().await;
}

/// A large prompt crosses many packets and arrives whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_prompt_arrives_whole() {
    let seen = Arc::new(Mutex::new(String::new()));
    let record = Arc::clone(&seen);
    let exec: Executor = Arc::new(move |request: Request, _c, _s| {
        let record = Arc::clone(&record);
        Box::pin(async move {
            *lock(&record) = request.prompt;
            Reply::default()
        })
    });
    let broker = Broker::start(&scratch(), Lifecycle::default(), exec).expect("broker");
    let _admission = broker.handle().register(parent_pid(), caller(0));
    let prompt: &'static str = Box::leak("x\u{00e9}".repeat(100_000).into_boxed_str());
    ask(broker.handle().path().to_path_buf(), prompt)
        .await
        .expect("served");
    assert_eq!(lock(&seen).as_str(), prompt);
    broker.shutdown().await;
}

/// No registered keeper above the sender: refused, nothing runs.
#[tokio::test(flavor = "multi_thread")]
async fn an_unregistered_sender_is_refused() {
    let ran = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ran);
    let exec: Executor = Arc::new(move |_r, _c, _s| {
        flag.store(true, Ordering::SeqCst);
        Box::pin(async { Reply::default() })
    });
    let broker = Broker::start(&scratch(), Lifecycle::default(), exec).expect("broker");
    let code = ask(broker.handle().path().to_path_buf(), "p").await;
    assert_eq!(code.expect("answered"), 1);
    assert!(!ran.load(Ordering::SeqCst));
    broker.shutdown().await;
}

/// A run's admission ends when its harness exits; its tree is refused from
/// then on, even though its keeper may still be tearing down.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_admission_is_refused() {
    let broker = Broker::start(&scratch(), Lifecycle::default(), echo()).expect("broker");
    let admission = broker.handle().register(parent_pid(), caller(0));
    drop(admission);
    let code = ask(broker.handle().path().to_path_buf(), "p").await;
    assert_eq!(code.expect("answered"), 1);
    broker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nesting_past_the_depth_limit_is_refused() {
    let broker = Broker::start(&scratch(), Lifecycle::default(), echo()).expect("broker");
    let _admission = broker.handle().register(parent_pid(), caller(MAX_DEPTH));
    let code = ask(broker.handle().path().to_path_buf(), "p").await;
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
    let root = Lifecycle::default();
    let broker = Broker::start(
        &scratch(),
        root.clone(),
        until_stopped(Arc::clone(&stopped), Arc::clone(&started)),
    )
    .expect("broker");
    let _admission = broker.handle().register(parent_pid(), caller(0));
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

/// Shutdown closes admission and stops every run in flight, and waits for
/// them to finish before returning.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_stops_runs_in_flight() {
    let stopped = Arc::new(AtomicBool::new(false));
    let started = Arc::new(tokio::sync::Notify::new());
    let broker = Broker::start(
        &scratch(),
        Lifecycle::default(),
        until_stopped(Arc::clone(&stopped), Arc::clone(&started)),
    )
    .expect("broker");
    let _admission = broker.handle().register(parent_pid(), caller(0));
    let path = broker.handle().path().to_path_buf();
    let client = tokio::spawn(ask(path.clone(), "p"));
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("run started");
    broker.shutdown().await;
    assert!(stopped.load(Ordering::SeqCst));
    assert!(!path.exists(), "the socket is removed");
    let _ = client.await;
}
