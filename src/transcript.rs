//! Codex on-disk transcript forensics.
//!
//! Codex writes a rollout transcript per session under `$CODEX_HOME/sessions`
//! (default `~/.codex/sessions`), named `rollout-<ts>-<session_id>.jsonl`. It
//! carries the same turn events as the `--json` stream plus tool calls, and it
//! survives a frozen/halted stream. `codex archive` moves it, flat, to
//! `$CODEX_HOME/archived_sessions`, and codex can compress one it has not
//! touched for a while to `.jsonl.zst`, back to the plain file before it next
//! appends. When a fresh codex run ends without a clean
//! capture, we read this to say how far it got: whether the turn completed, its
//! last event, and a terminal `function_call` with no matching output (the tool
//! that was running when it died).
//!
//! A session can have more than one rollout: a copy, a restored backup, or one
//! codex made itself. Its `thread/revert` keeps the thread id and goes on in a
//! new file, `rollout-<ts>-<session_id>_<rollout_id>.jsonl`, that holds only
//! what follows the point reverted to, and leaves the old file as it was. Which
//! one is current is in codex's state database, which hrafnar does not read, so
//! the search reports them all (`find_codex_transcript`).
//!
//! A rollout is one file whichever of its two forms is on disk: both are found
//! under one name, read as the same bytes (`read_transcript`), and have one
//! `identity`, so offsets and digests taken on one hold on the other.
//!
//! Discovery accepts a file only when its first record, capped at 1 MiB, is
//! `session_meta` whose `payload.id` or legacy `payload.session_id` matches the
//! requested id; both must be strings, and must agree when both are present.
//! That verifies identity at discovery, not the authenticity of the content or
//! that the file is not replaced later. `Scope::From` is the only scope that
//! authorizes watchdog monitoring, and an offset past EOF yields no evidence.

use std::{
    ffi::CStr,
    fmt, io,
    io::{BufRead, Read},
    os::unix::ffi::OsStrExt,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

/// A tool call with no matching output in the Codex rollout.
#[derive(Clone)]
pub struct InFlightTool {
    pub call_id: Option<String>,
    pub name: String,
    pub arguments: String,
}

impl fmt::Display for InFlightTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ", self.name)?;
        let mut chars = self.arguments.chars();
        for _ in 0..200 {
            let Some(ch) = chars.next() else {
                return Ok(());
            };
            write!(f, "{ch}")?;
        }
        if chars.next().is_some() {
            f.write_str("...")?;
        }
        Ok(())
    }
}

/// Physical event kind, open to future Codex event names. Display is only the
/// historical diagnostic projection; it is not a parser or a closed vocabulary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventKind {
    pub top: Option<String>,
    pub payload: Option<String>,
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}",
            self.top.as_deref().unwrap_or("?"),
            self.payload.as_deref().unwrap_or("?")
        )
    }
}

/// Byte boundary measured before a launch, not a timestamp or a turn number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RolloutOffset(pub u64);

/// Authority to attribute rollout bytes. WholeFile is for session inspection;
/// an unknown launch baseline must never become permission to read old turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    WholeFile,
    From(RolloutOffset),
    Untrusted,
}

impl Scope {
    pub fn bytes(self, bytes: &[u8]) -> &[u8] {
        match self {
            Self::WholeFile => bytes,
            Self::Untrusted => &[],
            Self::From(RolloutOffset(offset)) => match usize::try_from(offset) {
                Ok(offset) if offset <= bytes.len() => &bytes[offset..],
                _ => &[],
            },
        }
    }
}

pub struct TranscriptSummary {
    pub path: PathBuf,
    /// A `task_complete` event was seen (codex reported the turn done).
    pub task_complete: bool,
    /// `type/payload.type` of the final transcript event.
    pub last_event: Option<EventKind>,
    /// The last tool call with no matching output.
    pub last_in_flight_tool: Option<InFlightTool>,
    /// The last `final_answer`-phase agent message this turn, if any. codex
    /// tags interim progress notes `phase="commentary"` and the real report
    /// `phase="final_answer"`. When a shutdown-exit truncates the `--json`
    /// stream and `-o` file (captured=false) but the rollout still reached the
    /// answer, this is the authoritative response to recover. `None` means the
    /// turn ended without emitting a final answer (e.g. it stopped on a tool).
    pub final_answer: Option<String>,
}

/// Resolve the Codex home as the child sees it. Relative paths are based on
/// the harness working directory, not the caller's current directory.
pub(crate) fn codex_home(
    override_home: Option<&str>,
    home_override: Option<&str>,
    working_dir: &Path,
) -> Option<PathBuf> {
    use std::ffi::OsStr;
    // Read as codex reads them, so the search goes where codex wrote:
    // CODEX_HOME as UTF-8 only (codex's home-dir crate uses `env::var().ok()`,
    // so a non-UTF-8 value is unset to it), HOME natively, as `dirs` does.
    // The passwd fallback uses the effective uid where `dirs` uses the real
    // one; they differ only under setuid, which hrafnar never runs as.
    let override_home = override_home.map(OsStr::new);
    let code_home = if override_home.is_some() {
        None
    } else {
        std::env::var("CODEX_HOME")
            .ok()
            .map(std::ffi::OsString::from)
    };
    let home = std::env::var_os("HOME");
    let effective_home = home_override.map(OsStr::new).or(home.as_deref());
    let needs_passwd_home = override_home.is_none_or(OsStr::is_empty)
        && code_home.as_deref().is_none_or(OsStr::is_empty)
        && effective_home.is_none_or(OsStr::is_empty);
    let passwd_home = needs_passwd_home.then(home_directory_from_passwd).flatten();
    resolve_codex_home(
        override_home,
        code_home.as_deref(),
        effective_home,
        passwd_home.as_deref(),
        working_dir,
    )
}

fn resolve_codex_home(
    override_home: Option<&std::ffi::OsStr>,
    code_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
    passwd_home: Option<&Path>,
    working_dir: &Path,
) -> Option<PathBuf> {
    let configured = override_home
        .filter(|dir| !dir.is_empty())
        .or_else(|| code_home.filter(|dir| !dir.is_empty()));
    let home_dir = home
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| passwd_home.map(Path::to_path_buf));
    let (path, default) = match configured {
        Some(dir) => (PathBuf::from(dir), false),
        None => (home_dir?.join(".codex"), true),
    };
    let path = if path.is_absolute() {
        path
    } else if working_dir.is_absolute() {
        working_dir.join(path)
    } else {
        std::env::current_dir().ok()?.join(working_dir).join(path)
    };
    // Codex normalizes its default home lexically (`..` pops a component
    // without following a symlink), so the spelling it opens can differ from
    // the one the filesystem would resolve; an explicit CODEX_HOME it
    // canonicalizes instead, which opening the given spelling matches.
    Some(if default {
        normalize_lexically(&path)
    } else {
        path
    })
}

/// `.` dropped and `..` popping the previous component, without touching
/// the filesystem, as codex's `absolutize` does.
fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

/// The claude config directory of a claude run from this process:
/// `CLAUDE_CONFIG_DIR`, else `HOME/.claude`, a relative result based on the
/// harness working directory. No profile env reaches either variable
/// (`harness::home`). Claude keeps its session transcripts under `projects/`
/// there.
pub(crate) fn claude_config_dir(working_dir: &Path) -> Option<PathBuf> {
    // Claude is Node, which decodes its environment as UTF-8: a set value
    // that is not UTF-8 reaches it altered, so where it wrote is not known
    // and the directory is unresolved. Never treated as unset, which would
    // send the search to the passwd home instead. (Launching such a claude
    // is refused: `harness::claude_compat::refuse_config_dir_in`.)
    let var = |name: &str| -> Result<Option<String>, ()> {
        let value = match std::env::var_os(name) {
            None => return Ok(None),
            Some(value) => value.into_string().map_err(|_| ())?,
        };
        Ok(Some(value).filter(|v| !v.is_empty()))
    };
    let path = match var("CLAUDE_CONFIG_DIR").ok()? {
        Some(dir) => PathBuf::from(dir),
        None => var("HOME")
            .ok()?
            .map(PathBuf::from)
            .or_else(home_directory_from_passwd)?
            .join(".claude"),
    };
    if path.is_absolute() {
        Some(path)
    } else if working_dir.is_absolute() {
        Some(working_dir.join(path))
    } else {
        Some(std::env::current_dir().ok()?.join(working_dir).join(path))
    }
}

/// agy's data directory as the child sees it: `.gemini/antigravity-cli` under
/// `HOME`, taken from the run's env before the inherited one, a relative
/// one based on the harness working directory. (A profile cannot set it:
/// `harness::home`.) No other variable moves it
/// (`reference/agy.md`, "Transcript"). What agy does without a `HOME` is not
/// known, so an unset or empty one leaves the directory unresolved, never
/// guessed from the user database.
pub(crate) fn agy_dir(
    profile_env: Option<&std::collections::BTreeMap<String, String>>,
    working_dir: &Path,
) -> Option<PathBuf> {
    let home = match profile_env.and_then(|env| env.get("HOME")) {
        Some(home) => std::ffi::OsString::from(home),
        None => std::env::var_os("HOME")?,
    };
    if home.is_empty() {
        return None;
    }
    let dir = Path::new(&home).join(".gemini/antigravity-cli");
    if dir.is_absolute() {
        Some(dir)
    } else if working_dir.is_absolute() {
        Some(working_dir.join(dir))
    } else {
        Some(std::env::current_dir().ok()?.join(working_dir).join(dir))
    }
}

/// The transcript of an agy conversation under agy's data directory. agy
/// keeps two: `transcript.jsonl` beside this one holds the same steps with
/// long content cut, so only the full one is ever read.
pub(crate) fn find_agy_transcript(dir: Option<&Path>, session_id: &str) -> Located {
    let Ok(id) = crate::harness::SessionId::parse(session_id) else {
        return Located::Absent;
    };
    let Some(dir) = dir else {
        return Located::UnknownHome;
    };
    let path = dir
        .join("brain")
        .join(id.as_str())
        .join(".system_generated/logs/transcript_full.jsonl");
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => Located::Found(path),
        Ok(_) => Located::Absent,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Located::Absent,
        Err(e) => Located::Incomplete {
            seen: None,
            failures: vec![format!("{}: {e}", path.display())],
        },
    }
}

/// Whether agy's data directory holds the conversation: its database, which a
/// resume reads, or its transcript.
pub(crate) fn agy_conversation_exists(dir: &Path, session_id: &str) -> bool {
    let Ok(id) = crate::harness::SessionId::parse(session_id) else {
        return false;
    };
    dir.join("conversations")
        .join(format!("{}.db", id.as_str()))
        .is_file()
        || matches!(
            find_agy_transcript(Some(dir), session_id),
            Located::Found(_)
        )
}

/// Where a session's transcript is, as far as a search can say. Whether the
/// file found can then be read is the reader's to find out.
#[derive(Debug)]
pub enum Located {
    Found(PathBuf),
    Absent,
    /// The session under more than one location: the distinct ones observed,
    /// which a failed part of the search may leave short of all of them.
    Ambiguous(Vec<PathBuf>),
    /// Part of the search failed, or a harness directory it should have
    /// covered could not be resolved, so neither absence nor uniqueness
    /// holds. `seen` is the one location the rest of the search found, if
    /// any; each failure names the path or directory it concerns.
    Incomplete {
        seen: Option<PathBuf>,
        failures: Vec<String>,
    },
    UnknownHome,
}

impl Located {
    /// The verdict from everything a search observed: every distinct
    /// location, and every part of it that failed. Two locations are
    /// ambiguous whatever else failed; otherwise a failure leaves the search
    /// incomplete, and only clean misses are absent.
    pub(crate) fn decide(mut found: Vec<PathBuf>, failures: Vec<String>) -> Self {
        found.sort();
        found.dedup();
        if found.len() > 1 {
            return Self::Ambiguous(found);
        }
        match (found.pop(), failures.is_empty()) {
            (Some(path), true) => Self::Found(path),
            (None, true) => Self::Absent,
            (seen, false) => Self::Incomplete { seen, failures },
        }
    }

    /// The file a codex run takes for its own session, or why there is none.
    ///
    /// Laxer than a reader of the whole transcript, which takes only `Found`:
    /// it has nothing but uniqueness to keep it from showing a stale copy. A
    /// run reads only the bytes appended while it runs (`Scope::From`), so if
    /// the part of the search that failed hides the live file, the one seen
    /// does not grow and yields nothing, never an earlier turn's answer. One
    /// unreadable directory therefore does not cost every run on the host its
    /// recovery. Of several files nothing says which codex will append to.
    pub(crate) fn for_run(self) -> Result<PathBuf, String> {
        match self {
            Self::Found(path)
            | Self::Incomplete {
                seen: Some(path), ..
            } => Ok(path),
            Self::Ambiguous(paths) => Err(format!(
                "the session has more than one rollout ({})",
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Self::Absent => Err("the rollout was not found".to_owned()),
            Self::Incomplete {
                seen: None,
                failures,
            } => Err(format!(
                "the rollout search could not finish ({})",
                failures.join("; ")
            )),
            Self::UnknownHome => Err("Codex home is unknown".to_owned()),
        }
    }
}

/// Find `<config>/projects/<any>/<SESSION>.jsonl`. Claude names the project
/// directory after the launch cwd with its own mangling, which is not ours
/// to reproduce, so every project directory is checked; the session id is a
/// uuid, so more than one hit is not expected and is reported as such.
pub(crate) fn find_claude_transcript(config: Option<&Path>, session_id: &str) -> Located {
    find_claude_session(config, session_id, false)
}

/// Like `find_claude_transcript`, but a project directory also holds the
/// session when it has the session's subagent directory
/// (`claude_subagents_dir`) and no main file: a session whose main
/// transcript is gone while its subagent streams survive. `Found` is then the
/// main transcript's path whether or not the file exists, so the subagents
/// directory, and a continuation token bound to that path, are the same as
/// when it did. Each project directory counts once, so a main file and its
/// own subagents are one hit, and a main file in one project with subagents
/// in another are two.
pub(crate) fn find_claude_session_streams(config: Option<&Path>, session_id: &str) -> Located {
    find_claude_session(config, session_id, true)
}

fn find_claude_session(config: Option<&Path>, session_id: &str, streams: bool) -> Located {
    let Ok(id) = crate::harness::SessionId::parse(session_id) else {
        return Located::Absent;
    };
    let Some(config) = config else {
        return Located::UnknownHome;
    };
    let file = format!("{}.jsonl", id.as_str());
    let projects = config.join("projects");
    let entries = match std::fs::read_dir(&projects) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Located::Absent,
        Err(e) => {
            return Located::Incomplete {
                seen: None,
                failures: vec![format!("{}: {e}", projects.display())],
            };
        }
    };
    // Every hit and every failure is kept to the end: a failure part way
    // through must neither discard a hit already seen nor stop the scan
    // before a second copy.
    let mut found = Vec::new();
    let mut failures = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                failures.push(format!("{}: {e}", projects.display()));
                continue;
            }
        };
        let candidate = entry.path().join(&file);
        // Followed through symlinks, as every read of these files is; a
        // dangling link or another kind of entry is no evidence.
        let is = |path: &Path, dir: bool| match std::fs::metadata(path) {
            Ok(meta) => Ok(if dir { meta.is_dir() } else { meta.is_file() }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            // A project directory that vanished mid-scan holds nothing.
            Err(e) if e.kind() == io::ErrorKind::NotADirectory => Ok(false),
            Err(e) => Err(e),
        };
        // Either artifact puts the session in this project, which counts
        // once, so a probe that failed beside one that succeeded hides
        // nothing; only both failing leaves the project undecided.
        let main = is(&candidate, false);
        let subagents = if streams {
            is(&claude_subagents_dir(&candidate), true)
        } else {
            Ok(false)
        };
        match (main, subagents) {
            (Ok(true), _) | (_, Ok(true)) => found.push(candidate),
            (Ok(false), Ok(false)) => {}
            (Err(e), _) | (_, Err(e)) => {
                failures.push(format!("{}: {e}", entry.path().display()));
            }
        }
    }
    Located::decide(found, failures)
}

/// Claude writes each subagent's transcript to its own file,
/// `<SESSION>/subagents/agent-<AGENT>.jsonl`, beside the main
/// `<SESSION>.jsonl`, with an `agent-<AGENT>.meta.json` sidecar. This is the
/// directory for the main transcript at `main`.
pub(crate) fn claude_subagents_dir(main: &Path) -> PathBuf {
    main.with_extension("").join("subagents")
}

/// An agent id as claude names it in a subagent file name. Only these
/// characters are accepted, so an id can never steer a path join.
pub(crate) fn is_agent_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The transcript file of subagent `agent` in `dir`.
pub(crate) fn claude_subagent_file(dir: &Path, agent: &str) -> PathBuf {
    dir.join(format!("agent-{agent}.jsonl"))
}

/// The sidecar of subagent `agent` in `dir`.
pub(crate) fn claude_subagent_meta(dir: &Path, agent: &str) -> PathBuf {
    dir.join(format!("agent-{agent}.meta.json"))
}

/// The agent ids with a transcript file in `dir`, sorted, and the first
/// error that kept the listing from being complete. A missing directory is a
/// session with no subagent files. Only a regular file is a transcript.
pub(crate) fn claude_subagent_ids(dir: &Path) -> (Vec<String>, Option<io::Error>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (Vec::new(), None),
        Err(e) => return (Vec::new(), Some(e)),
    };
    let mut ids = Vec::new();
    let mut error = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                error.get_or_insert(e);
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(id) = name
            .strip_prefix("agent-")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
            .filter(|id| is_agent_id(id))
        else {
            continue;
        };
        match std::fs::metadata(entry.path()) {
            Ok(meta) if meta.is_file() => ids.push(id.to_owned()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                error.get_or_insert(e);
            }
        }
    }
    ids.sort();
    (ids, error)
}

/// Open a file only if it is a regular one, without blocking, so a FIFO in its
/// place is refused rather than waited on.
fn open_regular(path: &Path) -> io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Read a file only if it is a regular one (`open_regular`).
pub(crate) fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

const COMPRESSED: &[u8] = b".jsonl.zst";

/// Whether `path` names a rollout in codex's compressed form.
pub(crate) fn is_compressed(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_bytes().ends_with(COMPRESSED))
}

/// The plain `.jsonl` path of a rollout, whichever form `path` names; any
/// other path as it is.
pub(crate) fn plain_path(path: &Path) -> PathBuf {
    if is_compressed(path) {
        path.with_extension("")
    } else {
        path.to_path_buf()
    }
}

/// The compressed form of the rollout at `plain`.
fn compressed_path(plain: &Path) -> PathBuf {
    let mut name = plain.as_os_str().to_owned();
    name.push(".zst");
    PathBuf::from(name)
}

/// Open the transcript at `path` in the form it has now, and say which path
/// that is. Codex publishes one form before it removes the other, so the
/// plain file, the compressed one and the plain one again find it at any
/// point of a conversion in either direction, also one that finished since
/// `path` was found.
fn open_transcript(path: &Path) -> io::Result<(std::fs::File, PathBuf)> {
    let plain = plain_path(path);
    let compressed = compressed_path(&plain);
    for candidate in [&plain, &compressed] {
        match open_regular(candidate) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            opened => return Ok((opened?, candidate.clone())),
        }
    }
    Ok((open_regular(&plain)?, plain))
}

/// The decoded bytes of an open transcript. The decoder goes on over
/// concatenated frames and checks their checksums, so a cut or damaged file
/// is an error, never a shorter transcript.
fn decoded(file: std::fs::File, path: &Path) -> io::Result<Box<dyn Read>> {
    Ok(if is_compressed(path) {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    })
}

/// Read a transcript whole, as the harness wrote it: every offset and digest
/// hrafnar keeps is of these bytes, whichever form they were read from.
pub(crate) fn read_transcript(path: &Path) -> io::Result<Vec<u8>> {
    let (file, path) = open_transcript(path)?;
    let mut bytes = Vec::new();
    decoded(file, &path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// What says two paths name the same transcript. For codex the plain file
/// name: it holds the timestamp, thread id and rollout id, and is all that
/// stays when codex archives or compresses a rollout. For the others, whose
/// files never move, the whole path.
pub(crate) fn identity(format: crate::entries::Format, path: &Path) -> Vec<u8> {
    match format {
        crate::entries::Format::Codex => plain_path(path)
            .file_name()
            .map(|name| name.as_bytes().to_vec())
            .unwrap_or_default(),
        crate::entries::Format::Claude | crate::entries::Format::Agy => {
            path.as_os_str().as_bytes().to_vec()
        }
    }
}

fn home_directory_from_passwd() -> Option<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let mut capacity = 16 * 1024;
    loop {
        let mut buffer = vec![0u8; capacity];
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut result = std::ptr::null_mut();
        let code = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if code == libc::ERANGE && capacity < 1 << 20 {
            capacity *= 2;
            continue;
        }
        if code != 0 || result.is_null() {
            return None;
        }
        let entry = unsafe { entry.assume_init() };
        if entry.pw_dir.is_null() {
            return None;
        }
        let bytes = unsafe { CStr::from_ptr(entry.pw_dir) }.to_bytes();
        if bytes.is_empty() {
            return None;
        }
        return Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)));
    }
}

/// Where codex keeps the rollouts of sessions it can resume, and those of
/// archived ones, under its home.
const SESSIONS: &str = "sessions";
const ARCHIVED: &str = "archived_sessions";

/// The rollout a run of the session writes to: codex neither resumes an
/// archived session nor archives a running one, so the archive is not
/// searched, and cannot fail the search.
pub(crate) fn find_codex_rollout(home: Option<&Path>, session_id: &str) -> Located {
    search_rollouts(home, session_id, &[SESSIONS])
}

/// The rollout of a session for a reader, archived or not.
pub(crate) fn find_codex_transcript(home: Option<&Path>, session_id: &str) -> Located {
    search_rollouts(home, session_id, &[SESSIONS, ARCHIVED])
}

/// Whether the session is archived: its rollouts, of which a reverted one has
/// several, are in the archive and nowhere else. One seen there is enough,
/// whatever else of the archive could not be read.
pub(crate) fn codex_session_is_archived(home: Option<&Path>, session_id: &str) -> bool {
    matches!(find_codex_rollout(home, session_id), Located::Absent)
        && matches!(
            search_rollouts(home, session_id, &[ARCHIVED]),
            Located::Found(_) | Located::Ambiguous(_) | Located::Incomplete { seen: Some(_), .. }
        )
}

/// The rollouts of a codex session in the `roots` under `home`: every file
/// there whose name ends in the session id, or in the id and the rollout id of
/// a reverted thread, and whose first record names the session. A candidate
/// whose first record cannot be read is a failure of the search, since it may
/// be a copy.
///
/// A rollout being compressed or restored, with both forms on disk, counts
/// once. So does one file reached by several names, under a path that does not
/// depend on directory order: one reached through no symlink if there is one,
/// then the first by name. Metadata supplies identity at discovery time; a
/// later path read is not pinned against replacement.
fn search_rollouts(home: Option<&Path>, session_id: &str, roots: &[&str]) -> Located {
    let Ok(id) = crate::harness::SessionId::parse(session_id) else {
        return Located::Absent;
    };
    let Some(home) = home else {
        return Located::UnknownHome;
    };
    let id = id.as_str();
    // The plain path of each rollout named for the session, and whether its
    // directory was reached through a symlink.
    let mut named = std::collections::BTreeMap::new();
    let mut failures = Vec::new();
    let mut stack: Vec<_> = roots
        .iter()
        .map(|root| (home.join(root), 0u32, false))
        .collect();
    while let Some((dir, depth, linked)) = stack.pop() {
        let mut failed =
            |path: &Path, e: &io::Error| failures.push(format!("{}: {e}", path.display()));
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // A missing root or a directory that disappeared during the walk
            // is absence. Other errors mean the search may be incomplete.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                failed(&dir, &e);
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    failed(&dir, &e);
                    continue;
                }
            };
            let path = entry.path();
            // Only a symlink is statted: the tree holds every rollout on the
            // host, and the others' state is no part of this search.
            let kind = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => {
                    std::fs::metadata(&path).map(|meta| (meta.is_dir(), meta.is_file(), true))
                }
                Ok(kind) => Ok((kind.is_dir(), kind.is_file(), linked)),
                Err(e) => Err(e),
            };
            let (is_dir, is_file, through) = match kind {
                Ok(kind) => kind,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    failed(&path, &e);
                    continue;
                }
            };
            if is_dir {
                // sessions/YYYY/MM/DD/file.jsonl -> cap the descent.
                if depth < 5 {
                    stack.push((path, depth + 1, through));
                }
            } else if is_file && names_session(&path, id) {
                named.insert(plain_path(&path), linked);
            }
        }
    }
    // (reached through a symlink, path, device and inode)
    let mut hits: Vec<(bool, PathBuf, (u64, u64))> = Vec::new();
    for (plain, linked) in named {
        match identifies_session(&plain, id) {
            Ok(Some((path, file))) => {
                let linked =
                    linked || std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink());
                hits.push((linked, path, file));
            }
            Ok(None) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                // Named as it is on disk.
                let path = if plain.symlink_metadata().is_ok() {
                    plain
                } else {
                    compressed_path(&plain)
                };
                failures.push(format!("{}: {e}", path.display()));
            }
        }
    }
    hits.sort();
    let mut files = std::collections::HashSet::new();
    hits.retain(|(_, _, file)| files.insert(*file));
    Located::decide(
        hits.into_iter().map(|(_, path, _)| path).collect(),
        failures,
    )
}

/// Whether a file name is one a rollout of session `id` has: `...-ID.jsonl`,
/// or `...-ID_ROLLOUT.jsonl` with the uuid codex gives a reverted thread's
/// new rollout, or either compressed. A candidate only: its metadata decides.
fn names_session(path: &Path, id: &str) -> bool {
    let Some(stem) = plain_path(path)
        .file_name()
        .and_then(|name| name.as_bytes().strip_suffix(b".jsonl"))
        .map(<[u8]>::to_vec)
    else {
        return false;
    };
    let ends_in_id = |stem: &[u8]| {
        stem.strip_suffix(id.as_bytes())
            .is_some_and(|rest| rest.ends_with(b"-"))
    };
    let is_uuid = |text: &[u8]| {
        text.len() == 36
            && text.iter().enumerate().all(|(at, b)| match at {
                8 | 13 | 18 | 23 => *b == b'-',
                _ => b.is_ascii_hexdigit(),
            })
    };
    ends_in_id(&stem)
        || stem
            .iter()
            .rposition(|b| *b == b'_')
            .is_some_and(|at| is_uuid(&stem[at + 1..]) && ends_in_id(&stem[..at]))
}

// Bound the first physical record, including its optional LF, before decoding.
// A complete JSON record at EOF is valid. Never scan ahead or decode lossily.
const HEADER_LIMIT: u64 = 1 << 20;

/// The path, device and inode of the rollout at `path`, in the form it has
/// now, if it names `requested`.
fn identifies_session(path: &Path, requested: &str) -> io::Result<Option<(PathBuf, (u64, u64))>> {
    use std::os::unix::fs::MetadataExt;
    let (file, path) = open_transcript(path)?;
    let meta = file.metadata()?;
    let mut header = Vec::new();
    io::BufReader::new(decoded(file, &path)?.take(HEADER_LIMIT + 1))
        .read_until(b'\n', &mut header)?;
    if header.len() as u64 > HEADER_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "rollout metadata header is oversized",
        ));
    }
    Ok(metadata_identifies(&header, requested)?.then(|| (path, (meta.dev(), meta.ino()))))
}

fn metadata_identifies(header: &[u8], requested: &str) -> io::Result<bool> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid rollout session metadata",
        )
    };
    let event: serde_json::Value = serde_json::from_slice(header).map_err(|_| invalid())?;
    if event.get("type").and_then(|v| v.as_str()) != Some("session_meta") {
        return Err(invalid());
    }
    let payload = event
        .get("payload")
        .and_then(|v| v.as_object())
        .ok_or_else(invalid)?;
    let id = payload
        .get("id")
        .map(|v| v.as_str().ok_or_else(invalid))
        .transpose()?;
    let legacy = payload
        .get("session_id")
        .map(|v| v.as_str().ok_or_else(invalid))
        .transpose()?;
    match (id, legacy) {
        (Some(id), Some(legacy)) if id != legacy => Err(invalid()),
        (Some(id), _) | (_, Some(id)) => Ok(id == requested),
        (None, None) => Err(invalid()),
    }
}

/// Read the rollout at `path` as far as `scope` allows.
pub(crate) fn summarize(path: &Path, scope: Scope) -> io::Result<TranscriptSummary> {
    let bytes = read_transcript(path)?;
    // Lossy is safe: an offset landing mid-line leaves one unparseable fragment,
    // which is skipped like any other malformed line.
    let content = String::from_utf8_lossy(scope.bytes(&bytes));
    let mut summary = parse(&content);
    summary.path = path.to_path_buf();
    Ok(summary)
}

/// Current turn, using the same evidence fold as the watchdog and bundles.
fn parse(content: &str) -> TranscriptSummary {
    crate::harness::codex::rollout::fold(content).current_turn
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_fixtures as fixtures;

    #[test]
    fn codex_homes_resolve_as_codex_resolves_them() {
        use std::ffi::OsStr;
        let project = Path::new("/work/repo");
        let resolve = |configured: Option<&str>, home: Option<&str>| {
            resolve_codex_home(
                configured.map(OsStr::new),
                None,
                home.map(OsStr::new),
                None,
                project,
            )
            .expect("resolved")
        };
        // The default home is normalized lexically, from where codex starts.
        assert_eq!(
            resolve(None, Some("/a/link/../user")),
            Path::new("/a/user/.codex")
        );
        assert_eq!(resolve(None, Some("h")), Path::new("/work/repo/h/.codex"));
        // An explicit CODEX_HOME is canonicalized by codex instead, so its
        // spelling is kept.
        assert_eq!(
            resolve(Some("/a/link/../c"), Some("/ignored")),
            Path::new("/a/link/../c")
        );
        // Empty is unset.
        assert_eq!(resolve(Some(""), Some("/u")), Path::new("/u/.codex"));
    }

    // A run that ran one tool to completion, started a second and never
    // reached task_complete: the frozen-stream case.
    const FROZEN: &str = r#"
{"type":"session_meta","payload":{"originator":"codex_exec","session_id":"abc"}}
{"type":"event_msg","payload":{"type":"task_started"}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"ls\"}","call_id":"call_1"}}
{"type":"response_item","payload":{"type":"function_call_output","call_id":"call_1","output":"ok"}}
{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"sleep 999\"}","call_id":"call_2"}}
"#;

    #[test]
    fn frozen_run_surfaces_last_in_flight_tool() {
        let s = parse(FROZEN);
        assert!(!s.task_complete);
        assert_eq!(
            s.last_event.as_ref().map(ToString::to_string).as_deref(),
            Some("response_item/function_call")
        );
        let tool = s.last_in_flight_tool.expect("in-flight tool");
        assert_eq!(tool.name, "exec_command");
        assert!(
            tool.arguments.contains("sleep 999"),
            "args were: {}",
            tool.arguments
        );
    }

    #[test]
    fn in_flight_tool_display_truncates_long_arguments_with_ellipsis() {
        let tool = InFlightTool {
            call_id: None,
            name: "exec_command".to_string(),
            arguments: "a".repeat(201),
        };
        assert_eq!(
            format!("{tool}"),
            format!("exec_command {}...", "a".repeat(200))
        );
    }

    #[test]
    fn clean_run_has_no_in_flight_tool() {
        let clean = format!(
            "{}{}{}{}{}{}{}",
            fixtures::event(Some("event_msg"), "task_started"),
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{}","call_id":"c1"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#,
            "\n",
            fixtures::event(Some("event_msg"), "task_complete")
        );
        let s = parse(&clean);
        assert!(s.task_complete);
        assert!(s.last_in_flight_tool.is_none());
    }

    // A truncated run: the model emitted an interim commentary message, ran a
    // final tool, then a real final_answer, and reached task_complete, but the
    // exec stream/-o were cut off. The final_answer must be recoverable.
    #[test]
    fn recovers_final_answer_from_transcript() {
        let run = format!(
            "{}{}{}{}{}{}{}{}{}{}{}",
            fixtures::event(Some("event_msg"), "task_started"),
            "\n",
            fixtures::assistant_message("I am now running the checks.", "commentary"),
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{}","call_id":"c1"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#,
            "\n",
            fixtures::assistant_message("All checks passed. No files changed.", "final_answer"),
            "\n",
            fixtures::event(Some("event_msg"), "task_complete")
        );
        let s = parse(&run);
        assert!(s.task_complete);
        assert_eq!(
            s.final_answer.as_deref(),
            Some("All checks passed. No files changed.")
        );
    }

    // The shape of a real rollout: the answer is an assistant `message`
    // response item, preceded by an `item_completed` event carrying the same
    // text, which is not read, so here it carries different text, to show it.
    // A commentary-phase assistant message earlier in the turn must not count.
    #[test]
    fn recovers_final_answer_from_an_assistant_message() {
        let run = format!(
            "{}{}{}{}{}{}{}{}{}{}{}",
            fixtures::event(Some("event_msg"), "task_started"),
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Review this."}]}}"#,
            "\n",
            fixtures::assistant_message("Reading the fixtures now.", "commentary"),
            "\n",
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","content":[{"type":"Text","text":"NOT READ"}],"phase":"final_answer"}}}"#,
            "\n",
            fixtures::assistant_message("No problems.", "final_answer"),
            "\n",
            r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"No problems."}}"#
        );
        let s = parse(&run);
        assert!(s.task_complete);
        assert_eq!(s.final_answer.as_deref(), Some("No problems."));
    }

    #[test]
    fn an_empty_final_answer_message_is_not_an_answer() {
        let payload = serde_json::json!({
            "type": "message", "role": "assistant", "phase": "final_answer",
            "content": [{"type": "reasoning_text", "text": "thinking"}],
        });
        assert!(
            crate::harness::codex::rollout::fold(
                &serde_json::json!({"payload": payload}).to_string()
            )
            .current_turn
            .final_answer
            .is_none()
        );
    }

    #[test]
    fn commentary_assistant_message_is_not_a_final_answer() {
        let run = format!(
            "{}{}{}{}{}",
            fixtures::event(Some("event_msg"), "task_started"),
            "\n",
            fixtures::assistant_message("Reading the fixtures now.", "commentary"),
            "\n",
            r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":null}}"#
        );
        assert!(parse(&run).final_answer.is_none());
    }

    // A run that ended on a tool with only commentary; no final answer exists.
    #[test]
    fn no_final_answer_when_only_commentary() {
        let run = format!(
            "{}{}{}{}{}{}{}{}{}",
            fixtures::event(Some("event_msg"), "task_started"),
            "\n",
            fixtures::assistant_message("I am moving through the checks now.", "commentary"),
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{}","call_id":"c1"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#,
            "\n",
            fixtures::event(Some("event_msg"), "task_complete")
        );
        let s = parse(&run);
        assert!(s.task_complete);
        assert!(s.final_answer.is_none());
    }

    // A resumed rollout: the first turn completed, then a second turn started
    // (resume) and died in a tool without completing. The summary must reflect the current turn, not the completed earlier one.
    #[test]
    fn resumed_turn_does_not_inherit_prior_completion() {
        let resumed = format!(
            "{}{}{}{}{}{}{}",
            fixtures::event(Some("event_msg"), "task_started"),
            "\n",
            fixtures::event(Some("event_msg"), "task_complete"),
            "\n",
            fixtures::event(Some("event_msg"), "task_started"),
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"sleep 999\"}","call_id":"c9"}}"#
        );
        let s = parse(&resumed);
        assert!(!s.task_complete, "second turn must not report complete");
        let tool = s.last_in_flight_tool.expect("in-flight tool from turn 2");
        assert_eq!(tool.name, "exec_command");
    }

    // A turn aborted before it produced anything is the current turn, and must
    // never lend itself the completion or the answer of the one before it.
    #[test]
    fn an_aborted_turn_does_not_inherit_the_prior_turns_completion() {
        for content in [
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"<turn_aborted>"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"reasoning","summary":[]}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{}","call_id":"c1"}}"#,
        ] {
            let rollout = [
                &fixtures::event(Some("event_msg"), "task_started"),
                &fixtures::assistant_message("Old answer.", "final_answer"),
                &fixtures::event(Some("event_msg"), "task_complete"),
                &fixtures::event(Some("event_msg"), "task_started"),
                content,
                r#"{"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}"#,
            ]
            .join("\n");
            let s = parse(&rollout);
            assert!(!s.task_complete, "{content}");
            assert!(s.final_answer.is_none(), "{content}");
        }
    }

    // A prior turn completed with a real final_answer; a later resume died
    // before emitting any new event. Scoped to the bytes this run appended,
    // recovery must NOT surface the stale final_answer as its result: doing so
    // would report someone else's answer, suppress auto-resume, and write the
    // wrong response into the sidecar.
    fn parse_from(rollout: &str, from_offset: Option<u64>) -> TranscriptSummary {
        let bytes = rollout.as_bytes();
        let scope = from_offset.map_or(Scope::WholeFile, |offset| {
            Scope::From(RolloutOffset(offset))
        });
        parse(&String::from_utf8_lossy(scope.bytes(bytes)))
    }

    #[test]
    fn offset_excludes_a_prior_turns_final_answer() {
        let prior = format!(
            "{}{}{}{}{}{}",
            fixtures::timestamp(
                &fixtures::event(Some("event_msg"), "task_started"),
                "2026-07-17T10:00:00.000Z"
            ),
            "\n",
            fixtures::timestamp(
                &fixtures::assistant_message("Old answer from turn one.", "final_answer"),
                "2026-07-17T10:00:05.000Z"
            ),
            "\n",
            fixtures::timestamp(
                &fixtures::event(Some("event_msg"), "task_complete"),
                "2026-07-17T10:00:06.000Z"
            ),
            "\n"
        );
        let offset = u64::try_from(prior.len()).expect("test fixture fits in u64");
        // The resume died before writing anything of its own.
        let rollout = prior.clone();

        // Whole-file view (e.g. `hrafnar sessions <id>`): the old answer shows.
        assert_eq!(
            parse_from(&rollout, None).final_answer.as_deref(),
            Some("Old answer from turn one.")
        );
        // Scoped to this run's bytes: nothing of ours, so nothing to recover.
        let s = parse_from(&rollout, Some(offset));
        assert!(
            s.final_answer.is_none(),
            "stale final_answer must be gated out"
        );
        assert!(!s.task_complete, "prior task_complete must be gated out");
    }

    // The offset is immune to clock resolution, which a timestamp filter was
    // not: a prior answer written in the *same second* as the resume's launch
    // is still excluded.
    #[test]
    fn offset_excludes_a_prior_answer_from_the_same_second() {
        let prior = format!(
            "{}{}",
            fixtures::timestamp(
                &fixtures::assistant_message("Old answer.", "final_answer"),
                "2026-07-17T10:00:05.100Z"
            ),
            "\n"
        );
        let offset = u64::try_from(prior.len()).expect("test fixture fits in u64");
        let rollout = format!(
            "{prior}{}\n",
            fixtures::timestamp(
                &fixtures::event(Some("event_msg"), "task_started"),
                "2026-07-17T10:00:05.900Z"
            )
        );
        let s = parse_from(&rollout, Some(offset));
        assert!(s.final_answer.is_none());
    }

    // A rollout shorter than the offset was rotated or replaced under us;
    // attributing its contents to this run would be a lie.
    #[test]
    fn offset_past_the_end_yields_nothing() {
        let rollout = format!(
            "{}{}",
            fixtures::assistant_message("Answer.", "final_answer"),
            "\n"
        );
        let offset = u64::try_from(rollout.len() + 1000).expect("fits");
        assert!(parse_from(&rollout, Some(offset)).final_answer.is_none());
    }
}

#[cfg(test)]
mod agy_tests {
    use super::*;

    #[test]
    fn agys_directory_follows_the_profiles_home_only() {
        let env = |home: &str| std::collections::BTreeMap::from([("HOME".into(), home.into())]);
        let work = Path::new("/work/repo");
        assert_eq!(
            agy_dir(Some(&env("/h")), work).as_deref(),
            Some(Path::new("/h/.gemini/antigravity-cli"))
        );
        assert_eq!(
            agy_dir(Some(&env("rel")), work).as_deref(),
            Some(Path::new("/work/repo/rel/.gemini/antigravity-cli"))
        );
        assert!(agy_dir(Some(&env("")), work).is_none(), "empty is unknown");
    }

    #[test]
    fn only_the_full_transcript_of_a_safe_id_is_found() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::config::generate_uuid());
        let sid = "0bb64ad1-d49f-4ca4-92c4-03636a38478e";
        let logs = dir.join("brain").join(sid).join(".system_generated/logs");
        std::fs::create_dir_all(&logs).expect("logs");
        std::fs::write(logs.join("transcript.jsonl"), "{}\n").expect("cut");
        assert!(matches!(
            find_agy_transcript(Some(&dir), sid),
            Located::Absent
        ));
        let full = logs.join("transcript_full.jsonl");
        std::fs::write(&full, "{}\n").expect("full");
        assert!(matches!(
            find_agy_transcript(Some(&dir), sid),
            Located::Found(path) if path == full
        ));
        assert!(matches!(
            find_agy_transcript(Some(&dir), "../escape"),
            Located::Absent
        ));
        assert!(matches!(
            find_agy_transcript(None, sid),
            Located::UnknownHome
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod subagent_tests {
    use super::*;

    #[test]
    fn subagent_files_sit_beside_the_main_transcript() {
        assert_eq!(
            claude_subagents_dir(Path::new("/c/projects/p/abc.jsonl")),
            Path::new("/c/projects/p/abc/subagents")
        );
    }

    #[test]
    fn agent_ids_cannot_steer_a_path() {
        assert!(is_agent_id("a4e8b27ed7202a92a"));
        assert!(is_agent_id("acompact-1_x"));
        for bad in ["", "..", "a/b", "a.b", "a b", "a\0"] {
            assert!(!is_agent_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn subagent_ids_come_from_transcript_files_only() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::config::generate_uuid());
        let (none, error) = claude_subagent_ids(&dir);
        assert!(none.is_empty() && error.is_none(), "missing is empty");
        std::fs::create_dir_all(dir.join("agent-d.jsonl")).expect("scratch");
        let fifo = dir.join("agent-f.jsonl");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("path");
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        assert_eq!(
            read_regular(&fifo).expect_err("FIFO refused").kind(),
            io::ErrorKind::InvalidData
        );
        for name in [
            "agent-b.jsonl",
            "agent-b.meta.json",
            "agent-a.jsonl",
            "agent-x.y.jsonl",
            "other.jsonl",
            "agent-.jsonl",
        ] {
            std::fs::write(dir.join(name), "").expect("write");
        }
        let (ids, error) = claude_subagent_ids(&dir);
        assert!(error.is_none());
        assert_eq!(ids, vec!["a", "b"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    #[test]
    fn malformed_identity_never_searches_even_with_unknown_home() {
        for id in ["", "../escape", "a/b", "a.b"] {
            for home in [None, Some(Path::new("/missing"))] {
                assert!(matches!(find_codex_rollout(home, id), Located::Absent));
            }
        }
        assert!(matches!(
            find_codex_rollout(None, "foo"),
            Located::UnknownHome
        ));
    }
}

#[cfg(test)]
mod scope_and_metadata_tests {
    use super::*;
    use crate::codex_fixtures as fixtures;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target/test-scratch")
                .join(crate::config::generate_uuid());
            std::fs::create_dir_all(path.join("sessions")).expect("scratch");
            Self(path)
        }
        fn put(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join("sessions").join(name);
            std::fs::write(&path, bytes).expect("fixture");
            path
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn scopes_distinguish_inspection_attribution_and_unknown() {
        let bytes = b"old\nnew\n";
        assert_eq!(Scope::WholeFile.bytes(bytes), bytes);
        assert_eq!(Scope::Untrusted.bytes(bytes), b"");
        for (offset, expected) in [
            (0, &bytes[..]),
            (4, &bytes[4..]),
            (8, &b""[..]),
            (9, &b""[..]),
            (u64::MAX, &b""[..]),
        ] {
            assert_eq!(Scope::From(RolloutOffset(offset)).bytes(bytes), expected);
        }
    }

    #[test]
    fn metadata_checks_presence_types_and_raw_identity_without_normalizing() {
        assert!(
            metadata_identifies(fixtures::metadata("a-b-c").as_bytes(), "a-b-c").expect("header")
        );
        assert!(
            !metadata_identifies(fixtures::metadata("bar-foo").as_bytes(), "foo")
                .expect("different")
        );
        assert!(!metadata_identifies(fixtures::metadata("Foo").as_bytes(), "foo").expect("case"));
        assert!(!metadata_identifies(fixtures::metadata(" foo").as_bytes(), "foo").expect("space"));
        for payload in [
            r#"{"session_id":"foo"}"#,
            r#"{"id":"foo","session_id":"foo"}"#,
        ] {
            assert!(
                metadata_identifies(
                    format!(r#"{{"type":"session_meta","payload":{payload}}}"#).as_bytes(),
                    "foo"
                )
                .expect("legacy or agreeing IDs")
            );
        }
        for header in [
            "",
            "\n",
            "{",
            "[]",
            "{}",
            r#"{"type":"event_msg","payload":{"id":"foo"}}"#,
            r#"{"type":"session_meta","payload":[]}"#,
            r#"{"type":"session_meta","payload":{}}"#,
            r#"{"type":"session_meta","payload":{"id":null,"session_id":"foo"}}"#,
            r#"{"type":"session_meta","payload":{"id":"foo","session_id":1}}"#,
            r#"{"type":"session_meta","payload":{"id":"foo","session_id":"bar"}}"#,
        ] {
            assert_eq!(
                metadata_identifies(header.as_bytes(), "foo")
                    .expect_err(header)
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert!(
            metadata_identifies(
                b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"\xff\"}}",
                "foo"
            )
            .is_err()
        );
    }

    impl Scratch {
        fn find(&self, id: &str) -> Located {
            find_codex_rollout(Some(&self.0), id)
        }
    }

    #[test]
    fn discovery_verifies_metadata_and_reports_what_it_could_not_read() {
        let scratch = Scratch::new();
        let wrong = scratch.put(
            "rollout-date-bar-foo.jsonl",
            fixtures::metadata("bar-foo").as_bytes(),
        );
        assert!(matches!(scratch.find("foo"), Located::Absent));
        assert!(matches!(scratch.find("bar-foo"), Located::Found(p) if p == wrong));
        let broken = scratch.put("broken-foo.jsonl", b"not json\n");
        assert!(matches!(
            scratch.find("foo"),
            Located::Incomplete { seen: None, failures } if failures[0].contains("broken-foo")
        ));
        // The metadata is authoritative even when the candidate's prefix was
        // renamed. The unreadable one may be a copy: a reader is refused, and
        // a run, whose scope guards it, is not.
        let exact = scratch.put(
            "renamed-prefix-foo.jsonl",
            b"{\"type\":\"session_meta\",\"payload\":{\"session_id\":\"foo\"}}\r\n",
        );
        let located = scratch.find("foo");
        assert!(
            matches!(&located, Located::Incomplete { seen: Some(p), .. } if *p == exact),
            "{located:?}"
        );
        assert_eq!(located.for_run(), Ok(exact.clone()));
        std::fs::remove_file(broken).expect("remove broken");
        assert!(matches!(scratch.find("foo"), Located::Found(p) if p == exact));
    }

    #[test]
    fn every_rollout_of_a_session_is_reported() {
        let scratch = Scratch::new();
        let meta = fixtures::metadata("foo");
        let first = scratch.put("rollout-1-foo.jsonl", meta.as_bytes());
        // Named as codex names the new rollout of a reverted thread. The same
        // shape without a uuid is not one.
        let reverted = scratch.put(
            "rollout-2-foo_01920000-0000-7000-8000-00000000000a.jsonl",
            meta.as_bytes(),
        );
        scratch.put("rollout-2-foo_notes.jsonl", meta.as_bytes());
        let located = scratch.find("foo");
        assert!(
            matches!(&located, Located::Ambiguous(paths) if *paths == [first.clone(), reverted.clone()]),
            "{located:?}"
        );
        let why = located.for_run().expect_err("nothing says which");
        assert!(
            why.contains("rollout-1-foo") && why.contains("_01920000"),
            "{why}"
        );
        // Alone, the reverted one is the session's.
        std::fs::remove_file(first).expect("remove");
        assert!(matches!(scratch.find("foo"), Located::Found(p) if p == reverted));
    }

    #[test]
    fn one_file_under_several_names_is_one_rollout() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new();
        let sessions = scratch.0.join("sessions");
        std::fs::create_dir(sessions.join("real")).expect("real");
        let file = scratch.put(
            "real/rollout-foo.jsonl",
            fixtures::metadata("foo").as_bytes(),
        );
        // Sorting before the real directory, so order alone would pick them.
        symlink(sessions.join("real"), sessions.join("a-link")).expect("link");
        symlink(&sessions, sessions.join("loop")).expect("loop");
        symlink(&file, sessions.join("a-foo.jsonl")).expect("file link");
        symlink(sessions.join("gone"), sessions.join("dangling")).expect("dangling");
        assert!(matches!(scratch.find("foo"), Located::Found(p) if p == file));
        // Only through a symlink is still found, as codex writes through one.
        let outside = scratch.0.join("outside");
        std::fs::rename(sessions.join("real"), &outside).expect("move");
        std::fs::remove_file(sessions.join("a-foo.jsonl")).expect("unlink");
        std::fs::remove_file(sessions.join("a-link")).expect("unlink");
        std::fs::remove_file(sessions.join("loop")).expect("unlink");
        symlink(&outside, sessions.join("2026")).expect("year");
        let through = sessions.join("2026/rollout-foo.jsonl");
        assert!(matches!(scratch.find("foo"), Located::Found(p) if p == through));
    }

    #[test]
    fn discovery_and_summary_preserve_non_utf8_home_and_filename() {
        let scratch = Scratch::new();
        let home = scratch.0.join(std::ffi::OsStr::from_bytes(b"home-\xff"));
        std::fs::create_dir_all(home.join("sessions")).expect("native home");
        let path = home
            .join("sessions")
            .join(std::ffi::OsStr::from_bytes(b"rollout-\xfe-foo.jsonl"));
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                fixtures::metadata("foo"),
                fixtures::assistant_message("native answer", "final_answer")
            ),
        )
        .expect("native rollout");
        assert!(matches!(find_codex_rollout(Some(&home), "foo"), Located::Found(p) if p == path));
        let summary = summarize(&path, Scope::WholeFile).expect("native path summary");
        assert_eq!(summary.path, path);
        assert_eq!(summary.final_answer.as_deref(), Some("native answer"));
    }

    fn compress(bytes: &[u8]) -> Vec<u8> {
        zstd::stream::encode_all(bytes, 3).expect("zstd")
    }

    #[test]
    fn an_archived_rollout_is_a_readers_and_not_a_runs() {
        let scratch = Scratch::new();
        let archive = scratch.0.join("archived_sessions");
        std::fs::create_dir(&archive).expect("archive");
        let path = archive.join("rollout-1-foo.jsonl");
        std::fs::write(&path, fixtures::metadata("foo")).expect("rollout");
        assert!(matches!(scratch.find("foo"), Located::Absent));
        let read = || find_codex_transcript(Some(&scratch.0), "foo");
        assert!(matches!(read(), Located::Found(p) if p == path));
        assert!(codex_session_is_archived(Some(&scratch.0), "foo"));
        // Also beside one that cannot be read, which leaves a reader unsure.
        std::fs::write(archive.join("broken-foo.jsonl"), "not json").expect("broken");
        assert!(matches!(read(), Located::Incomplete { .. }));
        assert!(codex_session_is_archived(Some(&scratch.0), "foo"));
        std::fs::remove_file(archive.join("broken-foo.jsonl")).expect("remove");
        // A copy on either side is two, and the session is not archived.
        scratch.put("rollout-1-foo.jsonl", fixtures::metadata("foo").as_bytes());
        assert!(matches!(read(), Located::Ambiguous(paths) if paths.len() == 2));
        assert!(!codex_session_is_archived(Some(&scratch.0), "foo"));
    }

    #[test]
    fn a_compressed_rollout_is_found_and_read_as_the_plain_one() {
        let scratch = Scratch::new();
        let head = format!("{}\n", fixtures::metadata("foo"));
        let tail = format!("{}\n", fixtures::assistant_message("done", "final_answer"));
        // Two frames, which codex reads as one rollout.
        let mut frames = compress(head.as_bytes());
        frames.extend(compress(tail.as_bytes()));
        let path = scratch.put("rollout-1-foo.jsonl.zst", &frames);
        assert!(matches!(scratch.find("foo"), Located::Found(p) if p == path));
        let whole = format!("{head}{tail}");
        assert_eq!(read_transcript(&path).expect("decoded"), whole.as_bytes());
        let summary = summarize(&path, Scope::WholeFile).expect("summary");
        assert_eq!(summary.final_answer.as_deref(), Some("done"));
        // Both forms on disk, as while codex converts one: one rollout, the
        // plain one, also for a reader that found the other first.
        let plain = scratch.put("rollout-1-foo.jsonl", whole.as_bytes());
        assert!(matches!(scratch.find("foo"), Located::Found(p) if p == plain));
        std::fs::remove_file(&path).expect("converted");
        assert_eq!(read_transcript(&path).expect("restored"), whole.as_bytes());
        std::fs::rename(&plain, scratch.0.join("gone")).expect("gone");
        assert_eq!(
            read_transcript(&path).expect_err("neither").kind(),
            io::ErrorKind::NotFound
        );
        // A cut file is an error, not a short transcript.
        scratch.put("rollout-1-foo.jsonl.zst", &frames[..frames.len() - 3]);
        assert!(read_transcript(&path).is_err());
        scratch.put("rollout-1-foo.jsonl.zst", b"not zstd");
        assert!(matches!(
            scratch.find("foo"),
            Located::Incomplete { seen: None, failures } if failures[0].contains(".jsonl.zst: ")
        ));
    }

    #[test]
    fn a_codex_rollout_keeps_its_identity_when_archived_or_compressed() {
        use crate::entries::Format;
        let at = |path: &str| identity(Format::Codex, Path::new(path));
        let plain = at("/c/sessions/2026/01/02/rollout-1-foo.jsonl");
        assert_eq!(plain, at("/c/archived_sessions/rollout-1-foo.jsonl.zst"));
        assert_ne!(plain, at("/c/sessions/2026/01/02/rollout-2-foo.jsonl"));
        assert_ne!(
            identity(Format::Claude, Path::new("/a/s.jsonl")),
            identity(Format::Claude, Path::new("/b/s.jsonl"))
        );
    }

    #[test]
    fn physical_header_is_bounded_and_nonregular_candidates_do_not_block() {
        let scratch = Scratch::new();
        let header = fixtures::metadata("foo");
        let mut bytes = header.as_bytes().to_vec();
        bytes.resize(usize::try_from(HEADER_LIMIT).expect("fits"), b' ');
        let path = scratch.put("limit-foo.jsonl", &bytes);
        assert!(
            identifies_session(&path, "foo")
                .expect("limit includes optional LF")
                .is_some()
        );
        bytes.push(b'\n');
        std::fs::write(&path, &bytes).expect("oversize");
        assert_eq!(
            identifies_session(&path, "foo")
                .expect_err("over limit")
                .kind(),
            io::ErrorKind::InvalidData
        );
        std::fs::write(&path, format!("\n{header}\n")).expect("empty first line");
        assert!(identifies_session(&path, "foo").is_err());
        let fifo = scratch.0.join("sessions/fifo-foo.jsonl");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("path");
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        assert_eq!(
            identifies_session(&fifo, "foo")
                .expect_err("FIFO refused without reading")
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}
