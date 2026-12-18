//! Codex progress source and its measured silence/answer policy.
//!
//! Two verdicts. `Stranded` is an answer in this run's scope plus quiet
//! grace on the rollout's raw length: codex finished its turn and will not
//! exit (observed on 0.147.0). `Stalled` is no answer plus stall grace on
//! progress: the run is getting nowhere. An answer always prevents a stall.
//! The scope comes from the runner; an unknown baseline (`Scope::Untrusted`)
//! withholds every answer, because an earlier turn's answer must never license
//! killing this one or be reported as its result. It does not withhold the
//! stall: with no answer known, a run nothing advances is stopped like any
//! other. Every no-progress wait is bounded, which is the point: the caller
//! is usually an agent blocked on `hrafnar` that cannot look in on the run, and
//! waits for as long as the run does.
//!
//! Progress is two counters that only grow. The rollout's: every line of this
//! run's own bytes except a `token_count` that adds no tokens
//! (`rollout::is_progress`), because a request codex retries against a model
//! at capacity writes one of those every few minutes and nothing else, which
//! kept a raw-length watchdog from ever firing on a 40-minute retry loop.
//! And stdout's: each lifecycle event `codex exec` prints (thread, turn and
//! item events), never an `error`, because exec prints warnings and retry
//! notices as errors too and a repeating one must not keep a dead run alive.
//! Stdout bounds the runs whose rollout cannot be read: a fresh run before
//! `thread.started`, a resume with no baseline, a rollout that never
//! appeared, a session with more than one.
//!
//! The stall branch is a timeout and is named one, because it rests on an
//! observed property of codex, not a documented contract: codex does not go
//! long without progress. It wakes itself every 2 to 5 minutes even while
//! waiting on a long tool call (rollouts show `wait` calls with
//! `yield_time_ms: 30000` and events every 5 to 15s while working). Measured
//! over 18,000 completed turns on one host, the longest gap between progress
//! lines on builds since October 2026 was about 7 minutes; builds from early
//! 2026 had healthy gaps of 20 minutes, which today's default would have
//! stopped. A tool call that legitimately runs past the budget without codex
//! polling it is stopped too: the bound is on time without progress, which
//! cannot tell a slow tool from a wedge. That is why liveness is not `/proc`
//! CPU time either (healthy API waits are CPU-idle and broken processes can
//! spin). The budget is tunable and disableable (`stall_timeout_secs`, `0` is
//! off), and every verdict records `quiet_secs` and the last event so a
//! misfire after a codex cadence change shows how close the call was.
//!
//! Retry notices are diagnostics only. Exec prints one per reported retry;
//! the watchdog keeps the latest and its age and names it when it stops a run,
//! but it never fires, holds off or vetoes anything: the notice is read from a
//! pipe and can arrive after the recovery it preceded, and codex retries
//! quietly too.
use crate::transcript::{EventKind, RolloutOffset, Scope};
use crate::watchdog::{Evidence, Kind, Observation, Source, Timings, Verdict, monitor};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A retry notice codex printed (`rollout::is_retry_notice`), and when.
#[derive(Clone, Debug)]
pub(crate) struct RetryNotice {
    pub message: String,
    pub received: std::time::Instant,
}

impl RetryNotice {
    /// The notice with how long before `at` it arrived, for a report.
    pub(crate) fn line_at(&self, at: std::time::Instant) -> String {
        format!(
            "{} (received {} before)",
            self.message,
            crate::sessions::format_age(at.saturating_duration_since(self.received).as_secs())
        )
    }
}

/// What codex's stdout shows the watchdog. The stream reader fills it in as
/// lines arrive; the watchdog and the runner read it.
#[derive(Default)]
pub struct StdoutProgress {
    events: AtomicU64,
    turn_ended: AtomicBool,
    retry: std::sync::Mutex<Option<RetryNotice>>,
}

/// The exec events that show a run moving: a thread, turn or item starting,
/// changing or ending. `error` is not one: a warning or a retry notice says
/// nothing moved.
const LIFECYCLE: [&str; 7] = [
    "thread.started",
    "turn.started",
    "turn.completed",
    "turn.failed",
    "item.started",
    "item.updated",
    "item.completed",
];

impl StdoutProgress {
    /// Take one parsed exec event. Returns the notice when it is a retry
    /// notice, so the reader can publish it.
    pub(crate) fn observe(&self, event: &serde_json::Value) -> Option<RetryNotice> {
        let kind = event.get("type").and_then(|t| t.as_str())?;
        if LIFECYCLE.contains(&kind) {
            self.events.fetch_add(1, Ordering::SeqCst);
            if matches!(kind, "turn.completed" | "turn.failed") {
                self.turn_ended.store(true, Ordering::SeqCst);
            }
            return None;
        }
        let message = event.get("message").and_then(|m| m.as_str())?;
        if kind != "error" || !super::rollout::is_retry_notice(message) {
            return None;
        }
        let notice = RetryNotice {
            message: message.to_string(),
            received: std::time::Instant::now(),
        };
        if let Ok(mut latest) = self.retry.lock() {
            *latest = Some(notice.clone());
        }
        Some(notice)
    }

    fn events(&self) -> u64 {
        self.events.load(Ordering::SeqCst)
    }

    fn turn_ended(&self) -> bool {
        self.turn_ended.load(Ordering::SeqCst)
    }

    /// The latest retry notice, if codex printed any.
    pub(crate) fn retry_notice(&self) -> Option<RetryNotice> {
        self.retry.lock().ok().and_then(|latest| latest.clone())
    }
}

/// Watch the run until it looks stranded or stalled, then resolve.
///
/// Resolves only on a verdict; until then it keeps polling, so the caller can
/// hold it in a `select!` against `child.wait()` without it ever pre-empting a
/// healthy run.
///
/// `session_rx` is a watch channel because a fresh run does not know its session
/// id until `thread.started` arrives on the NDJSON stream; on a resume it is
/// populated from the start. `scope` is where this run's own rollout bytes
/// begin, which scopes both the answer scan and the progress count.
pub async fn wait_for_stranded_completion(
    session_rx: tokio::sync::watch::Receiver<Option<String>>,
    codex_home: Option<PathBuf>,
    scope: Scope,
    stdout: std::sync::Arc<StdoutProgress>,
    timings: Timings,
) -> Verdict<EventKind> {
    let baseline = match scope {
        Scope::From(offset) => Some(offset),
        Scope::Untrusted => None,
        // The whole file is a reader's view of a finished session, never a
        // run's scope: nothing in it is this run's to judge.
        Scope::WholeFile => std::future::pending().await,
    };
    let mut source = CodexRollout {
        session_rx,
        home: codex_home,
        baseline,
        cached_transcript: None,
        warned: false,
        gave_up: false,
        stdout,
        read_from: None,
        rollout_progress: 0,
        last_total: None,
        mid_line: false,
        observed: false,
    };
    let detection = monitor(&mut source, timings).await;
    let stopped = std::time::Instant::now();
    let quiet_secs = detection.quiet_secs;
    let last_event = detection.evidence.last_event;
    let path = source
        .cached_transcript
        .as_ref()
        .map(|(_, path)| path.display().to_string())
        .unwrap_or_default();
    let reason = match detection.kind {
        Kind::Stranded => format!(
            "codex has written a final answer to its rollout but has not exited, \
             and the rollout has not advanced in {quiet_secs}s.\n  \
             Treating the run as complete and terminating codex.\n  transcript: {path}"
        ),
        Kind::Stalled => {
            let what = if source.stdout.turn_ended() {
                "codex ended its turn on stdout but has not exited, and has made no progress"
                    .to_string()
            } else if !source.observed {
                "codex's rollout could not be observed, and its stdout has shown no progress"
                    .to_string()
            } else {
                "codex has made no progress and has produced no final answer".to_string()
            };
            let notice = source
                .stdout
                .retry_notice()
                .map(|notice| format!("\n  last retry notice: {}", notice.line_at(stopped)))
                .unwrap_or_default();
            format!(
                "stall timeout: {what} in {quiet_secs}s.\n  \
                 Terminating it and reporting failure.{notice}\n  last rollout event: {}\n  \
                 transcript: {}",
                last_event
                    .as_ref()
                    .map(ToString::to_string)
                    .as_deref()
                    .unwrap_or("(none)"),
                if path.is_empty() {
                    "(not found)"
                } else {
                    &path
                }
            )
        }
    };
    Verdict {
        kind: detection.kind,
        final_answer: detection.evidence.answer.map(|answer| answer.0),
        reason,
        quiet_secs,
        last_event,
        source_observed: source.observed,
    }
}

/// Codex's rollout and stdout, observed. The raw length is the rollout file's
/// size; any change, truncation included, resets stranded patience. Progress
/// is the stdout lifecycle count plus the rollout's progress lines, counted
/// once each over complete lines from the run's own start; a partial last
/// line waits for its newline. Equal-length replacement is not detected, and
/// stat and read are separate observations, not an atomic snapshot.
struct CodexRollout {
    session_rx: tokio::sync::watch::Receiver<Option<String>>,
    home: Option<PathBuf>,
    /// Where this run's bytes begin, or `None` when that is unknown: then the
    /// count starts where the rollout was first seen and no answer counts.
    baseline: Option<RolloutOffset>,
    cached_transcript: Option<(String, PathBuf)>,
    /// A search that yielded no rollout has been reported.
    warned: bool,
    /// The session has several rollouts, so none is watched.
    gave_up: bool,
    stdout: std::sync::Arc<StdoutProgress>,
    /// The next rollout byte to classify, once the rollout has been seen.
    read_from: Option<u64>,
    /// Rollout progress lines so far. Kept while the rollout cannot be read:
    /// losing it must not look like progress when it comes back.
    rollout_progress: u64,
    last_total: Option<serde_json::Value>,
    /// The run's bytes begin inside a line: the rest of that line is an
    /// earlier record's tail, skipped up to its newline.
    mid_line: bool,
    /// The rollout has been read at least once.
    observed: bool,
}

impl CodexRollout {
    /// The rollout's path and size, when it can be found and stated.
    async fn locate(&mut self) -> Option<(PathBuf, u64)> {
        // Still waiting to learn which session this is (fresh run, pre-
        // `thread.started`). Nothing to watch yet.
        let session_id = self.session_rx.borrow_and_update().clone()?;
        if self.gave_up {
            return None;
        }

        let codex_home = self.home.as_deref()?;

        let (path, cache_matches) = match self.cached_transcript.as_ref() {
            Some((cached_id, path)) if cached_id == &session_id => (path.clone(), true),
            _ => {
                let located = crate::transcript::find_codex_rollout(Some(codex_home), &session_id);
                // Not written yet, as before a fresh run's first record.
                if matches!(located, crate::transcript::Located::Absent) {
                    return None;
                }
                // A copy is not going to go away: stop walking the tree.
                let ambiguous = matches!(located, crate::transcript::Located::Ambiguous(_));
                match located.for_run() {
                    // Codex restores the plain file before it appends, so a
                    // compressed one holds nothing of this run, and its size
                    // is no offset into the rollout.
                    Ok(path) if crate::transcript::is_compressed(&path) => return None,
                    Ok(path) => (path, false),
                    Err(why) => {
                        // Without a baseline the runner has already said so.
                        if self.baseline.is_some() && !self.warned {
                            errln!("warning: codex session {session_id}: {why}");
                        }
                        self.warned = true;
                        self.gave_up = ambiguous;
                        return None;
                    }
                }
            }
        };

        let Ok(meta) = tokio::fs::metadata(&path).await else {
            // If the path vanished after it was cached, allow the next poll to
            // locate it again in case codex replaced the rollout.
            if cache_matches {
                self.cached_transcript = None;
            }
            return None;
        };
        if !cache_matches {
            self.cached_transcript = Some((session_id, path.clone()));
        }
        Some((path, meta.len()))
    }

    /// Classify the complete lines between `read_from` and `len`.
    async fn count(&mut self, path: &std::path::Path, len: u64) {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let from = match self.read_from {
            Some(from) => from,
            None => {
                // First sight. Seed the usage total from everything before
                // this run's bytes, so its first refresh is not new usage, and
                // note a start inside a line: its tail is an earlier record,
                // not this run's. Unreadable now, try again next poll rather
                // than count from an unseeded total.
                let start = self.baseline.map_or(len, |offset| offset.0);
                if start > 0 {
                    let Ok(bytes) = tokio::fs::read(path).await else {
                        return;
                    };
                    let end = usize::try_from(start)
                        .unwrap_or(usize::MAX)
                        .min(bytes.len());
                    self.last_total =
                        super::rollout::last_usage_total(&String::from_utf8_lossy(&bytes[..end]));
                    self.mid_line = end > 0 && bytes[end - 1] != b'\n';
                    self.observed = true;
                }
                self.read_from = Some(start);
                start
            }
        };
        if len < from {
            // Truncated or replaced: start again from where it now ends. Codex
            // only appends, so this is not tracked further: the usage total
            // stays the old file's, and the answer scope keeps its offset.
            self.read_from = Some(len);
            self.mid_line = false;
            return;
        }
        if len == from {
            return;
        }
        let Ok(mut file) = tokio::fs::File::open(path).await else {
            return;
        };
        if file.seek(std::io::SeekFrom::Start(from)).await.is_err() {
            return;
        }
        let mut bytes = Vec::new();
        if (&mut file)
            .take(len - from)
            .read_to_end(&mut bytes)
            .await
            .is_err()
        {
            return;
        }
        self.observed = true;
        // No complete line yet: wait for its newline.
        let Some(end) = bytes.iter().rposition(|&b| b == b'\n') else {
            return;
        };
        let complete = String::from_utf8_lossy(&bytes[..end]);
        let mut lines = complete.split('\n');
        if std::mem::take(&mut self.mid_line) {
            lines.next();
        }
        for line in lines {
            if !line.trim().is_empty() && super::rollout::is_progress(line, &mut self.last_total) {
                self.rollout_progress += 1;
            }
        }
        self.read_from = Some(from + end as u64 + 1);
    }
}

impl Source for CodexRollout {
    type Answer = super::rollout::PhaseAnswer;
    type Event = EventKind;
    async fn observe(&mut self) -> Observation {
        let raw = match self.locate().await {
            Some((path, len)) => {
                self.count(&path, len).await;
                Some(len)
            }
            None => None,
        };
        Observation {
            raw,
            progress: self.rollout_progress + self.stdout.events(),
        }
    }

    async fn evidence(&mut self) -> Option<Evidence<Self::Answer, Self::Event>> {
        // No baseline, no answer: an earlier turn's must never count.
        let baseline = self.baseline?;
        let (_, path) = self.cached_transcript.as_ref()?;
        let bytes = tokio::fs::read(path).await.ok()?;
        let ours = Scope::From(baseline).bytes(&bytes);
        let folded = crate::harness::codex::rollout::fold(&String::from_utf8_lossy(ours));
        Some(Evidence {
            answer: folded.latest_phase_answer,
            last_event: folded.current_turn.last_event,
        })
    }
}

#[cfg(test)]
fn final_answer(bytes: &[u8]) -> Option<String> {
    crate::harness::codex::rollout::fold(&String::from_utf8_lossy(bytes))
        .latest_phase_answer
        .map(|answer| answer.0)
}

#[cfg(test)]
fn last_event(bytes: &[u8]) -> Option<String> {
    crate::harness::codex::rollout::fold(&String::from_utf8_lossy(bytes))
        .current_turn
        .last_event
        .map(|event| event.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_fixtures as fixtures;

    fn task_started() -> String {
        fixtures::timestamp(
            &fixtures::event(Some("event_msg"), "task_started"),
            "2026-08-11T07:25:08.000Z",
        )
    }
    fn answer_record() -> String {
        fixtures::timestamp(
            &fixtures::assistant_message("Done.", "final_answer"),
            "2026-08-11T07:42:20.000Z",
        )
    }
    fn commentary() -> String {
        fixtures::timestamp(
            &fixtures::assistant_message("I am now regenerating the pilot.", "commentary"),
            "2026-08-11T07:30:00.000Z",
        )
    }

    fn scan(rollout: &str, baseline: u64) -> bool {
        final_answer(Scope::From(RolloutOffset(baseline)).bytes(rollout.as_bytes())).is_some()
    }

    #[test]
    fn detects_a_final_answer_from_this_run() {
        let final_answer = answer_record();
        let task_started = task_started();
        let rollout = format!("{task_started}\n{final_answer}\n");
        assert!(scan(&rollout, 0));
    }

    #[test]
    fn latest_answer_survives_trailing_turns() {
        let commentary = commentary();
        let final_answer = answer_record();
        let task_started = task_started();
        let later = final_answer.replace("Done.", "Latest.");
        let rollout =
            format!("{final_answer}\n{task_started}\n{later}\n{task_started}\n{commentary}\n");
        assert_eq!(
            super::final_answer(rollout.as_bytes()).as_deref(),
            Some("Latest.")
        );
    }

    #[test]
    fn commentary_alone_is_not_an_answer() {
        let commentary = commentary();
        let task_started = task_started();
        // The mid-turn wedge case: interim notes only. Killing here would throw
        // away a run that never reported.
        let rollout = format!("{task_started}\n{commentary}\n");
        assert!(!scan(&rollout, 0));
    }

    #[test]
    fn a_previous_turns_answer_does_not_count() {
        let commentary = commentary();
        let final_answer = answer_record();
        let task_started = task_started();
        // A resume appends to the same rollout. The prior turn's answer must not
        // make us kill a resume that has produced nothing yet.
        let prior = format!("{task_started}\n{final_answer}\n");
        let baseline = u64::try_from(prior.len()).expect("test fixture fits in u64");
        let rollout = format!("{prior}{task_started}\n{commentary}\n");
        assert!(!scan(&rollout, baseline));
        // Sanity: without the baseline the stale answer would have counted,
        // which is exactly the misfire the offset prevents.
        assert!(scan(&rollout, 0));
    }

    // The offset is immune to clock resolution: an earlier turn that completed
    // in the *same second* as this run's launch is still excluded, where a
    // second-truncated timestamp comparison would have let it through and
    // licensed killing a resume that had produced nothing.
    #[test]
    fn a_prior_answer_in_the_same_second_does_not_count() {
        let same_second_answer = fixtures::timestamp(
            &fixtures::assistant_message("Old answer.", "final_answer"),
            "2026-08-11T07:25:08.100Z",
        );
        let prior = format!("{same_second_answer}\n");
        let baseline = u64::try_from(prior.len()).expect("test fixture fits in u64");
        let launched_same_second = fixtures::timestamp(
            &fixtures::event(Some("event_msg"), "task_started"),
            "2026-08-11T07:25:08.900Z",
        );
        let rollout = format!("{prior}{launched_same_second}\n");
        assert!(!scan(&rollout, baseline));
    }

    // The last-event probe must be scoped to this run's bytes, like the answer
    // check. A resume that stalls before writing anything parseable must report
    // no event of its own rather than inheriting the previous turn's, since that
    // field's whole purpose is saying what *this* run was doing when it froze.
    #[test]
    fn last_event_is_scoped_to_this_run() {
        let final_answer = answer_record();
        let task_started = task_started();
        let prior = format!("{task_started}\n{final_answer}\n");
        let baseline = u64::try_from(prior.len()).expect("test fixture fits in u64");

        // A resume that has written nothing of its own yet.
        let bytes = prior.clone().into_bytes();
        assert_eq!(
            last_event(Scope::From(RolloutOffset(baseline)).bytes(&bytes)),
            None,
            "a run that wrote nothing must not inherit the prior turn's event"
        );
        // Unscoped, it would have reported the previous turn's answer event,
        // the misreport this scoping prevents.
        assert_eq!(last_event(&bytes).as_deref(), Some("response_item/message"));

        // Once the run does write, its own last event is reported.
        let tool_call =
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec"}}"#;
        let resumed = format!("{prior}{task_started}\n{tool_call}\n");
        let bytes = resumed.into_bytes();
        assert_eq!(
            last_event(Scope::From(RolloutOffset(baseline)).bytes(&bytes)).as_deref(),
            Some("response_item/custom_tool_call")
        );
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let final_answer = answer_record();
        let rollout = format!("not json at all\n{final_answer}\n");
        assert!(scan(&rollout, 0));
    }

    // A baseline landing mid-line leaves an unparseable fragment, which must be
    // skipped without hiding the answer that follows it.
    #[test]
    fn a_baseline_inside_a_line_skips_only_that_fragment() {
        let final_answer = answer_record();
        let task_started = task_started();
        let rollout = format!("{task_started}\n{final_answer}\n");
        let baseline = u64::try_from(task_started.len() / 2).expect("fits");
        assert!(scan(&rollout, baseline));
    }

    // A rollout shorter than the baseline was rotated or replaced; scanning it
    // whole could read another run's turn, so it must yield nothing.
    #[test]
    fn a_truncated_rollout_yields_nothing() {
        let final_answer = answer_record();
        let rollout = format!("{final_answer}\n");
        let baseline = u64::try_from(rollout.len() + 1000).expect("fits");
        assert!(!scan(&rollout, baseline));
    }

    fn rollout_source(baseline: Option<u64>) -> CodexRollout {
        let (_tx, rx) = tokio::sync::watch::channel(None);
        CodexRollout {
            session_rx: rx,
            home: None,
            baseline: baseline.map(RolloutOffset),
            cached_transcript: None,
            warned: false,
            gave_up: false,
            stdout: std::sync::Arc::default(),
            read_from: None,
            rollout_progress: 0,
            last_total: None,
            mid_line: false,
            observed: false,
        }
    }

    fn scratch_file(name: &str, content: &str) -> PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join(name);
        std::fs::write(&path, content).expect("write rollout");
        path
    }

    // A cold rollout is compressed until codex restores it for the resume.
    #[tokio::test]
    async fn a_compressed_rollout_is_not_watched_until_it_is_restored() {
        let home = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        std::fs::create_dir_all(home.join("sessions")).expect("home");
        let plain = home.join("sessions/rollout-1-foo.jsonl");
        let compressed = home.join("sessions/rollout-1-foo.jsonl.zst");
        let before = format!("{}\n", fixtures::metadata("foo"));
        let cold = zstd::stream::encode_all(before.as_bytes(), 3).expect("zstd");
        std::fs::write(&compressed, cold).expect("cold");
        let (_tx, rx) = tokio::sync::watch::channel(Some("foo".to_owned()));
        let baseline = u64::try_from(before.len()).expect("fits");
        let mut source = CodexRollout {
            session_rx: rx,
            home: Some(home.clone()),
            ..rollout_source(Some(baseline))
        };
        assert!(source.observe().await.raw.is_none());
        assert!(source.cached_transcript.is_none() && !source.warned);
        std::fs::write(&plain, format!("{before}{}\n", answer_record())).expect("restored");
        std::fs::remove_file(&compressed).expect("removed");
        let seen = source.observe().await;
        assert!(seen.raw.is_some_and(|len| len > baseline));
        assert_eq!(seen.progress, 1);
        std::fs::remove_dir_all(&home).expect("cleanup");
    }

    fn refresh(tokens: u64) -> String {
        format!(
            r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{tokens}}}}}}}}}"#
        )
    }

    async fn counted(source: &mut CodexRollout, path: &std::path::Path) -> u64 {
        let len = std::fs::metadata(path).expect("stat").len();
        source.count(path, len).await;
        source.rollout_progress
    }

    // The resumed turn's refreshes repeat the earlier turns' total, and a
    // baseline inside a line leaves that line's tail before this run's bytes:
    // neither is progress. A partial line waits for its newline.
    #[tokio::test]
    async fn counting_starts_at_the_run_and_skips_what_came_before() {
        let before = format!("{}\n", refresh(7));
        let half = "{\"type\":\"response_item\",";
        let path = scratch_file("rollout.jsonl", &format!("{before}{half}"));
        let baseline = u64::try_from(before.len() + half.len()).expect("fits");
        let mut source = rollout_source(Some(baseline));
        assert_eq!(counted(&mut source, &path).await, 0);
        assert!(source.observed);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open");
        use std::io::Write as _;
        write!(file, "\"payload\":{{}}}}\n{}\n{{\"partial", refresh(7)).expect("append");
        assert_eq!(
            counted(&mut source, &path).await,
            0,
            "the earlier line's tail and an unchanged refresh are not progress"
        );
        writeln!(file, "\":1}}\n{}", refresh(9)).expect("append");
        assert_eq!(
            counted(&mut source, &path).await,
            2,
            "the completed line and new usage are"
        );
    }

    fn exec(line: &str) -> serde_json::Value {
        serde_json::from_str(line).expect("fixture parses")
    }

    #[test]
    fn stdout_counts_lifecycle_events_and_keeps_retry_notices_apart() {
        let stdout = StdoutProgress::default();
        assert!(
            stdout
                .observe(&exec(r#"{"type":"thread.started","thread_id":"t"}"#))
                .is_none()
        );
        stdout.observe(&exec(
            r#"{"type":"item.started","item":{"id":"i","type":"command_execution"}}"#,
        ));
        assert_eq!(stdout.events(), 2);
        let notice = stdout.observe(&exec(
            r#"{"type":"error","message":"Reconnecting... 1/5 (Selected model is at capacity. Please try a different model.)"}"#,
        ));
        assert!(notice.is_some_and(|n| n.message.starts_with("Reconnecting... 1/5")));
        // A warning printed as an error is neither progress nor a notice.
        assert!(
            stdout
                .observe(&exec(r#"{"type":"error","message":"model warning"}"#))
                .is_none()
        );
        assert_eq!(stdout.events(), 2);
        assert!(
            stdout
                .retry_notice()
                .is_some_and(|n| n.message.contains("at capacity"))
        );
        assert!(!stdout.turn_ended());
        stdout.observe(&exec(r#"{"type":"turn.completed","usage":{}}"#));
        assert!(stdout.turn_ended());
    }
}

#[cfg(test)]
mod authority_tests {
    use super::*;

    fn timings(stall: Option<std::time::Duration>) -> Timings {
        Timings {
            poll_interval: std::time::Duration::from_millis(1),
            quiet_grace: std::time::Duration::ZERO,
            stall_grace: stall,
        }
    }

    #[tokio::test]
    async fn the_whole_file_scope_never_licenses_watchdog_judgment() {
        let (_tx, rx) = tokio::sync::watch::channel(Some("foo".to_string()));
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(10),
                wait_for_stranded_completion(
                    rx,
                    None,
                    Scope::WholeFile,
                    std::sync::Arc::default(),
                    timings(Some(std::time::Duration::ZERO)),
                )
            )
            .await
            .is_err()
        );
    }

    // No baseline and no rollout: no answer can be licensed, and the run is
    // still bounded.
    #[tokio::test]
    async fn an_untrusted_scope_stalls_without_an_answer() {
        let (_tx, rx) = tokio::sync::watch::channel(Some("foo".to_string()));
        let verdict = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_stranded_completion(
                rx,
                None,
                Scope::Untrusted,
                std::sync::Arc::default(),
                timings(Some(std::time::Duration::ZERO)),
            ),
        )
        .await
        .expect("an unobservable run is bounded");
        assert!(verdict.kind == Kind::Stalled);
        assert!(verdict.final_answer.is_none());
        assert!(verdict.reason.contains("could not be observed"));
    }

    // A fresh run that never prints its session id is bounded too.
    #[tokio::test]
    async fn a_run_with_no_session_id_stalls() {
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let stdout = std::sync::Arc::new(StdoutProgress::default());
        stdout.observe(
            &serde_json::from_str(r#"{"type":"error","message":"Reconnecting... 2/5 (x)"}"#)
                .expect("fixture parses"),
        );
        let verdict = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_stranded_completion(
                rx,
                None,
                Scope::From(RolloutOffset(0)),
                stdout,
                timings(Some(std::time::Duration::ZERO)),
            ),
        )
        .await
        .expect("a run with no session id is bounded");
        assert!(verdict.kind == Kind::Stalled);
        assert!(
            verdict
                .reason
                .contains("last retry notice: Reconnecting... 2/5 (x)")
        );
    }

    // With the stall branch off, nothing fires on a run that answered nothing.
    #[tokio::test]
    async fn a_disabled_stall_branch_never_fires() {
        let (_tx, rx) = tokio::sync::watch::channel(None);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                wait_for_stranded_completion(
                    rx,
                    None,
                    Scope::Untrusted,
                    std::sync::Arc::default(),
                    timings(None),
                )
            )
            .await
            .is_err()
        );
    }
}
