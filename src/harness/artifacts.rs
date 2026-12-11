//! Harness-owned discovery and presentation of session artifacts.
use super::Harness;
use crate::{sessions::SessionRecord, transcript};

pub(crate) enum SessionArtifacts {
    Codex(transcript::Lookup<transcript::TranscriptSummary>),
    Claude(transcript::ClaudeTranscript),
    /// A harness whose transcript hrafnar does not locate.
    None,
}

/// The transcript of the session `rows` belong to, `latest` last. Claude's
/// config directory can differ between a session's invocations (a resume
/// does not restore it), so each recorded directory is tried, newest first;
/// rows that recorded none use the reader's environment.
pub(crate) fn session_artifacts(
    latest: &SessionRecord,
    rows: &[&SessionRecord],
) -> SessionArtifacts {
    match latest.harness.parse::<Harness>() {
        Ok(Harness::Codex) => {
            let home = transcript::codex_home(
                latest.codex_home.as_deref(),
                None,
                std::path::Path::new(&latest.project),
            );
            SessionArtifacts::Codex(match home.as_deref() {
                Some(home) => transcript::summarize_session_in_home_lookup(
                    &latest.session_id,
                    home,
                    transcript::Scope::WholeFile,
                ),
                None => transcript::Lookup::UnknownHome,
            })
        }
        Ok(Harness::Claude) => SessionArtifacts::Claude(combine(
            claude_config_dirs(rows)
                .into_iter()
                .map(|dir| transcript::find_claude_transcript(dir.as_deref(), &latest.session_id)),
            false,
        )),
        // Historical names are still displayed even when their harness was removed.
        Ok(Harness::Grok | Harness::Maki) | Err(_) => SessionArtifacts::None,
    }
}

/// Every claude config directory a session's rows used, newest first; a row
/// that recorded none uses the reader's environment.
fn claude_config_dirs(rows: &[&SessionRecord]) -> Vec<Option<std::path::PathBuf>> {
    let mut dirs: Vec<Option<std::path::PathBuf>> = Vec::new();
    for row in rows.iter().rev() {
        let dir = match &row.claude_config_dir {
            Some(dir) => Some(std::path::PathBuf::from(dir)),
            None => transcript::claude_config_dir(None, std::path::Path::new(&row.project)),
        };
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Where a recorded claude session's streams are: its main transcript path,
/// found by the main file or, with that gone, by its surviving subagent
/// directory (`transcript::find_claude_session_streams`), across every
/// config directory its rows used. Strict: a scan that failed anywhere could
/// hide a second copy, so one hit beside a failure is not unique.
pub(crate) fn claude_session_streams(
    session_id: &str,
    rows: &[&SessionRecord],
) -> transcript::ClaudeTranscript {
    combine(
        claude_config_dirs(rows)
            .into_iter()
            .map(|dir| transcript::find_claude_session_streams(dir.as_deref(), session_id)),
        true,
    )
}

/// One answer from the scans of every directory a session used: all matches
/// together decide found or ambiguous; without a match, a failed scan means
/// absence was not established; only clean misses everywhere are absent.
/// `strict`: a failed scan, or a directory that could not be resolved, also
/// keeps a single match from counting as found and a miss from counting as
/// absent.
fn combine(
    scans: impl IntoIterator<Item = transcript::ClaudeTranscript>,
    strict: bool,
) -> transcript::ClaudeTranscript {
    use transcript::ClaudeTranscript as T;
    let mut found: Vec<std::path::PathBuf> = Vec::new();
    let mut failed = None;
    let mut resolved = false;
    for scan in scans {
        match scan {
            T::Found(path) => {
                resolved = true;
                found.push(path);
            }
            T::Ambiguous(paths) => {
                resolved = true;
                found.extend(paths);
            }
            T::Absent => resolved = true,
            T::Unreadable(e) => {
                resolved = true;
                failed.get_or_insert(e);
            }
            // Strict: a directory that could not even be resolved was not
            // searched, so it may hold a copy too.
            T::UnknownHome if strict => {
                resolved = true;
                failed.get_or_insert(std::io::Error::other(
                    "a claude config directory the session used could not be resolved",
                ));
            }
            T::UnknownHome => {}
        }
    }
    found.sort();
    found.dedup();
    match (found.len(), failed) {
        (1, Some(e)) if strict => T::Unreadable(e),
        (1, _) => T::Found(found.remove(0)),
        (n, _) if n > 1 => T::Ambiguous(found),
        (_, Some(e)) => T::Unreadable(e),
        _ if resolved => T::Absent,
        _ => T::UnknownHome,
    }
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

fn display(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

impl SessionArtifacts {
    pub fn final_answer(&self) -> Option<&str> {
        match self {
            Self::Codex(transcript::Lookup::Found(t)) => t.final_answer.as_deref(),
            _ => None,
        }
    }

    pub fn view(&self) -> Option<TranscriptView> {
        Some(match self {
            Self::Codex(transcript::Lookup::Found(t)) => TranscriptView {
                path: Some(display(&t.path)),
                ..TranscriptView::status("found")
            },
            Self::Claude(transcript::ClaudeTranscript::Found(path)) => TranscriptView {
                path: Some(display(path)),
                ..TranscriptView::status("found")
            },
            Self::Claude(transcript::ClaudeTranscript::Ambiguous(paths)) => TranscriptView {
                paths: paths.iter().map(|p| display(p)).collect(),
                ..TranscriptView::status("ambiguous")
            },
            Self::Codex(transcript::Lookup::Absent)
            | Self::Claude(transcript::ClaudeTranscript::Absent) => {
                TranscriptView::status("absent")
            }
            Self::Codex(transcript::Lookup::Unreadable(e))
            | Self::Claude(transcript::ClaudeTranscript::Unreadable(e)) => TranscriptView {
                error: Some(e.to_string()),
                ..TranscriptView::status("unreadable")
            },
            Self::Codex(transcript::Lookup::UnknownHome)
            | Self::Claude(transcript::ClaudeTranscript::UnknownHome) => {
                TranscriptView::status("unknown_home")
            }
            Self::None => return None,
        })
    }

    pub fn print(&self) {
        match self {
            Self::Codex(transcript::Lookup::Found(t)) => {
                super::codex::forensics::print_transcript(t);
                if t.task_complete && t.final_answer.is_none() {
                    outln!("note: rollout has no final answer; the turn produced no conclusion");
                }
            }
            Self::Codex(transcript::Lookup::Absent) => {
                outln!("transcript: (not found under the resolved CODEX_HOME)");
            }
            Self::Codex(transcript::Lookup::Unreadable(error)) => {
                outln!("transcript: (unreadable: {error})");
            }
            Self::Codex(transcript::Lookup::UnknownHome) => {
                outln!("transcript: (Codex home could not be resolved)");
            }
            Self::Claude(transcript::ClaudeTranscript::Found(path)) => {
                outln!("transcript: {}", path.display());
            }
            Self::Claude(transcript::ClaudeTranscript::Absent) => {
                outln!("transcript: (not found under the claude config directory)");
            }
            Self::Claude(transcript::ClaudeTranscript::Ambiguous(paths)) => {
                outln!("transcript: (ambiguous, {} matches)", paths.len());
                for path in paths {
                    outln!("  {}", path.display());
                }
            }
            Self::Claude(transcript::ClaudeTranscript::Unreadable(error)) => {
                outln!("transcript: (unreadable: {error})");
            }
            Self::Claude(transcript::ClaudeTranscript::UnknownHome) => {
                outln!("transcript: (claude config directory could not be resolved)");
            }
            Self::None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            crate::codex_fixtures::legacy_message("answer", "final_answer"),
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
        assert_eq!(
            session_artifacts(&record, &[&record]).final_answer(),
            Some("answer")
        );
        std::fs::write(
            &path,
            format!(
                "{initial}{}\n{}\n",
                r#"{"payload":{"type":"task_started"}}"#,
                r#"{"payload":{"type":"user_message","message":"next"}}"#
            ),
        )
        .expect("later real turn");
        assert!(
            session_artifacts(&record, &[&record])
                .final_answer()
                .is_none()
        );
        record.harness = "removed-provider".into();
        assert!(matches!(
            session_artifacts(&record, &[&record]),
            SessionArtifacts::None
        ));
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
        let view = session_artifacts(&second, &rows)
            .view()
            .expect("claude view");
        assert_eq!(view.status, "found");
        assert_eq!(view.path.as_deref(), Some(file.to_string_lossy().as_ref()));
        // Two project directories holding the same session is reported.
        let twin = old.join("projects/-other").join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(twin.parent().expect("dir")).expect("fixture");
        std::fs::write(&twin, "{}\n").expect("twin");
        let view = session_artifacts(&first, &[&first]).view().expect("view");
        assert_eq!(view.status, "ambiguous");
        assert_eq!(view.paths.len(), 2);
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn a_session_whose_main_transcript_is_gone_is_found_by_its_subagents() {
        use transcript::ClaudeTranscript as T;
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
        let only_main = session_artifacts(&row, &[&row]).view().expect("view");
        assert_eq!(only_main.status, "absent");
        match claude_session_streams(sid, &[&row]) {
            T::Found(path) => assert_eq!(path, main),
            other => panic!("not found: {}", matches!(other, T::Absent)),
        }
        // A main path that cannot be read (a symlink loop) beside readable
        // subagents still places the session here.
        std::os::unix::fs::symlink(&main, &main).expect("loop");
        assert!(matches!(claude_session_streams(sid, &[&row]), T::Found(_)));
        std::fs::remove_file(&main).expect("unloop");
        // The main file back beside its subagents: one session, not two.
        std::fs::write(&main, "{}\n").expect("main");
        assert!(matches!(claude_session_streams(sid, &[&row]), T::Found(_)));
        // A main file in another project: which copy is not known.
        let other = config.join("projects/-q").join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(other.parent().expect("dir")).expect("q");
        std::fs::write(&other, "{}\n").expect("other");
        std::fs::remove_file(&main).expect("main gone again");
        assert!(matches!(
            claude_session_streams(sid, &[&row]),
            T::Ambiguous(paths) if paths.len() == 2
        ));
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn a_strict_combine_does_not_call_one_hit_beside_a_failed_scan_unique() {
        use transcript::ClaudeTranscript as T;
        let scans = || {
            [
                T::Found("/a/s.jsonl".into()),
                T::Unreadable(std::io::Error::other("denied")),
            ]
        };
        assert!(matches!(combine(scans(), false), T::Found(_)));
        assert!(matches!(combine(scans(), true), T::Unreadable(_)));
        // An unresolved directory was not searched: not a clean miss.
        let unresolved = || [T::Absent, T::UnknownHome];
        assert!(matches!(combine(unresolved(), false), T::Absent));
        assert!(matches!(combine(unresolved(), true), T::Unreadable(_)));
    }
}
