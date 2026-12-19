//! agy 1.6.1 can persist a main-conversation quota refusal and never emit a
//! result. Read that conversation's committed tail, including its WAL.
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost::Message;
use rusqlite::{Connection, OpenFlags};
use tokio::time::Instant;

use super::{
    AgyStderr, AgyStream, Basis, BlockKind, Blocked, Reset, SessionStart, quota_text, resets_in,
};

const POLL: Duration = Duration::from_millis(500);
const QUIET: Duration = Duration::from_secs(3);

pub(super) struct Watch {
    dir: PathBuf,
    baseline: Option<i64>,
    started: SystemTime,
}

impl Watch {
    pub(super) async fn new(dir: PathBuf, start: &SessionStart) -> Option<Self> {
        let baseline = match start.id() {
            Some(id) => {
                let path = db_path(&dir, id.as_str());
                Some(
                    tokio::task::spawn_blocking(move || {
                        open(&path)?.query_row(
                            "SELECT coalesce(max(idx), -1) FROM steps",
                            [],
                            |row| row.get(0),
                        )
                    })
                    .await
                    .ok()?
                    .ok()?,
                )
            }
            None => None,
        };
        Some(Self {
            dir,
            baseline,
            started: SystemTime::now(),
        })
    }

    pub(super) async fn wait(
        self,
        stdout: &Mutex<AgyStream>,
        stderr: &Mutex<AgyStderr>,
    ) -> Blocked {
        let mut stable = None;
        loop {
            tokio::time::sleep(POLL).await;
            let progress = stdout
                .lock()
                .ok()
                .and_then(|stream| stream.quota_progress());
            let candidate = if let Some((session, _)) = &progress {
                let session = session.clone();
                let path = db_path(&self.dir, &session);
                let baseline = self.baseline;
                let started = self.started;
                tokio::task::spawn_blocking(move || read_tail(&path, &session, baseline, started))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let Some((index, created, text)) = candidate.filter(|(index, _, _)| {
                stderr
                    .lock()
                    .is_ok_and(|s| s.payloads.is_empty() && !s.lost())
                    && stdout.lock().is_ok_and(|s| {
                        s.quota_progress() == progress && s.watch_index.is_none_or(|n| n <= *index)
                    })
            }) else {
                stable = None;
                continue;
            };
            let key = (index, created, text, progress);
            if let Some((previous, since)) = &stable
                && previous == &key
            {
                if Instant::now().duration_since(*since) >= QUIET {
                    let (_, created, text, _) = key;
                    return Blocked {
                        auth_reason: None,
                        kind: BlockKind::Quota,
                        reset: resets_in(&text)
                            .and_then(|duration| {
                                created
                                    .duration_since(UNIX_EPOCH)
                                    .ok()?
                                    .as_secs()
                                    .checked_add(duration)
                            })
                            .map(|at| Reset {
                                at,
                                basis: Basis::Estimated,
                            }),
                        text,
                    };
                }
            } else {
                stable = Some((key, Instant::now()));
            }
        }
    }
}

fn db_path(dir: &Path, session: &str) -> PathBuf {
    dir.join("conversations").join(format!("{session}.db"))
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::ZERO)?;
    Ok(db)
}

fn read_tail(
    path: &Path,
    session: &str,
    baseline: Option<i64>,
    started: SystemTime,
) -> Option<(u64, SystemTime, String)> {
    let db = open(path).ok()?;
    // Select the tail before checking its type. An older refusal can be
    // followed by a successful wake-up, including on a resumed conversation.
    let (index, trajectory, payload) = db
        .query_row(
            "SELECT idx, trajectory_id, step_payload FROM steps, trajectory_meta
         WHERE idx = (SELECT max(idx) FROM steps) AND cascade_id = ?1
           AND step_type = 17 AND status = 3 AND step_format = 0
           AND length(step_payload) <= 1048576",
            [session],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .ok()?;
    if baseline.is_some_and(|previous| index <= previous) {
        return None;
    }
    let index = u64::try_from(index).ok()?;
    let step = Step::decode(payload.as_slice()).ok()?;
    let metadata = step.metadata?;
    let stamp = metadata.created?;
    let reference = metadata.reference?;
    let status = step.provider_error?.status?;
    if step.kind != 17
        || step.state != 3
        || status.http_code != 429
        || reference.conversation_id != session
        || reference.trajectory_id != trajectory
        || reference.index != Some(index)
        || stamp.nanos >= 1_000_000_000
    {
        return None;
    }
    let created = UNIX_EPOCH.checked_add(Duration::new(stamp.seconds, stamp.nanos))?;
    if created < started || created > SystemTime::now() {
        return None;
    }
    quota_text(&status.short_error).then_some((index, created, status.short_error))
}

// The subset of agy's v1.6.1 trajectory encoding needed to identify the
// provider error and bind it to this exact step. Other payload fields may
// contain credentials or conversation content and are never decoded.
#[derive(Clone, PartialEq, Message)]
struct Step {
    #[prost(uint32, tag = "1")]
    kind: u32,
    #[prost(uint32, tag = "4")]
    state: u32,
    #[prost(message, optional, tag = "5")]
    metadata: Option<Metadata>,
    #[prost(message, optional, tag = "24")]
    provider_error: Option<ProviderError>,
}

#[derive(Clone, PartialEq, Message)]
struct Metadata {
    #[prost(message, optional, tag = "1")]
    created: Option<Stamp>,
    #[prost(message, optional, tag = "20")]
    reference: Option<Reference>,
}

#[derive(Clone, PartialEq, Message)]
struct Stamp {
    #[prost(uint64, tag = "1")]
    seconds: u64,
    #[prost(uint32, tag = "2")]
    nanos: u32,
}

#[derive(Clone, PartialEq, Message)]
struct Reference {
    #[prost(string, tag = "1")]
    trajectory_id: String,
    #[prost(uint64, optional, tag = "2")]
    index: Option<u64>,
    #[prost(string, tag = "4")]
    conversation_id: String,
}

#[derive(Clone, PartialEq, Message)]
struct ProviderError {
    #[prost(message, optional, tag = "3")]
    status: Option<Status>,
}

#[derive(Clone, PartialEq, Message)]
struct Status {
    #[prost(string, tag = "2")]
    short_error: String,
    #[prost(uint32, tag = "7")]
    http_code: u32,
}
