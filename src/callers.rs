//! Which Claude Code agent sent a launch: the main conversation, or one of
//! its Agent-tool subagents. No environment variable says so (a subagent's
//! Bash commands carry the main session's `CLAUDE_CODE_SESSION_ID` and
//! nothing more), so the evidence comes from a Claude Code `PreToolUse` hook
//! on Bash (`hrafnar hook claude-pretooluse`, `app::hook`). It sees the
//! command before it runs and the calling agent: an `agent_id` and
//! `agent_type` inside a subagent, neither key on the main thread.
//!
//! The hook cannot pass anything to the command without rewriting it, which
//! would change what permission rules match. So it records an observation
//! here, keyed by the `--launch-id` the command gives, and admission
//! (`launches::Launch::admit_tagged`) resolves the launch's caller from the
//! observations of that id. A launch with no explicit id, or whose command
//! the hook could not read literally, has no caller: unknown, never main.
//!
//! The hook writes and admission reads under one per-id lock, held by
//! admission from its read until its receipt is published, so the receipt
//! reflects every observation published before it. An id is single use, so
//! observations of an id whose receipt exists are inert and need no cleanup.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::data::DataDir;

/// One Bash tool call that named a launch id, as its hook saw it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// The Claude Code session the call was made in.
    pub session: String,
    /// Claude Code's id for the tool call: one per Bash call.
    pub tool_use_id: String,
    /// The subagent that made the call; absent on the main thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// The hrafnar invocation whose claude worker made the call, for a hook
    /// hrafnar registered in a worker it started (`--run`). Absent for a hook
    /// in a Claude Code session hrafnar did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    pub observed_epoch: u64,
}

/// Whose observations a launch is resolved from.
#[derive(Clone, Copy, Debug)]
pub enum Scope<'a> {
    /// A launch entering hrafnar from Claude Code: the run-less observations
    /// of that session.
    Root { session: &'a str },
    /// A launch relayed from invocation `run`: the observations of the hook
    /// hrafnar registered in that invocation's claude worker, in whatever
    /// session it ran.
    Run { run: &'a str },
}

/// Who sent a launch, as resolved at its admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Caller {
    /// The Claude Code session's main conversation. `agent_type` is the
    /// agent the session itself runs as (`claude --agent`), when it does.
    Main {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_type: Option<String>,
    },
    /// An Agent-tool subagent of the session; `agent_id` names its stream
    /// in `hrafnar transcript SESSION --agents`.
    Agent {
        session: String,
        agent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_type: Option<String>,
    },
    /// More than one Bash call named this launch id: the id was reused, so
    /// which call launched it is not known.
    Ambiguous { session: String },
}

fn dir(data: &DataDir) -> Option<PathBuf> {
    Some(data.root()?.join("launches").join("callers"))
}

fn file_name(launch: &str) -> String {
    format!("{launch}.json")
}

/// A tool-call id or agent id as Claude Code writes them: short, and safe to
/// keep in a record. Anything else is not evidence.
pub fn is_safe_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// An agent type is a name Claude Code shows, not an id: free text, bounded.
pub fn is_safe_label(s: &str) -> bool {
    (1..=128).contains(&s.chars().count()) && !s.chars().any(char::is_control)
}

/// Record that a Bash call named `launch`. An identical observation of the
/// same call (a hook delivered twice, or registered in two places) is kept
/// once; one that disagrees with it is kept too, so resolution sees the
/// conflict.
pub fn record(data: &DataDir, launch: &str, observation: &Observation) -> anyhow::Result<()> {
    let dir = dir(data).ok_or_else(|| anyhow::anyhow!("no data directory"))?;
    let name = file_name(launch);
    let path = dir.join(&name);
    crate::fsutil::locked_update(&dir, &name, |text| {
        // Under the lock: an empty text is a fresh id only when no file is
        // there. An existing empty file is damage, and stays unknown.
        let mut all: Vec<Observation> = if text.is_empty() && !path.exists() {
            Vec::new()
        } else {
            // A damaged file stays damaged, so its launch stays unknown.
            parse(text).ok_or_else(|| anyhow::anyhow!("damaged observations"))?
        };
        // The same call seen again, at any time: kept once.
        if all.iter().any(|o| {
            Observation {
                observed_epoch: observation.observed_epoch,
                ..o.clone()
            } == *observation
        }) {
            return Ok(None);
        }
        all.push(observation.clone());
        Ok(Some(serde_json::to_string(&all)?))
    })
}

/// The caller of a launch, resolved from the observations of its id that
/// `scope` covers. `None` is unknown: none in scope, or evidence that cannot
/// be trusted.
pub fn resolve(observations: &[Observation], scope: Scope<'_>) -> Option<Caller> {
    let mine: Vec<&Observation> = observations
        .iter()
        .filter(|o| match scope {
            Scope::Root { session } => o.run.is_none() && o.session == session,
            Scope::Run { run } => o.run.as_deref() == Some(run),
        })
        .collect();
    let first = mine.first()?;
    // One invocation's worker is one claude session; observations of a run
    // from two sessions say two things, and are none.
    if mine.iter().any(|o| o.session != first.session) {
        return None;
    }
    let session = first.session.as_str();
    let mut calls: Vec<&str> = mine.iter().map(|o| o.tool_use_id.as_str()).collect();
    calls.sort_unstable();
    calls.dedup();
    match calls.as_slice() {
        [] => None,
        [_] => {
            // One call; every copy of it must agree on who made it.
            let first = mine[0];
            let agree = mine
                .iter()
                .all(|o| o.agent_id == first.agent_id && o.agent_type == first.agent_type);
            if !agree {
                return None;
            }
            // Claude Code sends `agent_id` only inside a subagent, and
            // `agent_type` also for a session started with `--agent`.
            Some(match &first.agent_id {
                None => Caller::Main {
                    session: session.to_owned(),
                    agent_type: first.agent_type.clone(),
                },
                Some(agent_id) => Caller::Agent {
                    session: session.to_owned(),
                    agent_id: agent_id.clone(),
                    agent_type: first.agent_type.clone(),
                },
            })
        }
        _ => Some(Caller::Ambiguous {
            session: session.to_owned(),
        }),
    }
}

/// The per-id lock, held from reading the observations until the receipt
/// that consumes them is published. The same file `record` locks through
/// `fsutil::locked_update`.
pub struct Held {
    _lock: std::fs::File,
    observations: Option<Vec<Observation>>,
}

impl Held {
    /// The caller from what this lock saw; unknown when the observations
    /// could not be read.
    pub fn caller(&self, scope: Scope<'_>) -> Option<Caller> {
        resolve(self.observations.as_deref()?, scope)
    }
}

/// Take the lock for `launch` and read its observations. `None` when the
/// lock cannot be taken: the launch then goes ahead with no caller.
pub fn hold(data: &DataDir, launch: &str) -> Option<Held> {
    let dir = dir(data)?;
    std::fs::create_dir_all(&dir).ok()?;
    let name = file_name(launch);
    let lock = open_lock(&dir.join(format!("{name}.lock")))?;
    let observations = read(&dir.join(&name));
    Some(Held {
        _lock: lock,
        observations,
    })
}

fn open_lock(path: &Path) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .ok()?;
    loop {
        // SAFETY: a valid fd owned by `file`; closing it releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Some(file);
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
}

/// `Some(empty)` when nothing was observed; `None` when the file is there
/// but unreadable or damaged, which must not read as no observation.
fn read(path: &Path) -> Option<Vec<Observation>> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    }
}

/// The stored observations, held to the hook's own checks: a record is
/// evidence only if every field is what the hook would have written. An
/// `agent_id` key present with anything but an id (an explicit null among
/// them) would otherwise deserialize as absent, and read as main.
fn parse(text: &str) -> Option<Vec<Observation>> {
    let serde_json::Value::Array(values) = parse_strict(text)? else {
        return None;
    };
    values
        .into_iter()
        .map(|v| {
            let optional = |key: &str, ok: fn(&str) -> bool| match v.get(key) {
                None => Some(None),
                Some(serde_json::Value::String(s)) if ok(s) => Some(Some(s.clone())),
                Some(_) => None,
            };
            let session = v.get("session")?.as_str()?;
            let call = v.get("tool_use_id")?.as_str()?;
            if !crate::harness::SessionId::is_safe(session) || !is_safe_id(call) {
                return None;
            }
            Some(Observation {
                session: session.to_owned(),
                tool_use_id: call.to_owned(),
                agent_id: optional("agent_id", is_safe_id)?,
                agent_type: optional("agent_type", is_safe_label)?,
                run: optional("run", is_safe_id)?,
                observed_epoch: v.get("observed_epoch")?.as_u64()?,
            })
        })
        .collect()
}

/// JSON with every object's keys distinct. `serde_json::Value` keeps the
/// last of a repeated key, so `"agent_id":null,"agent_id":"x"` would pass a
/// field check that the first copy fails; evidence that says two things is
/// none.
pub fn parse_strict(text: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<Strict>(text).ok().map(|s| s.0)
}

struct Strict(serde_json::Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> serde::de::Visitor<'de> for StrictVisitor {
    type Value = serde_json::Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("JSON without repeated keys")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
        Ok(serde_json::Number::from_f64(v).map_or(serde_json::Value::Null, Into::into))
    }
    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(Strict(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(out.into())
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let Strict(value) = map.next_value()?;
            if out.insert(key.clone(), value).is_some() {
                return Err(serde::de::Error::custom(format!("repeated key {key}")));
            }
        }
        Ok(out.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Scope<'static> = Scope::Root { session: "s" };

    fn seen(session: &str, call: &str, agent: Option<&str>) -> Observation {
        Observation {
            session: session.to_owned(),
            tool_use_id: call.to_owned(),
            agent_id: agent.map(str::to_owned),
            agent_type: agent.map(|_| "general-purpose".to_owned()),
            run: None,
            observed_epoch: 1,
        }
    }

    fn in_run(session: &str, call: &str, agent: Option<&str>, run: &str) -> Observation {
        Observation {
            run: Some(run.to_owned()),
            ..seen(session, call, agent)
        }
    }

    #[test]
    fn a_run_scope_takes_only_that_runs_worker_observations() {
        let run = Scope::Run { run: "r1" };
        let all = [
            seen("entry", "t0", None),
            in_run("worker", "t1", Some("a1"), "r1"),
            in_run("other", "t2", None, "r2"),
        ];
        assert_eq!(
            resolve(&all, run),
            Some(Caller::Agent {
                session: "worker".into(),
                agent_id: "a1".into(),
                agent_type: Some("general-purpose".into()),
            })
        );
        // The entry session's run-less observation is not a worker's.
        assert_eq!(resolve(&all, Scope::Root { session: "worker" }), None);
        assert!(matches!(
            resolve(&all, Scope::Root { session: "entry" }),
            Some(Caller::Main { .. })
        ));
        // A run seen from two sessions says two things.
        let split = [
            in_run("w1", "t1", None, "r1"),
            in_run("w2", "t2", None, "r1"),
        ];
        assert_eq!(resolve(&split, run), None);
    }

    #[test]
    fn one_call_names_main_or_its_agent() {
        assert_eq!(
            resolve(&[seen("s", "t1", None)], S),
            Some(Caller::Main {
                session: "s".into(),
                agent_type: None,
            })
        );
        // A session started with `--agent`: a type and no id.
        let mut typed = seen("s", "t1", None);
        typed.agent_type = Some("reviewer".into());
        assert_eq!(
            resolve(&[typed], S),
            Some(Caller::Main {
                session: "s".into(),
                agent_type: Some("reviewer".into()),
            })
        );
        assert_eq!(
            resolve(&[seen("s", "t1", Some("a1"))], S),
            Some(Caller::Agent {
                session: "s".into(),
                agent_id: "a1".into(),
                agent_type: Some("general-purpose".into()),
            })
        );
    }

    #[test]
    fn another_session_or_nothing_is_unknown_never_main() {
        assert_eq!(resolve(&[], S), None);
        assert_eq!(resolve(&[seen("other", "t1", None)], S), None);
    }

    #[test]
    fn two_calls_naming_one_id_are_ambiguous() {
        let both = [seen("s", "t1", None), seen("s", "t2", Some("a1"))];
        assert_eq!(
            resolve(&both, S),
            Some(Caller::Ambiguous {
                session: "s".into()
            })
        );
    }

    #[test]
    fn copies_of_one_call_that_disagree_are_unusable() {
        let copies = [seen("s", "t1", None), seen("s", "t1", Some("a1"))];
        assert_eq!(resolve(&copies, S), None);
        let same = [seen("s", "t1", Some("a1")), seen("s", "t1", Some("a1"))];
        assert!(matches!(resolve(&same, S), Some(Caller::Agent { .. })));
    }

    #[test]
    fn recorded_observations_resolve_under_the_lock_and_damage_is_unknown() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(crate::ids::generate_uuid());
        let data = DataDir::at(root.clone());
        let o = seen("s", "t1", Some("a1"));
        record(&data, "job", &o).expect("record");
        record(&data, "job", &o).expect("duplicate delivery");
        let held = hold(&data, "job").expect("lock");
        assert_eq!(held.observations.as_ref().map(Vec::len), Some(1));
        assert!(matches!(held.caller(S), Some(Caller::Agent { .. })));
        drop(held);
        let path = dir(&data).expect("dir").join(file_name("job"));
        std::fs::write(&path, "[{\"session\":").expect("damage");
        assert_eq!(hold(&data, "job").expect("lock").caller(S), None);
        // An explicit null is not an absent key: not main, unknown.
        std::fs::write(
            &path,
            r#"[{"session":"s","tool_use_id":"t1","agent_id":null,"observed_epoch":1}]"#,
        )
        .expect("null id");
        assert_eq!(hold(&data, "job").expect("lock").caller(S), None);
        assert!(record(&data, "job", &o).is_err(), "damage stays damage");
        // A truncated file is damage too, not a fresh id.
        std::fs::write(&path, "").expect("truncate");
        assert!(record(&data, "job", &o).is_err());
        assert_eq!(hold(&data, "job").expect("lock").caller(S), None);
        assert_eq!(hold(&data, "none").expect("lock").caller(S), None);
        let _ = std::fs::remove_dir_all(root);
    }
}
