//! A session whose next turn could run beside something not confirmed over.
//!
//! Two things raise one:
//!
//! - **Nested runs not settled.** `harness::invoke` waits, bounded, for the
//!   nested runs a turn asked for to be recorded before it hands the turn
//!   off. When they do not settle in time, or a relay ended without
//!   confirming its process exited, it raises a fence for the session, and
//!   clears its own only on a positive settlement.
//! - **A panicked launch.** `crate::launches` raises one for every session an
//!   attempt touched before it publishes that attempt's handoff, since the
//!   panic lost the evidence that its teardown finished. Only the operator
//!   clears it.
//!
//! While any fence stands, `hrafnar message` refuses the session. A fence is
//! evidence of an unconfirmed ending, not of live processes: a keeper's death
//! does not prove its tree was emptied. Each fence is its own file,
//! `fences/SESSION/RUN.REASON`, so one invocation clearing its own never
//! lifts another's. Unreadable fence state refuses, like a fence.

use std::path::PathBuf;

use crate::data::DataDir;
use crate::harness::SessionId;
use crate::sessions::handoff::RunId;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    Nested,
    Panic,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Nested => "nested",
            Self::Panic => "panic",
        }
    }
}

fn dir(data: &DataDir, session: &SessionId) -> Option<PathBuf> {
    Some(data.root()?.join("fences").join(session.as_str()))
}

fn entry(data: &DataDir, session: &SessionId, run: &RunId, reason: Reason) -> Option<PathBuf> {
    Some(dir(data, session)?.join(format!("{}.{}", run.as_str(), reason.as_str())))
}

/// Raise `run`'s fence on `session`, naming this process as its owner.
pub fn raise(
    data: &DataDir,
    session: &SessionId,
    run: &RunId,
    reason: Reason,
) -> std::io::Result<()> {
    let path = entry(data, session, run, reason)
        .ok_or_else(|| std::io::Error::other("no data directory"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, format!("{}\n", std::process::id()))
}

/// Lift `run`'s own fence, and only that.
pub fn clear(data: &DataDir, session: &SessionId, run: &RunId, reason: Reason) {
    if let Some(path) = entry(data, session, run, reason) {
        let _ = std::fs::remove_file(path);
    }
}

/// Why `session` may not be messaged yet, or `None`.
pub fn check(data: &DataDir, session: &SessionId) -> Option<String> {
    let dir = dir(data, session)?;
    let sid = session.as_str();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            return Some(format!(
                "session {sid}: its fence state at {} cannot be read ({e}); check it, \
                 remove it once nothing of the session is still running, and send the \
                 message again.",
                dir.display()
            ));
        }
    };
    let mut nested_alive = None;
    let mut stale = Vec::new();
    let mut panic = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return Some(format!(
                "session {sid}: its fence state at {} cannot be read; check it and remove it \
                 once nothing of the session is still running.",
                dir.display()
            ));
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".panic") {
            panic.push(path);
            continue;
        }
        let owner: Option<u32> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.trim().parse().ok());
        if owner.is_some_and(|pid| crate::process::identity_alive(pid, None)) {
            nested_alive = owner;
        } else {
            stale.push(path);
        }
    }
    if let Some(path) = panic.first() {
        return Some(format!(
            "session {sid}: a run of it ended in a hrafnar panic before its teardown was \
             confirmed. Check that nothing it started is still running in the project \
             (`hrafnar sessions`), then remove {} and send the message again.",
            path.display()
        ));
    }
    if let Some(pid) = nested_alive {
        return Some(format!(
            "session {sid}: nested runs its last turn started have not settled yet; \
             hrafnar (pid {pid}) is still waiting for them. Retry once it exits."
        ));
    }
    stale.first().map(|path| {
        format!(
            "session {sid}: nested runs its last turn started were never confirmed \
             settled, and the hrafnar waiting for them is gone. Check that nothing they \
             started is still running in the project (`hrafnar sessions`), then remove \
             {} and send the message again.",
            path.display()
        )
    })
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
    fn each_run_lifts_only_its_own_fence() {
        let (root, data) = scratch();
        let sid = SessionId::parse("s").expect("id");
        let (older, newer) = (RunId::default(), RunId::default());
        assert!(check(&data, &sid).is_none());
        raise(&data, &sid, &older, Reason::Nested).expect("raise");
        raise(&data, &sid, &newer, Reason::Panic).expect("raise");
        clear(&data, &sid, &older, Reason::Nested);
        let why = check(&data, &sid).expect("the panic fence stands");
        assert!(why.contains("panic"), "{why}");
        clear(&data, &sid, &newer, Reason::Panic);
        assert!(check(&data, &sid).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unreadable_fence_state_refuses() {
        let (root, data) = scratch();
        let sid = SessionId::parse("s").expect("id");
        // A file where the fence directory goes cannot be listed.
        let path = dir(&data, &sid).expect("dir");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, "1\n").expect("write");
        assert!(check(&data, &sid).is_some());
        let _ = std::fs::remove_dir_all(root);
    }
}
