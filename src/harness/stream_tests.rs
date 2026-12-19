use super::*;
use crate::harness::{Harness, Lease, new_shared_buf};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;

#[derive(Default)]
struct Seen {
    lines: Vec<Vec<u8>>,
    first: bool,
    skipped: usize,
    read_error: bool,
}
struct Recording {
    seen: Arc<Mutex<Seen>>,
    stop: bool,
}
impl Observer for Recording {
    fn first_bytes(&mut self) {
        self.seen.lock().expect("test operation succeeds").first = true;
    }
    fn line_cap(&self) -> Option<usize> {
        (!self.stop).then_some(8)
    }
    fn line(&mut self, line: &[u8]) {
        self.seen
            .lock()
            .expect("test operation succeeds")
            .lines
            .push(line.to_vec());
        if line == b"stop" {
            self.stop = true;
        }
    }
    fn skipped(&mut self) {
        self.seen.lock().expect("test operation succeeds").skipped += 1;
    }
    fn read_error(&mut self) {
        self.seen
            .lock()
            .expect("test operation succeeds")
            .read_error = true;
    }
}

#[test]
fn framing_is_independent_of_chunk_boundaries_and_discards_whole_oversized_lines() {
    let input = b"12345678\n123456789{}\nok\nlast";
    for split in 0..=input.len() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let mut observer = Recording {
            seen: std::sync::Arc::clone(&seen),
            stop: false,
        };
        let mut lines = Lines::default();
        lines.feed(&input[..split], &mut observer);
        assert!(lines.pending.len() <= 8);
        lines.feed(&input[split..], &mut observer);
        lines.finish(true, &mut observer);
        assert_eq!(
            seen.lock().expect("test operation succeeds").lines,
            [b"12345678".to_vec(), b"ok".to_vec(), b"last".to_vec()]
        );
    }
    let mut observer = Recording {
        seen: Arc::default(),
        stop: false,
    };
    let mut lines = Lines::default();
    lines.feed(b"123456789", &mut observer);
    lines.feed(b"{}", &mut observer);
    lines.finish(true, &mut observer);
    assert!(
        observer
            .seen
            .lock()
            .expect("test operation succeeds")
            .lines
            .is_empty()
    );
}

#[tokio::test]
async fn capture_and_observation_finish_independently() {
    for input in [b"stop\nafter\n".as_slice(), b"one\ntwo\nlast".as_slice()] {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let head = new_shared_buf();
        let capture = Capture::head(Arc::clone(&head), 5);
        read_stream(
            input,
            capture.clone(),
            Recording {
                seen: std::sync::Arc::clone(&seen),
                stop: false,
            },
        )
        .await;
        assert_eq!(*head.lock().expect("head"), &input[..5]);
        let seen = seen.lock().expect("test operation succeeds");
        assert!(seen.first);
        assert_eq!(
            seen.lines.len(),
            if input.starts_with(b"stop") { 1 } else { 3 }
        );
    }
    let head = new_shared_buf();
    let capture = Capture::head(Arc::clone(&head), 100);
    read_stream(
        b"stop\nafter\n".as_slice(),
        capture.clone(),
        Recording {
            seen: Arc::default(),
            stop: false,
        },
    )
    .await;
    assert_eq!(*head.lock().expect("head"), b"stop\nafter\n");
}

#[tokio::test]
async fn codex_first_byte_and_session_facts_survive_reader_abort() {
    let owner = Lease::learned(
        Harness::Codex,
        Path::new("/nonexistent"),
        &crate::data::DataDir::unavailable(),
        &crate::sessions::handoff::RunId::default(),
        None,
        None,
    );
    let lease = Lease::clone(&owner);
    let (mut writer, reader) = tokio::io::duplex(256);
    let capture = Capture::head(new_shared_buf(), 0);
    let task = tokio::spawn(read_stream(
        reader,
        capture,
        crate::harness::codex::CodexObserver {
            lease: lease.clone(),
            scanning: true,
            evidence: crate::harness::codex::CodexEvidence::new(0),
            progress: std::sync::Arc::default(),
            usage: std::sync::Arc::default(),
            start: std::sync::Arc::default(),
        },
    ));
    writer
        .write_all(b"x")
        .await
        .expect("test operation succeeds");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !lease.is_ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first-byte readiness published");
    assert!(lease.is_ready(), "no line delimiter required");
    writer
        .write_all(b"\n{\"type\":\"thread.started\",\"thread_id\":\"safe\"}\n")
        .await
        .expect("test operation succeeds");
    let mut sessions = lease.session_watch();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while sessions.borrow_and_update().is_none() {
            sessions.changed().await.expect("session publisher alive");
        }
    })
    .await
    .expect("session published before abort");
    task.abort();
    let _ = task.await;
    assert_eq!(lease.session().as_deref(), Some("safe"));
}

#[tokio::test]
async fn reader_cancellation_reports_only_a_pending_line_as_skipped() {
    use tokio::io::AsyncReadExt;

    for (tail, skipped) in [(b"".as_slice(), 0), (b"tail", 1), (b"oversized", 1)] {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (_writer, held) = tokio::io::duplex(32);
        let reader = b"whole\n".as_slice().chain(tail).chain(held);
        let mut stream = Box::pin(read_stream(
            reader,
            Capture::head(new_shared_buf(), 0),
            Recording {
                seen: Arc::clone(&seen),
                stop: false,
            },
        ));
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(stream.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(stream);
        let seen = seen.lock().expect("observations");
        assert_eq!(seen.lines, [b"whole".to_vec()]);
        assert_eq!(seen.skipped, skipped);
        assert!(!seen.read_error);
    }
}

struct ErrorAfter(std::io::Cursor<Vec<u8>>);
impl tokio::io::AsyncRead for ErrorAfter {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.0.position() == self.0.get_ref().len() as u64 {
            return std::task::Poll::Ready(Err(std::io::Error::other("read failed")));
        }
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

#[tokio::test]
async fn read_error_skips_the_torn_tail_and_offers_whole_lines() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    read_stream(
        ErrorAfter(std::io::Cursor::new(b"whole\nlast".to_vec())),
        Capture::head(new_shared_buf(), 0),
        Recording {
            seen: std::sync::Arc::clone(&seen),
            stop: false,
        },
    )
    .await;
    let seen = seen.lock().expect("test operation succeeds");
    assert_eq!(seen.lines, [b"whole".to_vec()]);
    assert_eq!(seen.skipped, 1);
    assert!(seen.read_error);
}

/// A read error on a line boundary skips nothing, so only `read_error`
/// tells the observer its view is cut; a clean end never reports one.
#[tokio::test]
async fn read_error_is_reported_even_on_a_line_boundary() {
    for (failing, expected) in [(true, true), (false, false)] {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let recording = Recording {
            seen: std::sync::Arc::clone(&seen),
            stop: false,
        };
        let bytes = std::io::Cursor::new(b"whole\n".to_vec());
        if failing {
            read_stream(
                ErrorAfter(bytes),
                Capture::head(new_shared_buf(), 0),
                recording,
            )
            .await;
        } else {
            read_stream(bytes, Capture::head(new_shared_buf(), 0), recording).await;
        }
        let seen = seen.lock().expect("test operation succeeds");
        assert_eq!(seen.lines, [b"whole".to_vec()]);
        assert_eq!(seen.skipped, 0);
        assert_eq!(seen.read_error, expected);
    }
}

/// Codex usage is read live: a completion past the capture cap still counts,
/// and a reader that ends on a read error never vouches for the whole.
#[tokio::test]
async fn codex_usage_is_read_live_and_needs_the_end_of_the_stream() {
    let done = b"{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":5,\"cached_input_tokens\":0,\"output_tokens\":2,\"reasoning_output_tokens\":0}}\n";
    let owner = Lease::learned(
        Harness::Codex,
        Path::new("/nonexistent"),
        &crate::data::DataDir::unavailable(),
        &crate::sessions::handoff::RunId::default(),
        None,
        None,
    );
    let observer = |usage: &Arc<Mutex<crate::harness::codex::rollout::ExecUsage>>| {
        crate::harness::codex::CodexObserver {
            lease: Lease::clone(&owner),
            scanning: false,
            evidence: crate::harness::codex::CodexEvidence::new(0),
            progress: Arc::default(),
            usage: Arc::clone(usage),
            start: Arc::default(),
        }
    };
    let usage = Arc::default();
    let head = new_shared_buf();
    read_stream(
        &done[..],
        Capture::head(Arc::clone(&head), 0),
        observer(&usage),
    )
    .await;
    assert!(head.lock().expect("lock").is_empty(), "nothing captured");
    let read = usage.lock().expect("lock").usage(true);
    assert_eq!(read.map(|u| u.total_input), Some(5));

    let usage = Arc::default();
    read_stream(
        ErrorAfter(std::io::Cursor::new(done.to_vec())),
        Capture::head(new_shared_buf(), 0),
        observer(&usage),
    )
    .await;
    assert!(usage.lock().expect("lock").usage(true).is_none());
}

#[tokio::test]
async fn collection_joins_reader_cancellation_before_snapshot() {
    struct Dropped(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = Dropped(Arc::clone(&dropped));
    let (ready, started) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _guard = guard;
        ready.send(()).expect("collector listening");
        std::future::pending::<()>().await;
    });
    started.await.expect("reader started");
    crate::harness::collect_reader(
        task,
        &new_shared_buf(),
        std::time::Duration::ZERO,
        "test reader",
    )
    .await;
    assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
}
