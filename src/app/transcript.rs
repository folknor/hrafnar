//! `hrafnar transcript ID`: a session transcript as decoded entries
//! (`crate::entries`), each attributed to the invocation that appended it.
//!
//! hrafnar is the transcript's reader, never its keeper: the file is the
//! harness's own storage, read as it is now. Attribution comes only from the
//! spans the harness adapters sealed (`harness::span`), and only from a span
//! whose bytes still verify, so a rewritten file reads as unattributed rather
//! than misattributed.
//!
//! Paging is stateless. A read covers the file up to a byte boundary, the
//! end of its last complete record, and each page prints that boundary with a
//! digest of everything before it. `--expect` holds the next read to the same
//! boundary and refuses it when those bytes changed, so the numbering and the
//! classification of every entry (which can look ahead in the file, see
//! `entries`) are the ones the earlier page saw.

use anyhow::{Result, bail};

use crate::{entries, harness, sessions};

/// `BYTES:SHA256` of the prefix a page was read from.
struct Continuation {
    bytes: usize,
    sha256: String,
}

impl Continuation {
    fn parse(text: &str) -> Result<Self> {
        let Some((bytes, sha256)) = text.split_once(':') else {
            bail!("--expect {text}: give the continuation a page printed, BYTES:SHA256");
        };
        Ok(Self {
            bytes: bytes
                .parse()
                .map_err(|_| anyhow::anyhow!("--expect {text}: BYTES is not a number"))?,
            sha256: sha256.to_owned(),
        })
    }

    fn token(&self) -> String {
        format!("{}:{}", self.bytes, self.sha256)
    }
}

/// Where the transcript is and how to decode it.
struct Source {
    path: std::path::PathBuf,
    harness: harness::Harness,
    format: entries::Format,
    /// The spans recorded for the session's invocations, with their run ids.
    spans: Vec<(String, harness::TranscriptSpan)>,
}

fn locate(id: &str, selector: Option<&str>) -> Result<Source> {
    let snapshot = sessions::query::Snapshot::read();
    let Some(session) = snapshot.find(id) else {
        // Not one hrafnar recorded: a claude session started elsewhere, found
        // under this environment's claude config directory.
        if selector.is_some() {
            bail!("no recorded session {id}; -C applies only to a session hrafnar recorded");
        }
        let cwd = std::env::current_dir()?;
        let config = crate::transcript::claude_config_dir(None, &cwd);
        return match crate::transcript::find_claude_transcript(config.as_deref(), id) {
            crate::transcript::ClaudeTranscript::Found(path) => Ok(Source {
                path,
                harness: harness::Harness::Claude,
                format: entries::Format::Claude,
                spans: Vec::new(),
            }),
            crate::transcript::ClaudeTranscript::Ambiguous(paths) => bail!(
                "claude session {id} has more than one transcript: {}",
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            crate::transcript::ClaudeTranscript::Unreadable(e) => {
                bail!("the claude config directory could not be searched: {e}")
            }
            crate::transcript::ClaudeTranscript::Absent
            | crate::transcript::ClaudeTranscript::UnknownHome => {
                Err(sessions::query::not_found(id))
            }
        };
    };
    let latest = session.latest();
    if let Some(sel) = selector {
        let selected = super::selected_root(sel)?;
        sessions::query::assert_project(id, &latest.project, selected.as_path(), sel)?;
    }
    let harness: harness::Harness = latest.harness.parse()?;
    let format = match harness {
        harness::Harness::Claude => entries::Format::Claude,
        harness::Harness::Codex => entries::Format::Codex,
        harness::Harness::Grok | harness::Harness::Maki => {
            bail!("hrafnar does not read {harness} transcripts: only claude and codex are served")
        }
    };
    let view = harness::session_artifacts(latest, &session.rows).view();
    let path = match view {
        Some(view) if view.status == "found" => view.path,
        Some(view) if view.status == "ambiguous" => bail!(
            "session {id} has more than one transcript: {}",
            view.paths.join(", ")
        ),
        Some(view) => bail!(
            "the transcript of session {id} is {}{}",
            view.status.replace('_', " "),
            view.error.map(|e| format!(": {e}")).unwrap_or_default()
        ),
        None => None,
    };
    let Some(path) = path else {
        bail!("the transcript of session {id} could not be located");
    };
    let spans = session
        .rows
        .iter()
        .filter_map(|row| Some((row.run_id.clone()?, row.transcript_span.clone()?)))
        .collect();
    Ok(Source {
        path: path.into(),
        harness,
        format,
        spans,
    })
}

#[derive(serde::Serialize)]
struct SpanView<'a> {
    run_id: &'a str,
    start: u64,
    end: u64,
    /// False when the span's bytes no longer match what was sealed, or it
    /// was sealed against another file: its entries are then unattributed.
    verified: bool,
}

#[derive(serde::Serialize)]
struct EntryView<'a> {
    #[serde(flatten)]
    entry: &'a entries::Entry,
    /// The invocation that appended the entry, when a verified span holds it.
    run_id: Option<&'a str>,
}

#[derive(serde::Serialize)]
struct Coverage<'a> {
    /// Record shapes the decoder does not recognise, with counts: entries
    /// they may hold are missing from this view.
    skipped: &'a std::collections::BTreeMap<String, u64>,
    /// Lines that are not JSON.
    malformed: u64,
    /// Recorded invocation spans and whether each still verifies.
    spans: Vec<SpanView<'a>>,
    /// Entries no verified span holds: written outside hrafnar, by
    /// invocations recorded before spans were, or in a span that failed.
    unattributed: usize,
}

#[derive(serde::Serialize)]
struct Page<'a> {
    session: &'a str,
    harness: harness::Harness,
    path: String,
    /// Bytes of the file this read covers.
    bytes: usize,
    /// Pass to `--expect` to read the next page from the same bytes.
    continuation: String,
    /// Entries in the whole view, of which this page holds `from` onwards.
    total: usize,
    from: usize,
    entries: Vec<EntryView<'a>>,
    coverage: Coverage<'a>,
}

pub(super) fn run(
    id: &str,
    json: bool,
    from: usize,
    limit: Option<usize>,
    expect: Option<&str>,
    selector: Option<&str>,
) -> Result<()> {
    let source = locate(id, selector)?;
    let bytes = std::fs::read(&source.path)
        .map_err(|e| anyhow::anyhow!("{} could not be read: {e}", source.path.display()))?;
    let boundary = match expect.map(Continuation::parse).transpose()? {
        Some(expected) => {
            let held = bytes
                .get(..expected.bytes)
                .is_some_and(|prefix| harness::span::sha256(prefix) == expected.sha256);
            if !held {
                bail!(
                    "the transcript changed under the earlier pages: --expect {} no longer \
                     matches; read again from --from 0 without --expect",
                    expected.token()
                );
            }
            expected.bytes
        }
        // The end of the last complete record: a line still being written
        // is left to a later read.
        None => bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1),
    };
    let view = &bytes[..boundary];
    let continuation = Continuation {
        bytes: boundary,
        sha256: harness::span::sha256(view),
    };
    let decoded = entries::decode(source.format, view);

    let path_text = source.path.to_string_lossy().into_owned();
    let spans: Vec<SpanView> = source
        .spans
        .iter()
        .map(|(run_id, span)| SpanView {
            run_id,
            start: span.start,
            end: span.end,
            verified: span.path == path_text && span.verifies(&bytes),
        })
        .collect();
    // Exactly one verified span must hold the entry: a file rewritten back
    // to an earlier prefix can leave two runs' spans over the same bytes,
    // and choosing either would be a guess.
    let owner = |entry: &entries::Entry| {
        let mut holders = spans
            .iter()
            .filter(|s| s.verified && s.start <= entry.offset && entry.end <= s.end);
        match (holders.next(), holders.next()) {
            (Some(only), None) => Some(only.run_id),
            _ => None,
        }
    };
    let unattributed = decoded
        .entries
        .iter()
        .filter(|e| owner(e).is_none())
        .count();
    let total = decoded.entries.len();
    let page: Vec<EntryView> = decoded
        .entries
        .iter()
        .skip(from)
        .take(limit.unwrap_or(usize::MAX))
        .map(|entry| EntryView {
            entry,
            run_id: owner(entry),
        })
        .collect();

    let out = Page {
        session: id,
        harness: source.harness,
        path: path_text,
        bytes: boundary,
        continuation: continuation.token(),
        total,
        from,
        entries: page,
        coverage: Coverage {
            skipped: &decoded.skipped,
            malformed: decoded.malformed,
            spans,
            unattributed,
        },
    };
    if json {
        outln!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    print_text(&out);
    Ok(())
}

fn print_text(page: &Page) {
    outln!("transcript: {}", page.path);
    outln!(
        "{} entries; showing {} from #{}",
        page.total,
        page.entries.len(),
        page.from
    );
    for entry in &page.entries {
        outln!("{}", entry_line(entry));
    }
    let c = &page.coverage;
    if !c.skipped.is_empty() {
        let shapes: Vec<String> = c.skipped.iter().map(|(k, n)| format!("{k} x{n}")).collect();
        outln!("not decoded: {}", shapes.join(", "));
    }
    if c.malformed > 0 {
        outln!("malformed lines: {}", c.malformed);
    }
    for span in c.spans.iter().filter(|s| !s.verified) {
        outln!(
            "run {}: its part of the file no longer verifies; its entries are unattributed",
            span.run_id
        );
    }
    outln!("continuation: {}", page.continuation);
}

/// One entry on one line, long text cut.
fn entry_line(view: &EntryView) -> String {
    let e = view.entry;
    let kind = serde_json::to_value(e.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let run = view
        .run_id
        .map(|r| format!(" run {}", &r[..r.len().min(8)]))
        .unwrap_or_default();
    let side = if e.sidechain { " sidechain" } else { "" };
    let body = match (&e.name, &e.arguments, &e.content, &e.text) {
        (Some(name), args, _, _) => format!(
            "{name} {}",
            args.as_ref().map(ToString::to_string).unwrap_or_default()
        ),
        (None, _, Some(content), _) => content
            .as_str()
            .map_or_else(|| content.to_string(), str::to_owned),
        (None, _, None, Some(text)) => text.clone(),
        (None, _, None, None) => String::new(),
    };
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    format!(
        "#{} {kind}{side}{run}: {}",
        e.n,
        harness_truncate(&flat, 200)
    )
}

fn harness_truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_continuation_round_trips_and_rejects_garbage() {
        let c = Continuation::parse("12:abc").expect("parses");
        assert_eq!((c.bytes, c.sha256.as_str()), (12, "abc"));
        assert_eq!(c.token(), "12:abc");
        assert!(Continuation::parse("12").is_err());
        assert!(Continuation::parse("x:abc").is_err());
    }
}
