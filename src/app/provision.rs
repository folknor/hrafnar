//! Ensuring the Claude Code session a launch came from runs hrafnar's
//! caller hook (`app::hook`, `crate::callers`). A claude worker hrafnar
//! starts gets it on its command line; the session the operator works in is
//! not started by hrafnar, so the hook goes into its user settings file,
//! which Claude Code watches and applies to the running session. The launch
//! that adds it was already past its own hook, so it records no caller; the
//! next ones do.
//!
//! Best effort, and careful with a file the operator owns:
//!
//! - only the user settings file Claude Code itself would read, and only
//!   when its location is certain: `CLAUDE_CONFIG_DIR` absolute, or a home
//!   directory, whose `.claude` exists
//! - through a symlink to its target, keeping the target's mode
//! - the hook is spliced into the text as written: every other byte, number
//!   formatting and key order included, stays as it was
//! - nothing when the file holds anything unexpected: not strict JSON, a
//!   repeated key, a `hooks` or `PreToolUse` of the wrong type, or hooks
//!   disabled
//! - the file is read again just before the replacement and left alone if it
//!   changed meanwhile; a new one is published only if none appeared
//!
//! A hook counts as present only in a form recognised exactly (`present`);
//! anything else gets ours beside it, and a call two handlers report is kept
//! once (`callers::record`).

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The handler group this adds to `hooks.PreToolUse`.
const GROUP: &str = r#"{"matcher": "Bash", "hooks": [{"type": "command", "command": "hrafnar", "args": ["hook", "claude-pretooluse"]}]}"#;

/// Called once a launch from a Claude Code session the operator started is
/// admitted. Quiet unless it changed something.
pub(super) fn ensure_hook() {
    let Some(path) = settings_path() else {
        return;
    };
    if let Outcome::Added(target) = ensure_at(&path) {
        errln!(
            "hrafnar: added its PreToolUse hook to {}; once Claude Code reloads it, launches \
             with a fresh --launch-id can record which agent sent them (`hrafnar man launches`)",
            target.display()
        );
    }
}

/// Where Claude Code keeps the user settings, when that is certain.
fn settings_path() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let dir = match var("CLAUDE_CONFIG_DIR") {
        // Relative, it resolves against a directory this process may not
        // share with Claude Code: not certain, so not touched.
        Some(dir) => Some(PathBuf::from(dir)).filter(|d| d.is_absolute())?,
        None => Some(PathBuf::from(var("HOME")?))
            .filter(|h| h.is_absolute())?
            .join(".claude"),
    };
    dir.is_dir().then(|| dir.join("settings.json"))
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Added(PathBuf),
    Present,
    /// Not touched: the reason, for tests.
    Left(&'static str),
}

fn ensure_at(path: &Path) -> Outcome {
    // Through a symlink to the file it names: replacing the link itself
    // would cut a settings file kept elsewhere loose from its source.
    let target = match std::fs::canonicalize(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                return Outcome::Left("a dangling symlink");
            }
            return create(path);
        }
        Err(_) => return Outcome::Left("unresolvable"),
    };
    let Ok(before) = std::fs::metadata(&target) else {
        return Outcome::Left("unreadable");
    };
    if !before.is_file() {
        return Outcome::Left("not a file");
    }
    let Ok(text) = std::fs::read_to_string(&target) else {
        return Outcome::Left("unreadable");
    };
    let updated = match splice(&text) {
        Ok(Some(updated)) => updated,
        Ok(None) => return Outcome::Present,
        Err(why) => return Outcome::Left(why),
    };
    replace(path, &target, &before, &text, &updated)
}

/// Write `body` to a fresh sibling of `dir`'s files, private while it is
/// written, then given `mode`; its path, or nothing (and no file) on error.
fn stage(dir: &Path, body: &str, mode: u32) -> Option<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let tmp = dir.join(format!(
        ".settings.json.hrafnar-{}",
        crate::ids::generate_uuid()
    ));
    // Only a file this opened is ever removed, and the mode goes to the
    // inode that took the bytes.
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
    else {
        return None;
    };
    let written = file
        .write_all(body.as_bytes())
        .and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(mode)));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(tmp)
}

/// A missing file: published whole, and only if none appeared meanwhile.
fn create(path: &Path) -> Outcome {
    let Some(dir) = path.parent() else {
        return Outcome::Left("no directory");
    };
    let body = format!("{{\n  \"hooks\": {{\"PreToolUse\": [{GROUP}]}}\n}}\n");
    let Some(tmp) = stage(dir, &body, 0o600) else {
        return Outcome::Left("not staged");
    };
    let published = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match published {
        Ok(()) => Outcome::Added(path.to_path_buf()),
        Err(_) => Outcome::Left("not created"),
    }
}

/// Replace `target`, which `path` resolved to, with `updated`, unless `path`
/// no longer resolves there or it no longer is the file `before` described
/// holding `text`.
fn replace(
    path: &Path,
    target: &Path,
    before: &std::fs::Metadata,
    text: &str,
    updated: &str,
) -> Outcome {
    let Some(dir) = target.parent() else {
        return Outcome::Left("no directory");
    };
    let Some(tmp) = stage(dir, updated, before.mode() & 0o7777) else {
        return Outcome::Left("not staged");
    };
    // Last look: the path still names this file (a symlink retargeted
    // meanwhile would leave the edit in a file no longer read), with the
    // same identity, mode and bytes as read. A write that lands between this
    // and the rename is the one race left; Claude Code shares no lock to
    // close it.
    let same = std::fs::canonicalize(path).is_ok_and(|now| now == target)
        && std::fs::metadata(target).is_ok_and(|now| {
            now.dev() == before.dev() && now.ino() == before.ino() && now.mode() == before.mode()
        })
        && std::fs::read_to_string(target).is_ok_and(|now| now == text);
    if !same {
        let _ = std::fs::remove_file(&tmp);
        return Outcome::Left("changed while being edited");
    }
    match std::fs::rename(&tmp, target) {
        Ok(()) => Outcome::Added(target.to_path_buf()),
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            Outcome::Left("not replaced")
        }
    }
}

/// `text` with the hook group added, `None` when one is present already, or
/// why it is left alone.
fn splice(text: &str) -> Result<Option<String>, &'static str> {
    let value = crate::callers::parse_strict(text).ok_or("not strict JSON")?;
    let root = value.as_object().ok_or("not an object")?;
    if root.get("disableAllHooks") == Some(&serde_json::Value::Bool(true)) {
        return Err("hooks are disabled");
    }
    let hooks = match root.get("hooks") {
        None => None,
        Some(serde_json::Value::Object(h)) => Some(h),
        Some(_) => return Err("hooks is not an object"),
    };
    let pre = match hooks.and_then(|h| h.get("PreToolUse")) {
        None => None,
        Some(serde_json::Value::Array(groups)) => Some(groups),
        Some(_) => return Err("PreToolUse is not an array"),
    };
    if pre.is_some_and(|groups| groups.iter().any(present)) {
        return Ok(None);
    }
    let bytes = text.as_bytes();
    let start = skip_ws(bytes, 0);
    let (root_members, root_close) = members(bytes, start).ok_or("unscannable")?;
    let (at, insert) = match find(&root_members, "hooks") {
        None => (
            root_close,
            member_text(
                &root_members,
                &format!("\"hooks\": {{\"PreToolUse\": [{GROUP}]}}"),
            ),
        ),
        Some(&(_, hooks_start, _)) => {
            let (hook_members, hooks_close) = members(bytes, hooks_start).ok_or("unscannable")?;
            match find(&hook_members, "PreToolUse") {
                None => (
                    hooks_close,
                    member_text(&hook_members, &format!("\"PreToolUse\": [{GROUP}]")),
                ),
                Some(&(_, array_start, array_end)) => {
                    let close = array_end - 1;
                    let empty = skip_ws(bytes, array_start + 1) == close;
                    (
                        close,
                        if empty {
                            GROUP.to_owned()
                        } else {
                            format!(", {GROUP}")
                        },
                    )
                }
            }
        }
    };
    // Right after the last member, not before the closing bracket, so the
    // file's own line break and indent before it stay where they were.
    let at = {
        let mut j = at;
        while j > 0 && matches!(bytes[j - 1], b' ' | b'\t' | b'\n' | b'\r') {
            j -= 1;
        }
        j
    };
    let mut out = String::with_capacity(text.len() + insert.len());
    out.push_str(&text[..at]);
    out.push_str(&insert);
    out.push_str(&text[at..]);
    // What was written must read back as what was meant.
    let check = crate::callers::parse_strict(&out).ok_or("splice broke the file")?;
    let added = check["hooks"]["PreToolUse"]
        .as_array()
        .is_some_and(|groups| groups.iter().any(present));
    if !added {
        return Err("splice did not take");
    }
    Ok(Some(out))
}

/// An object member: its key, and where its value starts and ends.
type Member = (String, usize, usize);

fn member_text(existing: &[Member], member: &str) -> String {
    if existing.is_empty() {
        member.to_owned()
    } else {
        format!(", {member}")
    }
}

fn find<'a>(members: &'a [Member], key: &str) -> Option<&'a Member> {
    members.iter().find(|(k, _, _)| k == key)
}

/// Whether a `PreToolUse` group already runs hrafnar's hook on every Bash
/// call, in a form recognised exactly: a matcher Claude Code applies to Bash
/// (none, empty, `*`, or a plain `|` list naming `Bash`; a regex is not
/// interpreted), and a synchronous, unconditional command handler that is
/// `hrafnar` with the arguments `hook claude-pretooluse`, or that shell text.
fn present(group: &serde_json::Value) -> bool {
    let matches_bash = match group.get("matcher") {
        None => true,
        Some(serde_json::Value::String(m)) => {
            m.is_empty()
                || m == "*"
                || m.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '|')
                    && m.split('|').any(|t| t == "Bash")
        }
        Some(_) => false,
    };
    matches_bash
        && group["hooks"].as_array().is_some_and(|handlers| {
            handlers.iter().any(|h| {
                let Some(h) = h.as_object() else {
                    return false;
                };
                let plain = h.get("type") == Some(&"command".into())
                    && !["async", "asyncRewake", "if"]
                        .iter()
                        .any(|k| h.contains_key(*k));
                let ours = match (h.get("command"), h.get("args")) {
                    (Some(c), Some(a)) => {
                        c == "hrafnar" && *a == serde_json::json!(["hook", "claude-pretooluse"])
                    }
                    (Some(serde_json::Value::String(c)), None) => {
                        c.trim() == "hrafnar hook claude-pretooluse"
                    }
                    _ => false,
                };
                plain && ours
            })
        })
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

/// The members of the object opening at `open`, each its key and the span
/// of its value, and where the closing brace is. Run only on text the
/// strict reader accepted, so it need only find boundaries.
fn members(b: &[u8], open: usize) -> Option<(Vec<Member>, usize)> {
    if b.get(open) != Some(&b'{') {
        return None;
    }
    let mut out = Vec::new();
    let mut i = skip_ws(b, open + 1);
    if b.get(i) == Some(&b'}') {
        return Some((out, i));
    }
    loop {
        let key_end = skip_string(b, i)?;
        let key: String = serde_json::from_slice(&b[i..key_end]).ok()?;
        i = skip_ws(b, key_end);
        if b.get(i) != Some(&b':') {
            return None;
        }
        let start = skip_ws(b, i + 1);
        let end = skip_value(b, start)?;
        out.push((key, start, end));
        i = skip_ws(b, end);
        match b.get(i) {
            Some(b',') => i = skip_ws(b, i + 1),
            Some(b'}') => return Some((out, i)),
            _ => return None,
        }
    }
}

/// The end (exclusive) of the string starting at `i`.
fn skip_string(b: &[u8], i: usize) -> Option<usize> {
    if b.get(i) != Some(&b'"') {
        return None;
    }
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return Some(j + 1),
            _ => j += 1,
        }
    }
    None
}

/// The end (exclusive) of the value starting at `i`.
fn skip_value(b: &[u8], i: usize) -> Option<usize> {
    match b.get(i)? {
        b'"' => skip_string(b, i),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        j = skip_string(b, j)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            None
        }
        _ => {
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
            {
                j += 1;
            }
            Some(j)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn the_hook_is_spliced_in_and_every_other_byte_kept() {
        let text = "{\n  \"cleanupPeriodDays\": 1.50e3,\n  \"z\": 1, \"a\": 2,\n  \"hooks\": {\n    \"PreToolUse\": [\n      {\"matcher\": \"Bash\", \"hooks\": [{\"type\": \"command\", \"command\": \"/x/policy.py\"}]}\n    ]\n  }\n}\n";
        let out = splice(text).expect("ok").expect("added");
        assert!(out.starts_with("{\n  \"cleanupPeriodDays\": 1.50e3,\n  \"z\": 1, \"a\": 2,"));
        assert!(out.contains("/x/policy.py\"}]}, {\"matcher\": \"Bash\""));
        assert_eq!(splice(&out), Ok(None), "present after: added once");
    }

    #[test]
    fn missing_keys_are_created_where_they_belong() {
        let out = splice("{}").expect("ok").expect("added");
        assert!(splice(&out) == Ok(None), "{out}");
        let out = splice("{\"model\": \"opus\"}").expect("ok").expect("added");
        assert!(out.starts_with("{\"model\": \"opus\", \"hooks\""), "{out}");
        let out = splice("{\"hooks\": {\"Stop\": []}}")
            .expect("ok")
            .expect("added");
        assert!(out.contains("\"Stop\": [], \"PreToolUse\""), "{out}");
        let out = splice("{\"hooks\": {\"PreToolUse\": [ ]}}")
            .expect("ok")
            .expect("added");
        assert!(out.contains("[{\"matcher\""), "{out}");
    }

    #[test]
    fn an_unexpected_file_is_left_alone() {
        assert!(splice("{\"hooks\": 3}").is_err());
        assert!(splice("{\"hooks\": {\"PreToolUse\": {}}}").is_err());
        assert!(splice("{\"a\": 1, \"a\": 2}").is_err());
        assert!(splice("[]").is_err());
        assert!(splice("{\"disableAllHooks\": true}").is_err());
        assert!(splice("{").is_err());
    }

    #[test]
    fn only_an_exact_synchronous_registration_counts_as_present() {
        let with = |handler: serde_json::Value, matcher: Option<&str>| {
            let mut group = serde_json::json!({"hooks": [handler]});
            if let Some(m) = matcher {
                group["matcher"] = m.into();
            }
            present(&group)
        };
        let exec = serde_json::json!({"type": "command", "command": "hrafnar", "args": ["hook", "claude-pretooluse"]});
        let shell =
            serde_json::json!({"type": "command", "command": "hrafnar hook claude-pretooluse"});
        assert!(with(exec.clone(), Some("Bash")));
        assert!(with(exec.clone(), None));
        assert!(with(exec.clone(), Some("*")));
        assert!(with(exec.clone(), Some("Edit|Bash")));
        assert!(with(shell.clone(), Some("")));
        // A regex is not interpreted, another tool is not Bash.
        assert!(!with(exec.clone(), Some("Bash|[")));
        assert!(!with(exec.clone(), Some("Edit")));
        let mut later = exec.clone();
        later["async"] = true.into();
        assert!(!with(later, Some("Bash")));
        let dev = serde_json::json!({"type": "command", "command": "/x/target/hrafnar", "args": ["hook", "claude-pretooluse"]});
        assert!(!with(dev, Some("Bash")));
        let echoed = serde_json::json!({"type": "command", "command": "echo 'hrafnar hook claude-pretooluse'"});
        assert!(!with(echoed, Some("Bash")));
    }

    #[test]
    fn the_file_is_written_through_its_symlink_with_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        let real = dir.join("real.json");
        std::fs::write(&real, "{\"model\": \"opus\"}\n").expect("real");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).expect("mode");
        let link = dir.join("settings.json");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        assert!(matches!(ensure_at(&link), Outcome::Added(_)));
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("link")
                .file_type()
                .is_symlink(),
            "still a link"
        );
        assert_eq!(
            std::fs::metadata(&real).expect("real").permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(ensure_at(&link), Outcome::Present);
        let fresh = dir.join("new.json");
        assert!(matches!(ensure_at(&fresh), Outcome::Added(_)));
        assert_eq!(ensure_at(&fresh), Outcome::Present);
        let _ = std::fs::remove_dir_all(dir);
    }
}
