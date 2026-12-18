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
}

impl Index {
    pub fn read() -> Self {
        Self::read_in(crate::data::DataDir::process())
    }

    pub fn read_in(data: &crate::data::DataDir) -> Self {
        Self::build(&super::read_all_in(data), data)
    }

    /// Index `rows`, already read from the session log, and the audit log:
    /// a caller showing those same rows gets one consistent view of them.
    pub fn build(rows: &[super::SessionRow], data: &crate::data::DataDir) -> Self {
        let mut index = Self::default();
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
        for entry in read_audit(data) {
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
}

/// Every audit line with a run id, from both families, skipping what cannot
/// be read: the audit log is the operator's record, and one damaged file must
/// not hide the rest of the graph.
fn read_audit(data: &crate::data::DataDir) -> Vec<crate::audit::AuditEntry> {
    let mut out = Vec::new();
    let Some(root) = data.root() else {
        return out;
    };
    for family in ["audit", "audit-private"] {
        let Ok(dirs) = std::fs::read_dir(root.join(family)) else {
            continue;
        };
        for dir in dirs.flatten() {
            let Ok(content) = crate::fsutil::read_jsonl(&dir.path().join("audit.jsonl")) else {
                continue;
            };
            for line in content.split(|byte| *byte == b'\n') {
                // Cheap filter first: most historical lines carry no run id,
                // and each holds a whole prompt and response.
                if !contains(line, b"\"run_id\"") {
                    continue;
                }
                if let Ok(entry) = serde_json::from_slice::<crate::audit::AuditEntry>(line) {
                    out.push(entry);
                }
            }
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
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
    fn a_child_whose_parent_was_never_recorded_is_still_listed() {
        let mut index = Index::default();
        index.insert(node("c", Some("missing"), Some("s"), Source::SessionLog));
        assert!(index.node("missing").is_none());
        assert_eq!(index.children("missing").len(), 1);
    }
}
