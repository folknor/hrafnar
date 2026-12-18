//! Discovery and presentation of session transcripts, one way for every
//! harness that keeps one hrafnar reads.
//!
//! Finding a transcript (`locate_in_home`, `locate_recorded`) says only where
//! it is, in the one verdict every reader takes (`transcript::Located`).
//! Reading it is the reader's own step. `SessionArtifacts` adds what only a
//! codex rollout gives, the summary of its turn and its final answer; no
//! other harness's transcript stands in for a recorded response.
use std::path::{Path, PathBuf};

use super::Harness;
use crate::entries::Format;
use crate::sessions::SessionRecord;
use crate::transcript::{self, Located};

/// Which transcript format hrafnar reads for a harness's sessions; `None`
/// for a harness whose transcript it does not locate. The one answer read by
/// the lookups here, `hrafnar transcript` and its help text, so they cannot
/// disagree.
pub(crate) fn transcript_format(harness: Harness) -> Option<Format> {
    match harness {
        Harness::Claude => Some(Format::Claude),
        Harness::Codex => Some(Format::Codex),
        Harness::Agy => Some(Format::Agy),
        Harness::Grok | Harness::Maki => None,
    }
}

/// The harnesses whose transcripts are served, as `claude, codex and agy`,
/// and the rest, as `grok or maki`.
pub(crate) fn transcript_served_names() -> (String, String) {
    let (served, refused): (Vec<Harness>, Vec<Harness>) = Harness::all()
        .iter()
        .partition(|h| transcript_format(**h).is_some());
    (
        super::and_names(served.into_iter()),
        super::or_names(refused.into_iter()),
    )
}

/// What the directory a harness keeps its sessions under is called.
pub(crate) fn transcript_home_name(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => "claude config directory",
        Harness::Codex => "codex home",
        Harness::Agy => "agy data directory",
        Harness::Grok | Harness::Maki => "harness home",
    }
}

/// Find a session's transcript under one harness directory; `None` for a
/// harness whose transcripts are not served.
pub(crate) fn locate_in_home(
    harness: Harness,
    home: Option<&Path>,
    session_id: &str,
) -> Option<Located> {
    Some(match transcript_format(harness)? {
        Format::Claude => transcript::find_claude_transcript(home, session_id),
        Format::Agy => transcript::find_agy_transcript(home, session_id),
        Format::Codex => transcript::find_codex_rollout(home, session_id),
    })
}

/// Every directory to search for the session `rows` belong to, `latest`
/// last. A row that recorded none uses the reader's environment.
///
/// A message restores a codex session's saved home, so its latest row speaks
/// for it. Claude's and agy's can differ between a session's invocations, so
/// each one its rows name is searched, newest first.
fn session_homes(
    harness: Harness,
    latest: &SessionRecord,
    rows: &[&SessionRecord],
) -> Vec<Option<PathBuf>> {
    let home = |row: &SessionRecord| {
        let project = Path::new(&row.project);
        match harness {
            Harness::Codex => row
                .codex_home
                .as_ref()
                .map(|home| home.to_path_buf())
                .or_else(|| transcript::codex_home(None, None, project)),
            Harness::Claude => row
                .claude_config_dir
                .as_ref()
                .map(|dir| dir.to_path_buf())
                .or_else(|| transcript::claude_config_dir(None, project)),
            Harness::Agy => row
                .agy_dir
                .as_ref()
                .map(|dir| dir.to_path_buf())
                .or_else(|| transcript::agy_dir(None, project)),
            Harness::Grok | Harness::Maki => None,
        }
    };
    if harness == Harness::Codex {
        return vec![home(latest)];
    }
    let mut homes: Vec<Option<PathBuf>> = Vec::new();
    for row in rows.iter().rev() {
        let home = home(row);
        if !homes.contains(&home) {
            homes.push(home);
        }
    }
    homes
}

/// Where a recorded session's transcript is, over every directory its rows
/// used; `None` for a harness whose transcripts are not served, or one that
/// no longer exists.
pub(crate) fn locate_recorded(latest: &SessionRecord, rows: &[&SessionRecord]) -> Option<Located> {
    let harness = latest.harness.parse::<Harness>().ok()?;
    transcript_format(harness)?;
    Some(combine(
        transcript_home_name(harness),
        session_homes(harness, latest, rows)
            .into_iter()
            .filter_map(|home| locate_in_home(harness, home.as_deref(), &latest.session_id)),
    ))
}

/// Where a recorded claude session's streams are: its main transcript path,
/// found by the main file or, with that gone, by its surviving subagent
/// directory (`transcript::find_claude_session_streams`), across every
/// config directory its rows used.
pub(crate) fn claude_session_streams(latest: &SessionRecord, rows: &[&SessionRecord]) -> Located {
    combine(
        transcript_home_name(Harness::Claude),
        session_homes(Harness::Claude, latest, rows)
            .into_iter()
            .map(|dir| transcript::find_claude_session_streams(dir.as_deref(), &latest.session_id)),
    )
}

/// One verdict from the scans of every directory a session used, decided
/// once over everything they observed (`Located::decide`). Every
/// reader of the main transcript takes this one answer, so it is never found
/// by one command and refused by another (a streams search, which also
/// counts subagent directories, can differ): a scan that failed anywhere, or a directory that
/// could not even be resolved and so was not searched, could hide a second
/// copy, and keeps a single hit from counting as found and a miss from
/// counting as absent. Only when no directory resolved at all is the home
/// unknown.
fn combine(home_name: &str, scans: impl IntoIterator<Item = Located>) -> Located {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut failures = Vec::new();
    let (mut resolved, mut unresolved) = (false, false);
    for scan in scans {
        match scan {
            Located::Found(path) => found.push(path),
            Located::Ambiguous(paths) => found.extend(paths),
            Located::Absent => {}
            Located::Incomplete { seen, failures: f } => {
                found.extend(seen);
                failures.extend(f);
            }
            Located::UnknownHome => {
                unresolved = true;
                continue;
            }
        }
        resolved = true;
    }
    if !resolved {
        return Located::UnknownHome;
    }
    if unresolved {
        failures.push(format!(
            "the {home_name} of a row that recorded none could not be resolved"
        ));
    }
    Located::decide(found, failures)
}

/// A recorded session's transcript as `hrafnar sessions ID` and the launch
/// views show it.
pub(crate) struct SessionArtifacts {
    harness: Harness,
    located: Located,
    /// Codex: what the rollout found says of its current turn, or why it
    /// could not be read.
    codex: Option<std::io::Result<transcript::TranscriptSummary>>,
}

/// The artifacts of the session `rows` belong to, `latest` last; `None` as
/// `locate_recorded`.
pub(crate) fn session_artifacts(
    latest: &SessionRecord,
    rows: &[&SessionRecord],
) -> Option<SessionArtifacts> {
    let harness = latest.harness.parse::<Harness>().ok()?;
    let mut located = locate_recorded(latest, rows)?;
    let mut codex = None;
    if harness == Harness::Codex
        && let Located::Found(path) = &located
    {
        match transcript::summarize(path, transcript::Scope::WholeFile) {
            // Gone since the search.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => located = Located::Absent,
            summary => codex = Some(summary),
        }
    }
    Some(SessionArtifacts {
        harness,
        located,
        codex,
    })
}

/// The transcript's location for machine readers: a status, and the path or
/// paths or error that go with it.
#[derive(serde::Serialize)]
pub(crate) struct TranscriptView {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl TranscriptView {
    fn status(status: &'static str) -> Self {
        Self {
            status,
            path: None,
            paths: Vec::new(),
            error: None,
        }
    }
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl SessionArtifacts {
    /// The answer a codex rollout holds. No other harness's transcript is
    /// evidence of one.
    pub fn final_answer(&self) -> Option<&str> {
        match &self.codex {
            Some(Ok(summary)) => summary.final_answer.as_deref(),
            _ => None,
        }
    }

    pub fn view(&self) -> TranscriptView {
        if let Some(Err(e)) = &self.codex {
            return TranscriptView {
                error: Some(e.to_string()),
                ..TranscriptView::status("unreadable")
            };
        }
        match &self.located {
            Located::Found(path) => TranscriptView {
                path: Some(display(path)),
                ..TranscriptView::status("found")
            },
            Located::Ambiguous(paths) => TranscriptView {
                paths: paths.iter().map(|p| display(p)).collect(),
                ..TranscriptView::status("ambiguous")
            },
            Located::Absent => TranscriptView::status("absent"),
            Located::Incomplete { seen, failures } => TranscriptView {
                paths: seen.iter().map(|p| display(p)).collect(),
                error: Some(failures.join("; ")),
                ..TranscriptView::status("unreadable")
            },
            Located::UnknownHome => TranscriptView::status("unknown_home"),
        }
    }

    pub fn print(&self) {
        let home = transcript_home_name(self.harness);
        match &self.codex {
            Some(Ok(summary)) => {
                super::codex::forensics::print_transcript(summary);
                if summary.task_complete && summary.final_answer.is_none() {
                    outln!("note: rollout has no final answer; the turn produced no conclusion");
                }
                return;
            }
            Some(Err(e)) => {
                outln!("transcript: (unreadable: {e})");
                return;
            }
            None => {}
        }
        match &self.located {
            Located::Found(path) => outln!("transcript: {}", path.display()),
            Located::Absent => outln!("transcript: (not found under the {home})"),
            Located::Ambiguous(paths) => {
                outln!("transcript: (ambiguous, {} matches)", paths.len());
                for path in paths {
                    outln!("  {}", path.display());
                }
            }
            Located::Incomplete { seen, failures } => {
                outln!("transcript: (unreadable: {})", failures.join("; "));
                if let Some(path) = seen {
                    outln!("  seen at {}", path.display());
                }
            }
            Located::UnknownHome => outln!("transcript: ({home} could not be resolved)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn combine(scans: impl IntoIterator<Item = Located>) -> Located {
        super::combine("claude config directory", scans)
    }

    fn shown(latest: &SessionRecord, rows: &[&SessionRecord]) -> SessionArtifacts {
        session_artifacts(latest, rows).expect("a served harness")
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(format!(
                "{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ))
    }

    #[test]
    fn saved_home_artifacts_use_current_turn_and_ignore_retired_harnesses() {
        let root = scratch("artifacts");
        let home = root.join("custom-codex");
        std::fs::create_dir_all(home.join("sessions")).expect("fixture home");
        let path = home.join("sessions/rollout-test-session.jsonl");
        let initial = format!(
            "{}\n{}\n{}\n{}\n",
            crate::codex_fixtures::metadata("session"),
            crate::codex_fixtures::event(None, "task_started"),
            crate::codex_fixtures::assistant_message("answer", "final_answer"),
            crate::codex_fixtures::event(None, "task_complete")
        );
        std::fs::write(&path, &initial).expect("rollout");
        let mut record: SessionRecord = serde_json::from_value(serde_json::json!({
            "timestamp":"2026-01-01T00:00:00Z","hostname":"old-host","audit_id":"old",
            "provider":"codex","archetype":"bare","session_id":"session",
            "project":root, "operator_prompt":"request", "assembled_prompt":"request",
            "hrafnar_version":"0.1.0", "codex_home":home,
        }))
        .expect("historical row with saved home");
        assert_eq!(shown(&record, &[&record]).final_answer(), Some("answer"));
        std::fs::write(
            &path,
            format!(
                "{initial}{}\n{}\n",
                r#"{"payload":{"type":"task_started"}}"#,
                r#"{"payload":{"type":"user_message","message":"next"}}"#
            ),
        )
        .expect("later real turn");
        assert!(shown(&record, &[&record]).final_answer().is_none());
        // A second rollout naming the session: neither is shown as its own.
        let copy = home.join("sessions/rollout-restored-session.jsonl");
        std::fs::write(&copy, &initial).expect("copy");
        let both = shown(&record, &[&record]);
        assert!(both.final_answer().is_none());
        assert_eq!(both.view().status, "ambiguous");
        assert_eq!(both.view().paths.len(), 2);
        std::fs::remove_file(&copy).expect("remove copy");
        // Historical names are still displayed even when their harness was
        // removed, with no transcript.
        record.harness = "removed-provider".into();
        assert!(session_artifacts(&record, &[&record]).is_none());
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn a_claude_transcript_is_found_under_any_saved_config_directory() {
        let root = scratch("claude-artifacts");
        let old = root.join("old-config");
        let new = root.join("new-config");
        let sid = "0b7a4c2e-1111-4222-8333-944455556666";
        let file = old
            .join("projects/-some-project")
            .join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(file.parent().expect("dir")).expect("fixture");
        std::fs::create_dir_all(new.join("projects")).expect("fixture");
        std::fs::write(&file, "{}\n").expect("transcript");
        let row = |dir: &std::path::Path| -> SessionRecord {
            serde_json::from_value(serde_json::json!({
                "timestamp":"t","hostname":"h","audit_id":"a","provider":"claude",
                "archetype":"bare","session_id":sid,"project":root,
                "operator_prompt":"p","assembled_prompt":"p","hrafnar_version":"0",
                "claude_config_dir":dir,
            }))
            .expect("row")
        };
        // The session was created under `old`; a later resume ran under `new`.
        let (first, second) = (row(&old), row(&new));
        let rows = [&first, &second];
        let view = shown(&second, &rows).view();
        assert_eq!(view.status, "found");
        assert_eq!(view.path.as_deref(), Some(file.to_string_lossy().as_ref()));
        // Two project directories holding the same session is reported.
        let twin = old.join("projects/-other").join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(twin.parent().expect("dir")).expect("fixture");
        std::fs::write(&twin, "{}\n").expect("twin");
        let view = shown(&first, &[&first]).view();
        assert_eq!(view.status, "ambiguous");
        assert_eq!(view.paths.len(), 2);
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn a_session_whose_main_transcript_is_gone_is_found_by_its_subagents() {
        use Located as T;
        let root = scratch("claude-streams");
        let config = root.join("config");
        let sid = "0b7a4c2e-1111-4222-8333-944455556677";
        let project = config.join("projects/-p");
        let main = project.join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(transcript::claude_subagents_dir(&main)).expect("subagents");
        let row: SessionRecord = serde_json::from_value(serde_json::json!({
            "timestamp":"t","hostname":"h","audit_id":"a","provider":"claude",
            "archetype":"bare","session_id":sid,"project":root,
            "operator_prompt":"p","assembled_prompt":"p","hrafnar_version":"0",
            "claude_config_dir":config,
        }))
        .expect("row");
        // The main stream alone is absent; the streams lookup finds the
        // session where its main transcript was.
        let only_main = shown(&row, &[&row]).view();
        assert_eq!(only_main.status, "absent");
        match claude_session_streams(&row, &[&row]) {
            T::Found(path) => assert_eq!(path, main),
            other => panic!("not found: {}", matches!(other, T::Absent)),
        }
        // A main path that cannot be read (a symlink loop) beside readable
        // subagents still places the session here.
        std::os::unix::fs::symlink(&main, &main).expect("loop");
        assert!(matches!(claude_session_streams(&row, &[&row]), T::Found(_)));
        std::fs::remove_file(&main).expect("unloop");
        // The main file back beside its subagents: one session, not two.
        std::fs::write(&main, "{}\n").expect("main");
        assert!(matches!(claude_session_streams(&row, &[&row]), T::Found(_)));
        // A main file in another project: which copy is not known.
        let other = config.join("projects/-q").join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(other.parent().expect("dir")).expect("q");
        std::fs::write(&other, "{}\n").expect("other");
        std::fs::remove_file(&main).expect("main gone again");
        assert!(matches!(
            claude_session_streams(&row, &[&row]),
            T::Ambiguous(paths) if paths.len() == 2
        ));
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn a_project_that_cannot_be_searched_neither_hides_nor_ends_the_scan() {
        use Located as T;
        let root = scratch("claude-scan");
        let config = root.join("config");
        let sid = "0b7a4c2e-1111-4222-8333-944455556688";
        let at = |project: &str| {
            config
                .join("projects")
                .join(project)
                .join(format!("{sid}.jsonl"))
        };
        for project in ["-a", "-b"] {
            std::fs::create_dir_all(at(project).parent().expect("dir")).expect("project");
        }
        std::fs::write(at("-a"), "{}\n").expect("a");
        // Project b's candidate is a symlink loop: undecidable.
        std::os::unix::fs::symlink(at("-b"), at("-b")).expect("loop");
        match transcript::find_claude_transcript(Some(&config), sid) {
            T::Incomplete {
                seen: Some(path),
                failures,
            } => {
                assert_eq!(path, at("-a"));
                assert_eq!(failures.len(), 1);
                assert!(failures[0].contains("-b"), "{failures:?}");
            }
            _ => panic!("one hit beside a failed probe must be incomplete"),
        }
        // A second copy past the failure is still seen.
        std::fs::create_dir_all(at("-c").parent().expect("dir")).expect("c");
        std::fs::write(at("-c"), "{}\n").expect("c");
        assert!(matches!(
            transcript::find_claude_transcript(Some(&config), sid),
            T::Ambiguous(paths) if paths.len() == 2
        ));
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn a_non_utf8_project_directory_is_found_byte_for_byte() {
        use std::os::unix::ffi::OsStrExt;
        let root = scratch("claude-bytes");
        let config = root.join("config");
        let sid = "0b7a4c2e-1111-4222-8333-9444555566aa";
        let project = config
            .join("projects")
            .join(std::ffi::OsStr::from_bytes(b"-p\xff"));
        std::fs::create_dir_all(&project).expect("project");
        let file = project.join(format!("{sid}.jsonl"));
        std::fs::write(&file, "{}\n").expect("transcript");
        let row: SessionRecord = serde_json::from_value(serde_json::json!({
            "timestamp":"t","hostname":"h","audit_id":"a","provider":"claude",
            "archetype":"bare","session_id":sid,"project":root,
            "operator_prompt":"p","assembled_prompt":"p","hrafnar_version":"0",
            "claude_config_dir":config,
        }))
        .expect("row");
        match locate_recorded(&row, &[&row]) {
            Some(Located::Found(path)) => assert_eq!(path, file),
            other => panic!("not found: {other:?}"),
        }
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn combine_does_not_call_one_hit_beside_a_failed_scan_unique() {
        use Located as T;
        let failed = || T::Incomplete {
            seen: None,
            failures: vec!["denied".into()],
        };
        assert!(matches!(
            combine([T::Found("/a/s.jsonl".into()), failed()]),
            T::Incomplete { seen: Some(_), .. }
        ));
        // Two locations are ambiguous whatever else failed.
        assert!(matches!(
            combine([
                T::Found("/a/s.jsonl".into()),
                failed(),
                T::Found("/b/s.jsonl".into())
            ]),
            T::Ambiguous(paths) if paths.len() == 2
        ));
        // The same location seen twice is one.
        assert!(matches!(
            combine([T::Found("/a/s.jsonl".into()), T::Found("/a/s.jsonl".into())]),
            T::Found(_)
        ));
        // An unresolved directory was not searched: not a clean miss, and
        // not a unique hit either.
        assert!(matches!(
            combine([T::Absent, T::UnknownHome]),
            T::Incomplete { seen: None, .. }
        ));
        assert!(matches!(
            combine([T::Found("/a/s.jsonl".into()), T::UnknownHome]),
            T::Incomplete { seen: Some(_), .. }
        ));
        assert!(matches!(combine([T::UnknownHome]), T::UnknownHome));
    }
}
