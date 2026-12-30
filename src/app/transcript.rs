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
//!
//! A claude session is several streams: the main file, and one file per
//! subagent (`crate::transcript::claude_subagents_dir`). A page reads exactly
//! one stream, and its digest covers which stream that is (the main
//! transcript's `identity` and a typed stream key) before the prefix, so a continuation
//! from another session or stream never matches, even over an identical or
//! empty prefix. `--agents` is a separate, live inventory: it is not pinned by
//! any continuation, because it spans files a page does not hold.
//!
//! `--watch` prints a page per change, each holding only the entries that
//! differ from what the reader has. The difference is taken over the whole
//! decoded view, never over the bytes appended, because a later record can
//! reclassify an earlier entry and a file can be rewritten. A continuation
//! names what a reader has as exactly as it names a page, so `--expect`
//! resumes a watch with no state kept here: the prefix is decoded again.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::transcript::Located;
use crate::{entries, harness, sessions};

/// Which stream of a session a read covers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stream {
    Main,
    Agent(String),
}

/// The bytes that bind a digest to one stream of one resolved session:
/// the main transcript's identity, NUL, stream key, NUL. A stream key is `main`, or `agent`, NUL
/// and the agent id; the NULs keep any two keys from running together.
fn source_key(format: entries::Format, main: &Path, stream: &Stream) -> Vec<u8> {
    let mut key = crate::transcript::identity(format, main);
    key.push(0);
    match stream {
        Stream::Main => key.extend_from_slice(b"main"),
        Stream::Agent(id) => {
            key.extend_from_slice(b"agent\0");
            key.extend_from_slice(id.as_bytes());
        }
    }
    key.push(0);
    key
}

fn digest(key: &[u8], prefix: &[u8]) -> String {
    harness::span::sha256_parts(&[key, prefix])
}

/// `BYTES:SHA256` of the stream and prefix a page was read from.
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

/// A run in flight whose harness has not written its transcript yet: the one
/// miss a watch waits out.
#[derive(Debug)]
struct NotWritten(String);

impl std::fmt::Display for NotWritten {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotWritten {}

/// Where the main transcript is and how to decode it.
#[derive(PartialEq)]
struct Source {
    path: PathBuf,
    harness: harness::Harness,
    format: entries::Format,
    /// The spans recorded for the session's invocations, with their run ids.
    spans: Vec<(String, harness::TranscriptSpan)>,
    /// What of the session log could not be read that may be about the
    /// session: its spans, or a home it used, are then missing above.
    unreadable: Vec<String>,
}

/// `Source::unreadable` for session `id`.
fn unread_rows<T>(snapshot: &sessions::query::Snapshot<T>, id: &str) -> Vec<String> {
    let hiding = snapshot.unread.hiding(id);
    hiding.iter().map(ToString::to_string).collect()
}

/// Where session `id`'s transcript is. `streams` is a read of its subagent
/// streams (`--agent`, `--agents`): the session is then found by its main
/// transcript or, with that gone, by its surviving subagent directory, and
/// the path is where the main transcript is or was, from which the subagent
/// directory and every continuation key derive. `quiet` leaves what of the
/// session log could not be read to `Source::unreadable`, for a caller that
/// asks again and again.
fn locate(id: &str, selector: Option<&str>, streams: bool, quiet: bool) -> Result<Source> {
    let read = || {
        if quiet {
            sessions::query::Snapshot::read_elided_quiet_in(crate::data::DataDir::process())
        } else {
            sessions::query::Snapshot::read_elided()
        }
    };
    let snapshot = read();
    if snapshot.find(id).is_some() {
        return locate_in(&snapshot, id, selector, streams);
    }
    // A first turn in flight has no row yet; its marker says where the
    // transcript is. Observed the way `hrafnar sessions` observes it, so the
    // two markers of a run and its auto-resume resolve to the one in flight.
    // A reader: the observation removes nothing, stale markers included.
    let observation = sessions::query::Observation::observe(None);
    // A turn of a recorded session is in flight like a first one when none
    // of the session's rows could be read.
    let in_flight = |marker: &crate::inflight::Marker, state: &str| -> Result<Source> {
        let mut source = in_flight(marker, state, id, selector, streams)?;
        source.unreadable = unread_rows(&snapshot, id);
        Ok(source)
    };
    match observation.state(id) {
        sessions::query::State::InFlight(m) => {
            return in_flight(m, "turn in flight");
        }
        sessions::query::State::HandoffPending(m) => {
            return in_flight(m, "turn that returned and is being recorded");
        }
        sessions::query::State::CleanupPending(m) => {
            return in_flight(
                m,
                "run whose hrafnar is gone while its processes are torn down",
            );
        }
        sessions::query::State::Ambiguous if observation.unreadable_for(id).next().is_some() => {
            bail!(
                "session {id} has no readable record yet: {}",
                observation.ambiguous_reason(id)
            )
        }
        sessions::query::State::Ambiguous => bail!(
            "session {id} has no readable record yet, and its in-flight markers on this host do not \
             single out one run (a scan can catch one mid-change); try again shortly"
        ),
        _ => {}
    }
    // No marker. The run may have recorded and ended since the rows were read:
    // read them again before deciding the session is not hrafnar's.
    locate_in(&read(), id, selector, streams)
}

/// The format of a harness's transcript, or the refusal naming what is served.
fn served_format(harness: harness::Harness) -> Result<entries::Format> {
    match harness::transcript_format(harness) {
        Some(format) => Ok(format),
        None => {
            let (served, _) = harness::transcript_served_names();
            bail!("hrafnar does not read {harness} transcripts: only {served} are served")
        }
    }
}

/// What a search looked for: a streams search (`--agent`, `--agents`) is also
/// satisfied by a claude session's subagent directory.
fn sought(streams: bool) -> &'static str {
    if streams {
        "transcript or subagent directory"
    } else {
        "transcript"
    }
}

/// The path a search settled on, or the refusal saying why it settled on
/// none. The path is taken as found, never through a display view: a
/// non-UTF-8 component must reach the read and the continuation key intact.
/// `what` names the session, `under` where the search looked.
fn settled(
    located: Located,
    harness: harness::Harness,
    what: &str,
    sought: &str,
    under: &str,
) -> Result<PathBuf> {
    match located {
        Located::Found(path) => Ok(path),
        Located::Ambiguous(paths) => bail!(
            "{what}: it has more than one {sought}: {}",
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        // Even with one seen: another may be where the search failed.
        Located::Incomplete { seen, failures } => bail!(
            "{what}: the search for its {sought} could not finish, so none is taken as \
             the session's{}: {}",
            seen.map(|p| format!(" (seen at {})", p.display()))
                .unwrap_or_default(),
            failures.join("; ")
        ),
        Located::Absent => bail!("{what}: no {sought} for it was found under {under}"),
        Located::UnknownHome => bail!(
            "{what}: its {} could not be resolved",
            harness::transcript_home_name(harness)
        ),
    }
}

/// Where the transcript of a session with no row yet is, from its in-flight
/// marker: the harness home the run resolved, searched as a row's would be.
/// Nothing is attributed: spans are sealed only when an attempt returns.
fn in_flight(
    marker: &crate::inflight::Marker,
    state: &str,
    id: &str,
    selector: Option<&str>,
    streams: bool,
) -> Result<Source> {
    if let Some(sel) = selector {
        let selected = super::selected_root(sel)?;
        sessions::query::assert_project(id, &marker.project, selected.as_path(), sel)?;
    }
    let harness: harness::Harness = marker.harness.parse()?;
    let what = format!("session {id} has a {harness} {state} and no readable record yet");
    let format = served_format(harness)?;
    if streams && harness != harness::Harness::Claude {
        bail!("--agent and --agents apply to a claude session; this is a {harness} session");
    }
    let Some(home) = marker.home.as_deref() else {
        bail!("{what}, and the hrafnar running it did not record where its transcript is");
    };
    let located = if streams {
        crate::transcript::find_claude_session_streams(Some(home), id)
    } else {
        harness::locate_in_home(harness, Some(home), id).unwrap_or(Located::UnknownHome)
    };
    let under = home.display().to_string();
    let unwritten = matches!(located, Located::Absent);
    let path = settled(located, harness, &what, sought(streams), &under).map_err(|e| {
        if unwritten {
            anyhow::Error::new(NotWritten(e.to_string()))
        } else {
            e
        }
    })?;
    Ok(Source {
        path,
        harness,
        format,
        spans: Vec::new(),
        unreadable: Vec::new(),
    })
}

fn locate_in<T>(
    snapshot: &sessions::query::Snapshot<T>,
    id: &str,
    selector: Option<&str>,
    streams: bool,
) -> Result<Source> {
    let Some(session) = snapshot.find(id) else {
        // Recorded, but not readably: a file found under this environment's
        // claude config directory could be another copy, or not claude's.
        if let Some(refusal) = snapshot.hidden(id) {
            return Err(refusal);
        }
        // Not one hrafnar recorded: a claude session started elsewhere, found
        // under this environment's claude config directory.
        if selector.is_some() {
            bail!("no recorded session {id}; -C applies only to a session hrafnar recorded");
        }
        // Not a session id at all: nothing was searched, so no miss to name.
        if harness::SessionId::parse(id).is_err() {
            return Err(sessions::query::not_found(id));
        }
        let cwd = std::env::current_dir()?;
        let Some(config) = crate::transcript::claude_config_dir(&cwd) else {
            return Err(sessions::query::not_found(id));
        };
        let located = if streams {
            crate::transcript::find_claude_session_streams(Some(&config), id)
        } else {
            crate::transcript::find_claude_transcript(Some(&config), id)
        };
        // Says where it looked, not only that hrafnar has no record.
        if matches!(located, Located::Absent) {
            bail!(
                "no recorded session {id}, and no claude {} for it under {}",
                sought(streams),
                config.display()
            );
        }
        let harness = harness::Harness::Claude;
        let what = format!("claude session {id}");
        let under = config.display().to_string();
        return Ok(Source {
            path: settled(located, harness, &what, sought(streams), &under)?,
            harness,
            format: entries::Format::Claude,
            spans: Vec::new(),
            unreadable: Vec::new(),
        });
    };
    let latest = session.latest();
    if let Some(sel) = selector {
        let selected = super::selected_root(sel)?;
        sessions::query::assert_project(id, &latest.project, selected.as_path(), sel)?;
    }
    let harness: harness::Harness = latest.harness.parse()?;
    let format = served_format(harness)?;
    if streams && harness != harness::Harness::Claude {
        bail!("--agent and --agents apply to a claude session; this is a {harness} session");
    }
    let located = if streams {
        harness::claude_session_streams(latest, &session.rows)
    } else {
        harness::locate_recorded(latest, &session.rows).unwrap_or(Located::UnknownHome)
    };
    let what = format!("session {id}");
    let under = format!("the {} it used", harness::transcript_home_name(harness));
    Ok(Source {
        path: settled(located, harness, &what, sought(streams), &under)?,
        harness,
        format,
        spans: spans_of(&session.rows),
        unreadable: unread_rows(snapshot, id),
    })
}

/// Whether `span` attributes bytes of the file at `path`, read as `bytes`:
/// sealed against this very transcript, compared natively, since distinct
/// files whose names decode alike lossily must not lend each other their
/// spans, and still holding the sealed bytes. A codex rollout stays the same
/// one when codex archives or compresses it (`transcript::identity`).
fn span_holds(
    format: entries::Format,
    span: &harness::TranscriptSpan,
    path: &Path,
    bytes: &[u8],
) -> bool {
    let identity = |path| crate::transcript::identity(format, path);
    identity(span.path.as_path()) == identity(path) && span.verifies(bytes)
}

/// The spans recorded for a session's invocations, with their run ids.
fn spans_of<T>(rows: &[&sessions::SessionRow<T>]) -> Vec<(String, harness::TranscriptSpan)> {
    rows.iter()
        .filter_map(|row| Some((row.run_id.clone()?, row.transcript_span.clone()?)))
        .collect()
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
    /// invocations recorded before spans were, in a span that failed, or by
    /// one whose row could not be read.
    unattributed: usize,
    /// `Source::unreadable`.
    unreadable: &'a [String],
}

/// A subagent's sidecar, as far as it could be read.
#[derive(serde::Serialize, Default)]
struct AgentMeta {
    /// `ok`, `missing`, `unreadable` or `malformed`; the fields below are
    /// null unless `ok`.
    meta: &'static str,
    description: Option<String>,
    agent_type: Option<String>,
    /// The tool call that started the subagent, as the sidecar reports it.
    spawn_call_id: Option<String>,
    /// The model the subagent ran on, as the sidecar reports it.
    model: Option<String>,
    /// Whether the sidecar says the subagent finished; null when it does
    /// not say, which is not the same as false.
    finished: Option<bool>,
}

/// `description`, `agentType` and `toolUseId` may be absent; present, each
/// must be a non-empty string, or the sidecar is malformed: an unusable value
/// must not read as an absent one. `model` and `finished` are descriptive and
/// read as null when absent or unusable. Other keys are not looked at.
fn read_meta(path: &Path) -> AgentMeta {
    let bytes = match crate::transcript::read_regular(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return AgentMeta {
                meta: "missing",
                ..AgentMeta::default()
            };
        }
        Err(_) => {
            return AgentMeta {
                meta: "unreadable",
                ..AgentMeta::default()
            };
        }
    };
    let Ok(value @ serde_json::Value::Object(_)) = serde_json::from_slice(&bytes) else {
        return AgentMeta {
            meta: "malformed",
            ..AgentMeta::default()
        };
    };
    let field = |k: &str| match value.get(k) {
        None => Ok(None),
        Some(serde_json::Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(()),
    };
    // Descriptive only, so an unusable value is unknown (null) and never
    // costs the fields above, the call id among them, which places the
    // subagent's parent. Only an explicit boolean establishes `finished`.
    let model = field("model").ok().flatten();
    let finished = value.get("finished").and_then(serde_json::Value::as_bool);
    match (field("description"), field("agentType"), field("toolUseId")) {
        (Ok(description), Ok(agent_type), Ok(spawn_call_id)) => AgentMeta {
            meta: "ok",
            description,
            agent_type,
            spawn_call_id,
            model,
            finished,
        },
        _ => AgentMeta {
            meta: "malformed",
            ..AgentMeta::default()
        },
    }
}

/// The subagent stream a page reads, when it is not the main one.
#[derive(serde::Serialize)]
struct AgentHead {
    agent_id: String,
    #[serde(flatten)]
    meta: AgentMeta,
}

#[derive(serde::Serialize)]
struct Page<'a> {
    session: &'a str,
    harness: harness::Harness,
    /// Null for the main stream.
    agent: Option<AgentHead>,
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

/// What `hrafnar transcript` was asked for.
pub(super) struct Request<'a> {
    pub id: &'a str,
    pub json: bool,
    pub from: usize,
    pub limit: Option<usize>,
    pub expect: Option<&'a str>,
    pub selector: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub agents: bool,
}

/// The end of the last complete record: a line still being written is left
/// to a later read.
fn complete_prefix(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1)]
}

fn subagents_of(source: &Source, flag: &str) -> Result<PathBuf> {
    if source.harness != harness::Harness::Claude {
        bail!(
            "{flag} applies to a claude session; this is a {} session",
            source.harness
        );
    }
    Ok(crate::transcript::claude_subagents_dir(&source.path))
}

/// The one stream of a session a request reads.
struct Target<'a> {
    stream: Stream,
    path: PathBuf,
    /// The spans that can attribute its entries.
    recorded: &'a [(String, harness::TranscriptSpan)],
    agent: Option<AgentHead>,
}

impl<'a> Target<'a> {
    fn of(req: &Request, source: &'a Source) -> Result<Self> {
        let Some(agent) = req.agent else {
            return Ok(Self {
                stream: Stream::Main,
                path: source.path.clone(),
                recorded: &source.spans,
                agent: None,
            });
        };
        if !crate::transcript::is_agent_id(agent) {
            bail!("--agent {agent}: an agent id is letters, digits, `_` and `-`");
        }
        let dir = subagents_of(source, "--agent")?;
        Ok(Self {
            stream: Stream::Agent(agent.to_owned()),
            path: crate::transcript::claude_subagent_file(&dir, agent),
            // Spans are sealed over the main file only.
            recorded: &[],
            agent: Some(AgentHead {
                agent_id: agent.to_owned(),
                meta: read_meta(&crate::transcript::claude_subagent_meta(&dir, agent)),
            }),
        })
    }

    fn read(&self, id: &str, format: entries::Format) -> Result<Vec<u8>> {
        let path = &self.path;
        // Only codex keeps a transcript in another form than it wrote.
        let read = match format {
            entries::Format::Codex => crate::transcript::read_transcript(path),
            entries::Format::Claude | entries::Format::Agy => crate::transcript::read_regular(path),
        };
        match read {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.agent.is_some() => bail!(
                "session {id} has no subagent file for {}: {} (`--agents` lists them)",
                stream_name(&self.stream),
                path.display()
            ),
            Err(e) => bail!("{} could not be read: {e}", path.display()),
        }
    }
}

/// The prefix of `bytes` the continuation `token` names, or the refusal when
/// the stream `key` binds no longer starts with it.
fn held<'a>(token: &str, key: &[u8], bytes: &'a [u8]) -> Result<&'a [u8]> {
    let expected = Continuation::parse(token)?;
    let held = bytes
        .get(..expected.bytes)
        .filter(|prefix| digest(key, prefix) == expected.sha256);
    let Some(view) = held else {
        bail!(
            "--expect {} does not match this stream as it is now: it changed under \
             the earlier pages, or the token is from another session or stream; read \
             again from --from 0 without --expect",
            expected.token()
        );
    };
    Ok(view)
}

pub(super) fn run(req: &Request) -> Result<()> {
    let streams = req.agents || req.agent.is_some();
    let source = locate(req.id, req.selector, streams, false)?;
    if req.agents {
        return inventory(req, &source);
    }
    let target = Target::of(req, &source)?;
    let bytes = target.read(req.id, source.format)?;
    let view = match req.expect {
        Some(token) => {
            let key = source_key(source.format, &source.path, &target.stream);
            held(token, &key, &bytes)?
        }
        None => complete_prefix(&bytes),
    };
    let decoded = entries::decode(source.format, view);
    let limit = req.limit.unwrap_or(usize::MAX);
    let mut out = page(req.id, &source, target, &bytes, view, &decoded, |entry| {
        entry.n >= req.from && entry.n - req.from < limit
    });
    out.from = req.from;
    if req.json {
        outln!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    print_text(&out);
    Ok(())
}

/// What `watch` has read and printed so far.
struct Watch<'a> {
    req: &'a Request<'a>,
    /// None until located, and again after a failure, to be located afresh.
    source: Option<Source>,
    located: std::time::Instant,
    /// What the last read was of. While it stands there is nothing to read.
    stamp: Option<Stamp>,
    /// The entries the reader has. None until the first line is printed.
    entries: Option<Vec<entries::Entry>>,
    /// The rest of the last line, less what moves with every record.
    frame: String,
}

/// Which file was read and its state just before, with the subagent's
/// sidecar, which can change when the stream does not.
#[derive(PartialEq)]
struct Stamp {
    path: PathBuf,
    file: Option<(u64, u64, Option<std::time::SystemTime>)>,
    agent: String,
}

impl Stamp {
    fn of(target: &Target) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            path: target.path.clone(),
            file: std::fs::metadata(&target.path)
                .ok()
                .map(|meta| (meta.ino(), meta.len(), meta.modified().ok())),
            agent: serde_json::to_string(&target.agent)?,
        })
    }
}

impl<'a> Watch<'a> {
    fn new(req: &'a Request<'a>) -> Self {
        Self {
            req,
            source: None,
            located: std::time::Instant::now(),
            stamp: None,
            entries: None,
            frame: String::new(),
        }
    }

    /// Look once: the line to print, if anything changed.
    fn look(&mut self, quiet: bool) -> Result<Option<String>> {
        let req = self.req;
        if self.source.is_none() || self.located.elapsed() >= crate::timings::WATCH_RELOCATE {
            let found = locate(req.id, req.selector, req.agent.is_some(), quiet)?;
            self.located = std::time::Instant::now();
            if self.source.as_ref() != Some(&found) {
                self.source = Some(found);
                self.stamp = None;
            }
        }
        match &self.source {
            Some(source) => {
                let line = Self::changes(
                    req,
                    source,
                    &mut self.stamp,
                    &mut self.entries,
                    &mut self.frame,
                )?;
                Ok(line)
            }
            None => Ok(None),
        }
    }

    /// The page that takes a reader from `entries` to `source` as it is now.
    fn changes(
        req: &Request,
        source: &Source,
        stamp: &mut Option<Stamp>,
        entries: &mut Option<Vec<entries::Entry>>,
        frame: &mut String,
    ) -> Result<Option<String>> {
        let target = Target::of(req, source)?;
        // Taken before the read, so a write during it shows on the next look.
        let now = Stamp::of(&target)?;
        if stamp.as_ref() == Some(&now) {
            return Ok(None);
        }
        let bytes = target.read(req.id, source.format)?;
        let first = entries.is_none();
        let had = match (entries.take(), req.expect) {
            (Some(had), _) => had,
            (None, Some(token)) => {
                let key = source_key(source.format, &source.path, &target.stream);
                entries::decode(source.format, held(token, &key, &bytes)?).entries
            }
            (None, None) => Vec::new(),
        };
        let view = complete_prefix(&bytes);
        let decoded = entries::decode(source.format, view);
        let mut out = page(req.id, source, target, &bytes, view, &decoded, |entry| {
            had.get(entry.n) != Some(entry)
        });
        out.from = out.entries.first().map_or(out.total, |e| e.entry.n);
        let rest = serde_json::to_string(&(&out.path, &out.agent, out.total, &out.coverage))?;
        let line = if first || !out.entries.is_empty() || rest != *frame {
            Some(serde_json::to_string(&out)?)
        } else {
            None
        };
        *frame = rest;
        *stamp = Some(now);
        *entries = Some(decoded.entries);
        Ok(line)
    }
}

/// `hrafnar transcript ID --json --watch`. Runs until its reader leaves or it
/// is stopped: a session can always be continued, so no turn's end is its end.
pub(super) fn watch(req: &Request, lifecycle: &crate::supervisor::Lifecycle) -> Result<()> {
    let mut watch = Watch::new(req);
    let mut waiting = false;
    let mut failed = false;
    while !lifecycle.stop_requested() {
        let started = waiting || watch.entries.is_some();
        match watch.look(started) {
            Ok(line) => {
                failed = false;
                if let Some(line) = line {
                    outln!("{line}");
                }
            }
            Err(e) if watch.entries.is_none() && e.is::<NotWritten>() => {
                failed = false;
                if !waiting {
                    errln!("{e}; waiting for it");
                }
                waiting = true;
            }
            // A look can catch a file being moved or a marker mid-change, so
            // only a second failure in a row, from a fresh search, ends a
            // watch that was under way.
            Err(_) if started && !failed => {
                failed = true;
                watch.source = None;
            }
            Err(e) => return Err(e),
        }
        if !crate::out::reader_still_connected(crate::timings::WATCH_INTERVAL)? {
            break;
        }
    }
    Ok(())
}

/// The page of `view`, a prefix of the stream's `bytes`, holding the entries
/// `pick` takes. Its `from` is the caller's to set.
fn page<'a>(
    id: &'a str,
    source: &'a Source,
    target: Target<'a>,
    bytes: &[u8],
    view: &[u8],
    decoded: &'a entries::Decoded,
    pick: impl Fn(&entries::Entry) -> bool,
) -> Page<'a> {
    let Target {
        stream,
        path,
        recorded,
        agent,
    } = target;
    let boundary = view.len();
    let continuation = Continuation {
        bytes: boundary,
        sha256: digest(&source_key(source.format, &source.path, &stream), view),
    };
    let spans: Vec<SpanView> = recorded
        .iter()
        .map(|(run_id, span)| SpanView {
            run_id,
            start: span.start,
            end: span.end,
            verified: span_holds(source.format, span, &path, bytes),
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
        .filter(|entry| pick(entry))
        .map(|entry| EntryView {
            entry,
            run_id: owner(entry),
        })
        .collect();

    Page {
        session: id,
        harness: source.harness,
        agent,
        path: path.to_string_lossy().into_owned(),
        bytes: boundary,
        continuation: continuation.token(),
        total,
        from: 0,
        entries: page,
        coverage: Coverage {
            skipped: &decoded.skipped,
            malformed: decoded.malformed,
            spans,
            unattributed,
            unreadable: &source.unreadable,
        },
    }
}

fn stream_name(stream: &Stream) -> String {
    match stream {
        Stream::Main => "the main stream".to_owned(),
        Stream::Agent(id) => format!("agent {id}"),
    }
}

/// How a subagent's spawning call was found among the streams scanned.
#[derive(serde::Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum ParentStatus {
    /// The main stream holds the call.
    Main,
    /// One other subagent's stream holds it: `parent_agent_id`.
    Agent,
    /// Only the subagent's own stream holds it: not a spawn link.
    #[serde(rename = "self")]
    SelfOnly,
    /// More than one stream holds it.
    Ambiguous,
    /// Every discovered stream was read and none holds it.
    NotFound,
    /// No stream read holds it, but a stream could not be read.
    Unknown,
    /// The sidecar names no call to look for.
    NoCallId,
}

#[derive(serde::Serialize)]
struct AgentRow {
    agent_id: String,
    path: String,
    #[serde(flatten)]
    meta: AgentMeta,
    parent: ParentStatus,
    parent_agent_id: Option<String>,
    /// Why this subagent's own file could not be read.
    error: Option<String>,
}

#[derive(serde::Serialize)]
struct Inventory<'a> {
    session: &'a str,
    path: String,
    /// The subagent directory was listed in full and every stream, main
    /// included, was read through its last complete record. A parent is what
    /// this scan observed: a call written after it, or a file created after
    /// it, shows on a later inventory.
    complete: bool,
    /// What kept the scan from being complete: the listing or the main file.
    /// A subagent file's own failure is on its row.
    errors: Vec<String>,
    agents: Vec<AgentRow>,
}

/// Each stream, its tool calls by call id; then each subagent's sidecar
/// call id is looked up among them.
fn resolve_parent(
    agent: &str,
    call: Option<&str>,
    calls: &BTreeMap<String, BTreeSet<Stream>>,
    complete: bool,
) -> (ParentStatus, Option<String>) {
    let Some(call) = call else {
        return (ParentStatus::NoCallId, None);
    };
    let holders = calls.get(call);
    let mut iter = holders.into_iter().flatten();
    match (iter.next(), iter.next()) {
        (Some(Stream::Main), None) => (ParentStatus::Main, None),
        (Some(Stream::Agent(id)), None) if id == agent => (ParentStatus::SelfOnly, None),
        (Some(Stream::Agent(id)), None) => (ParentStatus::Agent, Some(id.clone())),
        (Some(_), Some(_)) => (ParentStatus::Ambiguous, None),
        (None, _) if complete => (ParentStatus::NotFound, None),
        (None, _) => (ParentStatus::Unknown, None),
    }
}

fn index_calls(stream: &Stream, bytes: &[u8], calls: &mut BTreeMap<String, BTreeSet<Stream>>) {
    let decoded = entries::decode(entries::Format::Claude, complete_prefix(bytes));
    for entry in decoded.entries {
        if entry.kind == entries::Kind::ToolCall
            && let Some(id) = entry.call_id
        {
            calls.entry(id).or_default().insert(stream.clone());
        }
    }
}

fn inventory(req: &Request, source: &Source) -> Result<()> {
    let dir = subagents_of(source, "--agents")?;
    let mut errors = Vec::new();
    let (ids, listing) = crate::transcript::claude_subagent_ids(&dir);
    if let Some(e) = listing {
        errors.push(format!(
            "{} could not be listed in full: {e}",
            dir.display()
        ));
    }
    let mut calls = BTreeMap::new();
    match crate::transcript::read_regular(&source.path) {
        Ok(main) => index_calls(&Stream::Main, &main, &mut calls),
        Err(e) => errors.push(format!("{} could not be read: {e}", source.path.display())),
    }
    let mut complete = errors.is_empty();
    let mut rows = Vec::new();
    for id in ids {
        let path = crate::transcript::claude_subagent_file(&dir, &id);
        let error = match crate::transcript::read_regular(&path) {
            Ok(bytes) => {
                index_calls(&Stream::Agent(id.clone()), &bytes, &mut calls);
                None
            }
            Err(e) => {
                complete = false;
                Some(e.to_string())
            }
        };
        rows.push(AgentRow {
            meta: read_meta(&crate::transcript::claude_subagent_meta(&dir, &id)),
            path: path.to_string_lossy().into_owned(),
            agent_id: id,
            parent: ParentStatus::NoCallId,
            parent_agent_id: None,
            error,
        });
    }
    for row in &mut rows {
        (row.parent, row.parent_agent_id) = resolve_parent(
            &row.agent_id,
            row.meta.spawn_call_id.as_deref(),
            &calls,
            complete,
        );
    }
    let out = Inventory {
        session: req.id,
        path: source.path.to_string_lossy().into_owned(),
        complete,
        errors,
        agents: rows,
    };
    if req.json {
        outln!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    outln!("transcript: {}", out.path);
    outln!("{} subagent streams", out.agents.len());
    for row in &out.agents {
        let parent = match (row.parent, &row.parent_agent_id) {
            (ParentStatus::Agent, Some(id)) => format!("agent {id}"),
            (status, _) => serde_json::to_value(status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default(),
        };
        let mut line = format!("{} parent {parent}", row.agent_id);
        if let Some(call) = &row.meta.spawn_call_id {
            line.push_str(&format!(" call {call}"));
        }
        if let Some(ty) = &row.meta.agent_type {
            line.push_str(&format!(" {ty}"));
        }
        if let Some(model) = &row.meta.model {
            line.push_str(&format!(" {model}"));
        }
        match row.meta.finished {
            Some(true) => line.push_str(" finished"),
            Some(false) => line.push_str(" unfinished"),
            None => {}
        }
        if row.meta.meta != "ok" {
            line.push_str(&format!(" meta {}", row.meta.meta));
        }
        if let Some(desc) = &row.meta.description {
            line.push_str(&format!(": {}", harness_truncate(desc, 120)));
        }
        outln!("{line}");
        if let Some(e) = &row.error {
            outln!("  could not be read: {e}");
        }
    }
    for e in &out.errors {
        outln!("{e}");
    }
    if !out.complete {
        outln!("incomplete: not every stream was read, so an unmatched call reads `unknown`");
    }
    Ok(())
}

fn print_text(page: &Page) {
    outln!("transcript: {}", page.path);
    if let Some(agent) = &page.agent {
        let call = agent
            .meta
            .spawn_call_id
            .as_deref()
            .map(|c| format!(", started by call {c}"))
            .unwrap_or_default();
        let meta = if agent.meta.meta == "ok" {
            String::new()
        } else {
            format!(" (sidecar {})", agent.meta.meta)
        };
        outln!("agent: {}{call}{meta}", agent.agent_id);
    }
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
    for problem in c.unreadable {
        outln!(
            "a row of the session may be missing, and its run's entries unattributed: {problem}"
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
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let status = e
        .status
        .as_deref()
        .map(|s| format!(" {s}"))
        .unwrap_or_default();
    let error = e
        .error
        .as_deref()
        .map(|s| format!(" (error: {})", harness_truncate(&flat(s), 200)))
        .unwrap_or_default();
    format!(
        "#{} {kind}{side}{status}{run}:{error} {}",
        e.n,
        harness_truncate(&flat(&body), 200)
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

    // Two files whose names spell alike lossily, holding the same bytes: a
    // span sealed against one attributes nothing in the other.
    #[test]
    fn a_span_holds_only_in_the_file_it_was_sealed_against() {
        use std::os::unix::ffi::OsStrExt;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        std::fs::create_dir_all(&root).expect("root");
        let at = |name: &[u8]| root.join(std::ffi::OsStr::from_bytes(name));
        let (ff, fe) = (at(b"s\xff.jsonl"), at(b"s\xfe.jsonl"));
        assert_eq!(ff.to_string_lossy(), fe.to_string_lossy());
        let bytes = b"{}\n";
        std::fs::write(&ff, bytes).expect("ff");
        std::fs::write(&fe, bytes).expect("fe");
        let sealed = harness::span::seal(&harness::span::Opening::fresh(), &ff).expect("seal");
        assert!(span_holds(entries::Format::Codex, &sealed.span, &ff, bytes));
        assert!(!span_holds(
            entries::Format::Codex,
            &sealed.span,
            &fe,
            bytes
        ));
        // And the record keeps it apart through the session log.
        let json = serde_json::to_string(&sealed.span).expect("json");
        let back: harness::TranscriptSpan = serde_json::from_str(&json).expect("back");
        assert!(!span_holds(entries::Format::Codex, &back, &fe, bytes));
        assert!(span_holds(entries::Format::Codex, &back, &ff, bytes));
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    fn marker(sid: &str, harness: &str, home: Option<&std::path::Path>) -> crate::inflight::Marker {
        let mut marker: crate::inflight::Marker = serde_json::from_value(serde_json::json!({
            "session_id": sid, "provider": harness, "project": "/p", "started_epoch": 1,
            "pid": std::process::id(), "run_id": "first", "protocol": 1,
        }))
        .expect("marker");
        marker.home = home.map(Into::into);
        // The home survives the marker file exactly, as a row's does.
        let json = serde_json::to_string(&marker).expect("json");
        serde_json::from_str(&json).expect("back")
    }

    fn scratch() -> PathBuf {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        std::fs::create_dir_all(&root).expect("root");
        root
    }

    fn in_flight_now(
        marker: &crate::inflight::Marker,
        id: &str,
        selector: Option<&str>,
        streams: bool,
    ) -> Result<Source> {
        in_flight(marker, "turn in flight", id, selector, streams)
    }

    fn error_of(result: Result<Source>) -> String {
        match result {
            Ok(source) => panic!("expected an error, got {}", source.path.display()),
            Err(e) => e.to_string(),
        }
    }

    // A first codex turn in flight has no row: its marker's home finds the
    // rollout, unattributed, and says why not when it cannot.
    #[test]
    fn a_codex_turn_in_flight_is_read_from_its_markers_home() {
        let root = scratch();
        let sid = "01a26abc-ec1d-71f0-b32f-fbd36b0193a4";
        let home = root.join("custom-codex");
        let dir = home.join("sessions/2026/12/12");
        std::fs::create_dir_all(&dir).expect("sessions");

        let early = in_flight_now(&marker(sid, "codex", Some(&home)), sid, None, false);
        assert!(early.as_ref().is_err_and(anyhow::Error::is::<NotWritten>));
        let early = error_of(early);
        assert!(
            early.contains("has a codex turn in flight")
                && early.contains("no transcript for it was found under"),
            "{early}"
        );

        let rollout = dir.join(format!("rollout-2026-12-12T15-00-00-{sid}.jsonl"));
        std::fs::write(
            &rollout,
            format!("{}\n", crate::codex_fixtures::metadata(sid)),
        )
        .expect("rollout");
        let source = in_flight_now(&marker(sid, "codex", Some(&home)), sid, None, false)
            .expect("found through the marker");
        assert_eq!(source.path, rollout);
        assert_eq!(source.harness, harness::Harness::Codex);
        assert!(
            source.spans.is_empty(),
            "an attempt in flight has no sealed span"
        );

        let streams = error_of(in_flight_now(
            &marker(sid, "codex", Some(&home)),
            sid,
            None,
            true,
        ));
        assert!(streams.contains("apply to a claude session"), "{streams}");

        let unrecorded = error_of(in_flight_now(&marker(sid, "codex", None), sid, None, false));
        assert!(
            unrecorded.contains("did not record where its transcript is"),
            "{unrecorded}"
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    // A first claude turn in flight is found in the config directory the run
    // used, not the reader's.
    #[test]
    fn a_claude_turn_in_flight_is_read_from_its_markers_config_dir() {
        let root = scratch();
        let sid = "0b7a4c2e-1111-4222-8333-9444555566cc";
        let config = root.join("profile-claude");
        let project = config.join("projects").join("-p");
        std::fs::create_dir_all(&project).expect("project");
        let file = project.join(format!("{sid}.jsonl"));
        std::fs::write(&file, "{}\n").expect("transcript");
        let source = in_flight_now(&marker(sid, "claude", Some(&config)), sid, None, false)
            .expect("found through the marker");
        assert_eq!(source.path, file);
        assert_eq!(source.harness, harness::Harness::Claude);
        let maki = error_of(in_flight_now(
            &marker(sid, "maki", Some(&config)),
            sid,
            None,
            false,
        ));
        assert!(maki.contains("does not read maki"), "{maki}");
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    // An agy session is found in the directory its run resolved, in flight
    // and once recorded, and a failed or cut step says so on its line.
    #[test]
    fn an_agy_session_is_read_from_the_directory_its_run_used() {
        let root = scratch();
        let sid = "0bb64ad1-d49f-4ca4-92c4-03636a38478e";
        let dir = root.join("home/.gemini/antigravity-cli");
        let logs = dir.join("brain").join(sid).join(".system_generated/logs");
        std::fs::create_dir_all(&logs).expect("logs");
        let file = logs.join("transcript_full.jsonl");
        std::fs::write(&file, "{}\n").expect("transcript");

        let live = in_flight_now(&marker(sid, "agy", Some(&dir)), sid, None, false)
            .expect("found through the marker");
        assert_eq!(
            (live.path, live.format),
            (file.clone(), entries::Format::Agy)
        );

        let mut row = sessions::SessionRow::blank();
        row.session_id = sid.into();
        row.harness = "agy".into();
        row.project = root.to_string_lossy().into_owned();
        row.agy_dir = Some(dir.into());
        let snapshot = sessions::query::Snapshot::of(vec![row]);
        let source = locate_in(&snapshot, sid, None, false).expect("located");
        assert_eq!(source.path, file);
        let streams = error_of(locate_in(&snapshot, sid, None, true));
        assert!(streams.contains("apply to a claude session"), "{streams}");
        std::fs::remove_file(&file).expect("gone");
        let gone = error_of(locate_in(&snapshot, sid, None, false));
        assert!(
            gone.contains("no transcript for it was found under the agy data directory"),
            "{gone}"
        );

        let failed =
            r#"{"step_index":0,"type":"GENERIC","status":"ERROR","error":"denied","content":""}"#;
        let decoded = entries::decode(entries::Format::Agy, format!("{failed}\n").as_bytes());
        let line = entry_line(&EntryView {
            entry: &decoded.entries[0],
            run_id: None,
        });
        assert!(
            line.starts_with("#0 tool_result ERROR: (error: denied)"),
            "{line}"
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    fn request<'a>(id: &'a str, expect: Option<&'a str>) -> Request<'a> {
        Request {
            id,
            json: true,
            from: 0,
            limit: None,
            expect,
            selector: None,
            agent: None,
            agents: false,
        }
    }

    // What a reader has after a line: its entries' numbers, the kinds sent,
    // the total and the continuation.
    fn sent(line: Option<String>) -> (Vec<u64>, Vec<String>, u64, String) {
        let line = line.expect("a line");
        let page: serde_json::Value = serde_json::from_str(&line).expect("json");
        let entries = page["entries"].as_array().expect("entries");
        (
            entries.iter().filter_map(|e| e["n"].as_u64()).collect(),
            entries
                .iter()
                .filter_map(|e| e["kind"].as_str().map(str::to_owned))
                .collect(),
            page["total"].as_u64().expect("total"),
            page["continuation"].as_str().expect("token").to_owned(),
        )
    }

    // An earlier entry a later record reclassifies is sent again, alone, to a
    // watch under way and to one resumed from before; so is a recorded run's
    // span, with no entries; and a rewritten file refuses the resume while a
    // watch under way follows it.
    #[test]
    fn a_watch_sends_only_what_changed() {
        let root = scratch();
        let file = root.join("rollout-1-s.jsonl");
        let user = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
        let mirror = r#"{"type":"event_msg","payload":{"type":"user_message","message":"hi"}}"#;
        let answer = crate::codex_fixtures::assistant_message("done", "final_answer");
        std::fs::write(&file, format!("{user}\n")).expect("rollout");
        let mut source = Source {
            path: file.clone(),
            harness: harness::Harness::Codex,
            format: entries::Format::Codex,
            spans: Vec::new(),
            unreadable: Vec::new(),
        };
        let req = request("s", None);
        let (mut stamp, mut had, mut frame) = (None, None, String::new());
        let mut look = |source: &Source, moved: bool| {
            if moved {
                stamp = None;
            }
            Watch::changes(&req, source, &mut stamp, &mut had, &mut frame).expect("look")
        };
        let (ns, kinds, total, token) = sent(look(&source, true));
        assert_eq!((ns, total), (vec![0], 1));
        assert_eq!(kinds, ["unconfirmed"]);
        assert!(look(&source, false).is_none(), "nothing changed");
        assert!(look(&source, true).is_none(), "read again, nothing changed");

        std::fs::write(&file, format!("{user}\n{mirror}\n")).expect("mirror");
        let (ns, kinds, total, _) = sent(look(&source, true));
        assert_eq!((ns, total), (vec![0], 1));
        assert_eq!(kinds, ["user"]);

        // The last line is still being written.
        std::fs::write(&file, format!("{user}\n{mirror}\n{answer}\n{user}")).expect("answer");
        let (ns, _, total, _) = sent(look(&source, true));
        assert_eq!((ns, total), (vec![1], 2));

        let resumed = |token: &str| {
            let req = request("s", Some(token));
            Watch::changes(&req, &source, &mut None, &mut None, &mut String::new())
        };
        let (ns, kinds, total, last) = sent(resumed(&token).expect("resumed"));
        assert_eq!((ns, total), (vec![0, 1], 2));
        assert_eq!(kinds, ["user", "assistant"]);
        let (ns, _, total, _) = sent(resumed(&last).expect("resumed"));
        assert_eq!((ns, total), (vec![], 2), "up to date still gets a line");

        let sealed = harness::span::seal(&harness::span::Opening::fresh(), &file).expect("seal");
        source.spans.push(("run".into(), sealed.span));
        let line = look(&source, true).expect("the span is news");
        let page: serde_json::Value = serde_json::from_str(&line).expect("json");
        assert_eq!(page["entries"], serde_json::json!([]));
        assert_eq!(page["coverage"]["spans"][0]["run_id"], "run");

        std::fs::write(&file, format!("{answer}\n")).expect("rewrite");
        let (ns, _, total, _) = sent(look(&source, true));
        assert_eq!((ns, total), (vec![0], 1));
        let req = request("s", Some(&last));
        let refused = Watch::changes(&req, &source, &mut None, &mut None, &mut String::new());
        assert!(refused.is_err_and(|e| e.to_string().contains("does not match")));
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    // The main read and its continuation key take the path as the search
    // found it, byte for byte, never a display string of it.
    #[test]
    fn a_recorded_main_transcript_keeps_a_non_utf8_path() {
        use std::os::unix::ffi::OsStrExt;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let config = root.join("config");
        let sid = "0b7a4c2e-1111-4222-8333-9444555566bb";
        let project = config
            .join("projects")
            .join(std::ffi::OsStr::from_bytes(b"-p\xff"));
        std::fs::create_dir_all(&project).expect("project");
        let file = project.join(format!("{sid}.jsonl"));
        std::fs::write(&file, "{}\n").expect("transcript");
        let mut row = sessions::SessionRow::blank();
        row.session_id = sid.into();
        row.harness = "claude".into();
        row.project = root.to_string_lossy().into_owned();
        row.claude_config_dir = Some(config.clone().into());
        let snapshot = sessions::query::Snapshot::of(vec![row]);
        let source = locate_in(&snapshot, sid, None, false).expect("located");
        assert_eq!(source.path, file);
        assert_eq!(
            source_key(source.format, &source.path, &Stream::Main),
            source_key(source.format, &file, &Stream::Main)
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    // A session whose only row cannot be read is not one started elsewhere:
    // this environment's claude directory is never searched for it, and -C
    // does not call it unrecorded. With another row read, it is shown, saying
    // what is missing.
    #[test]
    fn a_session_with_an_unreadable_row_is_never_taken_for_an_external_one() {
        let root = scratch();
        let sid = "0b7a4c2e-1111-4222-8333-9444555566dd";
        let config = root.join("config");
        let project = config.join("projects").join("-p");
        std::fs::create_dir_all(&project).expect("project");
        let file = project.join(format!("{sid}.jsonl"));
        std::fs::write(&file, "{}\n").expect("transcript");
        let mut row = sessions::SessionRow::blank();
        row.session_id = sid.into();
        row.harness = "claude".into();
        row.project = root.to_string_lossy().into_owned();
        row.claude_config_dir = Some(config.into());
        let good = serde_json::to_value(&row).expect("row");
        let mut damaged = good.clone();
        damaged.as_object_mut().expect("object").remove("project");
        let data = crate::data::DataDir::at(root.join("data"));
        let log = data
            .sessions(crate::data::LogFamily::Public)
            .expect("log path");
        std::fs::create_dir_all(log.parent().expect("parent")).expect("data dir");
        let read = |text: String| {
            std::fs::write(&log, text).expect("write log");
            sessions::query::Snapshot::read_elided_quiet_in(&data)
        };
        let alone = read(format!("{damaged}\n"));
        for selector in [None, Some("/elsewhere")] {
            let refused = error_of(locate_in(&alone, sid, selector, false));
            assert!(
                refused.contains("is recorded on this host") && refused.contains("line 1 of"),
                "{refused}"
            );
        }
        let source = locate_in(&read(format!("{good}\n{damaged}\n")), sid, None, false)
            .expect("located by the row that reads");
        assert_eq!(source.path, file);
        assert_eq!(source.unreadable.len(), 1);
        assert!(source.unreadable[0].contains("line 2 of"));
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    // An empty prefix is the same in every stream, so only the source key
    // keeps one stream's token from passing on another.
    #[test]
    fn a_digest_is_bound_to_session_and_stream() {
        let a = Path::new("/p/a.jsonl");
        let b = Path::new("/p/b.jsonl");
        let main = digest(&source_key(entries::Format::Claude, a, &Stream::Main), b"");
        let agent = digest(
            &source_key(entries::Format::Claude, a, &Stream::Agent("x".into())),
            b"",
        );
        let other = digest(&source_key(entries::Format::Claude, b, &Stream::Main), b"");
        let named_main = digest(
            &source_key(entries::Format::Claude, a, &Stream::Agent("main".into())),
            b"",
        );
        assert_ne!(main, agent);
        assert_ne!(main, other);
        assert_ne!(main, named_main);
        assert_eq!(
            main,
            digest(&source_key(entries::Format::Claude, a, &Stream::Main), b"")
        );
    }

    #[test]
    fn parents_resolve_to_the_one_stream_holding_the_call() {
        let mut calls: BTreeMap<String, BTreeSet<Stream>> = BTreeMap::new();
        calls.entry("m".into()).or_default().insert(Stream::Main);
        calls
            .entry("n".into())
            .or_default()
            .insert(Stream::Agent("p".into()));
        calls
            .entry("s".into())
            .or_default()
            .insert(Stream::Agent("c".into()));
        let both = calls.entry("d".into()).or_default();
        both.insert(Stream::Main);
        both.insert(Stream::Agent("p".into()));
        let r = |call: Option<&str>, complete| resolve_parent("c", call, &calls, complete);
        assert_eq!(r(Some("m"), true), (ParentStatus::Main, None));
        assert_eq!(r(Some("n"), true), (ParentStatus::Agent, Some("p".into())));
        assert_eq!(r(Some("s"), true), (ParentStatus::SelfOnly, None));
        assert_eq!(r(Some("d"), true), (ParentStatus::Ambiguous, None));
        assert_eq!(r(Some("zz"), true), (ParentStatus::NotFound, None));
        assert_eq!(r(Some("zz"), false), (ParentStatus::Unknown, None));
        // A unique match stands on an incomplete scan: it was observed.
        assert_eq!(r(Some("m"), false), (ParentStatus::Main, None));
        assert_eq!(r(None, true), (ParentStatus::NoCallId, None));
    }

    #[test]
    fn calls_are_indexed_from_complete_records_only() {
        let mut calls = BTreeMap::new();
        let bytes = concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Agent","input":{}}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Agent","input":{}}]}}"#,
        );
        index_calls(&Stream::Main, bytes.as_bytes(), &mut calls);
        assert!(calls.contains_key("t1"));
        assert!(!calls.contains_key("t2"));
    }

    #[test]
    fn meta_statuses() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::config::generate_uuid());
        std::fs::create_dir_all(&dir).expect("scratch");
        let ok = dir.join("ok.json");
        std::fs::write(
            &ok,
            r#"{"agentType":"general-purpose","description":"d","toolUseId":"toolu_1",
                "model":"claude-opus-5-5","finished":false}"#,
        )
        .expect("write");
        // Unusable descriptive fields are unknown, and cost nothing else: the
        // call id that places the parent survives.
        let odd = dir.join("odd.json");
        std::fs::write(&odd, r#"{"toolUseId":"toolu_2","finished":null,"model":7}"#)
            .expect("write");
        let m = read_meta(&odd);
        assert_eq!(m.meta, "ok");
        assert_eq!(m.spawn_call_id.as_deref(), Some("toolu_2"));
        assert!(m.finished.is_none() && m.model.is_none());
        let bad = dir.join("bad.json");
        std::fs::write(&bad, "[1]").expect("write");
        let typed = dir.join("typed.json");
        std::fs::write(&typed, r#"{"toolUseId":42}"#).expect("write");
        let empty = dir.join("empty.json");
        std::fs::write(&empty, r#"{"toolUseId":""}"#).expect("write");
        let bare = dir.join("bare.json");
        std::fs::write(&bare, "{}").expect("write");
        assert_eq!(read_meta(&typed).meta, "malformed");
        assert_eq!(read_meta(&empty).meta, "malformed");
        assert_eq!(read_meta(&bare).meta, "ok");
        assert!(read_meta(&bare).spawn_call_id.is_none());
        // Not said is unknown, never unfinished.
        assert_eq!(read_meta(&bare).finished, None);
        assert!(read_meta(&bare).model.is_none());
        let m = read_meta(&ok);
        assert_eq!(m.meta, "ok");
        assert_eq!(m.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(m.finished, Some(false));
        assert_eq!(m.spawn_call_id.as_deref(), Some("toolu_1"));
        assert_eq!(m.agent_type.as_deref(), Some("general-purpose"));
        assert_eq!(read_meta(&bad).meta, "malformed");
        assert_eq!(read_meta(&dir.join("none.json")).meta, "missing");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
