//! `hrafnar ps`: what is running on this host now, across projects.
//!
//! Two records are joined, each the authority for its own part:
//!
//! - the open launches (`launches::open`): every `hrafnar` run or message
//!   whose command has not ended, with its labels, project and selection.
//!   That includes what no marker shows yet: a run queued behind the host
//!   launch lock, a fresh run whose harness has not reported its session,
//!   a launch between attempts.
//! - the steering observation (`sessions::query::Observation`), the same one
//!   `hrafnar message` and `hrafnar interrupt` decide on, so what this calls
//!   in flight is exactly what they would act on. Each session's state is
//!   classified over every marker before any selection applies, so a
//!   launch left out can still make a listed session ambiguous.
//!
//! A run attaches to the launch its marker names. One whose launch is not
//! among those read (sealed, its owner gone, admitted after the launches
//! were read, or a marker older than launch ids) is listed on its own, so
//! nothing a marker shows is dropped. A launch with no
//! run observed says only that, plus what its journal holds: an attempt with
//! no outcome line may still be starting, or may have ended with that write
//! failing, and the listing does not guess which.

use anyhow::Result;
use std::collections::BTreeMap;

use crate::{harness, launches, project, sessions};

/// Which launches to list: every predicate holds on the same launch.
#[derive(Default)]
pub(super) struct Selection {
    /// Each must be among the labels the launch was given itself.
    pub labels: BTreeMap<String, String>,
    /// The Claude Code session at the entry to its hrafnar tree
    /// (`launches::Tags::claude_code_session`).
    pub claude_session: Option<String>,
    /// The project it runs in.
    pub project: Option<project::ProjectRoot>,
}

impl Selection {
    fn is_empty(&self) -> bool {
        !self.names_launches() && self.project.is_none()
    }

    /// Whether it asks for something only a launch records, which a run
    /// listed on its own cannot be shown to match.
    fn names_launches(&self) -> bool {
        !self.labels.is_empty() || self.claude_session.is_some()
    }

    fn tags(&self, tags: &launches::Tags) -> bool {
        self.claude_session
            .as_ref()
            .is_none_or(|id| tags.claude_code_session.as_ref() == Some(id))
            && self
                .labels
                .iter()
                .all(|(k, v)| tags.labels.get(k) == Some(v))
    }

    /// An unknown project is kept: the listing answers what may already be
    /// running there, and a launch left out would read as not running.
    ///
    /// `same_project`, not a memoised `project::ProjectMatch`: a watch
    /// outlives what one of those may assume of the filesystem.
    fn project(&self, recorded: Option<&str>) -> bool {
        match (&self.project, recorded) {
            (Some(root), Some(recorded)) => project::same_project(recorded, root.as_path()),
            _ => true,
        }
    }
}

/// What a session's run is doing, as steering classifies it.
#[derive(serde::Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RunState {
    InFlight,
    Recording,
    CleanupPending,
    Ambiguous,
}

impl RunState {
    fn tag(self) -> &'static str {
        match self {
            Self::InFlight => "in flight",
            Self::Recording => "recording",
            Self::CleanupPending => "cleanup pending",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// A launch's state: its runs' when they agree, `mixed` when they do not,
/// `no_turn` with none observed, `unknown` when a marker that could show
/// one cannot be read.
#[derive(serde::Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum LaunchState {
    InFlight,
    Recording,
    CleanupPending,
    Ambiguous,
    Mixed,
    NoTurn,
    Unknown,
}

impl LaunchState {
    fn tag(self) -> &'static str {
        match self {
            Self::InFlight => "in flight",
            Self::Recording => "recording",
            Self::CleanupPending => "cleanup pending",
            Self::Ambiguous => "ambiguous",
            Self::Mixed => "mixed",
            Self::NoTurn => "no turn",
            Self::Unknown => "unknown",
        }
    }

    fn of(run: RunState) -> Self {
        match run {
            RunState::InFlight => Self::InFlight,
            RunState::Recording => Self::Recording,
            RunState::CleanupPending => Self::CleanupPending,
            RunState::Ambiguous => Self::Ambiguous,
        }
    }
}

/// One live marker, as steering selected it.
#[derive(serde::Serialize, Clone, Debug)]
struct Run {
    session: String,
    run_id: String,
    predecessor: Option<String>,
    launch: Option<String>,
    harness: String,
    project: String,
    state: RunState,
    /// When the marker was written: once the session was known.
    started_epoch: u64,
    /// `inflight::Marker::last_output_epoch`; null when it is not known.
    last_output_epoch: Option<u64>,
    retry_notice: Option<crate::inflight::RetryNoticeMark>,
}

#[derive(serde::Serialize)]
struct Entry {
    #[serde(flatten)]
    launch: launches::Open,
    state: LaunchState,
    runs: Vec<Run>,
    /// A message's: the profile entry its target session was opened with,
    /// null when that session has no single recorded opener.
    #[serde(skip_serializing_if = "Option::is_none")]
    opener_profile: Option<harness::ProfileOrigin>,
}

#[derive(serde::Serialize)]
struct Listing {
    launches: Vec<Entry>,
    runs_without_launch: Vec<Run>,
    /// Records that could not be read: markers, receipts, journals, their
    /// directories. Any entry means what is running may be more than shown.
    unreadable: Vec<String>,
    /// The labels selected. The other selectors have fields of their own,
    /// since a label may have any of their names as its key.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    selected: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_claude_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_project: Option<String>,
}

/// Every run the observation shows, one per selected marker (both markers
/// of an ambiguous session), sessions in id order.
fn runs(observation: &sessions::query::Observation) -> Vec<Run> {
    let run = |m: &crate::inflight::Live, state| Run {
        session: m.session_id.clone(),
        run_id: m.run_id.clone(),
        predecessor: m.predecessor.as_ref().map(|p| p.as_str().to_owned()),
        launch: m.launch.clone(),
        harness: m.harness.clone(),
        project: m.project.clone(),
        state,
        started_epoch: m.started_epoch,
        last_output_epoch: m.last_output_epoch,
        retry_notice: m.retry_notice.clone(),
    };
    let ids: std::collections::BTreeSet<&str> = observation
        .live
        .iter()
        .map(|m| m.session_id.as_str())
        .collect();
    // Only live states matter, which the session log plays no part in.
    let mut out = Vec::new();
    for id in ids {
        match observation.state(id) {
            sessions::query::State::InFlight(m) => out.push(run(m, RunState::InFlight)),
            sessions::query::State::HandoffPending(m) => out.push(run(m, RunState::Recording)),
            sessions::query::State::CleanupPending(m) => {
                out.push(run(m, RunState::CleanupPending));
            }
            sessions::query::State::Ambiguous => out.extend(
                observation
                    .live
                    .iter()
                    .filter(|m| m.session_id == id)
                    .map(|m| run(m, RunState::Ambiguous)),
            ),
            sessions::query::State::Queued | sessions::query::State::Inactive => {}
        }
    }
    out
}

/// The profile entry `session` was opened with: its one `run` row's.
fn opener_profile<T>(
    snapshot: &sessions::query::Snapshot<T>,
    session: &str,
) -> Option<harness::ProfileOrigin> {
    let session = snapshot.find(session)?;
    let mut runs = session
        .rows
        .iter()
        .filter(|r| r.kind == sessions::SessionKind::Run);
    match (runs.next(), runs.next()) {
        (Some(run), None) => run.profile_origin.clone(),
        _ => None,
    }
}

fn build<T>(
    scan: launches::OpenScan,
    observation: &sessions::query::Observation,
    snapshot: Option<&sessions::query::Snapshot<T>>,
    selected: &Selection,
) -> Listing {
    let mut runs = runs(observation);
    let mut unreadable = scan.unreadable;
    unreadable.extend(observation.unreadable.iter().map(|u| match &u.session {
        Some(session) => format!("{u} (session {session})"),
        None => u.to_string(),
    }));
    let mut entries = Vec::new();
    for mut launch in scan.launches {
        let (mine, rest): (Vec<Run>, Vec<Run>) = runs
            .into_iter()
            .partition(|r| r.launch.as_deref() == Some(launch.launch.as_str()));
        runs = rest;
        if !selected.tags(&launch.tags) {
            continue;
        }
        let hidden = observation.unreadable.iter().any(|u| match &u.session {
            None => true,
            Some(session) => {
                launch.target.as_deref() == Some(session.as_str())
                    || launch.attempts.iter().any(|a| {
                        a.session.as_deref() == Some(session.as_str())
                            || u.run.as_deref() == Some(a.run_id.as_str())
                    })
            }
        });
        let state = match mine.split_first() {
            None if hidden => LaunchState::Unknown,
            None => LaunchState::NoTurn,
            Some((first, rest)) if rest.iter().all(|r| r.state == first.state) => {
                LaunchState::of(first.state)
            }
            Some(_) => LaunchState::Mixed,
        };
        // A journal that names no selection, or could not be read, leaves
        // the harness and project to what is observed: first
        // the launch's own runs, then for a message the run steering
        // selects on its target, then that target's record.
        if launch.harness.is_none() {
            launch.harness = mine.first().map(|r| r.harness.clone());
        }
        if launch.project.is_none() {
            launch.project = mine.first().map(|r| r.project.clone());
        }
        if !selected.project(launch.project.as_deref()) {
            continue;
        }
        let mut opener = None;
        if launch.verb == launches::Verb::Message
            && let Some(target) = launch.target.clone()
        {
            if launch.harness.is_none() {
                launch.harness = match observation.state(&target) {
                    sessions::query::State::InFlight(m)
                    | sessions::query::State::HandoffPending(m)
                    | sessions::query::State::CleanupPending(m) => Some(m.harness.clone()),
                    _ => None,
                }
                .or_else(|| {
                    snapshot
                        .and_then(|s| s.latest(&target))
                        .map(|row| row.harness.clone())
                });
            }
            opener = snapshot.and_then(|s| opener_profile(s, &target));
        }
        entries.push(Entry {
            launch,
            state,
            runs: mine,
            opener_profile: opener,
        });
    }
    if selected.names_launches() {
        runs.clear();
    }
    runs.retain(|r| selected.project(Some(&r.project)));
    Listing {
        launches: entries,
        runs_without_launch: runs,
        unreadable,
        selected: selected.labels.clone(),
        selected_claude_session: selected.claude_session.clone(),
        selected_project: selected
            .project
            .as_ref()
            .map(|p| p.as_path().display().to_string()),
    }
}

fn observe(selected: &Selection) -> Listing {
    let data = crate::data::DataDir::process();
    let scan = launches::open(data);
    // Read-only: a listing removes no stale marker.
    let observation = sessions::query::Observation::observe(None);
    // Only a message's harness and opener profile come from the session
    // log, so it is read only when one is open. What kept rows from being
    // read is listed with the rest, so `--json` says the attribution may be
    // incomplete.
    let snapshot = scan
        .launches
        .iter()
        .any(|l| l.verb == launches::Verb::Message)
        .then(|| sessions::query::Snapshot::read_elided_quiet_in(data));
    let mut listing = build(scan, &observation, snapshot.as_ref(), selected);
    if let Some(snapshot) = &snapshot {
        listing
            .unreadable
            .extend(snapshot.unread.problems.iter().map(ToString::to_string));
    }
    listing
}

/// A process can die without writing a record. Sample the whole view again
/// even when nothing on disk has changed.
pub(super) fn watch(selected: &Selection, lifecycle: &crate::supervisor::Lifecycle) -> Result<()> {
    let mut previous = String::new();
    while !lifecycle.stop_requested() {
        let mut listing = observe(selected);
        // Receipt errors can arrive in a different hash order on each scan.
        listing.unreadable.sort_unstable();
        let current = serde_json::to_string(&listing)?;
        if current != previous {
            outln!("{current}");
            previous = current;
        }
        if !crate::out::reader_still_connected(crate::timings::PS_WATCH_INTERVAL)? {
            break;
        }
    }
    Ok(())
}

/// `hrafnar ps`.
pub(super) fn run(json: bool, selected: &Selection) -> Result<()> {
    let listing = observe(selected);
    if json {
        outln!("{}", serde_json::to_string_pretty(&listing)?);
        return Ok(());
    }
    print(&listing, selected);
    Ok(())
}

fn print(listing: &Listing, selected: &Selection) {
    let now = harness::now_epoch_secs();
    let age = |epoch: u64| sessions::Age::at_epoch(Some(epoch), now);
    let run_line = |r: &Run| {
        let state = match r.state {
            RunState::InFlight => {
                let output = r
                    .last_output_epoch
                    .map(|at| format!(", last output {}", age(at)))
                    .unwrap_or_default();
                format!("turn in flight since {}{output}", age(r.started_epoch))
            }
            other => other.tag().to_owned(),
        };
        format!("session: {} ({state}; run {})", r.session, r.run_id)
    };
    let notice = |r: &Run| {
        r.retry_notice.as_ref().map(|n| {
            format!(
                "last retry notice, {}: {}",
                sessions::Age::at_epoch(Some(n.epoch), now),
                n.message
            )
        })
    };
    for u in &listing.unreadable {
        outln!("[unreadable] {u}");
    }
    if !listing.unreadable.is_empty() {
        outln!();
    }
    for e in &listing.launches {
        let l = &e.launch;
        let verb = match l.verb {
            launches::Verb::Run => "run",
            launches::Verb::Message => "message",
        };
        let harness = l.harness.as_deref().unwrap_or("harness unknown");
        let profile = match (&l.profile, &e.opener_profile, &l.target) {
            (Some(p), _, _) => format!(" / {} ({})", p.table, p.layer),
            (None, Some(p), Some(target)) => {
                format!(" / {target} opened under {} ({})", p.table, p.layer)
            }
            _ => String::new(),
        };
        outln!(
            "[{}] {} / {verb} / {harness}{profile} / started {}",
            e.state.tag(),
            l.launch,
            age(l.started_epoch)
        );
        for r in &e.runs {
            outln!("       {}", run_line(r));
            if let Some(line) = notice(r) {
                outln!("       {line}");
            }
        }
        if e.runs.is_empty() {
            // A journal read in part says only what was read.
            let whole = l.unreadable.is_empty();
            let line = match l.attempts.last() {
                None if whole => "no attempt journaled yet".to_owned(),
                None => "no attempt read from its journal".to_owned(),
                Some(a) => {
                    let session = a
                        .session
                        .as_deref()
                        .map(|s| format!(" (session {s})"))
                        .unwrap_or_default();
                    let last = if whole {
                        "last attempt"
                    } else {
                        "latest readable attempt"
                    };
                    // An outcome line is what was journaled, not proof the
                    // attempt's processes are over: a panicked launch
                    // writes one before its teardown is known.
                    if a.outcome {
                        format!("{last} {}{session}: outcome journaled", a.run_id)
                    } else if whole {
                        format!("{last} {}{session}: no outcome journaled yet", a.run_id)
                    } else {
                        format!("{last} {}{session}: no outcome read", a.run_id)
                    }
                }
            };
            outln!("       {line}");
        }
        if let Some(target) = &l.target {
            outln!("       target:  {target}");
        }
        match &l.project {
            Some(p) => outln!("       project: {p}"),
            None => outln!("       project: not resolved yet"),
        }
        if !l.tags.labels.is_empty() {
            let labels: Vec<String> = l
                .tags
                .labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            outln!("       labels:  {}", labels.join(", "));
        }
        if let Some(session) = &l.tags.claude_code_session {
            outln!("       claude code session: {session}");
        }
        if let Some(parent) = &l.parent_run {
            outln!("       nested under run {parent}");
        }
        if l.owner == launches::Liveness::Unknown {
            outln!("       whether its hrafnar is still running is unknown");
        }
        for u in &l.unreadable {
            outln!("       unreadable: {u}");
        }
        outln!();
    }
    for r in &listing.runs_without_launch {
        outln!("[{}] {} / session {}", r.state.tag(), r.harness, r.session);
        outln!("       {}", run_line(r));
        if let Some(line) = notice(r) {
            outln!("       {line}");
        }
        match &r.launch {
            // Not joined proves little: it may have ended, or started after
            // the launches were read.
            Some(launch) => outln!("       launch:  {launch}"),
            None => outln!("       launch:  not recorded"),
        }
        outln!("       project: {}", r.project);
        outln!();
    }
    if listing.launches.is_empty()
        && listing.runs_without_launch.is_empty()
        && listing.unreadable.is_empty()
    {
        if selected.is_empty() {
            errln!("nothing is running on this host");
        } else {
            errln!("nothing running on this host matches the selection");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No session log read, as when no message is open.
    const NO_LOG: Option<&sessions::query::Snapshot> = None;

    fn marker(session: &str, run: &str, launch: Option<&str>) -> crate::inflight::Live {
        let mut value = serde_json::json!({
            "session_id": session, "provider": "codex", "project": "/p",
            "started_epoch": 5, "pid": std::process::id(), "run_id": run, "protocol": 1,
        });
        if let Some(launch) = launch {
            value["launch"] = launch.into();
        }
        crate::inflight::Live {
            marker: serde_json::from_value(value).expect("marker"),
            state: crate::inflight::RunState::Running,
        }
    }

    fn open(id: &str, verb: launches::Verb, labels: &[(&str, &str)]) -> launches::Open {
        launches::Open {
            launch: id.to_owned(),
            verb,
            started_epoch: 1,
            parent_run: None,
            tags: launches::Tags {
                labels: labels
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
                ..launches::Tags::default()
            },
            owner: launches::Liveness::Alive,
            project: Some("/p".into()),
            target: None,
            harness: Some("codex".into()),
            profile: None,
            attempts: Vec::new(),
            unreadable: Vec::new(),
        }
    }

    fn observation(live: Vec<crate::inflight::Live>) -> sessions::query::Observation {
        sessions::query::Observation {
            live,
            queued: Vec::new(),
            unreadable: Vec::new(),
        }
    }

    #[test]
    fn runs_attach_to_their_open_launch_and_the_rest_stand_alone() {
        let scan = launches::OpenScan {
            launches: vec![
                open("live", launches::Verb::Run, &[]),
                open("queued", launches::Verb::Run, &[]),
            ],
            unreadable: Vec::new(),
        };
        let obs = observation(vec![
            marker("s1", "r1", Some("live")),
            marker("s2", "r2", Some("sealed")),
            marker("s3", "r3", None),
        ]);
        let listing = build(scan, &obs, NO_LOG, &Selection::default());
        assert_eq!(listing.launches[0].state, LaunchState::InFlight);
        assert_eq!(listing.launches[0].runs[0].session, "s1");
        assert_eq!(listing.launches[1].state, LaunchState::NoTurn);
        let alone: Vec<_> = listing
            .runs_without_launch
            .iter()
            .map(|r| r.session.as_str())
            .collect();
        assert_eq!(alone, ["s2", "s3"]);
    }

    #[test]
    fn a_launch_whose_runs_disagree_is_mixed_and_an_unreadable_marker_makes_none_unknown() {
        // Two sessions of one run (a grok alias): one is ambiguous because
        // another launch's marker conflicts on it.
        let scan = launches::OpenScan {
            launches: vec![open("l", launches::Verb::Run, &[])],
            unreadable: Vec::new(),
        };
        let obs = observation(vec![
            marker("a", "r", Some("l")),
            marker("b", "r", Some("l")),
            marker("b", "x", Some("other")),
        ]);
        let listing = build(scan, &obs, NO_LOG, &Selection::default());
        assert_eq!(listing.launches[0].state, LaunchState::Mixed);

        let mut quiet = open("q", launches::Verb::Run, &[]);
        quiet.attempts.push(launches::OpenAttempt {
            run_id: "run9".into(),
            predecessor: None,
            start: "fresh".into(),
            started_epoch: Some(1),
            session: None,
            outcome: false,
        });
        let scan = launches::OpenScan {
            launches: vec![quiet],
            unreadable: Vec::new(),
        };
        let mut obs = observation(Vec::new());
        obs.unreadable.push(crate::inflight::Unreadable {
            session: Some("sick".into()),
            run: Some("run9".into()),
            path: "sick.run9.json".into(),
            error: "denied".into(),
        });
        let listing = build(scan, &obs, NO_LOG, &Selection::default());
        assert_eq!(listing.launches[0].state, LaunchState::Unknown);
        assert_eq!(listing.unreadable.len(), 1);
    }

    #[test]
    fn a_label_selection_keeps_the_launches_given_it_and_no_bare_runs() {
        let scan = launches::OpenScan {
            launches: vec![
                open(
                    "mine",
                    launches::Verb::Run,
                    &[("item", "86"), ("role", "x")],
                ),
                open("other", launches::Verb::Run, &[("item", "7")]),
            ],
            unreadable: Vec::new(),
        };
        let obs = observation(vec![marker("s", "r", None)]);
        let selected = Selection {
            labels: BTreeMap::from([("item".to_owned(), "86".to_owned())]),
            ..Selection::default()
        };
        let listing = build(scan, &obs, NO_LOG, &selected);
        let ids: Vec<_> = listing
            .launches
            .iter()
            .map(|e| e.launch.launch.as_str())
            .collect();
        assert_eq!(ids, ["mine"]);
        assert!(listing.runs_without_launch.is_empty());
        let json = serde_json::to_value(&listing).expect("json");
        assert_eq!(json["selected"]["item"], "86");
        assert_eq!(json["launches"][0]["labels"]["role"], "x");
        assert_eq!(json["launches"][0]["state"], "no_turn");
    }

    fn ids(listing: &Listing) -> Vec<&str> {
        listing
            .launches
            .iter()
            .map(|e| e.launch.launch.as_str())
            .collect()
    }

    #[test]
    fn a_claude_session_selection_keeps_its_launches_and_no_bare_runs() {
        let from = |id: &str, session: Option<&str>| {
            let mut launch = open(id, launches::Verb::Run, &[("item", "86")]);
            launch.tags.claude_code_session = session.map(str::to_owned);
            launch
        };
        let mut nested = from("nested", Some("orch"));
        nested.parent_run = Some("r".into());
        let mut unlabelled = from("unlabelled", Some("orch"));
        unlabelled.tags.labels.clear();
        let scan = launches::OpenScan {
            launches: vec![
                from("mine", Some("orch")),
                nested,
                unlabelled,
                from("theirs", Some("other")),
                from("typed", None),
            ],
            unreadable: Vec::new(),
        };
        let obs = observation(vec![marker("s", "r", None)]);
        // Beside a label, both must hold.
        let selected = Selection {
            labels: BTreeMap::from([("item".to_owned(), "86".to_owned())]),
            claude_session: Some("orch".into()),
            ..Selection::default()
        };
        let listing = build(scan, &obs, NO_LOG, &selected);
        assert_eq!(ids(&listing), ["mine", "nested"]);
        assert!(listing.runs_without_launch.is_empty());
        let json = serde_json::to_value(&listing).expect("json");
        assert_eq!(json["selected_claude_session"], "orch");
    }

    #[test]
    fn a_project_selection_keeps_what_runs_there_and_what_may() {
        let within = |id: &str, project: Option<&str>| {
            let mut launch = open(id, launches::Verb::Run, &[]);
            launch.project = project.map(str::to_owned);
            launch
        };
        let scan = launches::OpenScan {
            launches: vec![
                within("here", Some("/no/such/here")),
                within("elsewhere", Some("/no/such/elsewhere")),
                within("unresolved", None),
                // Its journal names none, its run does.
                within("observed-elsewhere", None),
            ],
            unreadable: Vec::new(),
        };
        let mut bare = marker("s1", "r1", None);
        bare.marker.project = "/no/such/here".into();
        let obs = observation(vec![
            bare,
            marker("s2", "r2", None),
            marker("s3", "r3", Some("observed-elsewhere")),
        ]);
        let selected = Selection {
            project: Some(project::ProjectRoot::observe(std::path::Path::new(
                "/no/such/here",
            ))),
            ..Selection::default()
        };
        let listing = build(scan, &obs, NO_LOG, &selected);
        assert_eq!(ids(&listing), ["here", "unresolved"]);
        let alone: Vec<_> = listing
            .runs_without_launch
            .iter()
            .map(|r| r.session.as_str())
            .collect();
        assert_eq!(alone, ["s1"]);
        let json = serde_json::to_value(&listing).expect("json");
        assert_eq!(json["selected_project"], "/no/such/here");
    }

    #[test]
    fn a_journal_without_selection_takes_harness_and_project_from_its_run() {
        let mut older = open("old", launches::Verb::Run, &[]);
        older.harness = None;
        older.project = None;
        let scan = launches::OpenScan {
            launches: vec![older],
            unreadable: Vec::new(),
        };
        let obs = observation(vec![marker("s", "r", Some("old"))]);
        let listing = build(scan, &obs, NO_LOG, &Selection::default());
        let launch = &listing.launches[0].launch;
        assert_eq!(launch.harness.as_deref(), Some("codex"));
        assert_eq!(launch.project.as_deref(), Some("/p"));
    }

    #[test]
    fn a_message_names_its_targets_harness_and_opener_profile() {
        let mut message = open("m", launches::Verb::Message, &[]);
        message.harness = None;
        message.target = Some("t".into());
        let scan = launches::OpenScan {
            launches: vec![message],
            unreadable: Vec::new(),
        };
        let mut opener = sessions::SessionRow::blank();
        opener.session_id = "t".into();
        opener.harness = "claude".into();
        opener.profile_origin = Some(harness::ProfileOrigin {
            layer: "global".into(),
            table: "[profiles.review.claude]".into(),
        });
        let snapshot = sessions::query::Snapshot::of(vec![opener]);
        let listing = build(
            scan,
            &observation(Vec::new()),
            Some(&snapshot),
            &Selection::default(),
        );
        let entry = &listing.launches[0];
        assert_eq!(entry.launch.harness.as_deref(), Some("claude"));
        assert_eq!(
            entry.opener_profile.as_ref().map(|p| p.table.as_str()),
            Some("[profiles.review.claude]")
        );
    }
}
