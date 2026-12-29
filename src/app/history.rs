//! Session artifacts, recent sessions, and incident listings.

use anyhow::Result;

use super::selected_root;
use crate::sessions::tree;
use crate::{config, harness, incident, project, sessions};

/// `hrafnar incidents`: list recent forensic bundles (see `incident.rs`) so a
/// dead run is triageable at a glance instead of buried under the incidents dir.
pub(super) fn run_incidents(limit: usize) -> Result<()> {
    let listing = incident::list_recent(limit);
    for failure in &listing.failures {
        let path = failure
            .path
            .as_deref()
            .map(|path| format!(" {}", path.display()))
            .unwrap_or_default();
        errln!(
            "warning: could not read incident data{path}: {}",
            failure.message
        );
    }
    if listing.incidents.is_empty() {
        if listing.failures.is_empty() {
            errln!("no incident bundles recorded (none of your codex runs have looked suspicious)");
        } else {
            errln!("no readable incident bundles found");
        }
        return Ok(());
    }
    for inc in &listing.incidents {
        outln!("{}", incident_line(&inc.meta));
        outln!("       {}", inc.dir.display());
    }
    Ok(())
}

/// One incident's summary line. The status is the harness child's, so it is
/// labelled `harness-exit` / `harness-signal`: a bare `exit` in hrafnar's text
/// output means hrafnar's own exit status, as in the digest's `harness exit:`.
/// The hyphen keeps each label one whitespace-delimited token on this line.
fn incident_line(m: &incident::Meta) -> String {
    let exit = match m.exit_code {
        Some(c) => c.to_string(),
        None => "-".to_string(),
    };
    let verdict = m.verdict();
    let sig = m
        .signal
        .as_deref()
        .map(|s| format!(" harness-signal={s}"))
        .unwrap_or_default();
    let ver = m
        .codex_version
        .as_deref()
        .map(|v| format!("  [{v}]"))
        .unwrap_or_default();
    let sid = m.session_id.as_deref().unwrap_or("no-session");
    format!(
        "{}  {} {sid}  harness-exit={exit}{sig}  {verdict}{ver}",
        m.timestamp, m.harness
    )
}

/// `hrafnar sessions <id>`: surface one session's artifacts, which are its
/// digest, the on-disk codex rollout transcript (the authoritative record), and
/// the final response. This is the on-demand form of the post-mortem that a
/// suspicious run prints inline, reachable for any past session by ID.
///
/// The session names its own project, so the caller's directory plays no part
/// and a checkout that has since been deleted still shows. `-C` is an
/// assertion that the session belongs to the selected project.
pub(super) fn run_session_show(session_id: &str, json: bool, selector: Option<&str>) -> Result<()> {
    let snapshot = sessions::query::Snapshot::read();
    // From the same rows the header shows, so a turn recorded meanwhile
    // cannot appear in one and not the other.
    let index = tree::Index::build(
        &snapshot.rows,
        &snapshot.unread,
        crate::data::DataDir::process(),
    );
    index.report_problems();
    // Session ids and run ids share one syntax, so a bare ID may name either.
    // Both at once is refused rather than guessed: `--run` is unambiguous.
    match (
        snapshot.latest(session_id).is_some(),
        index.node(session_id),
    ) {
        (true, Some(_)) => anyhow::bail!(
            "{session_id} names both a session and a run; use `hrafnar sessions --run {session_id}` for the run"
        ),
        (false, Some(_)) => return show_run(&index, session_id, json, selector),
        (false, None) => {
            // Neither was found: say what of either log may hold it, most
            // specific first. A line whose run id reads names a run; a
            // session-log line naming the session, or cut short with it (a
            // row is cut after its session id far more often than after its
            // run id), is the session's; then a cut audit line; only then a
            // file that could not be read at all.
            if let Some(e) = index
                .hidden_exact(session_id)
                .or_else(|| snapshot.hidden_line(session_id))
                .or_else(|| index.hidden_line(session_id))
            {
                return Err(e);
            }
            if snapshot.hidden(session_id).is_none()
                && let Some(e) = index.hidden(session_id)
            {
                return Err(e);
            }
        }
        (true, None) => {}
    }
    let session = snapshot.require(session_id)?;
    let records = &session.rows;
    let latest = session.latest();
    let latest_refusal = harness::RefusalEvidence {
        blocked: latest.blocked.clone(),
        auth_inputs: latest.auth_inputs.clone(),
        credential: latest.credential.clone(),
    };
    if let Some(sel) = selector {
        let selected = selected_root(sel)?;
        sessions::query::assert_project(session_id, &latest.project, selected.as_path(), sel)?;
    }
    let artifacts = harness::session_artifacts(latest, records);
    // Creation lineage comes from the row that opened the session, and only a
    // `run` row opens one; a later message from elsewhere does not reparent it.
    let opener = session.opener();
    let parent = (opener.kind == sessions::SessionKind::Run)
        .then_some(opener.parent_run.as_deref())
        .flatten()
        .map(|run| ParentView::of(run, &index));
    let invocations = index.of_session(session_id);
    // The brief that opened the session: only a session's unique `run` row
    // opened it, so a resume or an ambiguous history has no opening brief.
    let opened = {
        let mut runs = records
            .iter()
            .filter(|r| r.kind == sessions::SessionKind::Run);
        match (runs.next(), runs.next()) {
            (Some(run), None) => Preview::of(Some(&run.operator_prompt)),
            _ => None,
        }
    };

    if json {
        let view = SessionView {
            session_id,
            harness: &latest.harness,
            project: &latest.project,
            archetype: &opener.archetype,
            kind: opener.kind.to_string(),
            touches: records.len(),
            opened,
            model: latest.model.as_deref(),
            effort: latest.effort.as_deref(),
            served_model: latest.served_model.as_deref(),
            sandbox: latest.sandbox.as_deref(),
            parent,
            transcript: artifacts.as_ref().map(harness::SessionArtifacts::view),
            digest: latest.digest.as_ref(),
            refusal: latest_refusal.clone(),
            response: latest.response.as_deref(),
            error: latest.error.as_deref(),
            invocations: invocations
                .iter()
                .map(|node| InvocationView {
                    run_id: &node.run_id,
                    parent_run: node.parent_run.as_deref(),
                    kind: node.kind.as_deref(),
                    timestamp: &node.timestamp,
                    source: node.source,
                    launch: node.launch.as_deref(),
                    served_model: node.served_model.as_deref(),
                    digest: node.digest.as_ref(),
                    refusal: &node.refusal,
                    claudemd: node.claudemd.as_deref(),
                    harness_version: node.harness_version.as_ref(),
                    reported_version: node.reported_version.as_deref(),
                    caller: node.caller.as_ref(),
                    started_epoch: node.started_epoch,
                    operator_prompt: Preview::of(node.operator_prompt.as_deref()),
                    assembled_prompt: Preview::of(node.assembled_prompt.as_deref()),
                    children: index
                        .children(&node.run_id)
                        .into_iter()
                        .map(ChildView::of)
                        .collect(),
                })
                .collect(),
            spend: records
                .iter()
                .map(|row| SpendView {
                    timestamp: &row.timestamp,
                    kind: row.kind.to_string(),
                    run_id: row.run_id.as_deref(),
                    cost_usd: row.cost_usd,
                    usage_ledger: row.usage_ledger.as_ref(),
                })
                .collect(),
        };
        outln!("{}", serde_json::to_string_pretty(&view)?);
        return Ok(());
    }

    let now = harness::now_epoch_secs();
    // A bare `?` reads poorly in prose; the listing keeps it as its column.
    let age = sessions::Age::at_epoch(latest.epoch_secs, now);
    let last = match age.elapsed_secs() {
        Some(_) => age.to_string(),
        None => "at an unknown time".to_string(),
    };

    outln!("session: {session_id}");
    outln!(
        "harness: {} / archetype: {} ({}) / {} touch(es), last {last}",
        latest.harness,
        latest.archetype,
        latest.kind,
        records.len()
    );
    outln!("project: {}", latest.project);
    // The clock `hrafnar message` ages the session from, which a failed
    // attempt since does not move.
    match session.cache_clock() {
        sessions::query::CacheClock::Warm(at) => {
            outln!(
                "last model evidence: {}",
                sessions::Age::at_epoch(Some(at), now)
            );
        }
        sessions::query::CacheClock::Unknown { .. } | sessions::query::CacheClock::Unanchored => {
            outln!("cache warmth: unknown");
        }
    }
    if let Some(ref model) = latest.model {
        outln!("model: {model}");
    }
    if let Some(ref effort) = latest.effort {
        outln!("effort: {effort}");
    }
    if let Some(ref sandbox) = latest.sandbox {
        outln!("sandbox: {sandbox}");
    }
    for root in &latest.writable_roots {
        outln!("writable root: {root}");
    }
    if let Some(parent) = &parent {
        outln!("parent: {}", parent.line());
    }
    for node in &invocations {
        for child in index.children(&node.run_id) {
            outln!("nested: {}", ChildView::of(child).line());
        }
    }

    for node in invocations.iter().filter(|node| {
        node.source == tree::Source::Audit
            && node.refusal.blocked.is_some()
            && node.project == latest.project
            && node.harness == latest.harness
            && (node.timestamp > latest.timestamp
                || (node.timestamp == latest.timestamp
                    && node
                        .started_epoch
                        .zip(latest.started_epoch)
                        .is_some_and(|(attempt, row)| attempt > row)))
    }) {
        if let Some(blocked) = &node.refusal.blocked {
            outln!(
                "later attempt {} blocked: {} (hrafnar sessions --run {})",
                node.run_id,
                blocked.kind.token(),
                node.run_id
            );
        }
    }
    latest_refusal.print("");
    harness::print_digest_summary(
        latest.digest.as_ref(),
        latest.harness.parse().ok(),
        latest.blocked.as_ref(),
        "",
    );
    if latest
        .harness
        .parse::<harness::Harness>()
        .is_ok_and(harness::Harness::accounts_usage)
    {
        outln!("spend per invocation:");
        for line in super::usage::invocation_lines(records) {
            outln!("  {line}");
        }
    }

    if let Some(artifacts) = &artifacts {
        artifacts.print();
    }
    let recovered = if latest.blocked.is_none() {
        artifacts.as_ref().and_then(|a| a.final_answer())
    } else {
        None
    };
    outln!("--- response ---");
    match (recovered, &latest.response, &latest.error) {
        (Some(fa), sidecar, _) => {
            if sidecar.as_deref() != Some(fa) {
                outln!("(recovered final answer from transcript)");
            }
            outln!("{fa}");
        }
        (None, Some(r), _) if latest.blocked.is_some() => {
            print_recorded_interim(
                r,
                &latest.harness,
                latest.digest.as_ref(),
                latest.blocked.as_ref(),
            );
        }
        (None, Some(r), _) => outln!("{r}"),
        (None, None, Some(e)) => outln!("(no response) error: {e}"),
        (None, None, None) => outln!("(no response recorded)"),
    }
    Ok(())
}

/// `hrafnar sessions --run <RUN_ID>`, one invocation: what it recorded, the
/// run that relayed it, and the nested runs it relayed. The way down a job's
/// tree through an attempt that never got a session of its own.
pub(super) fn run_run_show(run_id: &str, json: bool, selector: Option<&str>) -> Result<()> {
    show_run(&tree::Index::read(), run_id, json, selector)
}

/// `run_run_show` over an index already read, so a bare ID that named a run
/// does not read both logs a second time.
fn show_run(index: &tree::Index, run_id: &str, json: bool, selector: Option<&str>) -> Result<()> {
    let node = index.require(run_id)?;
    if let Some(sel) = selector {
        let selected = selected_root(sel)?;
        sessions::query::assert_project(run_id, &node.project, selected.as_path(), sel)?;
    }
    let parent = node
        .parent_run
        .as_deref()
        .map(|run| ParentView::of(run, index));
    let children: Vec<_> = index
        .children(run_id)
        .into_iter()
        .map(ChildView::of)
        .collect();
    if json {
        #[derive(serde::Serialize)]
        struct RunView<'a> {
            #[serde(flatten)]
            node: &'a tree::Node,
            operator_prompt: Option<Preview>,
            assembled_prompt: Option<Preview>,
            parent: Option<ParentView>,
            children: Vec<ChildView<'a>>,
        }
        let view = RunView {
            node,
            operator_prompt: Preview::of(node.operator_prompt.as_deref()),
            assembled_prompt: Preview::of(node.assembled_prompt.as_deref()),
            parent,
            children,
        };
        outln!("{}", serde_json::to_string_pretty(&view)?);
        return Ok(());
    }
    outln!("run: {run_id}");
    outln!(
        "harness: {} / {} / recorded in the {}",
        node.harness,
        node.kind.as_deref().unwrap_or("unknown kind"),
        match node.source {
            tree::Source::SessionLog => "session log",
            tree::Source::Audit => "audit log only",
        }
    );
    match &node.session {
        Some(session) => outln!("session: {session}"),
        None => outln!("session: (none)"),
    }
    outln!("project: {}", node.project);
    if let Some(parent) = &parent {
        outln!("parent: {}", parent.line());
    }
    for child in &children {
        outln!("nested: {}", child.line());
    }
    node.refusal.print("");
    harness::print_digest_summary(
        node.digest.as_ref(),
        node.harness.parse().ok(),
        node.refusal.blocked.as_ref(),
        "",
    );
    outln!("--- response ---");
    match (&node.response, &node.error) {
        (Some(r), _) if node.refusal.blocked.is_some() => {
            print_recorded_interim(
                r,
                &node.harness,
                node.digest.as_ref(),
                node.refusal.blocked.as_ref(),
            );
        }
        (Some(r), _) => outln!("{r}"),
        (None, Some(e)) => outln!("(no response) error: {e}"),
        (None, None) => outln!("(no response recorded)"),
    }
    Ok(())
}

fn print_recorded_interim(
    text: &str,
    harness: &str,
    digest: Option<&harness::DigestSummary>,
    blocked: Option<&harness::Blocked>,
) {
    // Older rows sometimes stored refusal text or a generated placeholder
    // as the response. Neither is model output.
    let placeholder = harness
        .parse()
        .ok()
        .zip(digest)
        .is_some_and(|(harness, digest)| {
            text == harness::Outcome::interpret_summary(digest).placeholder(harness)
        });
    if !text.is_empty()
        && !placeholder
        && blocked.is_none_or(|verdict| text.trim() != verdict.text.trim())
    {
        outln!("interim model text:\n{text}");
    }
}

/// `hrafnar sessions --launch <LAUNCH_ID>`: one launch and every launch
/// reachable below it, read from the launch store alone (`crate::launches`).
/// Not scoped to a project: a launch's children can run in other projects.
pub(super) fn run_launch_show(launch: &str, json: bool) -> Result<()> {
    let id = crate::launches::LaunchId::try_from(launch.to_owned())?;
    let view = crate::launches::tree(crate::data::DataDir::process(), &id)?;
    if json {
        outln!("{}", serde_json::to_string_pretty(&view)?);
    } else {
        print_launch(&view, 0);
    }
    Ok(())
}

/// A launch tree as text, indented by depth.
fn print_launch(view: &crate::launches::LaunchView, depth: usize) {
    use crate::launches::{Liveness, Verb};
    let pad = "  ".repeat(depth);
    let state = match (&view.end, view.complete) {
        (Some(_), true) => "complete".to_string(),
        (Some(end), false) if !end.settled => "ended, subtree not confirmed settled".into(),
        (Some(_), false) => "ended, subtree open".into(),
        (None, _) => match view.owner {
            Liveness::Alive => "running".into(),
            Liveness::Gone => "owner gone without recording its end".into(),
            Liveness::Unknown => "open, owner state unknown".into(),
        },
    };
    let verb = match view.verb {
        Verb::Run => "run",
        Verb::Message => "message",
    };
    outln!("{pad}launch: {} ({verb}, {state})", view.launch);
    if let Some(end) = &view.end {
        outln!("{pad}  exit: {}", end.exit_code);
        if let Some(selected) = &end.selected {
            outln!("{pad}  selected: {selected}");
        }
        outln!(
            "{pad}  settlement: {}",
            if end.settled {
                "confirmed"
            } else {
                "unconfirmed"
            }
        );
        if let Some(check) = end
            .refusal
            .as_ref()
            .and_then(|r| r.harness_version.as_ref())
        {
            for line in format!("refused: {}", check.describe()).lines() {
                outln!("{pad}  {line}");
            }
        }
    }
    if view.end.is_none() {
        outln!("{pad}  settlement: unconfirmed");
    }
    for recovery in &view.recovery {
        let kind = match recovery.kind {
            Some(crate::launches::RecoveryKind::ClaudeToken) => "claude token",
            Some(crate::launches::RecoveryKind::AutoResume) => "auto-resume",
            _ => "unknown kind",
        };
        outln!("{pad}  recovery: {kind} from {}", recovery.source);
        if let Some(outcome) = &recovery.outcome {
            if let Some(replacement) = &outcome.replacement {
                outln!("{pad}    replacement: {replacement}");
            }
            let entry = match outcome.entry {
                Some(crate::launches::Entry::Entered) => "entered",
                Some(crate::launches::Entry::NotStarted) => "not started",
                Some(crate::launches::Entry::Uncertain) => "uncertain; possible execution",
                _ => "unrecorded",
            };
            outln!("{pad}    entry: {entry}");
            outln!("{pad}    replacement selected: {}", outcome.selected);
        } else {
            outln!("{pad}    outcome: unrecorded");
        }
    }
    if let Some(project) = &view.project {
        outln!("{pad}  project: {project}");
    }
    if let Some(parent) = &view.parent_run {
        outln!("{pad}  parent run: {parent}");
    }
    for (key, value) in &view.tags.labels {
        outln!("{pad}  label: {key}={value}");
    }
    // A launch `-H` submitted from another host: the nonce is what that
    // host's client named to tell this record from another under the id.
    if let Some(origin) = &view.tags.origin_host {
        outln!("{pad}  submitted from: {origin}");
    }
    if let Some(submission) = &view.tags.submission {
        outln!("{pad}  submission: {submission}");
    }
    if let Some(session) = &view.tags.claude_code_session {
        outln!("{pad}  claude code session: {session}");
    }
    // With its session: a relayed launch's caller is its worker's agent,
    // in another session than the claude code session above.
    if let Some(caller) = &view.tags.caller {
        let who = match caller {
            crate::callers::Caller::Main {
                session,
                agent_type,
            } => match agent_type {
                Some(t) => format!("the main conversation ({t}) of {session}"),
                None => format!("the main conversation of {session}"),
            },
            crate::callers::Caller::Agent {
                session,
                agent_id,
                agent_type,
            } => match agent_type {
                Some(t) => format!("subagent {agent_id} ({t}) of {session}"),
                None => format!("subagent {agent_id} of {session}"),
            },
            crate::callers::Caller::Ambiguous { session } => {
                format!("ambiguous: more than one Bash call in {session} named this launch id")
            }
        };
        outln!("{pad}  sent by: {who}");
    }
    for i in &view.interrupted {
        let effect = match i.effective {
            Some(true) => "interrupted",
            Some(false) => "had already finished",
            None => "outcome not recorded",
        };
        outln!(
            "{pad}  interrupted run {} of session {} ({effect})",
            i.run_id,
            i.session
        );
    }
    for a in &view.attempts {
        let session = a.session.as_deref().unwrap_or("(none)");
        let harness = a.harness.as_deref().unwrap_or("?");
        let kind = a.kind.as_deref().unwrap_or(&a.start);
        outln!(
            "{pad}  run: {} {harness} {kind} session {session}",
            a.run_id
        );
        if a.panicked {
            outln!("{pad}    the launch panicked before this attempt ended");
        } else if !a.recorded {
            outln!("{pad}    no outcome recorded");
        }
        if let Some(started) = a.started_epoch {
            outln!("{pad}    started: {}", crate::audit::chrono_utc(started));
        }
        if let Some(version) = a.harness_version.as_ref().and_then(|c| c.version.as_ref()) {
            outln!("{pad}    harness version: {version}");
        }
        if let Some(model) = &a.model {
            outln!("{pad}    model: {model}");
        }
        if let Some(served) = &a.served_model {
            outln!("{pad}    served model: {served}");
        }
        if let Some(usage) = super::usage::attempt_usage(
            a.harness.as_deref(),
            a.usage_ledger.as_ref(),
            a.digest.as_ref(),
        ) {
            outln!("{pad}    {usage}");
        }
        // An attempt that answered past refused calls is not a clean one,
        // and this view's status alone would read as if it were.
        if a.refusal.blocked.is_none()
            && let Some(line) = a.digest.as_ref().and_then(|d| d.denials().line())
        {
            outln!("{pad}    {line}");
        }
        let evidence_pad = format!("{pad}    ");
        a.refusal.print(&evidence_pad);
        if a.refusal.blocked.is_some() {
            harness::print_digest_summary(
                a.digest.as_ref(),
                a.harness.as_deref().and_then(|h| h.parse().ok()),
                a.refusal.blocked.as_ref(),
                &evidence_pad,
            );
        }
        if let Some(e) = &a.error {
            outln!("{pad}    error: {e}");
        }
        if let Some(t) = &a.transcript
            && let Some(path) = &t.path
        {
            outln!("{pad}    transcript (whole session): {path}");
        }
        for child in &a.children {
            print_launch(child, depth + 2);
        }
    }
    for u in &view.unreadable {
        outln!("{pad}  unreadable: {u}");
    }
}

/// The run that relayed a command, and its session when it was recorded.
#[derive(serde::Serialize)]
struct ParentView {
    run_id: String,
    session: Option<String>,
    /// False when no row of that run was found: it is still running, or its
    /// rows were never written.
    resolved: bool,
}

impl ParentView {
    fn of(run: &str, index: &tree::Index) -> Self {
        let node = index.node(run);
        Self {
            run_id: run.to_owned(),
            session: node.and_then(|n| n.session.clone()),
            resolved: node.is_some(),
        }
    }

    fn line(&self) -> String {
        match (&self.session, self.resolved) {
            (Some(session), _) => format!("session {session} (run {})", self.run_id),
            (None, true) => format!("run {} (no session)", self.run_id),
            (None, false) => format!("run {} (not recorded)", self.run_id),
        }
    }
}

/// A nested run, enough to follow it: by session when it has one, by run
/// (`--run`) always.
#[derive(serde::Serialize)]
struct ChildView<'a> {
    run_id: &'a str,
    session: Option<&'a str>,
    harness: &'a str,
    kind: Option<&'a str>,
    source: tree::Source,
    launch: Option<&'a str>,
}

impl<'a> ChildView<'a> {
    fn of(node: &'a tree::Node) -> Self {
        Self {
            run_id: &node.run_id,
            session: node.session.as_deref(),
            harness: &node.harness,
            kind: node.kind.as_deref(),
            source: node.source,
            launch: node.launch.as_deref(),
        }
    }

    fn line(&self) -> String {
        let kind = self.kind.unwrap_or("?");
        match self.session {
            Some(session) => format!(
                "{} {kind} session {session} (run {})",
                self.harness, self.run_id
            ),
            None => format!("{} {kind} run {} (no session)", self.harness, self.run_id),
        }
    }
}

/// How many characters of a prompt the JSON views publish. A brief is
/// usually far shorter; an assembled prompt carrying an archetype can be far
/// longer, and the audit log holds the whole of it.
const PREVIEW_CHARS: usize = 2000;

/// The start of a prompt, its full length, and whether it was cut. `chars`
/// counts Unicode scalar values. An empty prompt is a zero-length preview,
/// never a missing one.
#[derive(serde::Serialize)]
struct Preview {
    text: String,
    chars: usize,
    truncated: bool,
}

impl Preview {
    fn of(prompt: Option<&str>) -> Option<Self> {
        let prompt = prompt?;
        let chars = prompt.chars().count();
        Some(Self {
            text: prompt.chars().take(PREVIEW_CHARS).collect(),
            chars,
            truncated: chars > PREVIEW_CHARS,
        })
    }
}

#[derive(serde::Serialize)]
struct InvocationView<'a> {
    run_id: &'a str,
    parent_run: Option<&'a str>,
    kind: Option<&'a str>,
    timestamp: &'a str,
    source: tree::Source,
    launch: Option<&'a str>,
    served_model: Option<&'a str>,
    digest: Option<&'a harness::DigestSummary>,
    #[serde(flatten)]
    refusal: &'a harness::RefusalEvidence,
    /// The instruction files this invocation asked claude to read, by path.
    claudemd: Option<&'a [String]>,
    /// The version check its harness was admitted on, and what claude said
    /// of itself; null on records older than them.
    harness_version: Option<&'a harness::VersionCheck>,
    reported_version: Option<&'a str>,
    /// Which Claude Code agent sent this invocation's launch; null when not
    /// known.
    caller: Option<&'a crate::callers::Caller>,
    /// When the invocation began; null on records older than it.
    started_epoch: Option<u64>,
    /// What the operator asked; null on an audit line older than its record.
    operator_prompt: Option<Preview>,
    /// What the invocation was sent: for a recovery, its nudge.
    assembled_prompt: Option<Preview>,
    children: Vec<ChildView<'a>>,
}

/// `hrafnar sessions ID --json`. `digest`, `response` and `error` are the
/// latest row's, as stored; the text view may show a codex answer recovered
/// from the transcript instead.
#[derive(serde::Serialize)]
struct SessionView<'a> {
    session_id: &'a str,
    harness: &'a str,
    project: &'a str,
    archetype: &'a str,
    kind: String,
    touches: usize,
    /// The opening run's brief; null without exactly one `run` row.
    opened: Option<Preview>,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    served_model: Option<&'a str>,
    sandbox: Option<&'a str>,
    parent: Option<ParentView>,
    transcript: Option<harness::TranscriptView>,
    digest: Option<&'a harness::DigestSummary>,
    #[serde(flatten)]
    refusal: harness::RefusalEvidence,
    response: Option<&'a str>,
    error: Option<&'a str>,
    invocations: Vec<InvocationView<'a>>,
    /// What each recorded invocation of the session spent, oldest first.
    spend: Vec<SpendView<'a>>,
}

#[derive(serde::Serialize)]
struct SpendView<'a> {
    timestamp: &'a str,
    kind: String,
    run_id: Option<&'a str>,
    cost_usd: Option<f64>,
    usage_ledger: Option<&'a harness::UsageLedger>,
}

/// `hrafnar sessions`: aggregate sidecar records by session_id and print
/// recent sessions with their age, harness, archetype, touch count, and the
/// prompt that opened them. Filtered to the current project unless `--all`.
pub(super) fn run_sessions(
    all: bool,
    limit: usize,
    selector: Option<&str>,
    selection: &super::usage::Selection,
) -> Result<()> {
    let project_filter: Option<project::ProjectMatch> = if all {
        None
    } else {
        // Only which project we are in matters here, so no project config is
        // parsed: a broken one must not stop the operator listing sessions.
        // (A registered `-C` name does read the global file, to find it.)
        let sel = project::select(selector)?;
        Some(project::ProjectMatch::new(
            match config::project_root(&sel)? {
                Some(root) => root.to_path_buf(),
                None => sel.dir().to_path_buf(),
            },
        ))
    };
    let in_filter = |p: &str| project_filter.as_ref().is_none_or(|m| m.holds(p));

    // Runs that are happening *right now*. The sidecar is only written when a
    // run returns, so without this a session with a turn in flight is
    // indistinguishable from an idle one: it shows its previous response and a
    // touch count that has not moved. During the codex hang that motivated the
    // watchdog, that ambiguity is what made a wedged 10-hour run look like
    // nothing was happening at all.
    // Every project's rows, with only the opener's first line shown of any
    // text (`retain_project` says why the filter comes after).
    let snapshot = sessions::query::Snapshot::read_first_lines();
    // A selection matches recorded invocations, which a turn in flight or a
    // queued message does not have yet: with one, those are left out.
    let selecting = !selection.is_empty();
    let observation = if selecting {
        sessions::query::Observation {
            live: Vec::new(),
            queued: Vec::new(),
            unreadable: Vec::new(),
        }
    } else {
        sessions::query::Observation::capture(None)
    };
    let ids: std::collections::BTreeSet<_> = observation
        .live
        .iter()
        .map(|m| m.session_id.as_str())
        .collect();
    // From the scan itself, not per listed id: a session whose only marker is
    // unreadable has no readable marker to be listed by. Its project is
    // unknown, so the project filter cannot hide it.
    for u in &observation.unreadable {
        outln!("[unreadable] {u}");
        match &u.session {
            Some(sid) => outln!("       session: {sid} / whether a run is in flight is unknown"),
            None => outln!("       no session's run can be observed"),
        }
        outln!();
    }
    let mut live = Vec::new();
    for id in ids {
        if observation.unreadable_for(id).next().is_some() {
            continue;
        }
        match observation.state(id) {
            sessions::query::State::InFlight(m)
            | sessions::query::State::CleanupPending(m)
            | sessions::query::State::HandoffPending(m) => {
                if in_filter(&m.project) {
                    live.push(m.clone());
                }
            }
            sessions::query::State::Ambiguous => {
                if observation
                    .live
                    .iter()
                    .any(|m| m.session_id == id && in_filter(&m.project))
                {
                    outln!(
                        "[ambiguous] session: {id} / multiple live-run observations; retry shortly"
                    );
                }
            }
            sessions::query::State::Queued | sessions::query::State::Inactive => {}
        }
    }
    let now = harness::now_epoch_secs();
    if !live.is_empty() {
        live.sort_by_key(|m| m.started_epoch);
        for m in &live {
            let since = sessions::format_age(now.saturating_sub(m.started_epoch));
            if m.cleanup_pending() {
                outln!(
                    "[cleanup pending] {} / its hrafnar is gone; processes still being torn down",
                    m.harness
                );
            } else if m.phase == crate::inflight::Phase::HandoffPending {
                outln!("[recording] {} / waiting for the run handoff", m.harness);
            } else {
                let output = m
                    .last_output_epoch
                    .map(|at| {
                        let quiet = sessions::format_age(now.saturating_sub(at));
                        format!(" / last output {quiet} ago")
                    })
                    .unwrap_or_default();
                outln!(
                    "[in flight] {} / turn in flight since {since}{output}",
                    m.harness
                );
            }
            outln!("       session: {}", m.session_id);
            if let Some(notice) = &m.retry_notice {
                outln!(
                    "       last retry notice, {} ago: {}",
                    sessions::format_age(now.saturating_sub(notice.epoch)),
                    notice.message
                );
            }
            if all {
                outln!("       project: {}", m.project);
            }
            outln!();
        }
    }

    // Messages queued behind the global lock: no marker yet, so without this
    // they appear nowhere until they launch. A queued message only holds a
    // session id; its project comes from the session's own record.
    for sid in &observation.queued {
        let sessions::query::State::Queued = observation.state(sid) else {
            continue;
        };
        let project = snapshot.latest(sid).map(|r| r.project.clone());
        if project_filter.is_some() && !project.as_deref().is_some_and(in_filter) {
            continue;
        }
        outln!("[queued] message waiting to launch");
        outln!("       session: {sid}");
        if all && let Some(p) = project {
            outln!("       project: {p}");
        }
        outln!();
    }

    // The reader is gone: the project filter below can canonicalize the path
    // of every project the log names, slow on a dead mount, for output nobody
    // reads.
    if !crate::out::stdout_open() {
        return Ok(());
    }
    let mut snapshot = snapshot;
    // Labels resolve over every row (one can come from another project), but
    // the project and the selection must hold on the same invocation, as in
    // `--usage`.
    if selecting {
        let selected: std::collections::BTreeSet<String> = {
            let index = sessions::labels::Index::new(&snapshot.rows);
            snapshot
                .rows
                .iter()
                .filter(|row| in_filter(&row.project) && selection.matches(row, &index))
                .map(|row| row.session_id.clone())
                .collect()
        };
        snapshot
            .rows
            .retain(|row| selected.contains(&row.session_id));
    }
    if let Some(matcher) = &project_filter {
        snapshot.retain_project(matcher);
    }

    if snapshot.rows.is_empty() {
        if selecting {
            errln!("no recorded session has an invocation matching the selection");
        } else if live.is_empty() {
            if project_filter.is_some() {
                errln!("no sessions recorded for this project (try --all)");
            } else {
                errln!("no sessions recorded");
            }
        }
        return Ok(());
    }

    struct Row<'a> {
        latest_secs: Option<u64>,
        opener: &'a sessions::SessionRow<sessions::FirstLine>,
        latest: &'a sessions::SessionRow<sessions::FirstLine>,
        touches: usize,
    }
    let mut rows: Vec<_> = snapshot
        .sessions()
        .into_iter()
        .map(|session| Row {
            latest_secs: session.latest().epoch_secs,
            opener: session.opener(),
            latest: session.latest(),
            touches: session.rows.len(),
        })
        .collect();

    rows.sort_by_key(|r| std::cmp::Reverse(r.latest_secs));
    rows.truncate(limit);

    for row in &rows {
        let age = sessions::Age::at_epoch(row.latest_secs, now);
        let touches_label = if row.touches == 1 { "touch" } else { "touches" };
        outln!(
            "[{age}] {} / {} ({}) / {} {touches_label}",
            row.opener.harness,
            row.opener.archetype,
            row.opener.kind,
            row.touches
        );
        outln!("       session: {}", row.latest.session_id);
        outln!("       opened:  {}", row.opener.operator_prompt);
        if all {
            outln!("       project: {}", row.opener.project);
        }
        outln!();
    }

    Ok(())
}

/// `hrafnar sessions --json` with no ID: every recorded invocation in scope
/// that the selection matches, one object per session-log row.
///
/// The selection holds on each row itself: the text listing lifts a matching
/// row to its whole session, which here would publish invocations that did
/// not match. Labels resolve over every row before any filter, so a message
/// still inherits from an opener outside the scope (`sessions::labels`).
/// Oldest first, by completion time, and by recording order within one
/// second: rows are appended in the order their invocations were made, so a
/// recovery stays after the run it followed. `--limit` keeps the most recent.
/// Audit-only attempts are not listed: they carry no labels or launching
/// session, and `--launch` shows them.
pub(super) fn run_invocation_list(
    all: bool,
    limit: Option<usize>,
    selector: Option<&str>,
    selection: &super::usage::Selection,
) -> Result<()> {
    let root = if all {
        None
    } else {
        let sel = project::select(selector)?;
        Some(project::ProjectMatch::new(
            match config::project_root(&sel)? {
                Some(root) => root.to_path_buf(),
                None => sel.dir().to_path_buf(),
            },
        ))
    };
    // No prompt or response is listed.
    let snapshot = sessions::query::Snapshot::read_elided();
    let index = sessions::labels::Index::new(&snapshot.rows);
    let mut rows: Vec<&sessions::SessionRow<sessions::Elided>> = snapshot
        .rows
        .iter()
        .filter(|row| root.as_ref().is_none_or(|m| m.holds(&row.project)))
        .filter(|row| selection.matches(row, &index))
        .collect();
    // Stable: equal epochs keep recording order.
    rows.sort_by_key(|row| row.epoch_secs);
    if let Some(limit) = limit {
        let drop = rows.len().saturating_sub(limit);
        rows.drain(..drop);
    }

    fn no_selection(selection: &&super::usage::Selection) -> bool {
        selection.is_empty()
    }
    #[derive(serde::Serialize)]
    struct Listing<'a> {
        all_projects: bool,
        #[serde(skip_serializing_if = "no_selection")]
        selected: &'a super::usage::Selection,
        invocations: Vec<Listed<'a>>,
        /// What of the session log could not be read: any entry means
        /// invocations can be missing here, and labels from those listed.
        unreadable: Vec<String>,
    }
    let listing = Listing {
        all_projects: all,
        selected: selection,
        invocations: rows
            .into_iter()
            .map(|row| Listed::of(row, &index))
            .collect(),
        unreadable: snapshot
            .unread
            .problems
            .iter()
            .map(ToString::to_string)
            .collect(),
    };
    outln!("{}", serde_json::to_string_pretty(&listing)?);
    Ok(())
}

/// One invocation in the `hrafnar sessions --json` listing.
#[derive(serde::Serialize)]
struct Listed<'a> {
    /// Null on rows written before run ids were recorded.
    run_id: Option<&'a str>,
    session: &'a str,
    harness: &'a str,
    kind: String,
    timestamp: &'a str,
    epoch_secs: Option<u64>,
    project: &'a str,
    launch: Option<&'a str>,
    parent_run: Option<&'a str>,
    /// The labels a query counts the invocation under, inherited ones
    /// included (`hrafnar man usage`).
    labels: std::collections::BTreeMap<String, String>,
    claude_code_session: Option<&'a str>,
    /// This row's own spend, per model; null where none was recorded. Per
    /// row, as `--usage` sums it: rows sharing a run id each keep theirs,
    /// where `--run` resolves the id to its first row only.
    usage_ledger: Option<&'a harness::UsageLedger>,
    /// The instruction files this row's invocation asked claude to read.
    claudemd: Option<&'a [String]>,
    /// The version check this row's harness was admitted on, and what claude
    /// said of itself; null on rows older than them.
    harness_version: Option<&'a harness::VersionCheck>,
    reported_version: Option<&'a str>,
    /// Which Claude Code agent sent this row's launch (`crate::callers`):
    /// this row's own, never inherited from its session's opener. Null when
    /// not known.
    caller: Option<&'a crate::callers::Caller>,
    /// When this row's invocation began; null on rows older than it.
    started_epoch: Option<u64>,
}

impl<'a> Listed<'a> {
    fn of<T>(row: &'a sessions::SessionRow<T>, index: &sessions::labels::Index<'_, T>) -> Self {
        Self {
            run_id: row.run_id.as_deref(),
            session: &row.session_id,
            harness: &row.harness,
            kind: row.kind.to_string(),
            timestamp: &row.timestamp,
            epoch_secs: row.epoch_secs,
            project: &row.project,
            launch: row.launch.as_deref(),
            parent_run: row.parent_run.as_deref(),
            labels: index.effective(row),
            claude_code_session: row.claude_code_session.as_deref(),
            usage_ledger: row.usage_ledger.as_ref(),
            claudemd: row.claudemd.as_deref(),
            harness_version: row.harness_version.as_ref(),
            reported_version: row.reported_version.as_deref(),
            caller: row.caller.as_ref(),
            started_epoch: row.started_epoch,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incident_line_labels_the_status_as_the_harness() {
        let meta: incident::Meta = serde_json::from_str(
            r#"{"schema":1,"timestamp":"2026-01-01T00:00:00Z","provider":"codex",
                "session_id":"s1","exit_code":null,"signal":"SIGKILL"}"#,
        )
        .expect("meta");
        let line = incident_line(&meta);
        assert!(
            line.contains("harness-exit=- harness-signal=SIGKILL"),
            "{line}"
        );
        assert!(
            !line.contains(" exit=") && !line.contains(" signal="),
            "{line}"
        );
    }

    fn spent(session: &str, run_id: Option<&str>, input: u64) -> sessions::SessionRow {
        let mut row = sessions::SessionRow::blank();
        row.session_id = session.to_owned();
        row.harness = "codex".to_owned();
        row.run_id = run_id.map(str::to_owned);
        row.usage_ledger = Some(harness::UsageLedger {
            complete: true,
            partial_reasons: Default::default(),
            models: std::collections::BTreeMap::from([(
                "gpt".to_owned(),
                harness::ModelUsage {
                    input,
                    ..Default::default()
                },
            )]),
        });
        row
    }

    fn listed_json(rows: &[sessions::SessionRow]) -> serde_json::Value {
        let index = sessions::labels::Index::new(rows);
        serde_json::to_value(
            rows.iter()
                .map(|row| Listed::of(row, &index))
                .collect::<Vec<_>>(),
        )
        .expect("json")
    }

    #[test]
    fn a_listed_invocation_carries_its_ledger_or_null() {
        let mut bare = sessions::SessionRow::blank();
        bare.session_id = "s2".to_owned();
        let json = listed_json(&[spent("s1", None, 7), bare]);
        assert_eq!(json[0]["run_id"], serde_json::Value::Null);
        assert_eq!(json[0]["usage_ledger"]["models"]["gpt"]["input"], 7);
        assert_eq!(json[1]["usage_ledger"], serde_json::Value::Null);
    }

    #[test]
    fn rows_sharing_a_run_id_each_list_their_own_ledger() {
        let json = listed_json(&[spent("s1", Some("r"), 7), spent("s1", Some("r"), 11)]);
        assert_eq!(json[0]["usage_ledger"]["models"]["gpt"]["input"], 7);
        assert_eq!(json[1]["usage_ledger"]["models"]["gpt"]["input"], 11);
    }

    fn summary(v: serde_json::Value) -> harness::DigestSummary {
        serde_json::from_value(v).expect("summary parses")
    }

    /// The note lines (everything after the stated and diagnosed reasons)
    /// a persisted summary renders to.
    fn notes(d: &harness::DigestSummary) -> Vec<String> {
        harness::Outcome::interpret_summary(d)
            .lines(&d.status_facts())
            .into_iter()
            .filter(|l| l.starts_with("note:") || l.starts_with("terminated by hrafnar:"))
            .collect()
    }

    #[test]
    fn an_answer_with_a_non_zero_exit_is_not_called_inconclusive() {
        // What grok and claude record for an answer from a process that then
        // exited non-zero: captured, with the observed exit code and no
        // harness-stated `turn_error`.
        let d = summary(serde_json::json!({
            "exit_code": 1, "captured": true, "turns": 1,
            "input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0,
            "reasoning_output_tokens": 0,
        }));
        assert!(notes(&d).is_empty());
        // Rows recorded before that change carry a `turn_error` instead, and
        // still must not be called inconclusive or a failure.
        let legacy = summary(serde_json::json!({
            "exit_code": 1, "captured": true, "turns": 1,
            "input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0,
            "reasoning_output_tokens": 0,
            "turn_error": "claude exited non-zero after producing an answer",
        }));
        assert!(notes(&legacy).is_empty());
        let outcome = harness::Outcome::interpret_summary(&legacy);
        assert!(!outcome.failed() && outcome.stated_failure().is_none());
    }

    #[test]
    fn a_stated_failure_without_an_answer_is_called_inconclusive() {
        let d = summary(serde_json::json!({
            "exit_code": 1, "captured": false, "turns": 1,
            "input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0,
            "reasoning_output_tokens": 0,
            "turn_error": "claude reported an error (API status 404)",
        }));
        assert_eq!(
            notes(&d),
            ["note: no conclusion was produced; the text below is not an answer"]
        );
    }

    #[test]
    fn an_interrupt_names_how_the_run_was_stopped() {
        let d = summary(serde_json::json!({
            "exit_code": 0, "captured": false, "turns": 1,
            "input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0,
            "reasoning_output_tokens": 0, "interrupted": true,
            "terminated_by_hrafnar": "hrafnar was signalled to stop",
        }));
        let lines = notes(&d);
        assert_eq!(
            lines[0],
            "terminated by hrafnar: hrafnar was signalled to stop"
        );
        assert!(lines[1].starts_with("note: interrupted"), "{lines:?}");
    }
}
