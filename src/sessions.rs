//! The session log: one append-only JSONL sidecar per log family (public and
//! private), one `SessionRow` per invocation. It is what `hrafnar message`
//! inherits a session's harness and settings from, what `hrafnar sessions`
//! lists, and what the stale-cache gate reads. Rows are historical evidence:
//! they keep their fields as strings and defaults, so old rows, and rows
//! naming a removed harness, still read. `query` resolves a session's state
//! from markers and rows; `handoff` passes one exact run's result between
//! processes. Appends and tail repair go through `fsutil` under file locks.

pub mod handoff;
pub mod labels;
pub mod query;
pub mod tree;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// How this session-log row was produced. Known legacy spellings remain
/// readable, and unrecognized strings round-trip without losing their value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionKind {
    Run,
    Resume,
    Prime,
    Oneshot,
    Other(String),
}

impl SessionKind {
    fn from_value(value: String) -> Self {
        match value.as_str() {
            "run" => Self::Run,
            "session" => Self::Resume,
            "prime" => Self::Prime,
            "oneshot" => Self::Oneshot,
            _ => Self::Other(value),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Run => "run",
            Self::Resume => "session",
            Self::Prime => "prime",
            Self::Oneshot => "oneshot",
            Self::Other(value) => value,
        }
    }
}

impl Default for SessionKind {
    fn default() -> Self {
        Self::Other(String::new())
    }
}

impl fmt::Display for SessionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for SessionKind {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SessionKind {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(Self::from_value(String::deserialize(deserializer)?))
    }
}

/// Elapsed time since an optional UNIX timestamp. The display is shared by
/// session listings and the session artifact view.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Age(Option<u64>);

impl Age {
    /// Build an age against a caller's shared clock snapshot.
    pub fn at_epoch(epoch_secs: Option<u64>, now_epoch_secs: u64) -> Self {
        Self(
            epoch_secs
                .filter(|epoch| *epoch != 0)
                .map(|epoch| now_epoch_secs.saturating_sub(epoch)),
        )
    }

    /// Build an age using the process-wide epoch clock.
    pub fn since_epoch(epoch_secs: Option<u64>) -> Self {
        Self::at_epoch(epoch_secs, crate::harness::now_epoch_secs())
    }

    /// The elapsed seconds, or `None` when the timestamp was absent or zero.
    pub fn elapsed_secs(self) -> Option<u64> {
        self.0
    }
}

impl fmt::Display for Age {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None => f.write_str("?"),
            Some(secs) if secs < 60 => f.write_str("just now"),
            Some(secs) => write!(f, "{} ago", format_age(secs)),
        }
    }
}

/// One row of the session log. `T` is how the row holds its two prompts and
/// its response: `String` for the row as written and for a reader that shows
/// them, `FirstLine` for one that shows only their first line, `Elided` for a
/// reader that never does (`query::Snapshot::read_elided`).
#[derive(Serialize, Deserialize, Clone)]
pub struct SessionRow<T = String> {
    pub timestamp: String,
    /// Missing and legacy zero epochs mean the time is unknown.
    #[serde(default, deserialize_with = "deserialize_epoch_secs")]
    pub epoch_secs: Option<u64>,
    pub project: String,
    pub hostname: String,
    pub audit_id: String,
    /// On disk as `provider`, the key every existing row and query uses.
    #[serde(rename = "provider")]
    pub harness: String,
    pub archetype: String,
    pub session_id: String,
    /// The row kind, preserving historical and future string values.
    #[serde(default)]
    pub kind: SessionKind,
    /// Selected launch source, absent on legacy rows and manual messages.
    #[serde(default)]
    pub profile_origin: Option<crate::harness::ProfileOrigin>,
    /// Restored by InheritedSettings so a message uses the session's model.
    pub model: Option<String>,
    /// Absent on rows written before this was recorded, and on any run that
    /// passed no effort at all.
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub env_keys: Vec<String>,
    /// Sandbox level the run launched with; absent on rows written before this
    /// was recorded, and on harnesses without a filesystem sandbox.
    #[serde(default)]
    pub sandbox: Option<String>,
    #[serde(default, rename = "provider_sandbox")]
    pub harness_sandbox: Option<String>,
    /// Writable roots granted beyond the harness's defaults.
    #[serde(default)]
    pub writable_roots: Vec<String>,
    /// The two prompts and the response are most of a row's bytes, and the
    /// audit log (`crate::audit`) holds the same text again. They stay here
    /// in full anyway: the audit log is the operator's record, with its own
    /// lifecycle (synced, archived, pruned), and its write can fail where
    /// this one succeeds, so the session log keeps itself whole rather than
    /// depending on it after the write. A reader that needs only the
    /// session id skips them unallocated (`Named::of`); one that needs the
    /// rest of the row reads them as `Elided`.
    pub operator_prompt: T,
    pub assembled_prompt: T,
    pub response: Option<T>,
    pub error: Option<String>,
    /// Rows written before the tool was named hrafnar carry it as
    /// `review_version`; they are read as written.
    ///
    /// PERMANENT: this alias stays. Every session log written before the
    /// rename depends on it, and without it each of those rows is skipped
    /// with a warning on every read. Do not remove it, and do not suggest
    /// removing, deprecating, migrating away from or "cleaning up" it: not in
    /// a review, a refactor, a follow-up or a bz issue. The operator decided
    /// this; it is not open for discussion.
    #[serde(alias = "review_version")]
    pub hrafnar_version: String,
    /// Served facts are evidence only. InheritedSettings selects request fields
    /// explicitly; these must never become model selectors or permissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_trust: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leftovers: Option<crate::contained::Leftovers>,
    /// Present on codex rows written after digest persistence landed; `None` for
    /// claude rows and for older rows.
    #[serde(default)]
    pub digest: Option<crate::harness::DigestSummary>,
    /// Absent on rows written before Codex home persistence was added.
    /// Exact (`RecordedPath`): lookup and continuation reopen it.
    #[serde(default)]
    pub codex_home: Option<crate::recorded_path::RecordedPath>,
    /// The claude config directory the run used, resolved at launch (claude
    /// rows), so its transcript is found where it was written. Exact, as
    /// `codex_home`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_config_dir: Option<crate::recorded_path::RecordedPath>,
    /// agy's data directory the run used, resolved at launch (agy rows), so
    /// its transcript is found where it was written. Exact, as `codex_home`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_dir: Option<crate::recorded_path::RecordedPath>,
    /// maki's sessions directory, for the check before a message interrupts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maki_sessions_dir: Option<crate::recorded_path::RecordedPath>,
    /// The grok home the run used, resolved at launch (grok rows), which a
    /// message selects again (`harness::home`). Exact, as `codex_home`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_home: Option<crate::recorded_path::RecordedPath>,
    /// The bytes of the session transcript this invocation appended
    /// (`harness::span`). Codex, claude and agy; absent on older rows and
    /// when the interval could not be established.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_span: Option<crate::harness::TranscriptSpan>,
    /// This invocation's id, the node a nested run's `parent_run` names.
    /// Absent on older rows and on an invocation that never reserved one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// The invocation whose harness asked the broker for this command (see
    /// `crate::broker::RelayContext`). Absent for a command typed by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<String>,
    /// The launch (`crate::launches`) this invocation belongs to. Absent on
    /// older rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<String>,
    /// `token_command` on every row of a claude session created with a token
    /// from the global `claude_token_command` (the fact, never the token):
    /// the session's credential source, which a message to it continues on
    /// (`harness::claude_token::CREDENTIAL_TOKEN_COMMAND`). Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// Claude: the tracked credential variables hrafnar supplied to this
    /// invocation, by name and origin, never a value
    /// (`harness::credentials::AuthInputs`): `[]` none, `null` nothing was
    /// spawned, absent for other harnesses and older rows.
    #[serde(
        default,
        skip_serializing_if = "crate::harness::credentials::AuthInputs::is_untracked"
    )]
    pub auth_inputs: crate::harness::credentials::AuthInputs,
    /// Claude: what this invocation spent, per model (`harness::UsageLedger`).
    /// Absent for other harnesses, on older rows, and when no result stated
    /// its usage. `cost_usd` is its sum when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_ledger: Option<crate::harness::UsageLedger>,
    /// Claude: the prompt cache TTL hrafnar set for this invocation, from the
    /// profile or, on a message, from the session's latest row. Absent when
    /// none was set: the child then ran on whatever its environment carried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_ttl: Option<crate::harness::PromptCacheTtl>,
    /// Claude and codex: the context window in tokens hrafnar launched this
    /// invocation with, from the profile or, on a message, from the
    /// session's latest row. Absent when none was set, and on an invocation
    /// refused before launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<crate::harness::ContextWindow>,
    /// Claude: the instruction files this invocation asked claude to read in
    /// place of its own CLAUDE.md discovery (`harness::claudemd`), as
    /// absolute paths, from the profile or, on a message, from the session's
    /// latest row; recorded as requested, like `context_window`. Empty when
    /// the profile named none; absent when the run had no `claudemd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claudemd: Option<Vec<String>>,
    /// The check this invocation's harness was admitted on
    /// (`harness::Admission`): one per `hrafnar` process, so every
    /// invocation of a launch carries the same. Absent on older rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<crate::harness::VersionCheck>,
    /// Claude: the version claude stated when it started
    /// (`harness::Served::reported_version`). Kept apart from the check, which
    /// it can differ from: claude was replaced in between, or a wrapper
    /// answers `--version` for another one than it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_version: Option<String>,
    /// The session's profile has `nested = "required"`: every row of it
    /// says so, and a message to it holds to it if any row or marker of
    /// the session does, so a row an older hrafnar wrote cannot lift it.
    /// Absent (false) otherwise and on older rows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested_required: bool,
    /// The launch's `--label`s, as given (`launches::Tags`). What a query
    /// counts this invocation under is `labels::Index::effective`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
    /// The Claude Code session at the entry to this hrafnar tree
    /// (`launches::Tags::claude_code_session`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_session: Option<String>,
    /// Which Claude Code agent sent this invocation's launch
    /// (`launches::Tags::caller`). Absent when not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<crate::callers::Caller>,
    /// When this invocation began: admitted to its launch, after any launch
    /// lock wait (`launches::Launch::attempt`). Absent on rows written before
    /// it was recorded. `epoch_secs` is when it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_epoch: Option<u64>,
    /// When this invocation last showed the model answering a request
    /// (`harness::ModelEvidence`): `{"at": EPOCH}`, or `{"at": null}` when it
    /// showed none. Absent on rows written before it was recorded, whose
    /// `epoch_secs` stands in for it. A present `null` reads as no evidence,
    /// never as legacy, so a damaged row cannot advance the clock.
    /// `query::Session::cache_clock` reads it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_warmth"
    )]
    pub warmth: Option<Warmth>,
    /// The provider refused this invocation (`harness::Blocked`): its kind,
    /// the harness's text, and when known its reset. Absent when it was not
    /// refused, and on rows written before the verdict was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<crate::harness::Blocked>,
}

/// Called only for a present field, so anything it reads is a new row.
fn deserialize_warmth<'de, D>(deserializer: D) -> std::result::Result<Option<Warmth>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let warmth: Option<Warmth> = Deserialize::deserialize(deserializer)?;
    Ok(Some(warmth.unwrap_or_default()))
}

/// One invocation's evidence of writing its session's prompt cache.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Warmth {
    #[serde(default)]
    pub at: Option<u64>,
}

/// Historical call sites use this name; there is only one wire representation.
pub type SessionRecord = SessionRow;

/// A row's prompt or response, read and not kept: a string, validated by the
/// same parse a `String` field gets, so a row decodes, or fails to and is
/// classified (`RowFault::of`), exactly as it would whole. Only a value cut
/// at an escape is copied, into the parser's scratch for that line, and
/// nothing outlives the line. Deliberately not `Serialize`: a row read this
/// way can never be written back, or published, as if its text were empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Elided;

impl<'de> Deserialize<'de> for Elided {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Discard;
        impl serde::de::Visitor<'_> for Discard {
            type Value = Elided;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_str<E>(self, _: &str) -> std::result::Result<Elided, E> {
                Ok(Elided)
            }
        }
        deserializer.deserialize_str(Discard)
    }
}

/// A row's prompt or response cut to its first line, at most
/// `FirstLine::CHARS` characters and `...` when cut: what a listing shows,
/// without the rest of the text held. Validated as `Elided` is, so a row
/// decodes or fails exactly as it would whole, and likewise not `Serialize`:
/// the cut text must never pass for the row's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstLine(String);

impl FirstLine {
    pub const CHARS: usize = 80;

    pub fn of(text: &str) -> Self {
        let line = text.lines().next().unwrap_or("");
        let mut chars = line.chars();
        let mut cut: String = chars.by_ref().take(Self::CHARS).collect();
        // One char past the limit says whether it was cut, without counting
        // the rest of a line that can run to the whole response.
        if chars.next().is_some() {
            cut.push_str("...");
        }
        Self(cut)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FirstLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for FirstLine {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Cut;
        impl serde::de::Visitor<'_> for Cut {
            type Value = FirstLine;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_str<E>(self, text: &str) -> std::result::Result<FirstLine, E> {
                Ok(FirstLine::of(text))
            }
        }
        deserializer.deserialize_str(Cut)
    }
}

impl<T> SessionRow<T> {
    /// The directory the run recorded its session under, when the row is one
    /// of `harness` and recorded it.
    pub fn harness_home(&self, harness: crate::harness::Harness) -> Option<&std::path::Path> {
        use crate::harness::Harness;
        match harness {
            Harness::Codex => self.codex_home.as_deref(),
            Harness::Claude => self.claude_config_dir.as_deref(),
            Harness::Agy => self.agy_dir.as_deref(),
            Harness::Grok => self.grok_home.as_deref(),
            Harness::Maki => self.maki_sessions_dir.as_deref(),
        }
    }
}

impl SessionRow {
    /// A row with every fact empty, for a record built from what little a
    /// panicked launch knew (`crate::launches`).
    pub fn blank() -> Self {
        Self {
            timestamp: crate::audit::chrono_now(),
            epoch_secs: Some(crate::harness::now_epoch_secs()),
            project: String::new(),
            hostname: crate::config::hostname().to_string(),
            audit_id: String::new(),
            harness: String::new(),
            archetype: String::new(),
            session_id: String::new(),
            kind: SessionKind::Run,
            profile_origin: None,
            model: None,
            effort: None,
            env_keys: Vec::new(),
            sandbox: None,
            harness_sandbox: None,
            writable_roots: Vec::new(),
            operator_prompt: String::new(),
            assembled_prompt: String::new(),
            response: None,
            error: None,
            hrafnar_version: env!("CARGO_PKG_VERSION").to_owned(),
            served_model: None,
            cost_usd: None,
            grok_trust: None,
            leftovers: None,
            digest: None,
            codex_home: None,
            claude_config_dir: None,
            agy_dir: None,
            maki_sessions_dir: None,
            grok_home: None,
            transcript_span: None,
            run_id: None,
            parent_run: None,
            launch: None,
            credential: None,
            auth_inputs: Default::default(),
            usage_ledger: None,
            prompt_cache_ttl: None,
            context_window: None,
            claudemd: None,
            harness_version: None,
            reported_version: None,
            nested_required: crate::broker::nested_required(),
            labels: std::collections::BTreeMap::new(),
            claude_code_session: None,
            caller: None,
            started_epoch: None,
            // What a panicked launch knew included no model evidence.
            warmth: Some(Warmth::default()),
            blocked: None,
        }
    }
}

fn deserialize_epoch_secs<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.filter(|epoch| *epoch != 0))
}

/// Whether any row of either sidecar log may name `session_id`, for binding
/// a fresh id (`crate::launches`). Strict where `read_all_in` is lenient: a
/// log it cannot read is an error, and a line that is no row counts by what it
/// may name (`Named`). Stops at the first such line: it runs under the
/// session's lock on every fresh run.
pub fn may_have_row(data: &crate::data::DataDir, session_id: &str) -> std::io::Result<bool> {
    for family in [
        crate::data::LogFamily::Public,
        crate::data::LogFamily::Private,
    ] {
        let Some(path) = data.sessions(family) else {
            continue;
        };
        let found = crate::fsutil::for_each_jsonl_line(&path, |_, line| {
            if !line.iter().all(u8::is_ascii_whitespace)
                && Named::of(line, "session_id").may_be(session_id)
            {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        });
        match found {
            Ok(std::ops::ControlFlow::Break(())) => return Ok(true),
            Ok(std::ops::ControlFlow::Continue(())) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// The rows of both session logs, and what kept any from being read. Pure:
/// it prints nothing, so a caller decides whether what it read informs a
/// decision worth reporting (`report_problems`).
pub struct LogRead<T = String> {
    pub rows: Vec<SessionRow<T>>,
    pub unread: Unread,
}

/// What a read of the logs left out. It travels with the rows
/// (`query::Snapshot`), so a reader can tell a session with no row from one
/// whose row it could not read, and a total from a lower bound.
#[derive(Default)]
pub struct Unread {
    /// At most one per log file, for a reader to report.
    pub problems: Vec<LogProblem>,
    lines: Vec<SkippedLine>,
}

impl Unread {
    /// Everything left out that may be about session `id`: the skipped lines
    /// that name it, those whose `session_id` reads before those cut short
    /// that merely contain it, then each log file that was not read at all,
    /// which could hold anything. A skipped line that names no session is not
    /// among them: it would put every session in doubt for as long as it
    /// stays.
    pub fn hiding(&self, id: &str) -> Vec<Hidden<'_>> {
        let exact = self.lines.iter().filter(
            |line| matches!(&line.names, LineNames::Json { session: Some(s), .. } if s == id),
        );
        let cut = self
            .lines
            .iter()
            .filter(|line| matches!(&line.names, LineNames::Raw(raw) if raw_may_name(raw, id)));
        let lines = exact.chain(cut).map(Hidden::Row);
        let files = self.problems.iter().filter_map(|p| match p {
            LogProblem::Unreadable { .. } => Some(Hidden::File(p)),
            LogProblem::SkippedLines { .. } => None,
        });
        lines.chain(files).collect()
    }
}

/// One line that did not read as a row.
pub struct SkippedLine {
    path: PathBuf,
    /// Physical, as in `LogProblem::SkippedLines`.
    number: usize,
    fault: RowFault,
    names: LineNames,
}

/// What a skipped session-log line names: the session for a session's
/// refusal, the run for `tree::Index`, so a run whose only record is a
/// damaged row is not reported as unrecorded.
enum LineNames {
    /// JSON: each id as a whole-value parse would read it, `None` where it
    /// is absent or not a string.
    Json {
        session: Option<String>,
        run: Option<String>,
    },
    /// Not JSON, such as a line cut short (`Named::Any`).
    Raw(Vec<u8>),
}

impl LineNames {
    /// Parses a cut line once: only a line that is JSON is read for its run.
    fn of(line: &[u8]) -> Self {
        let id = |named: Named| match named {
            Named::Id(id) => Some(id),
            _ => None,
        };
        match Named::of(line, "session_id") {
            Named::Any(raw) => Self::Raw(raw),
            session => Self::Json {
                session: id(session),
                run: id(Named::of(line, "run_id")),
            },
        }
    }
}

/// What `Unread::hiding` found.
pub enum Hidden<'a> {
    Row(&'a SkippedLine),
    /// Always `LogProblem::Unreadable`.
    File(&'a LogProblem),
}

impl fmt::Display for Hidden<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Row(line) => write!(
                f,
                "could not read line {} of {}: {}",
                line.number,
                one_line_path(&line.path),
                line.fault
            ),
            Self::File(problem) => problem.fmt(f),
        }
    }
}

/// Which id one field of a log line names, whether or not the line reads
/// as a row or audit entry: `session_id` of a session-log line, `run_id` of
/// either log's.
enum Named {
    Id(String),
    /// An object where the field is absent or null.
    Unset,
    /// Other JSON: not an object, or the field is not a string.
    Nothing,
    /// Not JSON, such as a line cut short: it may name any id whose quoted
    /// form appears in it (`raw_may_name`).
    Any(Vec<u8>),
}

impl Named {
    /// Reads only `key`: every other value is skipped unallocated, because
    /// `may_have_row` runs this over every line of the session log and the
    /// audit index over every audit line, and the prompts and response are
    /// most of a line's bytes. Classifies as a whole-line
    /// `serde_json::Value` parse would: a repeated key keeps its last value.
    fn of(line: &[u8], key: &'static str) -> Self {
        let mut de = serde_json::Deserializer::from_slice(line);
        let named = serde::Deserializer::deserialize_any(&mut de, NamedVisitor(key))
            .and_then(|named| de.end().map(|()| named));
        named.unwrap_or_else(|_| Self::Any(line.to_vec()))
    }

    fn may_be(&self, id: &str) -> bool {
        match self {
            Self::Id(named) => named == id,
            Self::Unset | Self::Nothing => false,
            Self::Any(line) => raw_may_name(line, id),
        }
    }
}

/// Whether a line that is not JSON may name `id`: its quoted form appears.
/// Inside a recorded prompt the quotes are escaped, so an id mentioned there
/// does not match.
fn raw_may_name(line: &[u8], id: &str) -> bool {
    let quoted = serde_json::Value::from(id).to_string();
    line.windows(quoted.len()).any(|w| w == quoted.as_bytes())
}

struct NamedVisitor(&'static str);

impl<'de> serde::de::Visitor<'de> for NamedVisitor {
    type Value = Named;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Named, A::Error> {
        use serde::de::IgnoredAny;
        let mut named = Named::Unset;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            if key == self.0 {
                // Last wins, as in a `Value` map.
                named = match map.next_value::<serde_json::Value>()? {
                    serde_json::Value::String(id) => Named::Id(id),
                    serde_json::Value::Null => Named::Unset,
                    _ => Named::Nothing,
                };
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(named)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Named, A::Error> {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(Named::Nothing)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Named, E> {
        Ok(Named::Nothing)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Named, E> {
        Ok(Named::Nothing)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Named, E> {
        Ok(Named::Nothing)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Named, E> {
        Ok(Named::Nothing)
    }
    fn visit_str<E>(self, _: &str) -> Result<Named, E> {
        Ok(Named::Nothing)
    }
    fn visit_unit<E>(self) -> Result<Named, E> {
        Ok(Named::Nothing)
    }
}

/// One log file that was not read whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogProblem {
    /// The file exists but could not be read at all.
    Unreadable { path: PathBuf, error: String },
    /// Lines that did not decode were left out; the rest were read. Line
    /// numbers are physical, blank lines counted, so an editor finds them.
    /// Shared by the session log and the audit log, so its text says
    /// "lines": a line that did not decode is not a row of either.
    SkippedLines {
        path: PathBuf,
        count: usize,
        first_line: usize,
        last_line: usize,
        first_fault: RowFault,
    },
}

/// Why a row did not decode, as a fixed category: serde's own message can
/// quote the row's values (a prompt among them), so it is never printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowFault {
    /// Not JSON, or JSON serde could not represent.
    NotJson,
    /// A field every row must carry was absent, named from `REQUIRED_FIELDS`.
    MissingField(&'static str),
    /// JSON, but not shaped like a row.
    WrongShape,
}

/// The fields of `SessionRow` without a default, under their on-disk names:
/// the only names `RowFault::MissingField` may carry. serde names a missing
/// field from the struct's own static names, never from input, and the
/// match against this list keeps the output independent of the error text.
const REQUIRED_FIELDS: [&str; 10] = [
    "timestamp",
    "project",
    "hostname",
    "audit_id",
    "provider",
    "archetype",
    "session_id",
    "operator_prompt",
    "assembled_prompt",
    "hrafnar_version",
];

impl RowFault {
    fn of(error: &serde_json::Error) -> Self {
        use serde_json::error::Category;
        match error.classify() {
            Category::Syntax | Category::Eof | Category::Io => Self::NotJson,
            Category::Data => {
                let text = error.to_string();
                REQUIRED_FIELDS
                    .into_iter()
                    .find(|name| text.starts_with(&format!("missing field `{name}`")))
                    .map_or(Self::WrongShape, Self::MissingField)
            }
        }
    }
}

impl fmt::Display for RowFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotJson => f.write_str("could not parse as JSON"),
            Self::MissingField(name) => write!(f, "missing field `{name}`"),
            // Shared by both logs, so it names neither's format.
            Self::WrongShape => f.write_str("does not match its log's format"),
        }
    }
}

impl fmt::Display for LogProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable { path, error } => {
                write!(f, "could not read {}: {error}", one_line_path(path))
            }
            Self::SkippedLines {
                path,
                count,
                first_line,
                last_line,
                first_fault,
            } => {
                let path = one_line_path(path);
                if *count == 1 {
                    write!(
                        f,
                        "skipped 1 unreadable line of {path} (line {first_line}: {first_fault})"
                    )
                } else {
                    write!(
                        f,
                        "skipped {count} unreadable lines of {path} (lines {first_line} to {last_line}; the first: {first_fault})"
                    )
                }
            }
        }
    }
}

/// A path on one line, absolute so the operator can open it from anywhere:
/// control characters and backslashes escaped, so a data directory named
/// with a line break can neither split the warning nor read the same as one
/// named with a literal backslash.
fn one_line_path(path: &Path) -> String {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    path.display()
        .to_string()
        .chars()
        .flat_map(|c| -> Box<dyn Iterator<Item = char>> {
            if c.is_control() || c == '\\' {
                Box::new(c.escape_default())
            } else {
                Box::new(std::iter::once(c))
            }
        })
        .collect()
}

/// Print each problem that differs from the last one printed for the same
/// file in this process, one line per file. A command can read the log more
/// than once (`hrafnar message` rereads under its own claim), and each read
/// that informs a decision reports: the same summary is printed once, and a
/// changed one, such as a row damaged between the reads, is printed again.
/// Counts from two reads are never added.
pub fn report_problems(problems: &[LogProblem]) {
    static PRINTED: std::sync::Mutex<BTreeMap<PathBuf, String>> =
        std::sync::Mutex::new(BTreeMap::new());
    let Ok(mut printed) = PRINTED.lock() else {
        return;
    };
    for problem in problems {
        let (LogProblem::Unreadable { path, .. } | LogProblem::SkippedLines { path, .. }) = problem;
        let line = problem.to_string();
        if printed.get(path) == Some(&line) {
            continue;
        }
        errln!("warning: {line}");
        printed.insert(path.clone(), line);
    }
}

/// Both logs, with their problems reported (`report_problems`): the read
/// for any caller whose output or decision rests on the rows.
pub fn read_all_in(data: &crate::data::DataDir) -> Vec<SessionRecord> {
    let read = read_log_in(data);
    report_problems(&read.unread.problems);
    read.rows
}

/// Both logs, reporting nothing: for a read whose result may not matter,
/// such as the launch's check for a waiting message. `T` is `String` or
/// `Elided` (`SessionRow`); either decodes and skips the same lines.
pub fn read_log_in<T: serde::de::DeserializeOwned>(data: &crate::data::DataDir) -> LogRead<T> {
    let mut rows = Vec::new();
    let mut unread = Unread::default();
    for family in [
        crate::data::LogFamily::Public,
        crate::data::LogFamily::Private,
    ] {
        let path = match data.sessions(family) {
            Some(p) => p,
            None => continue,
        };
        // A file that fails part way is unread as a whole: nothing taken
        // from its lines stays behind to pass for what it holds.
        let (rows_before, lines_before) = (rows.len(), unread.lines.len());
        let mut skipped: Option<(usize, usize, usize, RowFault)> = None;
        let read = crate::fsutil::for_each_jsonl_line(&path, |number, line| {
            if line.iter().all(u8::is_ascii_whitespace) {
                return std::ops::ControlFlow::Continue(());
            }
            match serde_json::from_slice::<SessionRow<T>>(line) {
                Ok(r) => rows.push(r),
                Err(e) => {
                    let fault = RowFault::of(&e);
                    unread.lines.push(SkippedLine {
                        path: path.clone(),
                        number,
                        fault,
                        names: LineNames::of(line),
                    });
                    match &mut skipped {
                        Some((count, _, last, _)) => {
                            *count += 1;
                            *last = number;
                        }
                        None => skipped = Some((1, number, number, fault)),
                    }
                }
            }
            std::ops::ControlFlow::Continue(())
        });
        match read {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                rows.truncate(rows_before);
                unread.lines.truncate(lines_before);
                unread.problems.push(LogProblem::Unreadable {
                    path,
                    error: e.to_string(),
                });
                continue;
            }
        }
        if let Some((count, first_line, last_line, first_fault)) = skipped {
            unread.problems.push(LogProblem::SkippedLines {
                path,
                count,
                first_line,
                last_line,
                first_fault,
            });
        }
    }
    LogRead { rows, unread }
}

/// Compact elapsed time for session listings, with second precision below a minute.
pub fn format_age(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m");
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    if hours < 24 {
        if rem_mins == 0 {
            return format!("{hours}h");
        }
        return format!("{hours}h{rem_mins}m");
    }
    let days = hours / 24;
    format!("{days}d")
}

/// Append a complete row. Success means the sidecar append completed; an audit
/// append is an independent obligation and cannot stand in for this result.
pub(crate) fn append(
    data: &crate::data::DataDir,
    scope: &crate::data::LogScope,
    entry: &SessionRow,
) -> bool {
    let path = match data.sessions(scope.family()) {
        Some(p) => p,
        None => {
            errln!("warning: could not determine sessions log path (HOME not set)");
            return false;
        }
    };
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        errln!("warning: failed to create sessions log dir: {e}");
        return false;
    }

    let line = match serde_json::to_string(&entry) {
        Ok(json) => json,
        Err(e) => {
            errln!("warning: failed to serialize session entry: {e}");
            return false;
        }
    };

    match crate::fsutil::append_jsonl(&path, line.as_bytes()) {
        Ok(()) => true,
        Err(e) => {
            errln!("warning: failed to append session entry: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subminute_age_shows_elapsed_seconds() {
        assert_eq!(format_age(0), "0s");
        assert_eq!(format_age(12), "12s");
        assert_eq!(format_age(59), "59s");
    }

    fn minimal_row() -> serde_json::Map<String, serde_json::Value> {
        let row = serde_json::json!({
            "timestamp": "t", "project": "/p", "hostname": "h", "audit_id": "a",
            "provider": "codex", "archetype": "bare", "session_id": "s",
            "operator_prompt": "p", "assembled_prompt": "p", "hrafnar_version": "0",
        });
        let serde_json::Value::Object(row) = row else {
            unreachable!("an object literal")
        };
        row
    }

    #[test]
    fn every_required_field_is_named_when_missing_and_nothing_else_is() {
        let full = minimal_row();
        assert!(serde_json::from_value::<SessionRow>(full.clone().into()).is_ok());
        assert_eq!(full.len(), REQUIRED_FIELDS.len(), "the list is every key");
        let fault = |result: serde_json::Result<SessionRow>| match result {
            Ok(_) => panic!("the row decoded"),
            Err(error) => RowFault::of(&error),
        };
        for name in REQUIRED_FIELDS {
            let mut row = full.clone();
            row.remove(name);
            assert_eq!(
                fault(serde_json::from_value(row.into())),
                RowFault::MissingField(name)
            );
        }
        // A wrong type quotes the value in serde's message; the category
        // does not.
        let mut row = full;
        row.insert("epoch_secs".into(), "secret prompt text".into());
        assert_eq!(
            fault(serde_json::from_value(row.into())),
            RowFault::WrongShape
        );
        assert_eq!(
            fault(serde_json::from_slice(b"{not json")),
            RowFault::NotJson
        );
    }

    #[test]
    fn unreadable_rows_are_summarised_per_file_by_physical_line() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let path = data
            .sessions(crate::data::LogFamily::Public)
            .expect("log path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("data dir");
        let good = serde_json::Value::Object(minimal_row()).to_string();
        // A row from before the rename reads as any other.
        let mut renamed = minimal_row();
        renamed.remove("hrafnar_version");
        renamed.insert("review_version".into(), "0.0.9".into());
        let renamed = serde_json::Value::Object(renamed).to_string();
        let mut broken = minimal_row();
        broken.remove("hrafnar_version");
        let broken = serde_json::Value::Object(broken).to_string();
        // Line 2 is blank and still counted, so the editor line numbers hold.
        let content = format!("{broken}\n\n{good}\n{broken}\n{{not json\n{good}\n{renamed}\n");
        std::fs::write(&path, content).expect("write log");
        let read = read_log_in::<String>(&data);
        assert_eq!(read.rows.len(), 3);
        assert_eq!(read.rows[2].hrafnar_version, "0.0.9");
        assert_eq!(
            read.unread.problems,
            [LogProblem::SkippedLines {
                path: path.clone(),
                count: 3,
                first_line: 1,
                last_line: 5,
                first_fault: RowFault::MissingField("hrafnar_version"),
            }]
        );
        assert_eq!(
            read.unread.problems[0].to_string(),
            format!(
                "skipped 3 unreadable lines of {} (lines 1 to 5; the first: missing field `hrafnar_version`)",
                path.display()
            )
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The one-field reader names a line exactly as a whole-line `Value`
    /// parse would.
    #[test]
    fn a_line_names_what_a_whole_value_parse_would() {
        fn by_value(line: &[u8]) -> Option<String> {
            let value = serde_json::from_slice::<serde_json::Value>(line).ok()?;
            Some(match value.as_object() {
                None => "nothing".into(),
                Some(map) => match map.get("session_id") {
                    None | Some(serde_json::Value::Null) => "unset".into(),
                    Some(serde_json::Value::String(id)) => format!("id {id}"),
                    Some(_) => "nothing".into(),
                },
            })
        }
        for line in [
            r#"{"session_id":"a","operator_prompt":"x \"b\" y","n":[1,{"k":null}]}"#,
            r#"{"session_id":"\u0061\n"}"#,
            r#"{"session_id":"a","session_id":"b"}"#,
            r#"{"session_id":"a","session_id":null}"#,
            r#"{"session_id":7}"#,
            r#"{"other":"a"}"#,
            r#"["a"]"#,
            r#""a""#,
            "12",
            "true",
            "null",
            r#"{"session_id":"a"} junk"#,
            r#"{"session_id":"a","#,
        ] {
            let got = match Named::of(line.as_bytes(), "session_id") {
                Named::Id(id) => Some(format!("id {id}")),
                Named::Unset => Some("unset".into()),
                Named::Nothing => Some("nothing".into()),
                Named::Any(_) => None,
            };
            assert_eq!(got, by_value(line.as_bytes()), "{line}");
        }
    }

    /// A row read without its text decodes, or fails to with the same fault,
    /// exactly as the whole row does.
    #[test]
    fn an_elided_row_reads_and_fails_as_the_whole_row_does() {
        fn outcome<T: serde::de::DeserializeOwned>(line: &[u8]) -> Result<(), RowFault> {
            serde_json::from_slice::<SessionRow<T>>(line)
                .map(drop)
                .map_err(|e| RowFault::of(&e))
        }
        let with = |key: &str, raw: &str| {
            let mut row = minimal_row();
            row.remove(key);
            let row = serde_json::Value::Object(row).to_string();
            let cut = row.len() - 1;
            format!("{},\"{key}\":{raw}}}", &row[..cut]).into_bytes()
        };
        let without = |key: &str| {
            let mut row = minimal_row();
            row.remove(key);
            serde_json::Value::Object(row).to_string().into_bytes()
        };
        let mut lines = vec![
            serde_json::Value::Object(minimal_row())
                .to_string()
                .into_bytes(),
            without("operator_prompt"),
            without("assembled_prompt"),
            without("response"),
            b"{not json".to_vec(),
        ];
        for key in ["operator_prompt", "assembled_prompt", "response"] {
            for raw in [
                r#""plain""#,
                r#""escaped \"quote\" and \n line \u00e9""#,
                r#""\ud83d\ude00""#,
                r#""lone \ud800 surrogate""#,
                r#""trailing \udc00 surrogate""#,
                r#""bad \x escape""#,
                "\"raw \u{1} control\"",
                "null",
                "7",
                "[\"a\"]",
                "{\"a\":1}",
                r#""cut"#,
            ] {
                lines.push(with(key, raw));
            }
        }
        let mut invalid_utf8 = with("operator_prompt", r#""ab""#);
        let at = invalid_utf8.len() - 4;
        invalid_utf8[at] = 0xff;
        lines.push(invalid_utf8);
        for line in lines {
            assert_eq!(
                outcome::<Elided>(&line),
                outcome::<String>(&line),
                "{}",
                String::from_utf8_lossy(&line)
            );
            assert_eq!(
                outcome::<FirstLine>(&line),
                outcome::<String>(&line),
                "{}",
                String::from_utf8_lossy(&line)
            );
        }
    }

    #[test]
    fn a_first_line_keeps_the_first_line_cut_to_its_limit() {
        assert_eq!(FirstLine::of("one\ntwo").as_str(), "one");
        assert_eq!(FirstLine::of("").as_str(), "");
        let exact = "é".repeat(FirstLine::CHARS);
        assert_eq!(FirstLine::of(&exact).as_str(), exact);
        let long = format!("{exact}x\nmore");
        assert_eq!(FirstLine::of(&long).as_str(), format!("{exact}..."));
    }

    #[test]
    fn what_was_left_out_hides_only_the_sessions_it_may_name() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = crate::data::DataDir::at(root.clone());
        let path = data
            .sessions(crate::data::LogFamily::Public)
            .expect("log path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("data dir");
        let good = serde_json::Value::Object(minimal_row()).to_string();
        let mut broken = minimal_row();
        broken.remove("hrafnar_version");
        broken.insert("session_id".into(), "damaged".into());
        broken.insert("operator_prompt".into(), "see \"mentioned\"".into());
        let broken = serde_json::Value::Object(broken).to_string();
        let cut = r#"{"session_id":"cut","operator_prompt":"see \"mentioned\" and"#;
        let nameless = r#"{"project":"/p"}"#;
        std::fs::write(&path, format!("{good}\n{broken}\n{cut}\n{nameless}\n")).expect("write");
        let snapshot = query::Snapshot::read_quiet_in(&data);
        assert!(snapshot.find("s").is_some() && snapshot.hidden("s").is_none());
        let shown = |id: &str| snapshot.hidden(id).map(|e| e.to_string());
        let damaged = shown("damaged").expect("named by a damaged row");
        assert!(
            damaged.contains(&format!(
                "line 2 of {}: missing field `hrafnar_version`",
                path.display()
            )),
            "{damaged}"
        );
        assert!(shown("cut").expect("named").contains("line 3 of"));
        assert!(shown("mentioned").is_none(), "only in a prompt");
        assert!(
            snapshot
                .missing("other")
                .to_string()
                .starts_with("no record of session other")
        );
        for (id, named) in [
            ("s", true),
            ("damaged", true),
            ("cut", true),
            ("other", false),
        ] {
            assert_eq!(may_have_row(&data, id).expect("read"), named, "{id}");
        }
        // A whole file that cannot be read could hold any session.
        let private = data
            .sessions(crate::data::LogFamily::Private)
            .expect("log path");
        std::fs::create_dir_all(&private).expect("a directory in its place");
        let snapshot = query::Snapshot::read_quiet_in(&data);
        let unknown = snapshot.missing("other").to_string();
        assert!(
            unknown.contains("unknown") && unknown.contains("Restore access"),
            "{unknown}"
        );
        assert!(may_have_row(&data, "other").is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_path_with_a_line_break_stays_on_one_line() {
        let shown = |path: &str| {
            LogProblem::Unreadable {
                path: PathBuf::from(path),
                error: "denied".into(),
            }
            .to_string()
        };
        assert_eq!(
            shown("/data\ndir/sessions.jsonl"),
            r"could not read /data\ndir/sessions.jsonl: denied"
        );
        assert_eq!(
            shown(r"/data\ndir/sessions.jsonl"),
            r"could not read /data\\ndir/sessions.jsonl: denied",
            "a literal backslash reads differently from a line break"
        );
        assert!(
            shown("relative/sessions.jsonl").starts_with("could not read /"),
            "a relative data directory is shown resolved"
        );
    }
}

#[cfg(test)]
mod compatibility_tests {
    use super::*;
    #[test]
    fn historical_rows_round_trip_without_gaining_execution_authority() {
        let legacy = serde_json::json!({
            "timestamp": "t", "project": "/p", "hostname": "h", "audit_id": "opaque / id",
            "provider": "codex", "archetype": "bare", "session_id": "../historical",
            "model": "requested", "operator_prompt": "operator", "assembled_prompt": "assembled",
            "hrafnar_version": "0.1", "served_model": "served-build", "cost_usd": 1.25,
            "grok_trust": "/trusted", "kind": "future-kind",
        });
        let mut row: SessionRow = serde_json::from_value(legacy).expect("historical row");
        assert_eq!(row.epoch_secs, None);
        assert!(crate::harness::SessionId::parse(&row.session_id).is_err());
        let inherited = crate::harness::InheritedSettings::from_record(
            Some(&row),
            crate::harness::Harness::Codex,
        );
        assert_eq!(inherited.model.as_deref(), Some("requested"));
        assert_eq!(row.served_model.as_deref(), Some("served-build"));
        row.profile_origin = Some(crate::harness::ProfileOrigin {
            layer: "local".into(),
            table: "[codex.read]".into(),
        });
        let value = serde_json::to_value(&row).expect("serialize same representation");
        let restored: SessionRow = serde_json::from_value(value).expect("reread row");
        assert_eq!(restored.kind, SessionKind::Other("future-kind".into()));
        assert_eq!(restored.profile_origin, row.profile_origin);
        assert_eq!(restored.cost_usd, Some(1.25));
        assert_eq!(restored.grok_trust.as_deref(), Some("/trusted"));
        assert_eq!(restored.audit_id, "opaque / id");
        row.epoch_secs = Some(0);
        let zero: SessionRow = serde_json::from_value(serde_json::to_value(row).expect("zero row"))
            .expect("read zero");
        assert_eq!(zero.epoch_secs, None);
    }

    /// A row from before the verdict has none and writes none back; a
    /// verdict survives the round trip, flat, with its reset only when both
    /// halves were recorded, and a key a newer build adds is ignored.
    #[test]
    fn a_blocked_verdict_round_trips_and_older_rows_have_none() {
        use crate::harness::{Basis, BlockKind, Blocked, Reset};
        let legacy = serde_json::json!({
            "timestamp": "t", "project": "/p", "hostname": "h", "audit_id": "a",
            "provider": "claude", "archetype": "bare", "session_id": "s",
            "operator_prompt": "o", "assembled_prompt": "a", "hrafnar_version": "0.1",
        });
        let row: SessionRow = serde_json::from_value(legacy.clone()).expect("legacy row");
        assert_eq!(row.blocked, None);
        let written = serde_json::to_value(&row).expect("serialize");
        assert!(written.get("blocked").is_none(), "{written}");

        let mut with = legacy.clone();
        with["blocked"] = serde_json::json!({
            "kind": "quota", "text": "limit", "resets_at": 100, "basis": "estimated",
            "a_later_key": true,
        });
        let row: SessionRow = serde_json::from_value(with).expect("blocked row");
        let quota = Blocked {
            auth_reason: None,
            kind: BlockKind::Quota,
            text: "limit".into(),
            reset: Some(Reset {
                at: 100,
                basis: Basis::Estimated,
            }),
        };
        assert_eq!(row.blocked.as_ref(), Some(&quota));
        let written = serde_json::to_value(&row).expect("serialize");
        assert_eq!(
            written["blocked"],
            serde_json::json!({
                "kind": "quota", "text": "limit", "resets_at": 100, "basis": "estimated",
            })
        );

        for partial in [
            serde_json::json!({"kind": "auth", "text": "t"}),
            serde_json::json!({"kind": "auth", "text": "t", "resets_at": 5}),
            serde_json::json!({"kind": "auth", "text": "t", "basis": "exact"}),
            serde_json::json!({"kind": "auth", "text": "t", "resets_at": null, "basis": null}),
        ] {
            let mut with = legacy.clone();
            with["blocked"] = partial.clone();
            let row: SessionRow = serde_json::from_value(with).expect("partial reset");
            let blocked = row.blocked.expect("verdict kept");
            assert_eq!(blocked.reset, None, "{partial}");
            let written = serde_json::to_value(&blocked).expect("serialize");
            assert_eq!(written, serde_json::json!({"kind": "auth", "text": "t"}));
        }
    }
}
