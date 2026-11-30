//! A session whose turn ended with nested runs not confirmed settled.
//!
//! `harness::invoke` waits, bounded, for the nested runs a turn asked for to
//! be recorded before it hands the turn off. When they do not settle in time
//! it raises a fence for the session, and clears it only when they do. While
//! it stands, `hrafnar message` refuses the session: its next turn would run
//! beside nested runs that may still be changing the project.
//!
//! The fence is evidence of an unconfirmed settlement, not of live
//! processes: a keeper's death does not prove its tree was emptied. If the
//! hrafnar that raised it exits first, the fence stays, and the refusal says
//! how to clear it once the operator has checked.

use std::path::PathBuf;

use crate::data::DataDir;

fn path(data: &DataDir, session: &crate::harness::SessionId) -> Option<PathBuf> {
    Some(data.root()?.join("fences").join(session.as_str()))
}

/// Raise the fence for `session`, naming this process as its owner.
pub fn raise(data: &DataDir, session: &crate::harness::SessionId) {
    let Some(path) = path(data, session) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, format!("{}\n", std::process::id()));
}

pub fn clear(data: &DataDir, session: &crate::harness::SessionId) {
    if let Some(path) = path(data, session) {
        let _ = std::fs::remove_file(path);
    }
}

/// Why `session` may not be messaged yet, or `None`.
pub fn check(data: &DataDir, session: &crate::harness::SessionId) -> Option<String> {
    let path = path(data, session)?;
    let owner = std::fs::read_to_string(&path).ok()?;
    let owner: Option<u32> = owner.trim().parse().ok();
    let alive = owner.is_some_and(|pid| crate::process::identity_alive(pid, None));
    let session = session.as_str();
    Some(if alive {
        format!(
            "session {session}: nested runs its last turn started have not settled yet; \
             hrafnar (pid {}) is still waiting for them. Retry once it exits.",
            owner.unwrap_or_default()
        )
    } else {
        format!(
            "session {session}: nested runs its last turn started were never confirmed \
             settled, and the hrafnar waiting for them is gone. Check that nothing they \
             started is still running in the project (`hrafnar sessions`), then remove \
             {} and send the message again.",
            path.display()
        )
    })
}
