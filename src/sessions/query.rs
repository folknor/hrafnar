//! Explicit snapshots, not an immutable process cache: messages deliberately
//! refresh after another owner records a turn. Epoch ties retain append order;
//! epochs across public/private files are historical clocks, not a total order.
use super::{Elided, Hidden, SessionRow, Unread};
use anyhow::{Result, bail};

/// `T` is how the rows hold their prompts and response (`SessionRow`): a
/// reader that never shows them reads `Elided` (`read_elided`), and the
/// type keeps their absence from passing for empty text.
pub struct Snapshot<T = String> {
    pub rows: Vec<SessionRow<T>>,
    /// What the read left out: `rows` is all there is only when it is empty.
    pub unread: Unread,
}
impl<T> From<super::LogRead<T>> for Snapshot<T> {
    fn from(read: super::LogRead<T>) -> Self {
        let super::LogRead { rows, unread } = read;
        Self { rows, unread }
    }
}
impl Snapshot {
    /// With the prompts and response: about nine tenths of the log's bytes
    /// held for as long as the snapshot lives. `read_elided` unless they are
    /// shown.
    pub fn read() -> Self {
        Self::read_in(crate::data::DataDir::process())
    }
    /// The session log of `data`, for a reader whose other records come from
    /// there rather than the process data directory.
    pub fn read_in(data: &crate::data::DataDir) -> Self {
        Self::reported(Self::read_quiet_in(data))
    }
    /// As `read_in`, reporting nothing about rows it could not read: for a
    /// gate whose answer matters only when something is waiting on it.
    pub fn read_quiet_in(data: &crate::data::DataDir) -> Self {
        super::read_log_in(data).into()
    }
    pub fn empty() -> Self {
        Self::of(Vec::new())
    }
}
impl Snapshot<super::FirstLine> {
    /// As `read`, keeping only the first line of each prompt and response
    /// (`FirstLine`): the same rows, and the same lines left out.
    pub fn read_first_lines() -> Self {
        Self::reported(super::read_log_in(crate::data::DataDir::process()).into())
    }
}
impl Snapshot<Elided> {
    /// As `read`, without the prompts and response: the same rows, and the
    /// same lines left out (`Elided`).
    pub fn read_elided() -> Self {
        Self::read_elided_in(crate::data::DataDir::process())
    }
    pub fn read_elided_in(data: &crate::data::DataDir) -> Self {
        Self::reported(Self::read_elided_quiet_in(data))
    }
    pub fn read_elided_quiet_in(data: &crate::data::DataDir) -> Self {
        super::read_log_in(data).into()
    }
}
impl<T> Snapshot<T> {
    fn reported(self) -> Self {
        super::report_problems(&self.unread.problems);
        self
    }
    /// A snapshot of exactly `rows`, with nothing left out.
    pub fn of(rows: Vec<SessionRow<T>>) -> Self {
        Self {
            rows,
            unread: Unread::default(),
        }
    }
    pub fn find(&self, id: &str) -> Option<Session<'_, T>> {
        Session::new(self.rows.iter().filter(|r| r.session_id == id).collect())
    }
    pub fn sessions(&self) -> Vec<Session<'_, T>> {
        let mut groups: std::collections::BTreeMap<&str, Vec<&SessionRow<T>>> =
            std::collections::BTreeMap::new();
        for row in &self.rows {
            groups.entry(&row.session_id).or_default().push(row);
        }
        groups.into_values().filter_map(Session::new).collect()
    }
    /// Filters rows already decoded, deliberately: a listing reads every
    /// project's rows first, because a session's latest row can lie in
    /// another project (whether a queued message is this project's depends
    /// on it) and labels resolve across projects. Filtering while decoding
    /// would answer those from a partial log; `FirstLine` and `Elided` are
    /// what keep the whole read small. Runs after the reader is known to be
    /// there, since matching can canonicalize recorded paths.
    pub fn retain_project(&mut self, matcher: &crate::project::ProjectMatch) {
        self.rows.retain(|r| matcher.holds(&r.project));
    }
    pub fn latest(&self, id: &str) -> Option<&SessionRow<T>> {
        self.find(id).map(|s| s.latest())
    }
    pub fn require(&self, id: &str) -> Result<Session<'_, T>> {
        self.find(id).ok_or_else(|| self.missing(id))
    }
    /// The refusal of a caller that decides on session `id`'s whole record,
    /// when part of it may be among what was not read. The rows that were
    /// read, if any, cannot say what the others held.
    pub fn hidden(&self, id: &str) -> Option<anyhow::Error> {
        let hidden = self.unread.hiding(id).into_iter().next()?;
        Some(match hidden {
            Hidden::Row(_) => anyhow::anyhow!(
                "session {id} is recorded on this host, but a row that names it cannot be \
                 read: {hidden}\n  Repair that line, or delete it to go on with what the rest \
                 of the log says."
            ),
            Hidden::File(_) => anyhow::anyhow!(
                "what this host recorded of session {id} is unknown: {hidden}\n  Restore \
                 access to it, then retry."
            ),
        })
    }
    /// The part of `hidden` that is specific to `id`: a skipped line that
    /// may name it, never a whole unreadable file.
    pub fn hidden_line(&self, id: &str) -> Option<anyhow::Error> {
        let named = matches!(self.unread.hiding(id).first(), Some(Hidden::Row(_)));
        named.then(|| self.hidden(id)).flatten()
    }
    /// Why `find(id)` had no answer: the record is there and cannot be read,
    /// or there is none. The two are never reported alike.
    pub fn missing(&self, id: &str) -> anyhow::Error {
        self.hidden(id).unwrap_or_else(|| not_found(id))
    }
}
pub struct Session<'a, T = String> {
    pub rows: Vec<&'a SessionRow<T>>,
}
impl<'a, T> Session<'a, T> {
    fn new(mut rows: Vec<&'a SessionRow<T>>) -> Option<Self> {
        rows.sort_by_key(|r| r.epoch_secs);
        (!rows.is_empty()).then_some(Self { rows })
    }
    pub fn opener(&self) -> &'a SessionRow<T> {
        self.rows[0]
    }
    pub fn latest(&self) -> &'a SessionRow<T> {
        self.rows.last().expect("nonempty session query")
    }

    /// What the session's prompt cache is aged from. The latest model
    /// evidence over every row, a row written before evidence was recorded
    /// counting at its completion time: an invocation that showed no model
    /// work never moves the clock, so a resume that died before the model
    /// cannot make a cold session look warm. With no evidence on any row the
    /// warmth is unknown, and the session is aged from its opener: one
    /// window to continue an opener that died before the model, never one a
    /// string of evidence-free attempts could keep extending.
    pub fn cache_clock(&self) -> CacheClock {
        let evidenced = self
            .rows
            .iter()
            .filter_map(|row| match row.warmth {
                Some(warmth) => warmth.at,
                None => row.epoch_secs,
            })
            .max();
        let opener = self.opener();
        match (evidenced, opener.epoch_secs) {
            (Some(at), _) => CacheClock::Warm(at),
            (None, Some(at)) => CacheClock::Unknown { opener: Some(at) },
            // A legacy opener with no usable time keeps the old allowance; a
            // new one has nothing to bound its window with.
            (None, None) if opener.warmth.is_none() => CacheClock::Unknown { opener: None },
            (None, None) => CacheClock::Unanchored,
        }
    }
}

/// `Session::cache_clock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheClock {
    /// Last known written at this time.
    Warm(u64),
    /// Never shown written; `opener` is the session's first row's time.
    Unknown { opener: Option<u64> },
    /// Never shown written, and the opener's time is unusable on a row new
    /// enough to have recorded evidence: no window can be bounded.
    Unanchored,
}

impl CacheClock {
    /// The time the session is aged from, if any.
    pub fn epoch(self) -> Option<u64> {
        match self {
            Self::Warm(at) => Some(at),
            Self::Unknown { opener } => opener,
            Self::Unanchored => None,
        }
    }
}
pub fn not_found(id: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "no record of session {id} on this host\n  `hrafnar sessions` lists the sessions this host's hrafnar runs created."
    )
}
pub fn assert_project(
    id: &str,
    recorded: &str,
    selected: &std::path::Path,
    selector: &str,
) -> Result<()> {
    if !crate::project::same_project(recorded, selected) {
        bail!(
            "session {id} belongs to {recorded}, not {} (-C {selector})",
            selected.display()
        );
    }
    Ok(())
}
pub struct Observation {
    pub live: Vec<crate::inflight::Live>,
    pub queued: Vec<String>,
    /// Markers that exist but could not be read, and directory failures.
    /// `state` answers `Ambiguous` for every session one of them hides, so a
    /// lost marker refuses rather than reading as idle.
    pub unreadable: Vec<crate::inflight::Unreadable>,
}
pub enum State<'a, T = String> {
    InFlight(&'a crate::inflight::Live),
    CleanupPending(&'a crate::inflight::Live),
    HandoffPending(&'a crate::inflight::Live),
    /// Directory scanning is not atomic. Multiple observed live markers are
    /// ambiguous evidence, not proof that two harnesses actually overlapped.
    /// Also a marker of the session that could not be read: what it says is
    /// unknown, so the session is never taken for idle.
    /// `Observation::unreadable_for` tells the two apart.
    Ambiguous,
    Queued(Option<&'a SessionRow<T>>),
    Idle(&'a SessionRow<T>),
    Unknown,
}
impl Observation {
    /// A marker whose exact run has already published its receipt is no
    /// steering target, whatever is left of it on disk (removal follows the
    /// receipt and may fail): it is dropped before anything is classified, so
    /// it can neither be interrupted again nor make the session ambiguous.
    /// What follows such a run is its launch's claim (`crate::claims`).
    /// The same holds for an unreadable marker whose file name names a run
    /// with a published receipt: it is residue, and must not block steering
    /// the run that followed it. A legacy name or an unreadable receipt proves
    /// nothing, so those stay.
    pub fn capture(data_root: Option<&std::path::Path>) -> Self {
        Self::capture_with(data_root, crate::inflight::scan(data_root, true))
    }

    /// `capture` for a reader: it removes no stale marker.
    pub fn observe(data_root: Option<&std::path::Path>) -> Self {
        Self::capture_with(data_root, crate::inflight::scan(data_root, false))
    }

    fn capture_with(data_root: Option<&std::path::Path>, scan: crate::inflight::Scan) -> Self {
        let data = crate::data::DataDir::from_override(data_root);
        let done = |run: &str| {
            crate::sessions::handoff::RunId::try_from(run.to_owned())
                .ok()
                .is_some_and(|run| {
                    matches!(crate::sessions::handoff::read(&data, &run), Ok(Some(_)))
                })
        };
        let crate::inflight::Scan {
            mut live,
            mut unreadable,
        } = scan;
        live.retain(|m| !done(&m.run_id));
        unreadable.retain(|u| !u.run.as_deref().is_some_and(done));
        Self {
            live,
            queued: crate::claims::held_sessions(&data),
            unreadable,
        }
    }

    /// The read failures that hide what `id` is doing.
    pub fn unreadable_for<'a>(
        &'a self,
        id: &'a str,
    ) -> impl Iterator<Item = &'a crate::inflight::Unreadable> {
        self.unreadable.iter().filter(move |u| u.affects(id))
    }

    /// Why `id` classified `Ambiguous`, for a refusal: the unreadable marker
    /// when there is one, which retrying will not fix, else the scan race.
    pub fn ambiguous_reason(&self, id: &str) -> String {
        match self.unreadable_for(id).next() {
            Some(u) if u.session.is_none() => format!(
                "session {id}: the in-flight marker directory cannot be listed, so whether a \
                 run is in flight is unknown: {u}\n  Restore access to it, then retry."
            ),
            Some(u) => format!(
                "session {id}: an in-flight marker cannot be read, so whether a run is in \
                 flight is unknown: {u}\n  Restore access to it, or remove it if it is damaged \
                 and the session's last run and its teardown have both finished, then retry."
            ),
            None => format!("session {id}: ambiguous live-run observation; retry shortly"),
        }
    }

    pub fn state<'a, T>(&'a self, id: &str, snapshot: &'a Snapshot<T>) -> State<'a, T> {
        if self.unreadable_for(id).next().is_some() {
            return State::Ambiguous;
        }
        let matches: Vec<_> = self.live.iter().filter(|m| m.session_id == id).collect();
        let selected = match matches.as_slice() {
            [] => None,
            [only] => Some(*only),
            [a, b] if follows(a, b) => Some(*b),
            [a, b] if follows(b, a) => Some(*a),
            _ => return State::Ambiguous,
        };
        if let Some(m) = selected {
            return if m.cleanup_pending() {
                State::CleanupPending(m)
            } else if m.phase == crate::inflight::Phase::HandoffPending {
                State::HandoffPending(m)
            } else {
                State::InFlight(m)
            };
        }
        let row = snapshot.latest(id);
        if self.queued.iter().any(|s| s == id) {
            State::Queued(row)
        } else {
            row.map_or(State::Unknown, State::Idle)
        }
    }
}

// Exactly one automatic recovery is supported. This is target selection, not
// outcome merging: a waiter already holding the predecessor stays on it. The
// successor is selected only from exactly two markers that match here; any
// other set of live markers for a session is ambiguous.
fn follows(previous: &crate::inflight::Live, next: &crate::inflight::Live) -> bool {
    previous.phase == crate::inflight::Phase::HandoffPending
        && !previous.cleanup_pending()
        && !next.cleanup_pending()
        && previous.predecessor.is_none()
        && previous.run_id != next.run_id
        && crate::sessions::handoff::RunId::try_from(previous.run_id.clone()).is_ok()
        && crate::sessions::handoff::RunId::try_from(next.run_id.clone()).is_ok()
        && next
            .predecessor
            .as_ref()
            .is_some_and(|id| id.as_str() == previous.run_id)
        && previous.owner == next.owner
        && previous.session_id == next.session_id
        && previous.harness == next.harness
        && previous.project == next.project
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(epoch: Option<u64>, prompt: &str) -> SessionRow {
        serde_json::from_value(serde_json::json!({
            "timestamp": "t", "epoch_secs": epoch, "project": "/p", "hostname": "h",
            "audit_id": "a", "provider": "codex", "archetype": "bare", "session_id": "s",
            "operator_prompt": prompt, "assembled_prompt": prompt, "hrafnar_version": "0",
        }))
        .expect("row")
    }

    fn warm(epoch: u64, at: Option<u64>) -> SessionRow {
        let mut row = row(Some(epoch), "p");
        row.warmth = Some(super::super::Warmth { at });
        row
    }

    fn clock(rows: &[SessionRow]) -> CacheClock {
        Session::new(rows.iter().collect())
            .expect("rows")
            .cache_clock()
    }

    #[test]
    fn the_cache_clock_moves_only_on_model_evidence() {
        // The bug this exists for: a resume that died before the model
        // (evidence-free, later epoch) must not refresh a cold session.
        assert_eq!(
            clock(&[warm(100, Some(90)), warm(5000, None)]),
            CacheClock::Warm(90)
        );
        // The latest evidence wins, wherever it sits.
        assert_eq!(
            clock(&[warm(100, Some(90)), warm(200, Some(180)), warm(300, None)]),
            CacheClock::Warm(180)
        );
        // A row written before evidence was recorded counts at its epoch.
        assert_eq!(
            clock(&[row(Some(100), "legacy"), warm(5000, None)]),
            CacheClock::Warm(100)
        );
        // No evidence anywhere: one window from the opener, which later
        // evidence-free attempts never extend.
        assert_eq!(
            clock(&[warm(100, None), warm(1500, None), warm(3000, None)]),
            CacheClock::Unknown { opener: Some(100) }
        );
        assert_eq!(CacheClock::Unknown { opener: Some(100) }.epoch(), Some(100));
        // A new opener with no usable time bounds nothing; a legacy one keeps
        // its allowance.
        let mut unanchored = warm(100, None);
        unanchored.epoch_secs = None;
        assert_eq!(clock(&[unanchored]), CacheClock::Unanchored);
        assert_eq!(
            clock(&[row(None, "legacy")]),
            CacheClock::Unknown { opener: None }
        );
    }

    #[test]
    fn warmth_keeps_absent_and_unknown_apart_on_disk() {
        let unknown = warm(1, None);
        let json = serde_json::to_value(&unknown).expect("json");
        assert_eq!(json["warmth"], serde_json::json!({"at": null}));
        let back: SessionRow = serde_json::from_value(json).expect("row");
        assert_eq!(back.warmth, Some(super::super::Warmth { at: None }));
        let legacy = row(Some(1), "p");
        assert!(
            serde_json::to_value(&legacy)
                .expect("json")
                .get("warmth")
                .is_none()
        );
        assert_eq!(legacy.warmth, None);
        let mut damaged = serde_json::to_value(&legacy).expect("json");
        damaged["warmth"] = serde_json::Value::Null;
        let damaged: SessionRow = serde_json::from_value(damaged).expect("row");
        assert_eq!(damaged.warmth, Some(super::super::Warmth { at: None }));
    }

    #[test]
    fn only_explicit_recovery_can_supersede_a_pending_invocation() {
        let first: crate::inflight::Marker = serde_json::from_value(serde_json::json!({
            "session_id": "s", "provider": "codex", "project": "/p", "started_epoch": 1,
            "pid": std::process::id(), "run_id": "first", "protocol": 1, "phase": "handoff_pending",
        }))
        .expect("marker");
        let first = crate::inflight::Live {
            marker: first,
            state: crate::inflight::RunState::Running,
        };
        let mut second = first.clone();
        second.marker.run_id = "second".into();
        second.marker.predecessor = Some("first".to_owned().try_into().expect("run id"));
        let snapshot = Snapshot::empty();
        for phase in [
            crate::inflight::Phase::Running,
            crate::inflight::Phase::HandoffPending,
        ] {
            second.marker.phase = phase;
            for live in [
                vec![first.clone(), second.clone()],
                vec![second.clone(), first.clone()],
            ] {
                let observation = Observation {
                    live,
                    queued: Vec::new(),
                    unreadable: Vec::new(),
                };
                match observation.state("s", &snapshot) {
                    State::InFlight(m) | State::HandoffPending(m) => assert_eq!(m.run_id, "second"),
                    _ => panic!("explicit recovery should be selected"),
                }
            }
        }
        let rejects = |a: crate::inflight::Live, b: crate::inflight::Live| {
            assert!(matches!(
                Observation {
                    live: vec![a, b],
                    queued: Vec::new(),
                    unreadable: Vec::new()
                }
                .state("s", &snapshot),
                State::Ambiguous
            ));
        };
        let mut changed = second.clone();
        changed.marker.predecessor = None;
        rejects(first.clone(), changed);
        let mut changed = first.clone();
        changed.marker.phase = crate::inflight::Phase::Running;
        rejects(changed, second.clone());
        let mut changed = second.clone();
        changed.marker.project = "/other".into();
        rejects(first.clone(), changed);
        let mut changed = second.clone();
        changed.marker.harness = "claude".into();
        rejects(first.clone(), changed);
        let mut changed = second.clone();
        changed.marker.owner = crate::process::ProcessIdentity::recorded(1, None).expect("owner");
        rejects(first.clone(), changed);
        let mut changed = first.clone();
        changed.marker.predecessor = Some("second".to_owned().try_into().expect("id"));
        rejects(changed, second.clone());
        let mut changed = second.clone();
        changed.marker.predecessor = Some("second".to_owned().try_into().expect("id"));
        rejects(first.clone(), changed);
        let mut changed = first.clone();
        changed.state = crate::inflight::RunState::CleanupPending;
        rejects(changed, second.clone());
        assert!(matches!(
            Observation {
                live: vec![first.clone(), second, first],
                queued: Vec::new(),
                unreadable: Vec::new()
            }
            .state("s", &snapshot),
            State::Ambiguous
        ));
    }

    #[test]
    fn queries_share_stable_epoch_order_and_state_precedence() {
        let snapshot = Snapshot::of(vec![
            row(Some(7), "first"),
            row(None, "old"),
            row(Some(7), "last"),
        ]);
        assert_eq!(
            snapshot
                .require("s")
                .expect("session")
                .opener()
                .operator_prompt,
            "old"
        );
        assert_eq!(
            snapshot.latest("s").expect("latest").operator_prompt,
            "last"
        );
        assert_eq!(snapshot.sessions()[0].latest().operator_prompt, "last");
        assert!(snapshot.require("missing").is_err());
        let marker: crate::inflight::Marker = serde_json::from_value(serde_json::json!({
            "session_id": "s", "provider": "codex", "project": "/p", "started_epoch": 1,
            "pid": std::process::id(), "run_id": "run", "protocol": 1,
        }))
        .expect("marker");
        let live = crate::inflight::Live {
            marker,
            state: crate::inflight::RunState::Running,
        };
        let mut observation = Observation {
            live: vec![],
            queued: vec![],
            unreadable: vec![],
        };
        assert!(matches!(observation.state("s", &snapshot), State::Idle(_)));
        assert!(matches!(
            observation.state("unknown", &snapshot),
            State::Unknown
        ));
        observation.queued.push("s".into());
        assert!(matches!(
            observation.state("s", &snapshot),
            State::Queued(Some(_))
        ));
        observation.live.push(live.clone());
        assert!(matches!(
            observation.state("s", &snapshot),
            State::InFlight(_)
        ));
        observation.live[0].state = crate::inflight::RunState::CleanupPending;
        assert!(matches!(
            observation.state("s", &snapshot),
            State::CleanupPending(_)
        ));
        observation.live.push(live);
        assert!(matches!(
            observation.state("s", &snapshot),
            State::Ambiguous
        ));
    }
}
