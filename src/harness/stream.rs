//! One draining loop, independent bounded capture and physical-line framing.
use super::{SharedBuf, push_capped};

/// Observations must publish to shared owners synchronously: a reader may be
/// cancelled at its next read. A pending line is reported skipped on abort.
pub(super) trait Observer {
    fn first_bytes(&mut self) {}
    /// None disables scanning permanently. The cap excludes the newline.
    fn line_cap(&self) -> Option<usize>;
    fn line(&mut self, line: &[u8]);
    /// A line was discarded unobserved: longer than the cap, or an
    /// unterminated tail cut short by a read error or cancellation.
    fn skipped(&mut self) {}
    /// The stream reached end of file. Not called after a read error, nor on
    /// a reader cancelled before the end, so an observer that never sees it
    /// knows its view of the stream is partial.
    fn eof(&mut self) {}
    /// A read failed, so the stream ended at an unknown point. Called after
    /// any torn tail is reported skipped. A reader cancelled after its child
    /// was reaped, because something else still holds the pipe, does not
    /// call it. Any pending line is reported through `skipped` instead.
    fn read_error(&mut self) {}
}

pub(super) struct Ignore;
impl Observer for Ignore {
    fn line_cap(&self) -> Option<usize> {
        None
    }
    fn line(&mut self, _: &[u8]) {}
}

/// Notes that a stream was read to its end, so a capture of it is all of it
/// when it is under the cap.
pub(super) struct ReadToEnd(pub std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Observer for ReadToEnd {
    fn line_cap(&self) -> Option<usize> {
        None
    }
    fn line(&mut self, _: &[u8]) {}
    fn eof(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The first `cap` bytes of a stream, raw. A cap of 0 keeps none of it: the
/// runner decides everything from what its observer saw.
#[derive(Clone)]
pub(super) struct Capture {
    head: SharedBuf,
    cap: usize,
}

impl Capture {
    pub(super) fn head(head: SharedBuf, cap: usize) -> Self {
        Self { head, cap }
    }

    fn push(&self, bytes: &[u8]) {
        push_capped(&self.head, bytes, self.cap);
    }
}

/// Physical-line framing for observers such as session discovery. A line is
/// offered only up to the observer's cap (codex: 1 MiB). An oversized line is
/// discarded through its newline and never reparsed from a suffix, which could
/// otherwise read as a fabricated event. A final unterminated line is offered
/// at EOF only. A read error or cancellation skips it.
#[derive(Default)]
struct Lines {
    pending: Vec<u8>,
    oversized: bool,
}

impl Lines {
    fn append(&mut self, bytes: &[u8], cap: usize) {
        if self.oversized {
            return;
        }
        if bytes.len() > cap.saturating_sub(self.pending.len()) {
            self.pending.clear();
            self.oversized = true;
        } else {
            self.pending.extend_from_slice(bytes);
        }
    }

    fn feed(&mut self, mut bytes: &[u8], observer: &mut impl Observer) {
        while let Some(cap) = observer.line_cap() {
            let end = bytes.iter().position(|b| *b == b'\n');
            let len = end.unwrap_or(bytes.len());
            self.append(&bytes[..len], cap);
            let Some(end) = end else {
                return;
            };
            if self.oversized {
                observer.skipped();
            } else {
                observer.line(&self.pending);
            }
            self.pending.clear();
            self.oversized = false;
            bytes = &bytes[end + 1..];
        }
        // Once scanning stops, release even the allocation held by the carry.
        self.pending = Vec::new();
    }

    /// Without EOF the tail is cut at an unknown point: parsed, it
    /// could read as an event the harness never printed, so it is reported
    /// discarded instead of offered.
    fn finish(&mut self, reached_eof: bool, observer: &mut impl Observer) {
        if observer.line_cap().is_none() {
            return;
        }
        if self.oversized || (!reached_eof && !self.pending.is_empty()) {
            observer.skipped();
        } else if !self.pending.is_empty() {
            observer.line(&self.pending);
        }
    }
}

/// Armed only across the read. Joining an aborted reader waits for this
/// publication before the caller inspects the observer's facts.
struct PendingRead<'a, O: Observer> {
    framing: Option<(&'a mut Lines, &'a mut O)>,
}

impl<O: Observer> Drop for PendingRead<'_, O> {
    fn drop(&mut self) {
        if let Some((lines, observer)) = self.framing.take() {
            lines.finish(false, observer);
        }
    }
}

pub(super) async fn read_stream<R>(mut reader: R, capture: Capture, mut observer: impl Observer)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut chunk = [0u8; 16384];
    let mut lines = Lines::default();
    let mut first = true;
    let mut reached_eof = false;
    let mut failed = false;
    loop {
        let read = {
            let mut pending = PendingRead {
                framing: Some((&mut lines, &mut observer)),
            };
            let read = reader.read(&mut chunk).await;
            pending.framing = None;
            read
        };
        match read {
            Ok(0) => {
                reached_eof = true;
                break;
            }
            Err(_) => {
                failed = true;
                break;
            }
            Ok(n) => {
                if first {
                    observer.first_bytes();
                    first = false;
                }
                capture.push(&chunk[..n]);
                lines.feed(&chunk[..n], &mut observer);
            }
        }
    }
    lines.finish(reached_eof, &mut observer);
    if reached_eof {
        observer.eof();
    }
    if failed {
        observer.read_error();
    }
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
