//! Where a harness keeps its sessions, and how a `hrafnar message` gets back
//! there. A message carries no profile env, so a session kept somewhere only
//! that env names would be lost to it.
//!
//! - Codex and grok have a variable of their own that names the directory
//!   (`CODEX_HOME`, `GROK_HOME`), so the one a run used is recorded and a
//!   message selects it again (`selector`).
//! - Claude, maki and agy do not. `HOME` and `XDG_STATE_HOME` also move the
//!   state of every other program the session runs, and setting
//!   `CLAUDE_CONFIG_DIR` at all, to any value, also moves where claude reads
//!   `.claude.json`. So no value of theirs is saved and replayed: a profile
//!   env that sets one is refused when the config is read (`refuse_moved`).
//!
//! The environment a message is sent from can still name another directory
//! than the session's run had. `refuse_lost` says so before anything is
//! interrupted or launched.

use super::Harness;
use crate::transcript::{self, Located};
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The variables that move where `harness` keeps its sessions and that a
/// message cannot restore.
fn moving_vars(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Claude => &["CLAUDE_CONFIG_DIR", "HOME"],
        Harness::Maki => &["XDG_STATE_HOME", "HOME"],
        Harness::Agy => &["HOME"],
        Harness::Codex | Harness::Grok => &[],
    }
}

/// Refuse a profile env that moves where `harness` keeps its sessions to a
/// place a message could not find.
pub(crate) fn refuse_moved(harness: Harness, env: &BTreeMap<String, String>) -> Result<()> {
    if let Some(var) = moving_vars(harness)
        .iter()
        .find(|var| env.contains_key(**var))
    {
        anyhow::bail!(
            "{var} is set in this {harness} entry's env, which moves where {harness} keeps its \
             sessions: a later `hrafnar message` carries no profile env and could not find \
             the session. Remove it from env."
        );
    }
    Ok(())
}

/// The variables a continuation in `project` adds so that `harness` reopens
/// the directory its session was `saved` under: none for a harness without a
/// variable of its own, or for a row that recorded none. A directory that
/// cannot be selected is an error.
pub fn selector(
    harness: Harness,
    saved: Option<&Path>,
    project: &Path,
) -> Result<BTreeMap<String, String>> {
    let Some(saved) = saved else {
        return Ok(BTreeMap::new());
    };
    let selected = match harness {
        Harness::Codex => Some((
            "CODEX_HOME",
            select(
                harness,
                "CODEX_HOME",
                saved,
                transcript::codex_home(Some(""), None, project).as_deref(),
            )?,
        )),
        Harness::Grok => {
            // Left alone when grok would open it anyway, so an ordinary
            // continuation runs with the environment a fresh run has.
            let (resolved, default) = super::grok::homes();
            if resolved.as_deref() == Some(saved) {
                None
            } else {
                Some((
                    "GROK_HOME",
                    select(harness, "GROK_HOME", saved, default.as_deref())?,
                ))
            }
        }
        Harness::Claude | Harness::Maki | Harness::Agy => None,
    };
    Ok(selected
        .map(|(var, value)| (var.to_owned(), value))
        .into_iter()
        .collect())
}

/// The value of `var` that selects `saved`. A path that is not UTF-8 cannot be
/// passed (codex reads its variable as UTF-8 only, and a run's env is text),
/// but is still reached when it is the harness's `default`: `var` is then
/// passed empty, which both harnesses treat as unset, so one in hrafnar's own
/// environment cannot redirect the continuation.
fn select(harness: Harness, var: &str, saved: &Path, default: Option<&Path>) -> Result<String> {
    if let Some(text) = saved.to_str() {
        return Ok(text.to_owned());
    }
    if default == Some(saved) {
        return Ok(String::new());
    }
    anyhow::bail!(
        "the session's {harness} home {} is not valid UTF-8, so {var} cannot select it, and \
         it is not {harness}'s default home",
        saved.display()
    )
}

/// maki-storage's XDG state directory. Neither variable can come from
/// profile env (`refuse_moved`), so launch and message use the same lookup.
pub(super) fn maki_sessions(project: &Path) -> Option<PathBuf> {
    maki_sessions_in(
        project,
        std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
        std::env::home_dir(),
    )
}

fn maki_sessions_in(
    project: &Path,
    state: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    let base = state.filter(|p| p.is_absolute()).or_else(|| {
        let home = home.filter(|p| !p.as_os_str().is_empty())?;
        Some(project.join(home).join(".local/state"))
    })?;
    Some(base.join("maki/sessions"))
}

/// maki-storage/src/id.rs prints the 16 UUID bytes in base58. Each leading
/// zero byte contributes a '1' of its own, lost by integer conversion.
fn maki_uuid_stem(id: &str) -> Option<String> {
    const DIGITS: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    if !matches!(id.len(), 32 | 36) {
        return None;
    }
    let hex = id.replace('-', "");
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut n = u128::from_str_radix(&hex, 16).ok()?;
    let zeros = n.leading_zeros() / 8;
    let mut digits = String::new();
    while n != 0 {
        digits.push(char::from(DIGITS[usize::try_from(n % 58).ok()?]));
        n /= 58;
    }
    digits.extend((0..zeros).map(|_| '1'));
    Some(digits.chars().rev().collect())
}

/// Like maki-storage's `locate_session_file`, also accept a legacy UUID
/// filename. A resumed id may itself be base58. Probe the canonical file
/// directly since opening it need not require permission to list the directory.
fn maki_session_exists(dir: &Path, id: &str) -> bool {
    let canonical = maki_uuid_stem(id);
    let wanted = canonical.as_deref().unwrap_or(id);
    if super::SessionId::is_safe(wanted) && dir.join(format!("{wanted}.jsonl")).is_file() {
        return true;
    }
    let Ok(mut entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.any(|entry| {
        let Ok(entry) = entry else { return false };
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".jsonl")) else {
            return false;
        };
        maki_uuid_stem(stem).as_deref() == Some(wanted) && entry.path().is_file()
    })
}

/// Refuse to continue `session_id` in `project` from this process's
/// environment when its harness would not find it: `saved` is the directory
/// its run recorded. For claude, the vetoes of any launch from this
/// environment come first.
///
/// For claude, maki and agy, when this environment names another directory, or
/// none, and the session is not seen there. Another directory alone is no
/// reason: a home directory that was renamed, or sessions copied to another
/// one, still work. For codex, when the session was archived, which codex
/// refuses to resume. Grok's home is restored.
pub(crate) fn refuse_lost(
    harness: Harness,
    saved: Option<&Path>,
    session_id: &str,
    project: &Path,
) -> Result<()> {
    let (current, exists): (_, fn(&Path, &str) -> bool) = match harness {
        Harness::Codex => {
            let home = saved
                .map(Path::to_path_buf)
                .or_else(|| transcript::codex_home(None, None, project));
            if let Some(home) = home
                && transcript::codex_session_is_archived(Some(&home), session_id)
            {
                anyhow::bail!(
                    "session {session_id} is archived in the codex home {}, and codex does not \
                     resume an archived session\n  \
                     Run `codex unarchive {session_id}` first, with that CODEX_HOME.",
                    home.display()
                );
            }
            return Ok(());
        }
        Harness::Claude => {
            super::claude_compat::refuse_config_dir_in(|name| std::env::var_os(name))?;
            (transcript::claude_config_dir(project), |dir, id| {
                matches!(
                    transcript::find_claude_transcript(Some(dir), id),
                    Located::Found(_)
                        | Located::Ambiguous(_)
                        | Located::Incomplete { seen: Some(_), .. }
                )
            })
        }
        Harness::Agy => (
            transcript::agy_dir(None, project),
            transcript::agy_conversation_exists,
        ),
        Harness::Maki => (maki_sessions(project), maki_session_exists),
        Harness::Grok => return Ok(()),
    };
    let Some(saved) = saved else {
        return Ok(());
    };
    // Only search a different directory. The session need not exist yet
    // in its original one: maki may not have saved its first message.
    if current
        .as_deref()
        .is_some_and(|dir| settled(dir) == settled(saved) || exists(dir, session_id))
    {
        return Ok(());
    }
    let looks = match current {
        Some(dir) => format!("looks under {}, where it is not", dir.display()),
        None => "has no directory to look in".to_owned(),
    };
    let vars = if harness == Harness::Maki {
        "XDG_STATE_HOME and HOME"
    } else {
        "HOME"
    };
    anyhow::bail!(
        "session {session_id} is kept under {}, but with this environment's {vars} {harness} \
         {looks}\n  \
         Send the message with the {vars} the session was started with.",
        saved.display()
    )
}

/// `path` with its longest existing part resolved through symlinks, so two
/// spellings of one directory compare equal before it exists as after.
fn settled(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(real) = std::fs::canonicalize(ancestor) {
            return match path.strip_prefix(ancestor) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            };
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_that_is_not_utf8_is_selected_only_as_the_default() {
        use std::os::unix::ffi::OsStringExt;
        let odd = PathBuf::from(std::ffi::OsString::from_vec(b"/h/\xff/.codex".to_vec()));
        let other = Path::new("/h/other/.codex");
        for (harness, var) in [(Harness::Codex, "CODEX_HOME"), (Harness::Grok, "GROK_HOME")] {
            let err = select(harness, var, &odd, Some(other)).expect_err("not selectable");
            let err = err.to_string();
            assert!(
                err.contains("not valid UTF-8") && err.contains(var),
                "{err}"
            );
            assert!(select(harness, var, &odd, None).is_err());
            // The default is reached with the variable empty, so one in the
            // environment cannot redirect the resume.
            assert_eq!(select(harness, var, &odd, Some(&odd)).expect("default"), "");
            assert_eq!(
                select(harness, var, Path::new("/saved"), Some(other)).expect("utf8"),
                "/saved"
            );
        }
    }

    #[test]
    fn only_codex_and_grok_restore_a_saved_home() {
        let project = Path::new("/project");
        let saved = Path::new("/nowhere/a-saved-home");
        for (harness, var) in [
            (Harness::Codex, Some("CODEX_HOME")),
            (Harness::Grok, Some("GROK_HOME")),
            (Harness::Claude, None),
            (Harness::Maki, None),
            (Harness::Agy, None),
        ] {
            let env = selector(harness, Some(saved), project).expect("selectable");
            assert_eq!(
                env.into_iter().collect::<Vec<_>>(),
                var.map(|var| (var.to_owned(), "/nowhere/a-saved-home".to_owned()))
                    .into_iter()
                    .collect::<Vec<_>>(),
                "{harness}"
            );
            assert!(selector(harness, None, project).expect("none").is_empty());
        }
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target/test-scratch")
                .join(crate::ids::generate_uuid());
            std::fs::create_dir_all(&dir).expect("scratch");
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const SID: &str = "0b7a4c2e-1111-4222-8333-944455556699";

    #[test]
    fn a_session_kept_elsewhere_is_refused_naming_both_directories() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        for harness in [Harness::Claude, Harness::Maki, Harness::Agy] {
            // A session of a home this process does not have, and which its
            // own directory does not hold.
            let err = refuse_lost(harness, Some(Path::new("/other/kept")), SID, project)
                .expect_err("not found from here")
                .to_string();
            assert!(err.contains("/other/kept") && err.contains("HOME"), "{err}");
            // A row that recorded none says nothing.
            refuse_lost(harness, None, SID, project).expect("unknown");
        }
        let own = transcript::claude_config_dir(project).expect("a HOME");
        refuse_lost(Harness::Claude, Some(&own), SID, project).expect("the same directory");
        refuse_lost(Harness::Grok, Some(Path::new("/other/kept")), SID, project)
            .expect("not checked");
    }

    #[test]
    fn maki_uses_only_an_absolute_state_home() {
        let project = Path::new("/project");
        for state in [None, Some(""), Some("relative")] {
            let dir = maki_sessions_in(project, state.map(PathBuf::from), Some("/home/a".into()));
            assert_eq!(dir, Some("/home/a/.local/state/maki/sessions".into()));
        }
        assert_eq!(
            maki_sessions_in(project, Some("/state".into()), None),
            Some("/state/maki/sessions".into())
        );
        assert_eq!(maki_sessions_in(project, None, None), None);
        let own = maki_sessions(project).expect("a state directory");
        refuse_lost(Harness::Maki, Some(&own), SID, project)
            .expect("same directory before first save");
    }

    #[test]
    fn maki_finds_a_copied_session_by_uuid_or_base58() {
        let scratch = Scratch::new();
        let dir = &scratch.0;
        let stem = "2RCrq4DZyDeWk2epFTeHNp";
        assert_eq!(
            maki_uuid_stem("00004c2e-1111-4222-8333-944455556699").as_deref(),
            Some("11V1NKkdC7ZPiZVwQfRhA")
        );
        std::fs::write(dir.join(format!("{stem}.lock")), "").expect("lock");
        assert!(!maki_session_exists(dir, SID));
        for name in [
            stem.to_owned(),
            SID.to_owned(),
            SID.replace('-', "").to_uppercase(),
        ] {
            let path = dir.join(format!("{name}.jsonl"));
            std::fs::write(&path, "").expect("session");
            assert!(maki_session_exists(dir, SID));
            assert!(maki_session_exists(dir, stem));
            std::fs::remove_file(path).expect("remove session");
        }
    }

    #[test]
    fn an_archived_codex_session_is_refused_until_it_is_back() {
        let scratch = Scratch::new();
        let project = Path::new("/project");
        let name = format!("rollout-1-{SID}.jsonl");
        for dir in ["sessions", "archived_sessions"] {
            std::fs::create_dir_all(scratch.0.join(dir)).expect("dir");
        }
        let archived = scratch.0.join("archived_sessions").join(&name);
        std::fs::write(&archived, crate::codex_fixtures::metadata(SID)).expect("rollout");
        let check = || refuse_lost(Harness::Codex, Some(&scratch.0), SID, project);
        let err = check().expect_err("archived").to_string();
        assert!(err.contains("codex unarchive"), "{err}");
        // A reverted thread leaves two, which are archived together.
        let second = scratch.0.join("archived_sessions").join(format!(
            "rollout-2-{SID}_01920000-0000-7000-8000-00000000000a.jsonl"
        ));
        std::fs::copy(&archived, &second).expect("reverted");
        assert!(check().is_err());
        std::fs::rename(&archived, scratch.0.join("sessions").join(&name)).expect("unarchive");
        check().expect("codex can resume it");
    }

    #[test]
    fn one_directory_under_two_spellings_is_the_same_before_it_exists() {
        let scratch = Scratch::new();
        let real = scratch.0.join("real");
        let link = scratch.0.join("link");
        std::fs::create_dir(&real).expect("real");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        assert_eq!(
            settled(&link.join(".claude")),
            settled(&real.join(".claude"))
        );
        assert_eq!(settled(&link), settled(&real));
        assert_ne!(settled(&link.join("a")), settled(&real.join("b")));
    }
}
