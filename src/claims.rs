//! Claims: the one gate on continuing a session.
//!
//! A launch (one `hrafnar` process, `crate::launches`) that may advance a
//! session claims it first, and the claim stands until that launch has
//! positive evidence that everything it started on the session is over and
//! recorded. Markers (`crate::inflight`) say what is running and whom to
//! interrupt; they are reclaimed once their owner and keeper are gone, so they
//! cannot gate anything. A claim is never reclaimed: one whose owner is gone
//! without releasing it refuses until the operator removes it.
//!
//! Why it is raised before the work rather than after a failure: a guard
//! written only once something went wrong is a write that can itself fail,
//! and then nothing guards the session. A claim that could not be written
//! refuses the launch; a release that could not be written leaves the session
//! refused. Every failure is on the safe side.
//!
//! - `fences/SESSION/LAUNCH.claim`: owner identity, launch id, and `held` or
//!   `blocked` with the reason. One per launch and session, for the launch's
//!   whole life, so an automatic recovery or a grok wake in the same launch
//!   shares it.
//! - Taken only under the session's launch lock (`inflight::lock_session`),
//!   check then write, so two launches cannot both find the session free.
//! - Any other file in a session's directory (fence files from earlier
//!   versions included), and any state that cannot be read, refuses.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::data::DataDir;
use crate::harness::SessionId;
use crate::process::{Presence, ProcessIdentity};

const SCHEMA: u32 = 1;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
/// Private: `Blocked` here is the on-disk claim state, named as the claim
/// file spells it. Outside this module a kept claim is `claims_kept`, so it
/// never reads as the provider's `blocked: auth|quota` verdict
/// (`crate::harness::Blocked`).
enum State {
    /// The launch is working on the session, or recording it.
    Held,
    /// The launch ended without positive evidence; it will never release.
    Blocked { reason: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Claim {
    schema: u32,
    owner: ProcessIdentity,
    launch: String,
    #[serde(flatten)]
    state: State,
}

/// What a session's claims say about continuing it, for a launch that does
/// not hold one of them.
#[derive(Debug)]
pub enum Seen {
    /// No claim: free to claim.
    Free,
    /// A launch whose owner is alive holds it and has not decided yet.
    Held { launch: String, owner: u32 },
    /// It may not be continued until the operator looks: the explanation.
    Refused(String),
}

fn dir(data: &DataDir, session: &SessionId) -> Option<PathBuf> {
    Some(data.root()?.join("fences").join(session.as_str()))
}

fn path(data: &DataDir, session: &SessionId, launch: &str) -> Option<PathBuf> {
    Some(dir(data, session)?.join(format!("{launch}.claim")))
}

/// Read every claim on `session` except `own`'s.
pub fn observe(data: &DataDir, session: &SessionId, own: Option<&str>) -> Seen {
    let Some(dir) = dir(data, session) else {
        return Seen::Free;
    };
    let sid = session.as_str();
    let unreadable = |what: String| {
        Seen::Refused(format!(
            "session {sid}: its claim state at {} cannot be read ({what}); check that nothing \
             of the session is still running (`hrafnar sessions`), remove it, and send the \
             message again.",
            dir.display()
        ))
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Seen::Free,
        Err(e) => return unreadable(e.to_string()),
    };
    let mut held = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return unreadable(e.to_string()),
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        // A claim being written; the writer holds the session lock.
        if name.starts_with(".tmp-") {
            continue;
        }
        if own.is_some_and(|own| name == format!("{own}.claim")) {
            continue;
        }
        let path = entry.path();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            // Released between the listing and this read: lifted, not stuck.
            // A dangling link is still an entry, and refuses.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && vanished(&path) => continue,
            Err(_) => None,
        };
        let claim = name
            .strip_suffix(".claim")
            .and(bytes)
            .and_then(|bytes| serde_json::from_slice::<Claim>(&bytes).ok())
            .filter(|c| c.schema == SCHEMA);
        let Some(claim) = claim else {
            return Seen::Refused(format!(
                "session {sid}: a run of it ended without confirming that everything it \
                 started is over ({}). Check that nothing of the session is still running \
                 (`hrafnar sessions`), then remove that file and send the message again.",
                path.display()
            ));
        };
        let refused = |why: &str| {
            Seen::Refused(format!(
                "session {sid}: {why}. Check that nothing of the session is still running \
                 (`hrafnar sessions`), then remove {} and send the message again.",
                path.display()
            ))
        };
        match (&claim.state, claim.owner.presence()) {
            (State::Blocked { reason }, _) => {
                return refused(&format!(
                    "launch {} ended unconfirmed: {reason}",
                    claim.launch
                ));
            }
            // Lifted, then its owner exited, while we looked.
            (State::Held, Presence::Gone) if vanished(&path) => {}
            (State::Held, Presence::Gone) => {
                return refused(&format!(
                    "launch {} (hrafnar pid {}) ended before it could confirm the session's \
                     run was over",
                    claim.launch,
                    claim.owner.pid()
                ));
            }
            (State::Held, Presence::Alive | Presence::Unknown) => {
                held = Some((claim.launch, claim.owner.pid()));
            }
        }
    }
    match held {
        Some((launch, owner)) => Seen::Held { launch, owner },
        None => Seen::Free,
    }
}

/// Whether the entry at `path` is gone: only `NotFound` proves it, never
/// another error.
fn vanished(path: &std::path::Path) -> bool {
    matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// What one launch's own claim on a session says now, for `hrafnar
/// interrupt` reporting on the run it interrupted.
pub enum Own {
    /// Lifted: the session may be continued as far as that launch goes.
    Released,
    /// Its owner is still deciding.
    Held,
    /// It will never lift: why.
    Refused(String),
}

pub fn own(data: &DataDir, session: &SessionId, launch: &str) -> Own {
    let Some(path) = path(data, session, launch) else {
        return Own::Released;
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && vanished(&path) => {
            return Own::Released;
        }
        Err(e) => return Own::Refused(format!("its claim {} cannot be read: {e}", path.display())),
    };
    match serde_json::from_slice::<Claim>(&bytes)
        .map_err(|e| e.to_string())
        .and_then(|c| {
            if c.schema == SCHEMA {
                Ok(c)
            } else {
                Err(format!("unsupported claim schema {}", c.schema))
            }
        }) {
        Ok(claim) => match (claim.state, claim.owner.presence()) {
            (State::Blocked { reason }, _) => Own::Refused(format!(
                "{reason}. Check that nothing of the session is still running, then remove {}",
                path.display()
            )),
            (State::Held, Presence::Gone) if vanished(&path) => Own::Released,
            (State::Held, Presence::Gone) => Own::Refused(format!(
                "its hrafnar ended before confirming the run was over. Check that nothing of \
                 the session is still running, then remove {}",
                path.display()
            )),
            (State::Held, _) => Own::Held,
        },
        Err(e) => Own::Refused(format!("its claim {} cannot be read: {e}", path.display())),
    }
}

/// Sessions a live launch holds a claim on: with no marker beside it, a
/// message about to launch, or a run being recorded. For `hrafnar sessions`.
pub fn held_sessions(data: &DataDir) -> Vec<String> {
    let Some(root) = data.root().map(|r| r.join("fences")) else {
        return Vec::new();
    };
    let Ok(sessions) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    sessions
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let id = SessionId::parse(&name).ok()?;
            matches!(observe(data, &id, None), Seen::Held { .. }).then_some(name)
        })
        .collect()
}

/// Whether `launch` holds a claim on `session`. Only `launch` writes it, so
/// no lock is needed to read its own.
pub fn holds(data: &DataDir, session: &SessionId, launch: &str) -> bool {
    path(data, session, launch).is_some_and(|p| p.exists())
}

/// Write `launch`'s claim. The caller holds the session lock and has seen
/// the session free.
pub fn write_locked(data: &DataDir, session: &SessionId, launch: &str) -> std::io::Result<()> {
    write(data, session, launch, State::Held)
}

fn write(data: &DataDir, session: &SessionId, launch: &str, state: State) -> std::io::Result<()> {
    use std::io::Write;
    let path =
        path(data, session, launch).ok_or_else(|| std::io::Error::other("no data directory"))?;
    let dir = path.parent().expect("claim parent");
    std::fs::create_dir_all(dir)?;
    let claim = Claim {
        schema: SCHEMA,
        owner: ProcessIdentity::observe(std::process::id()).expect("own positive pid"),
        launch: launch.to_owned(),
        state,
    };
    let bytes = serde_json::to_vec(&claim).map_err(std::io::Error::other)?;
    let tmp = dir.join(format!(".tmp-{}", crate::ids::generate_uuid()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Claim `session` for `launch`: already held, or free under the session
/// lock. The error says why not.
pub fn claim(data: &DataDir, session: &SessionId, launch: &str) -> Result<(), String> {
    if holds(data, session, launch) {
        return Ok(());
    }
    claim_if(data, session, launch, || Ok(()))
}

/// `claim`, with `check` run inside the same transaction, under the session
/// lock, before the claim is written, and even when `launch` holds it
/// already (a resume claim says nothing about what `check` rules out).
/// Whatever it rules out cannot appear between the check and the claim,
/// since every row is written under a claim.
pub fn claim_if(
    data: &DataDir,
    session: &SessionId,
    launch: &str,
    check: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if data.root().is_none() {
        // Nothing can be recorded either, so nothing could continue it.
        return Ok(());
    }
    let sid = session.as_str();
    let _lock = crate::inflight::lock_session(sid, data)
        .map_err(|e| format!("session {sid}: could not take its launch lock: {e}"))?;
    // Observed before `check`: a holder writes its rows before it lifts its
    // claim, so a session seen free here already shows every row it got.
    let seen = observe(data, session, Some(launch));
    if matches!(seen, Seen::Free) {
        check()?;
    }
    if holds(data, session, launch) {
        return Ok(());
    }
    match seen {
        Seen::Free => write_locked(data, session, launch)
            .map_err(|e| format!("session {sid}: could not claim it: {e}")),
        Seen::Held {
            launch: other,
            owner,
        } => Err(format!(
            "session {sid} is held by launch {other} (hrafnar pid {owner})"
        )),
        Seen::Refused(why) => Err(why),
    }
}

/// Lift `launch`'s claim: everything it started on the session is over and
/// recorded. A failed removal leaves the session refused.
pub fn release(data: &DataDir, session: &SessionId, launch: &str) -> std::io::Result<()> {
    let Some(path) = path(data, session, launch) else {
        return Ok(());
    };
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Mark `launch`'s claim as never to be released, with why. A failed write
/// leaves it held, which refuses as soon as this process is gone.
pub fn block(
    data: &DataDir,
    session: &SessionId,
    launch: &str,
    reason: &str,
) -> std::io::Result<()> {
    write(
        data,
        session,
        launch,
        State::Blocked {
            reason: reason.to_owned(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> (PathBuf, DataDir) {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        (root.clone(), DataDir::at(root))
    }

    #[test]
    fn a_claim_is_exclusive_until_released_and_a_block_refuses() {
        let (root, data) = scratch();
        let sid = SessionId::parse("s").expect("id");
        assert!(matches!(observe(&data, &sid, None), Seen::Free));
        claim(&data, &sid, "a").expect("free");
        claim(&data, &sid, "a").expect("idempotent for its holder");
        let err = claim(&data, &sid, "b").expect_err("held by a");
        assert!(err.contains("held by launch a"), "{err}");
        assert!(matches!(observe(&data, &sid, Some("a")), Seen::Free));
        block(&data, &sid, "a", "a keeper left survivors").expect("block");
        match observe(&data, &sid, None) {
            Seen::Refused(why) => assert!(why.contains("survivors"), "{why}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        release(&data, &sid, "a").expect("release");
        claim(&data, &sid, "b").expect("free again");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_claim_whose_owner_is_gone_and_foreign_files_refuse() {
        let (root, data) = scratch();
        let sid = SessionId::parse("s").expect("id");
        let me = std::process::id();
        let start = crate::process::stat_ppid_start(me).map(|(_, s)| s);
        let gone = Claim {
            schema: SCHEMA,
            // Our pid with another start time: a reused pid, so gone.
            owner: ProcessIdentity::recorded(me, start.map(|s| s + 1)).expect("owner"),
            launch: "dead".into(),
            state: State::Held,
        };
        let dir = dir(&data, &sid).expect("dir");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("dead.claim"),
            serde_json::to_vec(&gone).expect("encode"),
        )
        .expect("write");
        assert!(matches!(observe(&data, &sid, None), Seen::Refused(_)));
        assert!(claim(&data, &sid, "next").is_err());
        std::fs::remove_file(dir.join("dead.claim")).expect("operator clears");
        std::fs::write(dir.join("old-run.nested"), "1\n").expect("legacy fence");
        assert!(matches!(observe(&data, &sid, None), Seen::Refused(_)));
        let _ = std::fs::remove_dir_all(root);
    }
}
