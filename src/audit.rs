//! The audit log: one append-only `audit.jsonl` per project and log family,
//! holding each invocation's full prompt and response. It is a record for the
//! operator, read back only by the invocation index (`sessions::tree`). Where
//! it lives is `data::DataDir::audit`.

use serde::{Deserialize, Serialize};

/// One audit line. The invocation index reads it for the attempts the session
/// log never holds.
#[derive(Serialize, Deserialize)]
pub(crate) struct AuditEntry {
    pub timestamp: String,
    pub project: String,
    pub archetype: String,
    /// On disk as `provider`, the key every existing row uses.
    #[serde(rename = "provider")]
    pub harness: String,
    pub session: String,
    /// What the invocation was sent: the session row's `assembled_prompt`.
    /// Always written; null on some older lines of attempts a panic cut
    /// short, whose launch did not keep what each was sent.
    #[serde(default)]
    pub prompt: Option<String>,
    /// What the operator asked: the session row's `operator_prompt`. Absent
    /// on older lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_prompt: Option<String>,
    pub response: Option<String>,
    pub error: Option<String>,
    /// The flat run digest, when the run recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<crate::harness::DigestSummary>,
    /// What the run's processes left behind (see `contained::Leftovers`);
    /// absent when nothing was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leftovers: Option<crate::contained::Leftovers>,
    /// The row kind, as in the session log. Absent on older lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<crate::sessions::SessionKind>,
    /// This invocation's id and its parent's, as in the session log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<String>,
    /// The launch the invocation belongs to, as in the session log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<String>,
    /// What the harness reported serving, as in the session log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    /// Which Claude Code agent sent the launch, as in the session log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<crate::callers::Caller>,
    /// When the invocation began, as in the session log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_epoch: Option<u64>,
    /// The provider's refusal, as in the session log: an invocation that
    /// writes no session row keeps its verdict here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<crate::harness::Blocked>,
    /// The session's credential source and this invocation's credential
    /// inputs, as in the session log: an invocation that writes no session
    /// row keeps them here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "crate::harness::credentials::AuthInputs::is_untracked"
    )]
    pub auth_inputs: crate::harness::credentials::AuthInputs,
}

pub(crate) fn log_result(
    data: &crate::data::DataDir,
    scope: &crate::data::LogScope,
    row: &crate::sessions::SessionRow,
) -> bool {
    let project_root = std::path::Path::new(&row.project);
    let dir = match data.audit(project_root, scope) {
        Some(d) => d,
        None => {
            errln!("warning: could not determine audit directory (HOME not set)");
            return false;
        }
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        errln!("warning: failed to create audit dir: {e}");
        return false;
    }

    let path = dir.join("audit.jsonl");

    let entry = AuditEntry {
        timestamp: row.timestamp.clone(),
        project: row.project.clone(),
        archetype: row.archetype.clone(),
        harness: row.harness.clone(),
        session: row.session_id.clone(),
        prompt: Some(row.assembled_prompt.clone()),
        operator_prompt: Some(row.operator_prompt.clone()),
        response: row.response.clone(),
        error: row.error.clone(),
        digest: row.digest.clone(),
        leftovers: row.leftovers.clone(),
        kind: Some(row.kind.clone()),
        run_id: row.run_id.clone(),
        parent_run: row.parent_run.clone(),
        launch: row.launch.clone(),
        served_model: row.served_model.clone(),
        caller: row.caller.clone(),
        started_epoch: row.started_epoch,
        blocked: row.blocked.clone(),
        credential: row.credential.clone(),
        auth_inputs: row.auth_inputs.clone(),
    };

    let line = match serde_json::to_string(&entry) {
        Ok(json) => json,
        Err(e) => {
            errln!("warning: failed to serialize audit entry: {e}");
            return false;
        }
    };

    match crate::fsutil::append_jsonl(&path, line.as_bytes()) {
        Ok(()) => true,
        Err(e) => {
            errln!("warning: failed to append audit entry: {e}");
            false
        }
    }
}

pub(crate) fn chrono_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    chrono_utc(secs)
}

/// Format a UNIX-seconds instant as a UTC `YYYY-MM-DDThh:mm:ssZ` string without
/// pulling in the chrono crate.
pub(crate) fn chrono_utc(secs: u64) -> String {
    // Convert to date-time components
    let days = secs / 86400;
    let time_secs = secs % 86400;
    let hours = time_secs / 3600;
    let minutes = (time_secs % 3600) / 60;
    let seconds = time_secs % 60;

    // Days since epoch to Y-M-D (simplified, good enough for logging)
    let mut y = 1970i64;
    let mut remaining = days.cast_signed();
    loop {
        let days_in_year = if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) {
            366
        } else {
            365
        };
        if remaining < days_in_year {
            break;
        }
        remaining -= days_in_year;
        y += 1;
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut m = 0usize;
    for md in &month_days {
        if remaining < *md as i64 {
            break;
        }
        remaining -= *md as i64;
        m += 1;
    }

    format!(
        "{y:04}-{:02}-{:02}T{hours:02}:{minutes:02}:{seconds:02}Z",
        m + 1,
        remaining + 1
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An audit line from before the verdict reads as none and writes none;
    /// one with a verdict keeps it.
    #[test]
    fn an_audit_line_keeps_its_verdict_and_older_lines_have_none() {
        let legacy = serde_json::json!({
            "timestamp": "t", "project": "/p", "archetype": "bare", "provider": "codex",
            "session": "", "prompt": "p", "response": null, "error": "not logged in",
        });
        let entry: AuditEntry = serde_json::from_value(legacy.clone()).expect("legacy line");
        assert!(entry.blocked.is_none());
        assert!(entry.auth_inputs.is_untracked());
        let written = serde_json::to_value(&entry).expect("serialize");
        assert!(written.get("blocked").is_none(), "{written}");
        assert!(written.get("auth_inputs").is_none(), "{written}");
        assert!(written.get("credential").is_none(), "{written}");

        // A claude line refused before anything spawned keeps that apart
        // from one whose child had no tracked variable.
        for (inputs, json) in [
            (
                crate::harness::credentials::AuthInputs::NotSpawned,
                serde_json::Value::Null,
            ),
            (
                crate::harness::credentials::AuthInputs::Supplied(Vec::new()),
                serde_json::json!([]),
            ),
        ] {
            let mut with = legacy.clone();
            with["auth_inputs"] = json.clone();
            with["credential"] = "token_command".into();
            let entry: AuditEntry = serde_json::from_value(with).expect("claude line");
            assert_eq!(entry.auth_inputs, inputs);
            assert_eq!(entry.credential.as_deref(), Some("token_command"));
            let written = serde_json::to_value(&entry).expect("serialize");
            assert_eq!(written["auth_inputs"], json);
        }

        let mut with = legacy;
        with["blocked"] = serde_json::json!({"kind": "auth", "text": "Not logged in"});
        let entry: AuditEntry = serde_json::from_value(with).expect("blocked line");
        let blocked = entry.blocked.expect("verdict");
        assert_eq!(blocked.kind, crate::harness::BlockKind::Auth);
        assert_eq!(blocked.text, "Not logged in");
        assert_eq!(blocked.reset, None);
    }
}
