//! The invocation graph: every recorded invocation as a node keyed by its
//! `run_id`, and the edges a nested run's `parent_run` draws to the
//! invocation that relayed it.
//!
//! The node is the invocation, not the session, because a session can span
//! invocations (a resume, an automatic recovery) and an invocation can have
//! no session row at all (a claude attempt abandoned for its token retry, a
//! failed resume): those are in the audit log only, yet a nested run they
//! started still names them. So the index reads the session log and every
//! audit file under the data directory, the session log winning where both
//! hold a run. Rows written before run ids were recorded are not nodes.
//!
//! The edge is stamped by the broker at registration (`crate::broker`), so it
//! is as trustworthy as the broker; nothing the agent printed takes part.
//! Rows are written when an invocation ends, so a child can be recorded
//! before its parent, or a parent never: a `parent_run` with no node is
//! reported as unresolved, never dropped.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::harness::DigestSummary;

/// Where a node's facts came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    SessionLog,
    /// Audit only: the invocation advanced no session (`hrafnar man sessions`).
    Audit,
}

#[derive(Clone, Serialize)]
pub struct Node {
    pub run_id: String,
    pub parent_run: Option<String>,
    /// The session the invocation ran in, or asked to run in; `None` when
    /// it never named one.
    pub session: Option<String>,
    pub harness: String,
    pub project: String,
    pub kind: Option<String>,
    pub timestamp: String,
    pub source: Source,
    /// The launch the invocation belongs to (`crate::launches`).
    pub launch: Option<String>,
    pub served_model: Option<String>,
    pub digest: Option<DigestSummary>,
    #[serde(flatten)]
    pub(crate) refusal: crate::harness::RefusalEvidence,
    /// What the invocation spent, per model (claude and codex rows).
    pub usage_ledger: Option<crate::harness::UsageLedger>,
    /// `SessionRow::claudemd`; the audit log does not hold it.
    pub claudemd: Option<Vec<String>>,
    /// `SessionRow::harness_version` and `SessionRow::reported_version`; the
    /// audit log does not hold them.
    pub harness_version: Option<crate::harness::VersionCheck>,
    pub reported_version: Option<String>,
    /// Which Claude Code agent sent the invocation's launch, when known.
    pub caller: Option<crate::callers::Caller>,
    /// When the invocation began; `timestamp` is when it ended.
    pub started_epoch: Option<u64>,
    pub response: Option<String>,
    pub error: Option<String>,
    /// What the operator asked; absent on audit lines written before it
    /// was recorded there. Published only as a bounded preview.
    #[serde(skip)]
    pub operator_prompt: Option<String>,
    /// What the invocation was sent. Published only as a bounded preview.
    #[serde(skip)]
    pub assembled_prompt: Option<String>,
}

#[derive(Default)]
pub struct Index {
    nodes: BTreeMap<String, Node>,
    /// parent run id -> child run ids, in recording order.
    children: BTreeMap<String, Vec<String>>,
    /// What of the audit log was not read, and the session-log lines that
    /// did not read and may name a run, so a run the index lacks can be told
    /// apart from one whose record it could not read.
    unread: AuditUnread,
    /// The session log files that could not be read at all, as handed to
    /// `build`: any run may be in them. Reported by whoever read the log.
    session_log_unread: Vec<LogProblem>,
}

use super::{LineNames, LogProblem, Named, RowFault};

#[derive(Default)]
struct AuditUnread {
    /// At most one per audit file or family directory, for the reader to report.
    problems: Vec<LogProblem>,
    lines: Vec<SkippedLine>,
}

/// One line of either log that did not read and may name a run: an audit
/// line, or a session-log row whose audit line may never have been written
/// (the two writes fail independently).
struct SkippedLine {
    path: std::path::PathBuf,
    /// Physical, blank lines counted, as in `LogProblem::SkippedLines`.
    number: usize,
    fault: RowFault,
    /// `Id` or `Any`; a line that names no run is not kept. An audit line
    /// whose `run_id` is `Unset` was written before run ids were recorded,
    /// so it is not a node: it is passed over, never kept as damage, since
    /// such lines predate fields `AuditEntry` now requires and would
    /// otherwise warn forever.
    names: Named,
}

/// The fields of `AuditEntry` without a default, under their on-disk names
/// (serde lets an absent `Option` pass): the only names a
/// `RowFault::MissingField` from an audit line may carry.
const AUDIT_REQUIRED_FIELDS: [&str; 5] =
    ["timestamp", "project", "archetype", "provider", "session"];

fn audit_fault(error: &serde_json::Error) -> RowFault {
    use serde_json::error::Category;
    match error.classify() {
        Category::Syntax | Category::Eof | Category::Io => RowFault::NotJson,
        Category::Data => {
            let text = error.to_string();
            AUDIT_REQUIRED_FIELDS
                .into_iter()
                .find(|name| text.starts_with(&format!("missing field `{name}`")))
                .map_or(RowFault::WrongShape, RowFault::MissingField)
        }
    }
}

impl Index {
    pub fn read() -> Self {
        Self::read_in(crate::data::DataDir::process())
    }

    /// Reports what of either log it could not read, as the session log's
    /// own readers do.
    pub fn read_in(data: &crate::data::DataDir) -> Self {
        let snapshot = super::query::Snapshot::read_in(data);
        let index = Self::build(&snapshot.rows, &snapshot.unread, data);
        index.report_problems();
        index
    }

    /// Warn about what of the audit log was not read, once per file
    /// (`sessions::report_problems`). `build` prints nothing, so its caller
    /// decides.
    pub fn report_problems(&self) {
        super::report_problems(&self.unread.problems);
    }

    /// Index `rows`, already read from the session log, and the audit log:
    /// a caller showing those same rows gets one consistent view of them.
    /// `session_log_unread` is what that read left out: the files it could
    /// not read at all, since any run may be in them, and the lines that
    /// may name a run. Its problems were reported by whoever read the log.
    pub fn build(
        rows: &[super::SessionRow],
        session_log_unread: &super::Unread,
        data: &crate::data::DataDir,
    ) -> Self {
        let mut index = Self {
            session_log_unread: session_log_unread
                .problems
                .iter()
                .filter(|p| matches!(p, LogProblem::Unreadable { .. }))
                .cloned()
                .collect(),
            ..Self::default()
        };
        for line in &session_log_unread.lines {
            let names = match &line.names {
                LineNames::Json { run: Some(run), .. } => Named::Id(run.clone()),
                LineNames::Json { run: None, .. } => continue,
                LineNames::Raw(raw) => Named::Any(raw.clone()),
            };
            index.unread.lines.push(SkippedLine {
                path: line.path.clone(),
                number: line.number,
                fault: line.fault,
                names,
            });
        }
        for row in rows {
            let Some(run_id) = row.run_id.clone() else {
                continue;
            };
            index.insert(Node {
                run_id,
                parent_run: row.parent_run.clone(),
                session: (!row.session_id.is_empty()).then(|| row.session_id.clone()),
                harness: row.harness.clone(),
                project: row.project.clone(),
                kind: Some(row.kind.to_string()),
                timestamp: row.timestamp.clone(),
                source: Source::SessionLog,
                launch: row.launch.clone(),
                served_model: row.served_model.clone(),
                digest: row.digest.clone(),
                refusal: crate::harness::RefusalEvidence {
                    blocked: row.blocked.clone(),
                    auth_inputs: row.auth_inputs.clone(),
                    credential: row.credential.clone(),
                },
                usage_ledger: row.usage_ledger.clone(),
                claudemd: row.claudemd.clone(),
                harness_version: row.harness_version.clone(),
                reported_version: row.reported_version.clone(),
                caller: row.caller.clone(),
                started_epoch: row.started_epoch,
                response: row.response.clone(),
                error: row.error.clone(),
                operator_prompt: Some(row.operator_prompt.clone()),
                assembled_prompt: Some(row.assembled_prompt.clone()),
            });
        }
        for entry in index.read_audit(data) {
            let Some(run_id) = entry.run_id else {
                continue;
            };
            index.insert(Node {
                run_id,
                parent_run: entry.parent_run,
                session: (!entry.session.is_empty()).then_some(entry.session),
                harness: entry.harness,
                project: entry.project,
                kind: entry.kind.map(|k| k.to_string()),
                timestamp: entry.timestamp,
                source: Source::Audit,
                launch: entry.launch,
                served_model: entry.served_model,
                digest: entry.digest,
                refusal: crate::harness::RefusalEvidence {
                    blocked: entry.blocked,
                    auth_inputs: entry.auth_inputs,
                    credential: entry.credential,
                },
                usage_ledger: None,
                claudemd: None,
                harness_version: None,
                reported_version: None,
                caller: entry.caller,
                started_epoch: entry.started_epoch,
                response: entry.response,
                error: entry.error,
                operator_prompt: entry.operator_prompt,
                assembled_prompt: entry.prompt,
            });
        }
        index
    }

    /// First writer wins: the session log is read first, and an invocation's
    /// audit line repeats what its session-log row says.
    fn insert(&mut self, node: Node) {
        if self.nodes.contains_key(&node.run_id) {
            return;
        }
        if let Some(parent) = &node.parent_run {
            self.children
                .entry(parent.clone())
                .or_default()
                .push(node.run_id.clone());
        }
        self.nodes.insert(node.run_id.clone(), node);
    }

    pub fn node(&self, run_id: &str) -> Option<&Node> {
        self.nodes.get(run_id)
    }

    pub fn children(&self, run_id: &str) -> Vec<&Node> {
        self.children
            .get(run_id)
            .map(|ids| ids.iter().filter_map(|id| self.nodes.get(id)).collect())
            .unwrap_or_default()
    }

    /// Every invocation that ran, or asked to run, in `session`, oldest first.
    pub fn of_session(&self, session: &str) -> Vec<&Node> {
        let mut nodes: Vec<_> = self
            .nodes
            .values()
            .filter(|n| n.session.as_deref() == Some(session))
            .collect();
        nodes.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
        nodes
    }

    /// Why `node(run)` had no answer, when part of the record may be among
    /// what was not read: a line of either log that names `run` and did not
    /// read, before a file that could not be read at all, which could hold
    /// anything. `None` when nothing left out can be about `run`.
    pub fn hidden(&self, run: &str) -> Option<anyhow::Error> {
        self.hidden_line(run).or_else(|| {
            let file = self
                .unread
                .problems
                .iter()
                .chain(&self.session_log_unread)
                .find(|p| matches!(p, LogProblem::Unreadable { .. }))?;
            Some(anyhow::anyhow!(
                "what this host recorded of run {run} is unknown: {file}\n  Restore access to \
                 it, then retry."
            ))
        })
    }

    /// The part of `hidden` that is specific to `run`: a line of either log
    /// naming it that did not read, one whose `run_id` reads before one cut
    /// short that merely contains it. A caller weighing it against a generic
    /// hit from the session log puts this first.
    pub fn hidden_line(&self, run: &str) -> Option<anyhow::Error> {
        self.hidden_exact(run).or_else(|| {
            let line = self.unread.lines.iter().find(|l| l.names.may_be(run))?;
            Some(Self::refusal(run, line))
        })
    }

    /// A skipped line whose `run_id` reads as `run`: unlike a line cut
    /// short, it names a run and nothing else, so a caller resolving an id
    /// that may be a session or a run puts it before a session's.
    pub fn hidden_exact(&self, run: &str) -> Option<anyhow::Error> {
        let line = self
            .unread
            .lines
            .iter()
            .find(|l| matches!(&l.names, Named::Id(id) if id == run))?;
        Some(Self::refusal(run, line))
    }

    fn refusal(run: &str, line: &SkippedLine) -> anyhow::Error {
        anyhow::anyhow!(
            "run {run} may be recorded on this host, but a line that names it cannot be \
             read: could not read line {} of {}: {}\n  Repair that line, or delete it.",
            line.number,
            super::one_line_path(&line.path),
            line.fault
        )
    }

    /// `node(run)`, or why there is none: a record that cannot be read and
    /// no record at all are never reported alike.
    pub fn require(&self, run: &str) -> anyhow::Result<&Node> {
        self.node(run).ok_or_else(|| {
            self.hidden(run)
                .unwrap_or_else(|| anyhow::anyhow!("no recorded run {run}"))
        })
    }

    /// Every audit line with a run id the session log does not already
    /// hold, from both families. What cannot be read is kept in `unread`,
    /// not dropped: the audit log is the operator's record, and one damaged
    /// file must neither hide the rest of the graph nor pass for a run that
    /// never happened. A line the session log already holds is not parsed
    /// whole, since the session log wins and its prompts and response are
    /// most of the bytes.
    fn read_audit(&mut self, data: &crate::data::DataDir) -> Vec<crate::audit::AuditEntry> {
        let mut out = Vec::new();
        let Some(root) = data.root() else {
            return out;
        };
        for family in ["audit", "audit-private"] {
            let family_dir = root.join(family);
            let dirs = match std::fs::read_dir(&family_dir) {
                Ok(dirs) => dirs,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    self.unread.problems.push(LogProblem::Unreadable {
                        path: family_dir,
                        error: e.to_string(),
                    });
                    continue;
                }
            };
            for dir in dirs {
                let dir = match dir {
                    Ok(dir) => dir,
                    Err(e) => {
                        // One report for the directory, not one per retry.
                        self.unread.problems.push(LogProblem::Unreadable {
                            path: family_dir.clone(),
                            error: e.to_string(),
                        });
                        break;
                    }
                };
                // Followed, so a symlinked project directory still counts; a
                // stray file is not a project's audit directory.
                match dir.path().metadata() {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        self.unread.problems.push(LogProblem::Unreadable {
                            path: dir.path(),
                            error: e.to_string(),
                        });
                        continue;
                    }
                }
                let path = dir.path().join("audit.jsonl");
                match self.read_audit_file(&path, &mut out) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => self.unread.problems.push(LogProblem::Unreadable {
                        path,
                        error: e.to_string(),
                    }),
                }
            }
        }
        out
    }

    /// One project's audit log into `out`. On an error nothing read from the
    /// file stays in `out` or among the skipped lines: the caller records the
    /// whole file as unread.
    fn read_audit_file(
        &mut self,
        path: &std::path::Path,
        out: &mut Vec<crate::audit::AuditEntry>,
    ) -> std::io::Result<()> {
        use std::ops::ControlFlow::Continue;
        let (out_before, lines_before) = (out.len(), self.unread.lines.len());
        let nodes = &self.nodes;
        let lines = &mut self.unread.lines;
        let mut skipped: Option<(usize, usize, usize, RowFault)> = None;
        let read = crate::fsutil::for_each_jsonl_line(path, |number, line| {
            if line.iter().all(u8::is_ascii_whitespace) {
                return Continue(());
            }
            let (fault, names) = match Named::of(line, "run_id") {
                Named::Unset => return Continue(()),
                Named::Id(run) if nodes.contains_key(&run) => return Continue(()),
                Named::Id(run) => match serde_json::from_slice::<crate::audit::AuditEntry>(line) {
                    Ok(entry) => {
                        out.push(entry);
                        return Continue(());
                    }
                    Err(e) => (audit_fault(&e), Some(Named::Id(run))),
                },
                // Damaged, but naming no run: counted, never a refusal.
                Named::Nothing => (RowFault::WrongShape, None),
                any @ Named::Any(_) => (RowFault::NotJson, Some(any)),
            };
            if let Some(names) = names {
                lines.push(SkippedLine {
                    path: path.to_path_buf(),
                    number,
                    fault,
                    names,
                });
            }
            match &mut skipped {
                Some((count, _, last, _)) => {
                    *count += 1;
                    *last = number;
                }
                None => skipped = Some((1, number, number, fault)),
            }
            Continue(())
        });
        if let Err(e) = read {
            out.truncate(out_before);
            self.unread.lines.truncate(lines_before);
            return Err(e);
        }
        if let Some((count, first_line, last_line, first_fault)) = skipped {
            self.unread.problems.push(LogProblem::SkippedLines {
                path: path.to_path_buf(),
                count,
                first_line,
                last_line,
                first_fault,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(run: &str, parent: Option<&str>, session: Option<&str>, source: Source) -> Node {
        Node {
            run_id: run.into(),
            parent_run: parent.map(Into::into),
            session: session.map(Into::into),
            harness: "claude".into(),
            project: "/p".into(),
            kind: Some("run".into()),
            timestamp: run.into(),
            source,
            launch: None,
            served_model: None,
            digest: None,
            refusal: Default::default(),
            usage_ledger: None,
            claudemd: None,
            harness_version: None,
            reported_version: None,
            caller: None,
            started_epoch: None,
            response: None,
            error: None,
            operator_prompt: None,
            assembled_prompt: None,
        }
    }

    #[test]
    fn an_audit_only_attempt_keeps_its_children_reachable() {
        // P relays C1, whose startup launched G before C1 was abandoned for
        // its token retry C2: C1 has no session row, but G still names it.
        let mut index = Index::default();
        index.insert(node("p", None, Some("sp"), Source::SessionLog));
        index.insert(node("c2", Some("p"), Some("s2"), Source::SessionLog));
        index.insert(node("g", Some("c1"), Some("sg"), Source::SessionLog));
        index.insert(node("c1", Some("p"), Some("s1"), Source::Audit));
        let kids: Vec<_> = index.children("p").iter().map(|n| &n.run_id).collect();
        assert_eq!(kids, ["c2", "c1"]);
        let grandkids: Vec<_> = index.children("c1").iter().map(|n| &n.run_id).collect();
        assert_eq!(grandkids, ["g"]);
    }

    #[test]
    fn the_session_log_wins_over_the_audit_line_of_the_same_run() {
        let mut index = Index::default();
        index.insert(node("r", Some("p"), Some("s"), Source::SessionLog));
        index.insert(node("r", Some("p"), Some("s"), Source::Audit));
        assert_eq!(index.node("r").map(|n| n.source), Some(Source::SessionLog));
        assert_eq!(index.children("p").len(), 1, "one edge, not two");
    }

    #[test]
    fn an_audit_line_that_cannot_be_read_is_not_reported_as_no_run() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let audit = data.root().expect("root").join("audit");
        let dir = audit.join("host-proj-1");
        std::fs::create_dir_all(&dir).expect("audit dir");
        // A stray file beside the project directories is not a log.
        std::fs::write(audit.join("stray"), "x").expect("stray");
        let good = r#"{"timestamp":"t","project":"/p","archetype":"a","provider":"claude","session":"s","response":null,"error":null,"run_id":"good"}"#;
        let old = r#"{"timestamp":"t","project":"/p"}"#;
        let shapeless = r#"{"project":"/p","run_id":"damaged"}"#;
        let cut = r#"{"timestamp":"t","run_id":"cut","prompt":"see \"mentioned\" and"#;
        let odd = r#"{"run_id":7}"#;
        std::fs::write(
            dir.join("audit.jsonl"),
            format!("{good}\n{old}\n\n{shapeless}\n{cut}\n{odd}\n"),
        )
        .expect("write");
        let index = Index::build(&[], &super::super::Unread::default(), &data);
        assert!(index.node("good").is_some());
        assert_eq!(
            index.unread.problems,
            [LogProblem::SkippedLines {
                path: dir.join("audit.jsonl"),
                count: 3,
                first_line: 4,
                last_line: 6,
                first_fault: RowFault::MissingField("timestamp"),
            }],
            "the pre-run-id line is not damage"
        );
        let err = |run: &str| index.require(run).err().map(|e| e.to_string());
        assert!(err("damaged").expect("hidden").contains("line 4"));
        assert!(err("cut").expect("hidden").contains("line 5"));
        assert!(
            err("mentioned")
                .expect("absent")
                .starts_with("no recorded run")
        );
        assert!(err("good").is_none());

        let unread = super::super::Unread {
            problems: vec![LogProblem::Unreadable {
                path: root.join("sessions.jsonl"),
                error: "denied".into(),
            }],
            ..Default::default()
        };
        let index = Index::build(&[], &unread, &data);
        assert!(
            index
                .require("never")
                .err()
                .expect("unknown")
                .to_string()
                .contains("is unknown")
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// The session-log row and the audit line are written separately, so a
    /// damaged row may be all that records a run.
    #[test]
    fn a_session_row_that_cannot_be_read_is_not_reported_as_no_run() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let log = data
            .sessions(crate::data::LogFamily::Public)
            .expect("session log");
        std::fs::create_dir_all(log.parent().expect("parent")).expect("dir");
        let shapeless = r#"{"session_id":"s","run_id":"damaged"}"#;
        let cut = r#"{"session_id":"t","operator_prompt":"see \"mentioned\" and"#;
        let unnamed = r#"{"session_id":"u"}"#;
        std::fs::write(&log, format!("{shapeless}\n{cut}\n{unnamed}\n")).expect("write");
        let read = super::super::read_log_in::<String>(&data);
        let index = Index::build(&read.rows, &read.unread, &data);
        let err = |run: &str| index.require(run).err().map(|e| e.to_string());
        let damaged = err("damaged").expect("hidden");
        assert!(damaged.contains("line 1"), "{damaged}");
        assert!(index.hidden_exact("damaged").is_some());
        assert!(index.hidden_exact("t").is_none(), "a cut line is not exact");
        assert!(err("t").expect("hidden").contains("line 2"));
        assert!(
            err("mentioned")
                .expect("absent")
                .starts_with("no recorded run")
        );
        assert!(
            err("u").expect("absent").starts_with("no recorded run"),
            "a row naming no run refuses no run"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_child_whose_parent_was_never_recorded_is_still_listed() {
        let mut index = Index::default();
        index.insert(node("c", Some("missing"), Some("s"), Source::SessionLog));
        assert!(index.node("missing").is_none());
        assert_eq!(index.children("missing").len(), 1);
    }
}
