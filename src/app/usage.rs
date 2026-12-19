//! What claude and codex invocations spent: `hrafnar sessions --usage`, and
//! the per-invocation lines `hrafnar sessions ID` shows.
//!
//! The source is each row's `usage_ledger` (`harness::UsageLedger`), so the
//! report covers recorded session invocations only: an attempt that left no
//! session row (a refused login before any work, a failed automatic resume)
//! is in the audit log, not here. Only the harnesses `Harness::accounts_usage`
//! names keep a ledger, so only their rows are counted; the others' rows are
//! left out rather than counted as invocations with no ledger, which they
//! would all be. The report's header names both sets from that predicate.
//!
//! Each group is split by harness, then model, so a model name both harnesses
//! use never pools: the figures mean different things (claude states cost and
//! a cache TTL split, codex states neither). Tokens and reported cost are per
//! model, the model that incurred them; invocation and turn counts are per
//! harness within a group, since one invocation can spend on several models
//! and the ledger does not say which of them served the main loop's turns.
//!
//! A codex digest's token figures are the session total codex reported
//! (`Harness::digest_usage_is_session_total`), not the invocation's, so token figures here come from the ledger only, never from
//! a digest. A digest's turn count is per invocation for both harnesses.
//!
//! A message carries no profile of its own, so it is charged to the profile
//! of the `run` row that opened its session: the question answered is what
//! sessions started under a profile cost, continuations included. The opener
//! is resolved over every row of the session before any time filter, so a
//! message inside the window still finds an opener outside it.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::harness::{Harness, ModelUsage, UsageLedger};
use crate::{config, project, sessions};

/// A row is counted when its harness keeps a usage ledger; a harness name
/// that does not parse is left out like a harness that keeps none.
fn is_counted(harness: &str) -> bool {
    harness
        .parse::<Harness>()
        .is_ok_and(Harness::accounts_usage)
}

/// Whether a row's figures are in codex's terms (no cost, no cache TTL)
/// rather than claude's. Exhaustive, so a new harness must be placed.
fn is_codex(harness: &str) -> bool {
    match harness.parse::<Harness>() {
        Ok(Harness::Codex) => true,
        Ok(Harness::Claude | Harness::Grok | Harness::Maki | Harness::Agy) | Err(_) => false,
    }
}

/// Totals for one group (a profile, or a label value), split by harness.
#[derive(Default, serde::Serialize)]
struct ProfileUsage {
    harnesses: BTreeMap<String, HarnessUsage>,
}

/// One harness's totals within a group.
#[derive(Default, serde::Serialize)]
struct HarnessUsage {
    invocations: u64,
    turns: u64,
    /// Invocations whose turn count was never reported.
    turns_unreported: u64,
    /// Invocations with no ledger: older rows, or no result stated its usage.
    without_ledger: u64,
    /// Invocations whose ledger is partial: later usage went unstated.
    partial: u64,
    models: BTreeMap<String, ModelTotals>,
}

#[derive(Default, serde::Serialize)]
struct ModelTotals {
    /// `input` is uncached input only, for both harnesses; `reasoning_output`
    /// (codex) is part of `output`.
    #[serde(flatten)]
    usage: ModelUsage,
    /// Every input token, cache reads and writes included.
    total_input: Option<u64>,
    /// Cache writes claude put in neither TTL. Always zero for codex, whose
    /// cache has no TTL to classify by.
    cache_write_unclassified: Option<u64>,
    /// Invocations that spent on this model.
    invocations: u64,
    /// Some of them had a partial ledger: the totals are a lower bound.
    partial: bool,
}

#[derive(Default, serde::Serialize)]
struct Report {
    /// `--since`, in seconds, when given.
    since_secs: Option<u64>,
    all_projects: bool,
    /// The `--label` and `--claude-session` an invocation had to match.
    #[serde(skip_serializing_if = "Selection::is_empty")]
    selected: Selection,
    /// Grouped by the profile a session was started under (the default).
    /// Always present, empty under `--by label:KEY`.
    profiles: BTreeMap<String, ProfileUsage>,
    /// Grouped by a label's value (`--by label:KEY`).
    #[serde(skip_serializing_if = "Option::is_none")]
    by_label: Option<LabelGroups>,
    /// Rows with no completion time, left out because `--since` was given.
    undated_excluded: u64,
    /// What of the session log could not be read, as `hrafnar ps` lists it.
    /// Any entry makes every figure a lower bound, and can leave a session
    /// without its opener or its labels; empty means the log was read whole.
    unreadable: Vec<String>,
}

#[derive(serde::Serialize)]
struct LabelGroups {
    key: String,
    /// One group per value; `value` is absent for invocations with no such
    /// label, so no label value can be mistaken for that group.
    groups: Vec<LabelGroup>,
}

#[derive(serde::Serialize)]
struct LabelGroup {
    value: Option<String>,
    #[serde(flatten)]
    usage: ProfileUsage,
}

/// Which invocations count: every predicate holds on the same invocation.
#[derive(Default, Clone, serde::Serialize)]
pub(super) struct Selection {
    /// Each must be among the invocation's labels as a query counts them
    /// (`sessions::labels`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// The Claude Code session at the entry to its hrafnar tree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_session: Option<String>,
}

impl Selection {
    pub(super) fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.claude_session.is_none()
    }

    pub(super) fn matches<T>(
        &self,
        row: &sessions::SessionRow<T>,
        index: &sessions::labels::Index<'_, T>,
    ) -> bool {
        if self
            .claude_session
            .as_ref()
            .is_some_and(|id| row.claude_code_session.as_ref() != Some(id))
        {
            return false;
        }
        if self.labels.is_empty() {
            return true;
        }
        let effective = index.effective(row);
        self.labels
            .iter()
            .all(|(key, value)| effective.get(key) == Some(value))
    }
}

/// How the report groups invocations.
pub(super) enum GroupBy {
    Profile,
    Label(String),
}

impl GroupBy {
    pub(super) fn parse(text: Option<&str>) -> Result<Self> {
        match text {
            None | Some("profile") => Ok(Self::Profile),
            Some(other) => match other.strip_prefix("label:") {
                Some(key) if !key.is_empty() => Ok(Self::Label(key.to_owned())),
                _ => bail!("--by {other}: give profile or label:KEY"),
            },
        }
    }
}

/// `7d`, `12h`, `30m` or `45s`: a window back from now.
pub(super) fn parse_since(text: &str) -> Result<std::time::Duration> {
    let text = text.trim();
    let parsed = [("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)]
        .into_iter()
        .find_map(|(unit, secs)| {
            let n = text.strip_suffix(unit)?.parse::<u64>().ok()?;
            Some(n.saturating_mul(secs))
        });
    let Some(secs) = parsed else {
        bail!("--since {text}: give a number and a unit, d, h, m or s (7d, 12h)");
    };
    Ok(std::time::Duration::from_secs(secs))
}

/// The profile a session's spend is charged to. A session with no `run` row
/// read is told apart from one that has none.
fn opener_label<T>(session: &sessions::query::Session<'_, T>, unread: &sessions::Unread) -> String {
    let runs: Vec<_> = session
        .rows
        .iter()
        .filter(|r| r.kind == sessions::SessionKind::Run)
        .collect();
    match runs.as_slice() {
        [] if !unread.hiding(&session.opener().session_id).is_empty() => {
            "(no readable opener)".to_owned()
        }
        [] => "(no opener recorded)".to_owned(),
        [run] => match &run.profile_origin {
            Some(origin) => format!("{} ({})", origin.table, origin.layer),
            None => "(opened without a profile)".to_owned(),
        },
        _ => "(ambiguous opener)".to_owned(),
    }
}

/// Openers and label ancestry are resolved over every row before any filter,
/// so an invocation inside the window or selection still finds them outside.
fn build<T>(
    snapshot: &sessions::query::Snapshot<T>,
    in_scope: impl Fn(&str) -> bool,
    cutoff: Option<u64>,
    selection: &Selection,
    group_by: &GroupBy,
) -> Report {
    let index = sessions::labels::Index::new(&snapshot.rows);
    let mut report = Report {
        selected: selection.clone(),
        unreadable: snapshot
            .unread
            .problems
            .iter()
            .map(ToString::to_string)
            .collect(),
        ..Report::default()
    };
    let mut by_value: BTreeMap<Option<String>, ProfileUsage> = BTreeMap::new();
    for session in snapshot.sessions() {
        let profile = opener_label(&session, &snapshot.unread);
        for row in &session.rows {
            if !is_counted(&row.harness) || !in_scope(&row.project) {
                continue;
            }
            if !selection.matches(row, &index) {
                continue;
            }
            if let Some(cutoff) = cutoff {
                match row.epoch_secs {
                    None => {
                        report.undated_excluded += 1;
                        continue;
                    }
                    Some(epoch) if epoch < cutoff => continue,
                    Some(_) => {}
                }
            }
            match group_by {
                GroupBy::Profile => {
                    add_row(report.profiles.entry(profile.clone()).or_default(), row);
                }
                GroupBy::Label(key) => {
                    let value = index.effective(row).remove(key);
                    add_row(by_value.entry(value).or_default(), row);
                }
            }
        }
    }
    if let GroupBy::Label(key) = group_by {
        report.by_label = Some(LabelGroups {
            key: key.clone(),
            groups: by_value
                .into_iter()
                .map(|(value, usage)| LabelGroup { value, usage })
                .collect(),
        });
    }
    report
}

fn add_row<T>(group: &mut ProfileUsage, row: &sessions::SessionRow<T>) {
    let codex = is_codex(&row.harness);
    let usage = group.harnesses.entry(row.harness.clone()).or_default();
    usage.invocations += 1;
    // Only the digest's turn count is used: on codex its token figures are
    // the session's running total, not this invocation's.
    match row
        .digest
        .as_ref()
        .and_then(|d| d.turns_known(row.harness.parse().ok()))
    {
        Some(turns) => usage.turns += u64::from(turns),
        None => usage.turns_unreported += 1,
    }
    let Some(ledger) = &row.usage_ledger else {
        usage.without_ledger += 1;
        return;
    };
    if !ledger.complete {
        usage.partial += 1;
    }
    for (model, spent) in &ledger.models {
        let totals = usage.models.entry(model.clone()).or_default();
        totals.usage.add(spent);
        totals.total_input = totals.usage.total_input();
        totals.cache_write_unclassified = totals.total_input.map(|_| {
            if codex {
                0
            } else {
                unclassified(&totals.usage)
            }
        });
        totals.invocations += 1;
        totals.partial |= !ledger.complete;
    }
}

/// `hrafnar sessions --usage`.
pub(super) fn run_usage(
    all: bool,
    since: Option<&str>,
    json: bool,
    selector: Option<&str>,
    selection: &Selection,
    group_by: &GroupBy,
) -> Result<()> {
    let window = since.map(parse_since).transpose()?;
    let root = if all {
        None
    } else {
        let sel = project::select(selector)?;
        Some(match config::project_root(&sel)? {
            Some(root) => root.to_path_buf(),
            None => sel.dir().to_path_buf(),
        })
    };
    let matcher = root.clone().map(project::ProjectMatch::new);
    let cutoff = window.map(|w| crate::harness::now_epoch_secs().saturating_sub(w.as_secs()));
    let snapshot = sessions::query::Snapshot::read_elided();
    let mut report = build(
        &snapshot,
        |p| matcher.as_ref().is_none_or(|m| m.holds(p)),
        cutoff,
        selection,
        group_by,
    );
    report.since_secs = window.map(|w| w.as_secs());
    report.all_projects = all;
    if json {
        outln!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    out!("{}", render(&report, root.as_deref(), since));
    Ok(())
}

fn render(report: &Report, root: Option<&std::path::Path>, since: Option<&str>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let scope = match root {
        Some(root) => format!("in {}", root.display()),
        None => "across all projects".to_owned(),
    };
    let window = since.map(|s| format!(", last {s}")).unwrap_or_default();
    let (kept, left) = crate::harness::Harness::usage_ledger_names();
    let _ = writeln!(
        out,
        "{kept} usage of recorded session invocations {scope}{window} \
         ({left} keep no per-invocation usage ledger and are left out)"
    );
    let _ = writeln!(
        out,
        "input counts cache reads and writes; output counts reasoning; cost is as \
         claude reported it, and codex reports none"
    );
    for (key, value) in &report.selected.labels {
        let _ = writeln!(out, "selected: label {key}={value}");
    }
    if let Some(id) = &report.selected.claude_session {
        let _ = writeln!(out, "selected: Claude Code session {id}");
    }
    let groups: Vec<(String, &ProfileUsage)> = match &report.by_label {
        None => report
            .profiles
            .iter()
            .map(|(label, p)| (label.clone(), p))
            .collect(),
        Some(by) => by
            .groups
            .iter()
            .map(|g| {
                let head = match &g.value {
                    Some(value) => format!("{}={value}", by.key),
                    None => format!("(no {} label)", by.key),
                };
                (head, &g.usage)
            })
            .collect(),
    };
    if groups.is_empty() {
        let _ = writeln!(out, "(none)");
    }
    for (label, group) in groups {
        let _ = writeln!(out, "\n{label}");
        for (harness, p) in &group.harnesses {
            let mut counts = format!(
                "  {harness}: {} invocations, {} turns",
                p.invocations, p.turns
            );
            for (n, what) in [
                (p.turns_unreported, "with turns unreported"),
                (p.without_ledger, "without a usage ledger"),
                (p.partial, "with a partial ledger"),
            ] {
                if n > 0 {
                    let _ = write!(counts, ", {n} {what}");
                }
            }
            let _ = writeln!(out, "{counts}");
            for (model, t) in &p.models {
                let _ = writeln!(
                    out,
                    "    {model}{}: {}",
                    if t.partial { " (partial)" } else { "" },
                    usage_text(harness, &t.usage)
                );
            }
        }
    }
    if report.undated_excluded > 0 {
        let _ = writeln!(
            out,
            "\n{} invocations with no completion time left out of the window",
            report.undated_excluded
        );
    }
    if !report.unreadable.is_empty() {
        let _ = writeln!(
            out,
            "\nincomplete: part of the session log could not be read, so invocations can be \
             missing from these figures, and a session's profile or labels from its group"
        );
        for problem in &report.unreadable {
            let _ = writeln!(out, "  {problem}");
        }
    }
    out
}

fn unclassified(u: &ModelUsage) -> u64 {
    u.cache_write
        .saturating_sub(u.cache_write_5m)
        .saturating_sub(u.cache_write_1h)
}

/// One model's usage on one line, in its harness's terms: codex states no
/// cost and its cache has no TTL, so its line has neither.
fn usage_text(harness: &str, u: &ModelUsage) -> String {
    let codex = is_codex(harness);
    let cost = if codex {
        "no reported cost".to_owned()
    } else {
        format!(
            "reported cost ${:.4}{}",
            u.cost_usd,
            if u.cost_unknown { " or more" } else { "" }
        )
    };
    let Some(total_input) = u.total_input() else {
        return format!("tokens unreported, {cost}");
    };
    if codex {
        let reasoning = if u.reasoning_output > 0 {
            format!(" (reasoning {})", u.reasoning_output)
        } else {
            String::new()
        };
        return format!(
            "input {total_input} (cache read {}, cache write {}), output {}{reasoning}, {cost}",
            u.cache_read, u.cache_write, u.output
        );
    }
    let unclassified = unclassified(u);
    let mut line = format!(
        "input {total_input} (cache read {}, cache write {}: 5m {}, 1h {}",
        u.cache_read, u.cache_write, u.cache_write_5m, u.cache_write_1h
    );
    if unclassified > 0 {
        line.push_str(&format!(", unclassified {unclassified}"));
    }
    line.push_str(&format!("), output {}, {cost}", u.output));
    line
}

/// The usage lines for each invocation of a session, oldest first: what
/// `hrafnar sessions ID` shows beside the latest digest, so an opener's spend
/// stays visible after a message.
pub(super) fn invocation_lines(rows: &[&sessions::SessionRow]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let head = format!("{} {}", row.timestamp, row.kind);
            match (&row.usage_ledger, row.cost_usd) {
                // A claude row written before the ledger: its cost was
                // claude's session total, which on a message includes
                // earlier spend. Codex states no cost, so has no such note.
                (None, Some(cost)) if !is_codex(&row.harness) => format!(
                    "{head}: no usage ledger; recorded cost ${cost:.4}, which may \
                     include the session's earlier spend"
                ),
                (None, _) => format!("{head}: no usage ledger"),
                (Some(ledger), _) => ledger_line(&row.harness, &head, ledger),
            }
        })
        .collect()
}

/// One launch attempt's usage line for `hrafnar sessions --launch`. The ledger
/// is the attempt's own spend, so it wins even when partial or empty. Without
/// one, the digest stands in: labelled as the session's total where the
/// harness reports cumulative usage, and as not reported where its zeros
/// mean unknown. A harness name missing or unparsed never hides a ledger.
pub(super) fn attempt_usage(
    harness: Option<&str>,
    ledger: Option<&UsageLedger>,
    digest: Option<&crate::harness::DigestSummary>,
) -> Option<String> {
    if let Some(ledger) = ledger {
        return Some(ledger_line(harness.unwrap_or(""), "usage", ledger));
    }
    let d = digest?;
    if d.usage_unreported {
        return Some("usage: not reported".to_owned());
    }
    let total = harness
        .and_then(|h| h.parse::<Harness>().ok())
        .is_some_and(Harness::digest_usage_is_session_total);
    let head = if total {
        "usage: no ledger; reported session total"
    } else {
        "usage:"
    };
    Some(format!(
        "{head} input={} cached={} output={} reasoning={}",
        d.input_tokens, d.cached_input_tokens, d.output_tokens, d.reasoning_output_tokens
    ))
}

fn ledger_line(harness: &str, head: &str, ledger: &UsageLedger) -> String {
    // A row written before reasons were recorded is partial with none.
    let partial = match (ledger.complete, ledger.describe_reasons()) {
        (true, _) => String::new(),
        (false, reasons) if reasons.is_empty() => " (partial)".to_owned(),
        (false, reasons) => format!(" (partial: {reasons})"),
    };
    let models: Vec<String> = ledger
        .models
        .iter()
        .map(|(model, usage)| format!("{model}: {}", usage_text(harness, usage)))
        .collect();
    if models.is_empty() {
        let none = if ledger.complete {
            "nothing spent"
        } else {
            "no spend observed"
        };
        return format!("{head}{partial}: {none}");
    }
    format!("{head}{partial}: {}", models.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        session: &str,
        kind: sessions::SessionKind,
        epoch: Option<u64>,
        profile: Option<&str>,
        ledger: Option<UsageLedger>,
    ) -> sessions::SessionRow {
        let mut row = sessions::SessionRow::blank();
        row.session_id = session.to_owned();
        row.harness = "claude".to_owned();
        row.project = "/p".to_owned();
        row.kind = kind;
        row.epoch_secs = epoch;
        row.profile_origin = profile.map(|table| crate::harness::ProfileOrigin {
            layer: "global".to_owned(),
            table: table.to_owned(),
        });
        row.usage_ledger = ledger;
        row
    }

    fn ledger(model: &str, cost: f64, complete: bool) -> UsageLedger {
        UsageLedger {
            complete,
            partial_reasons: Default::default(),
            models: BTreeMap::from([(
                model.to_owned(),
                ModelUsage {
                    input: 1,
                    cache_read: 2,
                    cache_write: 10,
                    cache_write_1h: 10,
                    output: 3,
                    cost_usd: cost,
                    ..ModelUsage::default()
                },
            )]),
        }
    }

    #[test]
    fn grouped_token_overflow_keeps_cost_and_other_models() {
        let mut group = ProfileUsage::default();
        let mut first = ledger("opus", 0.25, true);
        let opus = first.models.get_mut("opus").expect("opus");
        opus.input = u64::MAX - 12;
        let persisted = serde_json::to_value(&first).expect("ledger JSON");
        assert!(
            persisted["models"]["opus"]
                .get("usage_unreported")
                .is_none()
        );
        let first = serde_json::from_value(persisted).expect("old ledger");
        for spent in [
            first,
            ledger("opus", 0.25, true),
            ledger("opus", 0.25, true),
            ledger("sonnet", 0.25, true),
        ] {
            add_row(
                &mut group,
                &row("s", sessions::SessionKind::Run, None, None, Some(spent)),
            );
        }
        let report = Report {
            profiles: BTreeMap::from([("p".to_owned(), group)]),
            ..Report::default()
        };
        let models = &report.profiles["p"].harnesses["claude"].models;
        let opus = &models["opus"];
        assert!(opus.usage.usage_unreported);
        assert_eq!(opus.invocations, 3);
        assert_eq!(models["sonnet"].total_input, Some(13));
        let json = serde_json::to_value(opus).expect("model JSON");
        assert_eq!(json["usage_unreported"], true);
        assert_eq!(json["output"], 0);
        assert_eq!(json["cost_usd"], 0.75);
        assert!(json["total_input"].is_null());
        assert!(json["cache_write_unclassified"].is_null());
        let text = render(&report, None, None);
        assert!(text.contains("opus: tokens unreported, reported cost $0.7500"));
    }

    #[test]
    fn a_message_is_charged_to_its_openers_profile_even_when_the_opener_is_out_of_window() {
        let snapshot = sessions::query::Snapshot::of(vec![
            row(
                "s",
                sessions::SessionKind::Run,
                Some(100),
                Some("[profiles.p.claude]"),
                Some(ledger("opus", 1.0, true)),
            ),
            row(
                "s",
                sessions::SessionKind::Resume,
                Some(1_000),
                None,
                Some(ledger("opus", 0.25, false)),
            ),
            row("t", sessions::SessionKind::Resume, None, None, None),
        ]);
        let report = build(
            &snapshot,
            |_| true,
            Some(500),
            &Selection::default(),
            &GroupBy::Profile,
        );
        let p = &report.profiles["[profiles.p.claude] (global)"].harnesses["claude"];
        assert_eq!(p.invocations, 1, "only the message is in the window");
        assert_eq!(p.partial, 1);
        let opus = &p.models["opus"];
        assert!((opus.usage.cost_usd - 0.25).abs() < 1e-12);
        assert!(opus.partial);
        assert_eq!(report.undated_excluded, 1);
        assert!(
            !report.profiles.contains_key("(no opener recorded)"),
            "the undated row was left out, not charged"
        );
    }

    #[test]
    fn without_a_window_every_invocation_counts_and_unknowns_are_named() {
        let snapshot = sessions::query::Snapshot::of(vec![
            row("a", sessions::SessionKind::Run, Some(1), Some("[x]"), None),
            row("a", sessions::SessionKind::Run, Some(2), Some("[y]"), None),
            row("b", sessions::SessionKind::Resume, None, None, None),
        ]);
        let report = build(
            &snapshot,
            |_| true,
            None,
            &Selection::default(),
            &GroupBy::Profile,
        );
        let ambiguous = &report.profiles["(ambiguous opener)"].harnesses["claude"];
        assert_eq!(ambiguous.invocations, 2);
        assert_eq!(ambiguous.without_ledger, 2);
        assert_eq!(
            report.profiles["(no opener recorded)"].harnesses["claude"].invocations,
            1
        );
    }

    #[test]
    fn grouping_by_a_label_counts_a_message_under_its_workers_value() {
        let mut opener = row(
            "s",
            sessions::SessionKind::Run,
            Some(1),
            Some("[p]"),
            Some(ledger("opus", 1.0, true)),
        );
        opener.run_id = Some("r1".into());
        opener.labels = BTreeMap::from([("item".into(), "BUG-717".into())]);
        opener.claude_code_session = Some("orch".into());
        let mut message = row(
            "s",
            sessions::SessionKind::Resume,
            Some(2),
            None,
            Some(ledger("opus", 0.5, true)),
        );
        message.run_id = Some("r2".into());
        let mut other = row(
            "t",
            sessions::SessionKind::Run,
            Some(3),
            Some("[p]"),
            Some(ledger("opus", 2.0, true)),
        );
        other.run_id = Some("r3".into());
        let snapshot = sessions::query::Snapshot::of(vec![opener, message, other]);
        let report = build(
            &snapshot,
            |_| true,
            None,
            &Selection::default(),
            &GroupBy::Label("item".into()),
        );
        let by = report.by_label.expect("label groups");
        let tagged = by
            .groups
            .iter()
            .find(|g| g.value.as_deref() == Some("BUG-717"))
            .expect("BUG-717");
        let claude = &tagged.usage.harnesses["claude"];
        assert_eq!(claude.invocations, 2, "the message counts with its worker");
        assert!((claude.models["opus"].usage.cost_usd - 1.5).abs() < 1e-12);
        assert!(by.groups.iter().any(|g| g.value.is_none()));
        let selected = build(
            &snapshot,
            |_| true,
            None,
            &Selection {
                labels: BTreeMap::from([("item".into(), "BUG-717".into())]),
                claude_session: None,
            },
            &GroupBy::Profile,
        );
        assert_eq!(
            selected.profiles["[p] (global)"].harnesses["claude"].invocations,
            2
        );
        let by_session = build(
            &snapshot,
            |_| true,
            None,
            &Selection {
                labels: BTreeMap::new(),
                claude_session: Some("orch".into()),
            },
            &GroupBy::Profile,
        );
        assert_eq!(
            by_session.profiles["[p] (global)"].harnesses["claude"].invocations, 1,
            "the entry session is recorded, never inferred"
        );
    }

    fn codex_ledger(model: &str, complete: bool) -> UsageLedger {
        UsageLedger {
            complete,
            partial_reasons: Default::default(),
            models: BTreeMap::from([(
                model.to_owned(),
                ModelUsage {
                    input: 5,
                    cache_read: 20,
                    cache_write: 7,
                    output: 9,
                    reasoning_output: 4,
                    cost_unknown: true,
                    ..ModelUsage::default()
                },
            )]),
        }
    }

    fn digest(unreported: bool) -> crate::harness::DigestSummary {
        serde_json::from_value(serde_json::json!({
            "captured": true, "turns": 3, "input_tokens": 1000,
            "cached_input_tokens": 800, "output_tokens": 50,
            "reasoning_output_tokens": 10, "usage_unreported": unreported,
        }))
        .expect("digest")
    }

    #[test]
    fn an_attempt_ledger_wins_over_the_digest_even_without_a_harness() {
        let ledger = codex_ledger("gpt", true);
        let line =
            attempt_usage(Some("codex"), Some(&ledger), Some(&digest(false))).expect("usage line");
        assert!(line.starts_with("usage: gpt: "), "{line}");
        assert!(!line.contains("1000"), "the session total leaked: {line}");
        let line = attempt_usage(None, Some(&ledger), None).expect("usage line");
        assert!(line.starts_with("usage: gpt: "), "{line}");
    }

    #[test]
    fn a_codex_attempt_without_a_ledger_names_the_digest_a_session_total() {
        let line = attempt_usage(Some("codex"), None, Some(&digest(false))).expect("usage line");
        assert_eq!(
            line,
            "usage: no ledger; reported session total input=1000 cached=800 output=50 reasoning=10"
        );
        let line = attempt_usage(Some("claude"), None, Some(&digest(false))).expect("usage line");
        assert_eq!(line, "usage: input=1000 cached=800 output=50 reasoning=10");
    }

    #[test]
    fn unreported_digest_usage_is_never_shown_as_zeros() {
        let line = attempt_usage(Some("codex"), None, Some(&digest(true))).expect("usage line");
        assert_eq!(line, "usage: not reported");
        assert_eq!(attempt_usage(Some("codex"), None, None), None);
    }

    fn with_harness(mut row: sessions::SessionRow, harness: &str) -> sessions::SessionRow {
        row.harness = harness.to_owned();
        row
    }

    fn mixed_snapshot() -> sessions::query::Snapshot {
        sessions::query::Snapshot::of(vec![
            row(
                "c",
                sessions::SessionKind::Run,
                Some(1),
                Some("[p]"),
                Some(ledger("shared", 1.0, true)),
            ),
            with_harness(
                row(
                    "x",
                    sessions::SessionKind::Run,
                    Some(2),
                    Some("[p]"),
                    Some(codex_ledger("shared", true)),
                ),
                "codex",
            ),
            with_harness(
                row("x", sessions::SessionKind::Resume, Some(3), None, None),
                "codex",
            ),
            with_harness(
                row("g", sessions::SessionKind::Run, Some(4), Some("[p]"), None),
                "grok",
            ),
        ])
    }

    #[test]
    fn a_report_over_a_log_not_read_whole_says_so() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let path = data
            .sessions(crate::data::LogFamily::Public)
            .expect("log path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("data dir");
        let line = |session: &str, kind| {
            serde_json::to_value(row(session, kind, Some(1), None, None)).expect("row")
        };
        // Session a's opener lost a required field; b never had one.
        let mut opener = line("a", sessions::SessionKind::Run);
        opener.as_object_mut().expect("object").remove("project");
        let messages = ["a", "b"].map(|s| line(s, sessions::SessionKind::Resume));
        let write = |lines: &[&serde_json::Value]| {
            let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
            std::fs::write(&path, text).expect("write log");
            build(
                &sessions::query::Snapshot::read_elided_quiet_in(&data),
                |_| true,
                None,
                &Selection::default(),
                &GroupBy::Profile,
            )
        };
        let report = write(&[&opener, &messages[0], &messages[1]]);
        assert_eq!(
            report.profiles.keys().collect::<Vec<_>>(),
            ["(no opener recorded)", "(no readable opener)"]
        );
        assert_eq!(report.unreadable.len(), 1);
        let text = render(&report, None, None);
        assert!(
            text.contains("incomplete: ") && text.contains("skipped 1 unreadable line of"),
            "{text}"
        );
        // Nothing left to group still says why.
        let text = render(&write(&[&opener]), None, None);
        assert!(text.contains("(none)") && text.contains("incomplete: "));
        let whole = write(&[&messages[1]]);
        assert!(!render(&whole, None, None).contains("incomplete"));
        let json = serde_json::to_value(&whole).expect("json");
        assert_eq!(json["unreadable"], serde_json::json!([]));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn codex_is_counted_apart_from_claude_and_grok_is_left_out() {
        let report = build(
            &mixed_snapshot(),
            |_| true,
            None,
            &Selection::default(),
            &GroupBy::Profile,
        );
        let group = &report.profiles["[p] (global)"];
        assert_eq!(
            group
                .harnesses
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["claude", "codex"],
            "grok rows are not counted"
        );
        let claude = &group.harnesses["claude"];
        let codex = &group.harnesses["codex"];
        assert_eq!(claude.invocations, 1);
        assert_eq!(codex.invocations, 2);
        assert_eq!(codex.without_ledger, 1, "a ledgerless codex row is counted");
        let shared_claude = &claude.models["shared"];
        let shared_codex = &codex.models["shared"];
        assert_eq!(shared_claude.usage.output, 3, "same name does not pool");
        assert_eq!(shared_codex.usage.output, 9);
        assert_eq!(shared_codex.usage.reasoning_output, 4);
        assert_eq!(shared_codex.total_input, Some(32));
        assert_eq!(shared_codex.cache_write_unclassified, Some(0));
        assert!(shared_codex.usage.cost_unknown);
    }

    #[test]
    fn a_codex_line_has_no_cost_and_no_ttl_split() {
        let report = build(
            &mixed_snapshot(),
            |_| true,
            None,
            &Selection::default(),
            &GroupBy::Profile,
        );
        let text = render(&report, None, None);
        let codex_line = text
            .lines()
            .find(|l| l.contains("shared") && l.contains("no reported cost"))
            .expect("codex model line");
        assert_eq!(
            codex_line,
            "    shared: input 32 (cache read 20, cache write 7), output 9 (reasoning 4), \
             no reported cost"
        );
        assert!(!codex_line.contains('$'));
        assert!(!codex_line.contains("5m"));
        assert!(text.contains("claude and codex usage of recorded session invocations"));
        assert!(
            text.contains(
                "(grok, maki and agy keep no per-invocation usage ledger and are left out)"
            )
        );

        let mut ledgerless = with_harness(
            row("x", sessions::SessionKind::Resume, Some(3), None, None),
            "codex",
        );
        ledgerless.cost_usd = Some(1.0);
        let codex_run = with_harness(
            row(
                "x",
                sessions::SessionKind::Run,
                Some(2),
                None,
                Some(codex_ledger("gpt", false)),
            ),
            "codex",
        );
        let lines = invocation_lines(&[&codex_run, &ledgerless]);
        assert!(lines[0].contains("(partial): gpt: input 32"));
        assert!(lines[0].ends_with("no reported cost"));
        assert!(lines[1].ends_with(": no usage ledger"), "{}", lines[1]);
    }

    #[test]
    fn since_takes_a_number_and_a_unit() {
        assert_eq!(parse_since("7d").expect("d").as_secs(), 7 * 86_400);
        assert_eq!(parse_since("12h").expect("h").as_secs(), 12 * 3_600);
        assert!(parse_since("7").is_err());
        assert!(parse_since("d").is_err());
        assert!(parse_since("1w").is_err());
        assert!(parse_since("7é").is_err(), "no panic on a multibyte unit");
    }
}
