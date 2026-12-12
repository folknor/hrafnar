//! Progress watchdog: source-owned observations and answer evidence, shared
//! patience. Two clocks, because the two verdicts ask different questions.
//! Stranded asks whether a run that answered has stopped writing, so it reads
//! the raw length of what the source watches. Stalled asks whether a run is
//! still getting anywhere, so it reads a progress count the source defines.
//! The stall clock starts at spawn and runs whether or not the source can be
//! observed: a run nothing can be seen of is bounded like any other.
//! The Codex source and its measured policy live on `src/harness/codex/watch.rs`.
//! Other adapters must supply their own measured policy;
//! generic timings disable stall detection by default.

use std::time::{Duration, Instant};

/// Polling and patience settings, injectable so tests can drive the whole
/// watchdog in milliseconds instead of minutes.
#[derive(Clone, Copy)]
pub struct Timings {
    /// How often to stat/read the rollout. Cheap (a stat, plus a read only when
    /// the file grew), and slow enough to be invisible next to a long turn.
    pub poll_interval: Duration,
    /// How long observed progress must stay unchanged, *after* a final
    /// answer exists, before we call it stranded. The cost of firing early is
    /// killing a run that was about to continue; the cost of firing late is a
    /// few idle minutes.
    pub quiet_grace: Duration,
    /// How long progress must stay unchanged with *no* answer before we call
    /// the run stalled, counted from spawn. `None` disables the stall branch
    /// entirely.
    ///
    /// This one is a timeout, and is named as such deliberately; see the module
    /// docs for why the honest name matters.
    pub stall_grace: Option<Duration>,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            poll_interval: crate::timings::POLL_INTERVAL,
            quiet_grace: crate::timings::QUIET_GRACE,
            stall_grace: None,
        }
    }
}

/// Which of the two failure shapes the poller detected.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The source holds an answer and the process has gone quiet.
    Stranded,
    /// No answer is known and progress exceeded its measured silence budget.
    Stalled,
}

/// Verdict handed back to the runner when the watchdog fires.
pub struct Verdict<E = String> {
    pub kind: Kind,
    /// Exact answer that licensed a stranded kill, scoped to this run.
    pub final_answer: Option<String>,
    /// Operator-facing explanation, printed before we kill the child.
    pub reason: String,
    /// How long the clock that fired had seen nothing: the raw length for a
    /// stranded run, progress for a stalled one. Recorded on the digest and in
    /// the incident bundle: if the stall branch ever misfires on a healthy
    /// run, this is the number that shows how close the call was.
    pub quiet_secs: u64,
    /// `type/payload.type` of the last event in the rollout: what codex was
    /// doing when it went quiet.
    pub last_event: Option<E>,
    /// Whether the source could ever be read. A stall decided without it
    /// rests on the harness's output alone, and says so.
    pub source_observed: bool,
}

impl<E> Verdict<E> {
    /// The cause recorded for the kill. `reason` is the longer operator-facing
    /// explanation of the same verdict; this is its fixed, persisted name.
    pub fn termination(&self) -> crate::harness::Termination {
        use crate::harness::{Termination, WatchdogTermination};
        Termination::Watchdog(match self.kind {
            Kind::Stranded => WatchdogTermination::Stranded,
            Kind::Stalled => WatchdogTermination::Stalled {
                quiet_secs: self.quiet_secs,
            },
        })
    }
}

/// Answer and diagnostic evidence from one successful source read. None from
/// Source::evidence means unreadable, not a successful read with no answer.
pub(crate) struct Evidence<A, E = String> {
    pub answer: Option<A>,
    pub last_event: Option<E>,
}

/// One poll of a source. `raw` is the length of what it watches, `None` while
/// it cannot be observed; `progress` only ever grows, and grows only when the
/// run got somewhere. Sources own both definitions; the monitor owns elapsed
/// patience, never harness decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub raw: Option<u64>,
    pub progress: u64,
}

pub(crate) trait Source {
    type Answer;
    type Event: std::fmt::Display;
    async fn observe(&mut self) -> Observation;
    /// `None` when no answer evidence can be read: no answer is known.
    async fn evidence(&mut self) -> Option<Evidence<Self::Answer, Self::Event>>;
}

pub(crate) struct Detection<A, E> {
    pub kind: Kind,
    pub evidence: Evidence<A, E>,
    pub quiet_secs: u64,
}

pub(crate) async fn monitor<S: Source>(
    source: &mut S,
    timings: Timings,
) -> Detection<S::Answer, S::Event> {
    let mut raw: Option<u64> = None;
    let mut raw_change = Instant::now();
    let mut progress = 0;
    let mut progress_change = Instant::now();
    loop {
        tokio::time::sleep(timings.poll_interval).await;
        let seen = source.observe().await;
        if seen.raw != raw {
            raw = seen.raw;
            raw_change = Instant::now();
        }
        if seen.progress != progress {
            progress = seen.progress;
            progress_change = Instant::now();
        }
        let raw_quiet = raw_change.elapsed();
        let stranded_due = raw.is_some() && raw_quiet >= timings.quiet_grace;
        let stall_quiet = progress_change.elapsed();
        let stall_due = timings
            .stall_grace
            .is_some_and(|grace| stall_quiet >= grace);
        if !stranded_due && !stall_due {
            continue;
        }
        let evidence = source.evidence().await;
        // The evidence read takes time, and either source may have moved
        // during it: look once more before stopping the run, so a verdict
        // never rests on a reading older than the decision.
        let again = source.observe().await;
        match evidence {
            Some(evidence) if evidence.answer.is_some() => {
                // An answer always prevents a stall; it strands the run only
                // once the raw length has stopped moving, the answer included.
                if stranded_due {
                    if again.raw != raw {
                        raw = again.raw;
                        raw_change = Instant::now();
                        continue;
                    }
                    return Detection {
                        kind: Kind::Stranded,
                        evidence,
                        quiet_secs: raw_quiet.as_secs(),
                    };
                }
            }
            evidence if stall_due => {
                if again.progress != progress {
                    progress = again.progress;
                    progress_change = Instant::now();
                    continue;
                }
                // A failed read while the source is visible may have missed an
                // answer: read once more rather than stop a run that answered.
                let evidence = match evidence {
                    None if again.raw.is_some() => {
                        let evidence = source.evidence().await;
                        // That read took time too.
                        let last = source.observe().await;
                        if last.progress != progress {
                            progress = last.progress;
                            progress_change = Instant::now();
                            continue;
                        }
                        evidence
                    }
                    evidence => evidence,
                };
                if evidence.as_ref().is_some_and(|e| e.answer.is_some()) {
                    continue;
                }
                return Detection {
                    kind: Kind::Stalled,
                    evidence: evidence.unwrap_or(Evidence {
                        answer: None,
                        last_event: None,
                    }),
                    quiet_secs: stall_quiet.as_secs(),
                };
            }
            _ => {}
        }
    }
}

// Preserve the established caller seam; Codex owns rollout IO and verdict prose.
pub use crate::harness::codex::watch::wait_for_stranded_completion;

#[cfg(test)]
mod tests {
    use super::*;

    /// Replays observations, repeating the last one forever.
    struct Probe {
        observations: std::collections::VecDeque<Observation>,
        last: Observation,
        answers: std::collections::VecDeque<Option<Evidence<String>>>,
        evidence_reads: usize,
    }
    impl Probe {
        fn new(
            observations: impl IntoIterator<Item = (Option<u64>, u64)>,
            answers: impl IntoIterator<Item = Option<Evidence<String>>>,
        ) -> Self {
            Self {
                observations: observations
                    .into_iter()
                    .map(|(raw, progress)| Observation { raw, progress })
                    .collect(),
                last: Observation {
                    raw: None,
                    progress: 0,
                },
                answers: answers.into_iter().collect(),
                evidence_reads: 0,
            }
        }
    }
    impl Source for Probe {
        type Answer = String;
        type Event = String;
        async fn observe(&mut self) -> Observation {
            if let Some(next) = self.observations.pop_front() {
                self.last = next;
            }
            self.last
        }
        async fn evidence(&mut self) -> Option<Evidence<Self::Answer, Self::Event>> {
            self.evidence_reads += 1;
            self.answers.pop_front().unwrap_or(None)
        }
    }

    fn answered(text: &str) -> Option<Evidence<String>> {
        Some(Evidence {
            answer: Some(text.into()),
            last_event: Some("final".into()),
        })
    }

    fn unanswered() -> Option<Evidence<String>> {
        Some(Evidence {
            answer: None,
            last_event: None,
        })
    }

    fn instant(stall: Option<Duration>) -> Timings {
        Timings {
            poll_interval: Duration::from_millis(1),
            quiet_grace: Duration::ZERO,
            stall_grace: stall,
        }
    }

    async fn resolve(probe: &mut Probe, timings: Timings) -> Detection<String, String> {
        tokio::time::timeout(Duration::from_secs(1), monitor(probe, timings))
            .await
            .expect("monitor resolves")
    }

    #[tokio::test]
    async fn an_answer_strands_once_the_raw_length_is_still_and_never_stalls() {
        let mut probe = Probe::new([(Some(4), 0)], [answered("licensed")]);
        let detected = resolve(&mut probe, instant(Some(Duration::ZERO))).await;
        assert!(detected.kind == Kind::Stranded);
        assert_eq!(detected.evidence.answer.as_deref(), Some("licensed"));
        assert_eq!(probe.evidence_reads, 1);
    }

    // Nothing can be observed and no evidence can be read: the run is still
    // bounded. This is the run whose rollout was never found, or whose
    // baseline was unknown; its caller is blocked on it and cannot look in.
    #[tokio::test]
    async fn an_unobservable_run_still_stalls() {
        assert!(Timings::default().stall_grace.is_none());
        let mut probe = Probe::new([(None, 0)], [None]);
        let detected = resolve(&mut probe, instant(Some(Duration::ZERO))).await;
        assert!(detected.kind == Kind::Stalled);
        assert!(detected.evidence.answer.is_none());
    }

    // Raw growth that is not progress, the retry loop's no-op refreshes,
    // does not hold off a stall.
    #[tokio::test]
    async fn raw_growth_without_progress_stalls() {
        let mut probe = Probe::new(
            [(Some(1), 0), (Some(2), 0), (Some(3), 0)],
            [unanswered(), unanswered(), unanswered()],
        );
        let detected = resolve(&mut probe, instant(Some(Duration::ZERO))).await;
        assert!(detected.kind == Kind::Stalled);
    }

    // Progress that lands while the evidence is read defers the stall.
    #[tokio::test]
    async fn progress_seen_on_the_final_look_defers_the_stall() {
        // The poll sees no progress and reads the evidence; the final look
        // finds progress, so the verdict waits for a whole new grace.
        let mut probe = Probe::new([(Some(4), 0), (Some(9), 1)], [unanswered(), unanswered()]);
        let detected = resolve(&mut probe, instant(Some(Duration::ZERO))).await;
        assert!(detected.kind == Kind::Stalled);
        assert_eq!(probe.evidence_reads, 2, "the first verdict was deferred");
    }

    // An answer holds off a stall for as long as the run keeps writing.
    #[tokio::test]
    async fn an_answered_run_that_keeps_writing_is_never_stalled() {
        let mut probe = Probe::new(
            (1..).map(|n| (Some(n), 0)).take(10_000),
            std::iter::repeat_with(|| answered("still going")).take(10_000),
        );
        let timings = Timings {
            poll_interval: Duration::from_millis(1),
            quiet_grace: Duration::from_secs(3600),
            stall_grace: Some(Duration::ZERO),
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(50), monitor(&mut probe, timings))
                .await
                .is_err()
        );
    }
}
