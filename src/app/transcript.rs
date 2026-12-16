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
//! one stream, and its digest covers which stream that is (the main path's
//! native bytes and a typed stream key) before the prefix, so a continuation
//! from another session or stream never matches, even over an identical or
//! empty prefix. `--agents` is a separate, live inventory: it is not pinned by
//! any continuation, because it spans files a page does not hold.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::{entries, harness, sessions};

/// Which stream of a session a read covers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stream {
    Main,
    Agent(String),
}

/// The bytes that bind a digest to one stream of one resolved session:
/// main path, NUL, stream key, NUL. A stream key is `main`, or `agent`, NUL
/// and the agent id; the NULs keep any two keys from running together.
fn source_key(main: &Path, stream: &Stream) -> Vec<u8> {
    let mut key = main.as_os_str().as_bytes().to_vec();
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

/// Where the main transcript is and how to decode it.
struct Source {
    path: PathBuf,
    harness: harness::Harness,
    format: entries::Format,
    /// The spans recorded for the session's invocations, with their run ids.
    spans: Vec<(String, harness::TranscriptSpan)>,
}

/// Where session `id`'s transcript is. `streams` is a read of its subagent
/// streams (`--agent`, `--agents`): the session is then found by its main
/// transcript or, with that gone, by its surviving subagent directory, and
/// the path is where the main transcript is or was, from which the subagent
/// directory and every continuation key derive.
fn locate(id: &str, selector: Option<&str>, streams: bool) -> Result<Source> {
    let snapshot = sessions::query::Snapshot::read();
    if snapshot.find(id).is_some() {
        return locate_in(&snapshot, id, selector, streams);
    }
    // A first turn in flight has no row yet; its marker says where the
    // transcript is. Observed the way `hrafnar sessions` observes it, so the
    // two markers of a run and its auto-resume resolve to the one in flight.
    // A reader: the observation removes nothing, stale markers included.
    let observation = sessions::query::Observation::observe(None);
    match observation.state(id, &snapshot) {
        sessions::query::State::InFlight(m) => {
            return in_flight(m, "turn in flight", id, selector, streams);
        }
        sessions::query::State::HandoffPending(m) => {
            return in_flight(
                m,
                "turn that returned and is being recorded",
                id,
                selector,
                streams,
            );
        }
        sessions::query::State::CleanupPending(m) => {
            return in_flight(
                m,
                "run whose hrafnar is gone while its processes are torn down",
                id,
                selector,
                streams,
            );
        }
        sessions::query::State::Ambiguous if observation.unreadable_for(id).next().is_some() => {
            bail!(
                "session {id} has no record yet: {}",
                observation.ambiguous_reason(id)
            )
        }
        sessions::query::State::Ambiguous => bail!(
            "session {id} has no record yet, and its in-flight markers on this host do not \
             single out one run (a scan can catch one mid-change); try again shortly"
        ),
        _ => {}
    }
    // No marker. The run may have recorded and ended since the rows were read:
    // read them again before deciding the session is not hrafnar's.
    locate_in(&sessions::query::Snapshot::read(), id, selector, streams)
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
    let what = format!("session {id} has a {harness} {state} and no record yet");
    let format = match harness {
        harness::Harness::Claude => entries::Format::Claude,
        harness::Harness::Codex => entries::Format::Codex,
        harness::Harness::Grok | harness::Harness::Maki | harness::Harness::Agy => {
            bail!("hrafnar does not read {harness} transcripts: only claude and codex are served")
        }
    };
    if streams && harness != harness::Harness::Claude {
        bail!("--agent and --agents apply to a claude session; this is a {harness} session");
    }
    let Some(home) = marker.home.as_deref() else {
        bail!("{what}, and the hrafnar running it did not record where its transcript is");
    };
    let path = match harness {
        harness::Harness::Codex => {
            use crate::transcript::Lookup;
            match crate::transcript::find_transcript_path_in_home_lookup(id, home) {
                Lookup::Found(path) => path,
                Lookup::Absent => bail!(
                    "{what}; no rollout for it was found under {}",
                    home.display()
                ),
                Lookup::Unreadable(e) => bail!(
                    "{what}; the search for its rollout under {} failed: {e}",
                    home.display()
                ),
                Lookup::UnknownHome => bail!(
                    "{what}; its codex home {} could not be searched",
                    home.display()
                ),
            }
        }
        _ => {
            use crate::transcript::ClaudeTranscript as T;
            let lookup = if streams {
                crate::transcript::find_claude_session_streams(Some(home), id)
            } else {
                crate::transcript::find_claude_transcript(Some(home), id)
            };
            match lookup {
                T::Found(path) => path,
                T::Ambiguous(paths) => bail!(
                    "{what}, and it has more than one transcript under {}: {}",
                    home.display(),
                    paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                T::Incomplete { seen, failures } => {
                    bail!("{}", incomplete(id, seen.as_deref(), &failures))
                }
                T::Absent => bail!(
                    "{what}; no {} for it was found under {}",
                    if streams {
                        "transcript or subagent directory"
                    } else {
                        "transcript"
                    },
                    home.display()
                ),
                T::UnknownHome => bail!(
                    "{what}; its claude config directory {} could not be searched",
                    home.display()
                ),
            }
        }
    };
    Ok(Source {
        path,
        harness,
        format,
        spans: Vec::new(),
    })
}

fn locate_in(
    snapshot: &sessions::query::Snapshot,
    id: &str,
    selector: Option<&str>,
    streams: bool,
) -> Result<Source> {
    let Some(session) = snapshot.find(id) else {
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
        let config = crate::transcript::claude_config_dir(None, &cwd);
        let lookup = if streams {
            crate::transcript::find_claude_session_streams(config.as_deref(), id)
        } else {
            crate::transcript::find_claude_transcript(config.as_deref(), id)
        };
        return match lookup {
            crate::transcript::ClaudeTranscript::Found(path) => Ok(Source {
                path,
                harness: harness::Harness::Claude,
                format: entries::Format::Claude,
                spans: Vec::new(),
            }),
            crate::transcript::ClaudeTranscript::Ambiguous(paths) => bail!(
                "claude session {id} has more than one {}: {}",
                if streams {
                    "transcript or subagent directory"
                } else {
                    "transcript"
                },
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            crate::transcript::ClaudeTranscript::Incomplete { seen, failures } => {
                bail!("{}", incomplete(id, seen.as_deref(), &failures))
            }
            // Says where it looked, not only that hrafnar has no record.
            crate::transcript::ClaudeTranscript::Absent => match &config {
                Some(config) => bail!(
                    "no recorded session {id}, and no claude {} for it under {}",
                    if streams {
                        "transcript or subagent directory"
                    } else {
                        "transcript"
                    },
                    config.display()
                ),
                None => Err(sessions::query::not_found(id)),
            },
            crate::transcript::ClaudeTranscript::UnknownHome => Err(sessions::query::not_found(id)),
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
        harness::Harness::Grok | harness::Harness::Maki | harness::Harness::Agy => {
            bail!("hrafnar does not read {harness} transcripts: only claude and codex are served")
        }
    };
    if streams && harness == harness::Harness::Claude {
        use crate::transcript::ClaudeTranscript as T;
        let path = match harness::claude_session_streams(id, &session.rows) {
            T::Found(path) => path,
            T::Ambiguous(paths) => bail!(
                "session {id} has more than one transcript or subagent directory: {}",
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            T::Incomplete { seen, failures } => {
                bail!("{}", incomplete(id, seen.as_deref(), &failures))
            }
            T::Absent => bail!(
                "session {id} has neither a transcript nor a subagent directory under the \
                 claude config directories it used"
            ),
            T::UnknownHome => bail!("the transcript of session {id} could not be located"),
        };
        return Ok(Source {
            path,
            harness,
            format,
            spans: spans_of(&session.rows),
        });
    }
    // The path is taken as found, never through the display view: a
    // non-UTF-8 component must reach the read and the continuation key intact.
    use crate::transcript::{ClaudeTranscript as T, Lookup};
    let path = match harness::session_artifacts(latest, &session.rows) {
        harness::SessionArtifacts::Codex(Lookup::Found(t)) => t.path,
        harness::SessionArtifacts::Claude(T::Found(path)) => path,
        harness::SessionArtifacts::Claude(T::Ambiguous(paths)) => bail!(
            "session {id} has more than one transcript: {}",
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        harness::SessionArtifacts::Claude(T::Incomplete { seen, failures }) => {
            bail!("{}", incomplete(id, seen.as_deref(), &failures))
        }
        harness::SessionArtifacts::Codex(Lookup::Unreadable(e)) => {
            bail!("the transcript of session {id} is unreadable: {e}")
        }
        harness::SessionArtifacts::Codex(Lookup::Absent)
        | harness::SessionArtifacts::Claude(T::Absent) => {
            bail!("the transcript of session {id} is absent")
        }
        harness::SessionArtifacts::Codex(Lookup::UnknownHome)
        | harness::SessionArtifacts::Claude(T::UnknownHome) => {
            bail!(
                "the transcript of session {id} cannot be located: its harness home could not be resolved"
            )
        }
        harness::SessionArtifacts::None => {
            bail!("the transcript of session {id} could not be located")
        }
    };
    Ok(Source {
        path,
        harness,
        format,
        spans: spans_of(&session.rows),
    })
}

/// Why a claude session whose search did not finish cleanly is refused: which
/// copy is the session's is not known, even with one seen.
fn incomplete(id: &str, seen: Option<&std::path::Path>, failures: &[String]) -> String {
    let seen = seen
        .map(|p| format!(" (seen at {})", p.display()))
        .unwrap_or_default();
    format!(
        "the search for claude session {id} could not finish, so which copy is the session's \
         is not known{seen}: {}",
        failures.join("; ")
    )
}

/// Whether `span` attributes bytes of the file at `path`, read as `bytes`:
/// sealed against this very file, compared natively, since distinct files
/// whose names decode alike lossily must not lend each other their spans,
/// and still holding the sealed bytes.
fn span_holds(span: &harness::TranscriptSpan, path: &Path, bytes: &[u8]) -> bool {
    span.path.as_path() == path && span.verifies(bytes)
}

/// The spans recorded for a session's invocations, with their run ids.
fn spans_of(rows: &[&sessions::SessionRow]) -> Vec<(String, harness::TranscriptSpan)> {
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
    /// invocations recorded before spans were, or in a span that failed.
    unattributed: usize,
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

pub(super) fn run(req: &Request) -> Result<()> {
    let source = locate(req.id, req.selector, req.agents || req.agent.is_some())?;
    if req.agents {
        return inventory(req, &source);
    }
    let (stream, path, recorded, agent) = match req.agent {
        None => (
            Stream::Main,
            source.path.clone(),
            source.spans.as_slice(),
            None,
        ),
        Some(agent) => {
            if !crate::transcript::is_agent_id(agent) {
                bail!("--agent {agent}: an agent id is letters, digits, `_` and `-`");
            }
            let dir = subagents_of(&source, "--agent")?;
            let head = AgentHead {
                agent_id: agent.to_owned(),
                meta: read_meta(&crate::transcript::claude_subagent_meta(&dir, agent)),
            };
            (
                Stream::Agent(agent.to_owned()),
                crate::transcript::claude_subagent_file(&dir, agent),
                // Spans are sealed over the main file only.
                &[][..],
                Some(head),
            )
        }
    };
    let bytes = match crate::transcript::read_regular(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && agent.is_some() => bail!(
            "session {} has no subagent file for {}: {} (`--agents` lists them)",
            req.id,
            stream_name(&stream),
            path.display()
        ),
        Err(e) => bail!("{} could not be read: {e}", path.display()),
    };
    let key = source_key(&source.path, &stream);
    let view = match req.expect.map(Continuation::parse).transpose()? {
        Some(expected) => {
            let held = bytes
                .get(..expected.bytes)
                .filter(|prefix| digest(&key, prefix) == expected.sha256);
            let Some(view) = held else {
                bail!(
                    "--expect {} does not match this stream as it is now: it changed under \
                     the earlier pages, or the token is from another session or stream; read \
                     again from --from 0 without --expect",
                    expected.token()
                );
            };
            view
        }
        None => complete_prefix(&bytes),
    };
    let boundary = view.len();
    let continuation = Continuation {
        bytes: boundary,
        sha256: digest(&key, view),
    };
    let decoded = entries::decode(source.format, view);

    let spans: Vec<SpanView> = recorded
        .iter()
        .map(|(run_id, span)| SpanView {
            run_id,
            start: span.start,
            end: span.end,
            verified: span_holds(span, &path, &bytes),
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
        .skip(req.from)
        .take(req.limit.unwrap_or(usize::MAX))
        .map(|entry| EntryView {
            entry,
            run_id: owner(entry),
        })
        .collect();

    let out = Page {
        session: req.id,
        harness: source.harness,
        agent,
        path: path.to_string_lossy().into_owned(),
        bytes: boundary,
        continuation: continuation.token(),
        total,
        from: req.from,
        entries: page,
        coverage: Coverage {
            skipped: &decoded.skipped,
            malformed: decoded.malformed,
            spans,
            unattributed,
        },
    };
    if req.json {
        outln!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    print_text(&out);
    Ok(())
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
        assert!(span_holds(&sealed.span, &ff, bytes));
        assert!(!span_holds(&sealed.span, &fe, bytes));
        // And the record keeps it apart through the session log.
        let json = serde_json::to_string(&sealed.span).expect("json");
        let back: harness::TranscriptSpan = serde_json::from_str(&json).expect("back");
        assert!(!span_holds(&back, &fe, bytes));
        assert!(span_holds(&back, &ff, bytes));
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
        let early = error_of(early);
        assert!(
            early.contains("has a codex turn in flight")
                && early.contains("no rollout for it was found under"),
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
        let snapshot = sessions::query::Snapshot { rows: vec![row] };
        let source = locate_in(&snapshot, sid, None, false).expect("located");
        assert_eq!(source.path, file);
        assert_eq!(
            source_key(&source.path, &Stream::Main),
            source_key(&file, &Stream::Main)
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    // An empty prefix is the same in every stream, so only the source key
    // keeps one stream's token from passing on another.
    #[test]
    fn a_digest_is_bound_to_session_and_stream() {
        let a = Path::new("/p/a.jsonl");
        let b = Path::new("/p/b.jsonl");
        let main = digest(&source_key(a, &Stream::Main), b"");
        let agent = digest(&source_key(a, &Stream::Agent("x".into())), b"");
        let other = digest(&source_key(b, &Stream::Main), b"");
        let named_main = digest(&source_key(a, &Stream::Agent("main".into())), b"");
        assert_ne!(main, agent);
        assert_ne!(main, other);
        assert_ne!(main, named_main);
        assert_eq!(main, digest(&source_key(a, &Stream::Main), b""));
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
