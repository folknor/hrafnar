//! The labels a query counts an invocation under, from the `--label`s rows
//! record as given (`launches::Tags`). Computed at query time over every row,
//! never written back, so the rows stay what each command line said.
//!
//! Per key, an invocation's own label wins. A key it lacks comes from:
//!
//! - a fresh run: the invocation that relayed it (`parent_run`), so a
//!   worker's untagged helper counts under the worker's item;
//! - a message: the run that opened the session it continues, never the
//!   sender. A message continues the same worker with the same context, so
//!   an unlabelled one is that worker's spend, whoever sent it; the sender
//!   is `parent_run`, and taking its labels would let a reviewer relabel an
//!   implementer's work by messaging it.
//!
//! A key neither supplies stays missing. A worker that switches items labels
//! the launch it starts for the new one.

use std::collections::{BTreeMap, HashMap};

use super::{SessionKind, SessionRow};

pub struct Index<'a, T = String> {
    by_run: HashMap<&'a str, &'a SessionRow<T>>,
    /// The session's unique `run` row; absent when it has none or several.
    openers: HashMap<&'a str, &'a SessionRow<T>>,
}

impl<'a, T> Index<'a, T> {
    pub fn new(rows: &'a [SessionRow<T>]) -> Self {
        let mut by_run = HashMap::new();
        let mut runs: HashMap<&str, Vec<&SessionRow<T>>> = HashMap::new();
        for row in rows {
            if let Some(run) = row.run_id.as_deref() {
                by_run.insert(run, row);
            }
            if row.kind == SessionKind::Run {
                runs.entry(row.session_id.as_str()).or_default().push(row);
            }
        }
        let openers = runs
            .into_iter()
            .filter_map(|(session, rows)| match rows.as_slice() {
                [only] => Some((session, *only)),
                _ => None,
            })
            .collect();
        Self { by_run, openers }
    }

    /// The labels `row` counts under.
    pub fn effective(&self, row: &SessionRow<T>) -> BTreeMap<String, String> {
        let mut labels = row.labels.clone();
        let mut current = row;
        // The chain is as long as the history: a worker messaged and then
        // relaying a fresh one adds two links per generation. It ends only
        // at a row with no source, or at one already visited, which only a
        // corrupted log can produce.
        let mut visited = std::collections::HashSet::new();
        visited.insert(std::ptr::from_ref(row));
        loop {
            let next = match current.kind {
                SessionKind::Resume => self
                    .openers
                    .get(current.session_id.as_str())
                    .copied()
                    .filter(|opener| !std::ptr::eq(*opener, current)),
                // A fresh invocation of any kind takes its relaying parent's.
                SessionKind::Run
                | SessionKind::Prime
                | SessionKind::Oneshot
                | SessionKind::Other(_) => current
                    .parent_run
                    .as_deref()
                    .and_then(|run| self.by_run.get(run).copied()),
            };
            let Some(next) = next else {
                break;
            };
            if !visited.insert(std::ptr::from_ref(next)) {
                break;
            }
            for (key, value) in &next.labels {
                labels.entry(key.clone()).or_insert_with(|| value.clone());
            }
            current = next;
        }
        labels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        session: &str,
        run: &str,
        kind: SessionKind,
        parent: Option<&str>,
        labels: &[(&str, &str)],
    ) -> SessionRow {
        let mut row = SessionRow::blank();
        row.session_id = session.to_owned();
        row.run_id = Some(run.to_owned());
        row.kind = kind;
        row.parent_run = parent.map(str::to_owned);
        row.labels = labels
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        row
    }

    #[test]
    fn a_helper_takes_its_relaying_workers_labels_and_a_message_its_openers() {
        let rows = vec![
            row(
                "w",
                "w1",
                SessionKind::Run,
                None,
                &[("item", "BUG-717"), ("role", "implementer")],
            ),
            // An untagged helper the worker relayed.
            row("h", "h1", SessionKind::Run, Some("w1"), &[]),
            // A child the worker tagged for another item.
            row(
                "c",
                "c1",
                SessionKind::Run,
                Some("w1"),
                &[("item", "BUG-718")],
            ),
            row("r", "r1", SessionKind::Run, None, &[("role", "reviewer")]),
            // The reviewer messages the worker, unlabelled.
            row("w", "w2", SessionKind::Resume, Some("r1"), &[]),
        ];
        let index = Index::new(&rows);
        let get = |i: usize, k: &str| index.effective(&rows[i]).get(k).cloned();
        assert_eq!(get(1, "item").as_deref(), Some("BUG-717"));
        assert_eq!(get(1, "role").as_deref(), Some("implementer"));
        assert_eq!(get(2, "item").as_deref(), Some("BUG-718"));
        assert_eq!(get(2, "role").as_deref(), Some("implementer"));
        assert_eq!(
            get(4, "role").as_deref(),
            Some("implementer"),
            "the message is the worker's spend, not the sender's"
        );
        assert_eq!(get(4, "item").as_deref(), Some("BUG-717"));
        assert_eq!(get(3, "item"), None, "nothing supplies it");
    }

    #[test]
    fn a_label_reaches_down_a_long_valid_history() {
        // Each generation: a message to the worker, which relays a fresh one.
        let mut rows = vec![row("s0", "f0", SessionKind::Run, None, &[("item", "x")])];
        for g in 1..=40 {
            let prev = format!("s{}", g - 1);
            let msg = format!("m{g}");
            rows.push(row(&prev, &msg, SessionKind::Resume, None, &[]));
            rows.push(row(
                &format!("s{g}"),
                &format!("f{g}"),
                SessionKind::Run,
                Some(&msg),
                &[],
            ));
        }
        rows.push(row("s40", "last", SessionKind::Resume, None, &[]));
        let index = Index::new(&rows);
        let last = rows.last().expect("row");
        assert_eq!(
            index.effective(last).get("item").map(String::as_str),
            Some("x")
        );
    }

    #[test]
    fn a_cycle_in_a_corrupted_log_ends_the_walk() {
        let rows = vec![
            row("a", "1", SessionKind::Run, Some("2"), &[]),
            row("b", "2", SessionKind::Run, Some("1"), &[("k", "v")]),
        ];
        let index = Index::new(&rows);
        assert_eq!(
            index.effective(&rows[0]).get("k").map(String::as_str),
            Some("v")
        );
    }

    #[test]
    fn a_session_with_several_run_rows_lends_its_messages_nothing() {
        let rows = vec![
            row("s", "a", SessionKind::Run, None, &[("item", "x")]),
            row("s", "b", SessionKind::Run, None, &[("item", "y")]),
            row("s", "c", SessionKind::Resume, None, &[]),
        ];
        let index = Index::new(&rows);
        assert!(index.effective(&rows[2]).is_empty());
    }
}
