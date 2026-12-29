//! Session steering, validation, and inherited launch settings.

use anyhow::{Result, bail};

use super::{format_runtime, run_exit, selected_root};
// Interrupt remains a separate verb owner; message composes its signalling
// and wording without duplicating it or moving storage policy into the app.
use crate::supervisor::StopCause;
use crate::{config, config_write, harness, inflight, input, interrupt_cmd, project, sessions};

/// The harness a `hrafnar message` talks to: the one the sidecar recorded for the
/// session.
///
/// A session belongs to exactly one harness, and the only place an operator
/// gets a session ID from is `hrafnar`'s own output, whose run wrote that record.
/// So there is nothing to ask for: no `--harness`, and no scanning harness
/// session stores. No record means the session is not one this host's `hrafnar`
/// created: another host's (whose harness store is not here either), one made
/// outside `hrafnar`, or a lost log. That is an error, not a guess.
///
/// A recorded harness is still parsed, so a row naming a harness this build
/// does not drive cannot turn into an unrunnable invocation.
///
/// Recognising the name is not the same as the current runner understanding
/// the session. Every recognised name has had one integration, so the two
/// coincide. They stop coinciding if a name that rows already record is ever
/// given a new integration: rows the earlier one wrote would parse as the new
/// one. The stale-session gate does
/// not cover that (rows with no usable epoch bypass it), so re-adding a name
/// must come with a compatibility check here, a minimum `hrafnar_version` per
/// harness below which rows are refused, with the crate version bumped past
/// every build of the old integration (rows record `CARGO_PKG_VERSION`), and
/// a missing or malformed version refused.
fn resume_record<'a, T>(
    session_id: &str,
    snapshot: &'a sessions::query::Snapshot<T>,
) -> Result<(&'a sessions::SessionRow<T>, harness::Harness)> {
    let record = snapshot.require(session_id)?.latest();
    let Ok(harness) = record.harness.parse::<harness::Harness>() else {
        bail!(
            "session {session_id} was recorded for harness '{}', which hrafnar no \
             longer supports\n  supported: {}",
            record.harness,
            harness::Harness::supported()
        );
    };
    Ok((record, harness))
}

/// Refuse to continue a session part of whose record cannot be read. What a
/// message continues with is decided from all of its rows: the settings from
/// the latest, the credential source from its `run` row, the need for nested
/// calls from any, the cache's age from every one. Missing one, each of those
/// falls back to another answer and nothing would say so. A message only
/// handed to a run in flight decides none of them, so it is not refused.
fn whole_record<T>(session_id: &str, snapshot: &sessions::query::Snapshot<T>) -> Result<()> {
    snapshot.hidden(session_id).map_or(Ok(()), Err)
}

/// The project a message to `session_id` runs in, with its config: the one
/// the session was started in, never the caller's directory.
///
/// Deciding it from the cwd would run a message sent from another checkout
/// there, under that checkout's audit id and privacy setting, and file the row
/// under it, after which the next resume would inherit the misfiled row. So
/// the project comes from the session's record (or, for a fresh run still in
/// flight, its marker) and `-C` can only confirm it.
///
/// Everything is checked before anything is interrupted: the recorded root
/// must still exist and hold its `.hrafnar.toml` directly (every recorded run
/// required one, so its absence is drift, and walking up instead would adopt an
/// ancestor's audit id and privacy), and that config must parse. The audit id
/// must match the record too: a path alone cannot tell the original checkout
/// from another project initialized in its place.
struct MessageTarget {
    config: config::HrafnarConfig,
}

/// A snapshot to compare with a newly loaded target after interruption. Keeping
/// this distinct from launch policy prevents reusing the first filesystem check.
/// Privacy is part of it: the launch's journal is routed by it before the
/// interrupt, and the rows written after must go to the same family.
#[derive(PartialEq, Eq)]
struct TargetIdentity {
    root: project::ProjectRoot,
    audit: Option<crate::data::AuditId>,
    private: bool,
}

impl MessageTarget {
    fn identity(&self) -> Result<TargetIdentity> {
        Ok(TargetIdentity {
            root: self.config.require_project_root()?.clone(),
            audit: self.config.audit.id.clone(),
            private: self.config.audit.private,
        })
    }

    fn family(&self) -> crate::data::LogFamily {
        if self.config.audit.private {
            crate::data::LogFamily::Private
        } else {
            crate::data::LogFamily::Public
        }
    }
}

fn message_target<T>(
    session_id: &str,
    record: Option<&sessions::SessionRow<T>>,
    marker_project: Option<&str>,
    selector: Option<&str>,
) -> Result<MessageTarget> {
    let recorded = match (record.map(|r| r.project.as_str()), marker_project) {
        (Some(r), Some(m)) if !project::same_project(r, std::path::Path::new(m)) => bail!(
            "session {session_id} is recorded in {r} but its turn in flight runs in {m}\n  \
             Refusing to guess which project the message belongs to."
        ),
        (Some(p), _) | (None, Some(p)) => p,
        (None, None) => return Err(sessions::query::not_found(session_id)),
    };
    let root = std::path::PathBuf::from(recorded);
    if !root.is_dir() {
        bail!(
            "session {session_id} belongs to {recorded}, which no longer exists\n  \
             `hrafnar sessions {session_id}` still shows what it recorded."
        );
    }
    if let Some(sel) = selector {
        let selected = selected_root(sel)?;
        sessions::query::assert_project(session_id, recorded, selected.as_path(), sel)?;
    }
    // Under a pin only a session of the pinned project, continued on the
    // pinned file: a continuation keeps the session's own settings, so the
    // pin decides which sessions, not which model.
    let cfg = match project::pinned()? {
        Some(file) => {
            let pinned = project::ProjectRoot::from_config_path(&file)?;
            if !project::same_project(recorded, pinned.as_path()) {
                bail!(
                    "session {session_id} belongs to {recorded}, not {}, the project {} pins",
                    pinned.as_path().display(),
                    project::PIN_ENV
                );
            }
            config::load(&config::Selection::Pinned(file))?
        }
        None => config::load(&config::Selection::Exact(root))?,
    };
    let root = cfg.require_project_root()?.as_path();
    if let Some(rec) = record
        && let Some(recorded_id) = crate::data::AuditId::from_record(&rec.audit_id)
        && cfg.audit.id.as_ref() != Some(&recorded_id)
    {
        // Empty historical ids carry no identity assertion.
        let current_audit_id = cfg.audit.id.as_deref().unwrap_or("none");
        bail!(
            "session {session_id} was recorded under audit id {} but {} now has {}\n  \
             The checkout at that path is not the project the session was started in.",
            rec.audit_id,
            root.display(),
            current_audit_id
        );
    }
    Ok(MessageTarget { config: cfg })
}

/// Whether the session's own fresh launch (its `run` row) authenticated with
/// `claude_token_command`. Later rows only report what each attempt used, so
/// they neither grant nor revoke this; a session whose run row predates the
/// field carries no such policy.
fn session_uses_token_command<T>(
    snapshot: &sessions::query::Snapshot<T>,
    record: &sessions::SessionRow<T>,
    project_root: &std::path::Path,
) -> bool {
    // Bound to the session this message was validated against (its audit
    // id, this host), so a row from another host or audit trail sharing the
    // data directory cannot opt this continuation into the local command.
    let host = crate::config::hostname();
    // An empty historical id identifies nothing, so it cannot bind a policy.
    if record.audit_id.is_empty() {
        return false;
    }
    // `same_project` per row, not a memoised `project::ProjectMatch`: only
    // this session's rows are matched, and a row recording the canonical
    // root (every new row) matches by raw equality with no filesystem IO.
    // A memo kept for the command would also answer the checks repeated
    // after steering from before the interrupt, which they exist to avoid.
    snapshot.find(&record.session_id).is_some_and(|session| {
        session.rows.iter().any(|row| {
            row.kind == sessions::SessionKind::Run
                && row.harness == harness::Harness::Claude.as_str()
                && crate::host::Host::new(&row.hostname) == host
                && row.audit_id == record.audit_id
                && crate::project::same_project(&row.project, project_root)
                && row.credential.as_deref()
                    == Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND)
        })
    })
}

/// Whether the session is a token-command session. A session's credential
/// source is fixed when it is created, so any marker or row of it gives the
/// same answer: a marker that declares it is read first (a first turn in
/// flight has no row yet), then the session's `run` row. A marker from before
/// markers declared it says nothing.
fn token_command_session<T>(
    marker: Option<&inflight::Marker>,
    snapshot: &sessions::query::Snapshot<T>,
    record: Option<&sessions::SessionRow<T>>,
    project_root: &std::path::Path,
) -> bool {
    if let Some(declared) = marker.and_then(|m| m.credential.as_deref()) {
        return declared == harness::claude_token::CREDENTIAL_TOKEN_COMMAND;
    }
    record.is_some_and(|r| session_uses_token_command(snapshot, r, project_root))
}

/// What continuing the session needs, settled before anything is
/// interrupted: a refusal found after the interrupt would cost the turn in
/// flight and deliver nothing.
struct Prepared {
    harness: harness::Harness,
    /// For every turn this command goes on to start. A run in flight that
    /// takes the message has its own.
    admission: harness::Admission,
    /// Claude only: the session is a token-command session.
    token_command: bool,
    /// The token fetched for it; `None` when the environment already has one.
    token: Option<harness::claude_token::ClaudeToken>,
    /// A claude turn in flight whose marker declares no source cannot be
    /// signalled: an older `hrafnar` wrote it, the session has no row to
    /// read the source from, and that first turn may be a token retry whose
    /// source its writer drops when it is interrupted. Only when the token
    /// could matter: the command is configured and the environment has none.
    refuse_undeclared: bool,
    /// `Plan::nested`.
    nested: bool,
}

impl Prepared {
    /// The credential source a claude marker of this session must declare.
    fn credential(&self) -> Option<&'static str> {
        credential_source(self.harness, self.token_command)
    }
}

/// The credential source a claude marker of a session must declare, from
/// whether it is a token-command session; none for another harness.
fn credential_source(kind: harness::Harness, token_command: bool) -> Option<&'static str> {
    (kind == harness::Harness::Claude).then_some(if token_command {
        harness::claude_token::CREDENTIAL_TOKEN_COMMAND
    } else {
        harness::claude_token::CREDENTIAL_LOGIN
    })
}

/// The vetoes against continuing a session that need nothing run to decide,
/// and what they leave for the effectful part to do. One definition for
/// `prepare` and for the dry run's preview, so the preview cannot drift from
/// the refusals it previews.
struct Plan {
    harness: harness::Harness,
    /// The saved home's selector, for the version check.
    env: std::collections::BTreeMap<String, String>,
    token_command: bool,
    /// The token command to run; `None` when no token is needed or the
    /// environment already has one.
    fetch: Option<String>,
    refuse_undeclared: bool,
    /// The session needs nested calls (`nested_seen`), so its broker must
    /// start before anything is interrupted. Starting it is the caller's.
    nested: bool,
}

/// The side-effect-free vetoes of `prepare`, in its order; `tail` is the
/// line each refusal ends on. All of them come before the version probe and
/// the token command: neither is worth running for a message refused anyway.
fn plan<T>(
    session_id: &str,
    marker: Option<&inflight::Marker>,
    snapshot: &sessions::query::Snapshot<T>,
    record: Option<&sessions::SessionRow<T>>,
    project_root: &std::path::Path,
    cfg: &config::HrafnarConfig,
    tail: &str,
) -> Result<Plan> {
    let named = marker
        .map(|m| m.harness.as_str())
        .or(record.map(|r| r.harness.as_str()))
        .unwrap_or_default();
    let Ok(harness_name) = named.parse::<harness::Harness>() else {
        bail!(
            "session {session_id} runs on harness '{named}', which hrafnar does not support\n  \
             {tail}"
        );
    };
    let home = session_home(harness_name, marker, record);
    refuse_continuation(harness_name, project_root, session_id, home, tail)?;
    // The saved home must be selectable before the turn is signalled;
    // `RunSettings::from_inherited` checks again on the row as it is then.
    let env = harness::home_selector(harness_name, home, project_root)
        .map_err(|e| anyhow::anyhow!("{e}\n  {tail}"))?;
    let configured = match cfg.claude_token_command() {
        Some(command) => TokenConfig::Set(command),
        None => TokenConfig::Unset {
            pinned: cfg.files().pinned,
        },
    };
    let CredentialPlan {
        token_command,
        fetch,
        refuse_undeclared,
    } = credential_plan(
        session_id,
        harness_name,
        marker,
        snapshot,
        record,
        project_root,
        configured,
        harness::claude_token::env_has_token(None),
        tail,
    )?;
    // The session's instruction files are read again for the resume: one
    // gone missing refuses now, before a turn is interrupted. Only for a row
    // that is claude's as well, so a marker disagreeing with it cannot make
    // another harness's row speak for the files.
    if harness_name == harness::Harness::Claude
        && let Some(files) = record
            .filter(|r| r.harness == harness::Harness::Claude.as_str())
            .and_then(|r| r.claudemd.as_ref())
    {
        harness::claudemd::assemble(files).map_err(|e| {
            anyhow::anyhow!(
                "{e:#}\n  The session's claudemd files are read again on every message. {tail}"
            )
        })?;
    }
    let nested = nested_seen(
        snapshot,
        marker,
        &SessionAnchor {
            session_id,
            audit: cfg.audit.id.as_ref().map(crate::data::AuditId::as_str),
            harness: harness_name.as_str(),
            project: project_root,
        },
    );
    Ok(Plan {
        harness: harness_name,
        env,
        token_command,
        fetch,
        refuse_undeclared,
        nested,
    })
}

/// `claude_token_command` as the config gives it.
#[derive(Clone, Copy)]
enum TokenConfig<'a> {
    Set(&'a str),
    /// `pinned`: the project is pinned, so the global config that would set
    /// it is not read at all.
    Unset {
        pinned: bool,
    },
}

/// What `plan` settles about the session's claude credential.
struct CredentialPlan {
    token_command: bool,
    fetch: Option<String>,
    refuse_undeclared: bool,
}

/// `plan`'s credential vetoes, apart from the harness-binary lookup before
/// them so they can be tested without one; `env_token` is whether this
/// process's environment already supplies a claude token.
#[allow(clippy::too_many_arguments)]
fn credential_plan<T>(
    session_id: &str,
    harness_name: harness::Harness,
    marker: Option<&inflight::Marker>,
    snapshot: &sessions::query::Snapshot<T>,
    record: Option<&sessions::SessionRow<T>>,
    project_root: &std::path::Path,
    configured: TokenConfig<'_>,
    env_token: bool,
    tail: &str,
) -> Result<CredentialPlan> {
    let claude = harness_name == harness::Harness::Claude;
    // The marker decides, but a run row already on record can contradict a
    // marker declaring the session's own login, and the session's source
    // never changes: refused now, before the turn is signalled. (A marker
    // declaring the token beside a row without it is an older row that lost
    // it; the marker is right.)
    if claude
        && marker.and_then(|m| m.credential.as_deref())
            == Some(harness::claude_token::CREDENTIAL_LOGIN)
        && record.is_some_and(|r| session_uses_token_command(snapshot, r, project_root))
    {
        bail!(
            "session {session_id}: its turn in flight declares claude's own login, but the \
             session was created with a claude_token_command token\n  {tail}"
        );
    }
    let token_command = claude && token_command_session(marker, snapshot, record, project_root);
    let refuse_undeclared = claude
        && record.is_none()
        && !token_command
        && matches!(configured, TokenConfig::Set(_))
        && !env_token;
    // A token in this process's environment still wins, as on any launch
    // (`hrafnar man claude-token`); the session keeps its recorded source either way.
    let fetch = if token_command && !env_token {
        let TokenConfig::Set(command) = configured else {
            if matches!(configured, TokenConfig::Unset { pinned: true }) {
                bail!(
                    "session {session_id} was created with a token from claude_token_command, \
                     which {} keeps out of reach by not reading the global config\n  \
                     Set CLAUDE_CODE_OAUTH_TOKEN in the environment instead. {tail}",
                    crate::project::PIN_ENV
                );
            }
            bail!(
                "session {session_id} was created with a token from claude_token_command, which \
                 the global config does not set\n  {tail}"
            );
        };
        Some(command.to_owned())
    } else {
        None
    };
    Ok(CredentialPlan {
        token_command,
        fetch,
        refuse_undeclared,
    })
}

#[allow(clippy::too_many_arguments)]
async fn prepare<T>(
    session_id: &str,
    marker: Option<&inflight::Marker>,
    snapshot: &sessions::query::Snapshot<T>,
    record: Option<&sessions::SessionRow<T>>,
    project_root: &std::path::Path,
    cfg: &config::HrafnarConfig,
    lifecycle: &crate::supervisor::Lifecycle,
    launch: &crate::launches::Launch,
) -> Result<Prepared> {
    const NOTHING: &str = "Nothing was interrupted or sent.";
    let Plan {
        harness: harness_name,
        env,
        token_command,
        fetch,
        refuse_undeclared,
        nested,
    } = plan(
        session_id,
        marker,
        snapshot,
        record,
        project_root,
        cfg,
        NOTHING,
    )?;
    // For the turn this command may start itself, checked here and never
    // again: refused now, it has interrupted and taken nothing.
    let admission = super::admission::admit(
        &super::admission::Target {
            harness: harness_name,
            project: project_root,
            env: Some(&env),
            lifecycle,
        },
        Some(launch),
        NOTHING,
    )
    .await?;
    let token = if let Some(command) = fetch {
        let source = harness::claude_token::TokenSource::new(command);
        let teardown = crate::contained::Settings::default();
        match source.fetch(lifecycle, &teardown, Some(launch)).await {
            Ok(token) => {
                errln!("credential: claude_token_command (inherited from the session record)");
                Some(token)
            }
            Err(harness::claude_token::NoToken::Stopped(_)) => {
                return Err(lifecycle.stopped(|cause| format!("{cause}.\n  {NOTHING}")));
            }
            Err(why) => bail!(
                "session {session_id} needs a token from claude_token_command: {why}\n  {NOTHING}"
            ),
        }
    } else {
        None
    };
    Ok(Prepared {
        harness: harness_name,
        admission,
        token_command,
        token,
        refuse_undeclared,
        nested,
    })
}

/// The directory the session is kept under: from its row or, when that
/// recorded none (a first turn in flight has no row yet, an older row may not
/// say), from the marker of the turn in flight, which its row will repeat.
fn session_home<'a, T>(
    harness: harness::Harness,
    marker: Option<&'a inflight::Marker>,
    record: Option<&'a sessions::SessionRow<T>>,
) -> Option<&'a std::path::Path> {
    record
        .and_then(|record| record.harness_home(harness))
        .or_else(|| marker.and_then(|m| m.home.as_deref()))
}

/// The vetoes against continuing `session_id` of `harness` in `project`,
/// `home` being the directory its run recorded, checked before a turn in
/// flight is ended: a refusal found only after the interrupt would cost the
/// turn and deliver nothing. `tail` is the line each refusal ends on. A
/// missing binary also gets the ssh-command PATH note, and only it: a session
/// the harness lost is not a PATH problem.
fn refuse_continuation(
    harness: harness::Harness,
    project: &std::path::Path,
    session_id: &str,
    home: Option<&std::path::Path>,
    tail: &str,
) -> Result<()> {
    harness::refuse_unlaunchable(harness, project)
        .map_err(|e| anyhow::anyhow!("{e}\n  {tail}{}", crate::remote::ssh_path_note()))?;
    harness::refuse_lost(harness, home, session_id, project)
        .map_err(|e| anyhow::anyhow!("{e}\n  {tail}"))
}

/// A dry run's warning that the message it previews would be refused, when
/// this command had to start the turn itself: `prepare`'s vetoes in its
/// order, up to the token command, which is not run for a preview, then the
/// broker a session that needs nested calls must start.
async fn warn_unsupported<T>(
    session_id: &str,
    marker: Option<&inflight::Marker>,
    snapshot: &sessions::query::Snapshot<T>,
    record: Option<&sessions::SessionRow<T>>,
    project: &std::path::Path,
    cfg: &config::HrafnarConfig,
    lifecycle: &crate::supervisor::Lifecycle,
) -> Option<(Option<&'static str>, bool)> {
    const REFUSED: &str = "The real command would be refused.";
    let plan = match plan(session_id, marker, snapshot, record, project, cfg, REFUSED) {
        Ok(plan) => plan,
        Err(e) => {
            errln!("warning: {e:#}");
            return None;
        }
    };
    let checks = (
        credential_source(plan.harness, plan.token_command),
        plan.refuse_undeclared,
    );
    // Only binding says whether the broker can start, so the preview binds
    // one in hrafnar's own data directory and lets it go
    // (`brokered::probe`).
    if plan.nested
        && let Err(e) = super::brokered::probe(crate::data::DataDir::process())
    {
        errln!("warning: {e:#}\n  {REFUSED}");
        return Some(checks);
    }
    super::admission::warn_unsupported(&super::admission::Target {
        harness: plan.harness,
        project,
        env: Some(&plan.env),
        lifecycle,
    })
    .await;
    Some(checks)
}

/// The dry run's preview of what `steer` would refuse on the session as
/// first observed, through the checks `steer` itself makes
/// (`refuse_marker`, `refuse_credential`, `on_running`). What ends the real
/// command with an error (a relay cycle, a run being cleaned up, a claim or
/// closure that cannot be read, another project) ends the preview with it;
/// `Some` is a reason a `--no-continue` send would not be delivered, which
/// the preview answers as the send does. A continuing send's refusals of the
/// turn itself (its credential, a harness it cannot interrupt) warn, as
/// `plan`'s do. `checks` is `plan`'s credential source and
/// `refuse_undeclared`, absent under `--no-continue` or when `plan` refused.
fn preview_steer(
    session_id: &str,
    sid: &harness::SessionId,
    observation: &sessions::query::Observation,
    project: &std::path::Path,
    no_continue: bool,
    checks: Option<(Option<&'static str>, bool)>,
) -> Result<Option<String>> {
    const REFUSED: &str = "The real command would be refused.";
    let data = crate::data::DataDir::process();
    match observation.state(session_id) {
        sessions::query::State::Ambiguous => {
            bail!("{}", observation.ambiguous_reason(session_id))
        }
        sessions::query::State::CleanupPending(m) => {
            bail!("{}", interrupt_cmd::cleanup_pending_message(session_id, m))
        }
        sessions::query::State::InFlight(m) | sessions::query::State::HandoffPending(m) => {
            refuse_marker(session_id, m, project)?;
            if let Some((credential, undeclared)) = checks
                && let Err(e) = refuse_credential(session_id, m, credential, undeclared)
            {
                errln!("warning: {e:#}\n  {REFUSED}");
            }
            if m.phase != inflight::Phase::Running {
                errln!(
                    "session {session_id} is being recorded; a real message would wait for its \
                     handoff and look again"
                );
                return Ok(None);
            }
            Ok(match on_running(data, m, no_continue)? {
                OnRunning::Refused(why) => Some(why),
                OnRunning::Uninterruptible(why) => {
                    errln!("warning: session {session_id}: {why}\n  {REFUSED}");
                    None
                }
                OnRunning::Proceed { .. } => None,
            })
        }
        sessions::query::State::Queued | sessions::query::State::Inactive => {
            match crate::claims::observe(data, sid, None) {
                crate::claims::Seen::Refused(why) => bail!("{why}"),
                crate::claims::Seen::Held { launch, .. }
                    if crate::broker::relay_context().claim_cycle(&launch) =>
                {
                    bail!("{}", interrupt_cmd::cycle_message(session_id))
                }
                crate::claims::Seen::Held { launch, owner } => {
                    errln!(
                        "session {session_id} is held by launch {launch} (hrafnar pid {owner}); \
                         a real message would wait for it"
                    );
                    Ok(None)
                }
                crate::claims::Seen::Free if no_continue => {
                    Ok(Some("no run in flight could take it".into()))
                }
                crate::claims::Seen::Free => Ok(None),
            }
        }
    }
}

/// When `id` names no session but is a launch on this host: the session it
/// runs or recorded, when exactly one is evidenced (a classified turn in
/// flight of that launch, or a row this host recorded for it); else where to
/// look. A launch id is printed first on a run's output, and the session id
/// only after the run, so the mix-up is an easy one. Only pointed at, never
/// followed: whether that session can take a message is `hrafnar message`'s
/// own admission to decide.
fn launch_pointer<T>(
    id: &str,
    observation: &sessions::query::Observation,
    snapshot: &sessions::query::Snapshot<T>,
) -> Option<String> {
    let launch = crate::launches::LaunchId::try_from(id.to_owned()).ok()?;
    let data = crate::data::DataDir::process();
    crate::launches::read_receipt(data, &launch).ok()??;
    let host = crate::config::hostname();
    let mut live: Vec<&str> = observation
        .live
        .iter()
        .filter(|m| m.launch.as_deref() == Some(id) && !m.cleanup_pending())
        .map(|m| m.session_id.as_str())
        .collect();
    let mut recorded: Vec<&str> = snapshot
        .rows
        .iter()
        .filter(|r| r.launch.as_deref() == Some(id) && crate::host::Host::new(&r.hostname) == host)
        .map(|r| r.session_id.as_str())
        .collect();
    for list in [&mut live, &mut recorded] {
        list.sort_unstable();
        list.dedup();
    }
    let usable = |s: &str| harness::SessionId::parse(s).is_ok();
    let found = match (live.as_slice(), recorded.as_slice()) {
        ([session], []) if usable(session) => {
            Some(format!("has a turn in flight on session {session}"))
        }
        ([], [session]) if usable(session) => Some(format!("recorded session {session}")),
        ([a], [b]) if a == b && usable(a) => {
            Some(format!("recorded session {a}, with a turn in flight"))
        }
        _ => None,
    };
    Some(match found {
        Some(what) => format!(
            "{id} is a launch id, not a session id: launch {id} {what}\n  \
             `hrafnar message` takes the session id (the `session:` line of a run's output), \
             or the launch as `hrafnar message --launch {id}`."
        ),
        None => format!(
            "{id} is a launch id, not a session id\n  \
             `hrafnar sessions --launch {id}` shows what it ran; `hrafnar message` takes a \
             session id from there, or the launch as `hrafnar message --launch {id}`."
        ),
    })
}

/// What a message that ends before it is sent leaves undone.
const NOT_SENT: &str = "Nothing was sent.";

fn stopped_unsent(lifecycle: &crate::supervisor::Lifecycle) -> anyhow::Error {
    lifecycle.stopped(|cause| format!("{cause}.\n  {NOT_SENT}"))
}

/// What the continuation limit decided for a message that was not refused.
struct Gate {
    /// The line said about the session's age, if it has one to say.
    line: Option<String>,
    /// `--cold` lifted a refusal: the line already warned of reprocessing.
    cold: bool,
}

/// What steering did to the turn in flight, kept outside the steering future
/// so a refusal, a failure or a stop after it can still say so.
#[derive(Clone, Copy, Default)]
struct Acted {
    /// An interrupt of the turn was about to be requested: from here on it
    /// may have been interrupted.
    requested: bool,
    /// The interrupt's outcome, once known: whether the turn ended
    /// interrupted (`false`: it finished on its own first).
    outcome: Option<bool>,
}

impl Acted {
    fn interrupted(self) -> bool {
        self.outcome == Some(true)
    }
}

/// A published message whose fate could not be established: it may have
/// been taken, so no refusal note may add that nothing was sent.
#[derive(Debug)]
struct UnknownTake(String);

impl std::fmt::Display for UnknownTake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnknownTake {}

/// `why`, saying what became of the turn in flight when steering acted on
/// it: interrupted, or possibly interrupted when the outcome never came. A
/// turn that finished on its own before the interrupt took effect needs no
/// note. Every refusal after an interrupt goes through this, once, at the
/// caller of the steering.
fn interrupted_note(why: anyhow::Error, acted: Acted) -> anyhow::Error {
    let turn = match acted.outcome {
        Some(true) => "The turn that was in flight was interrupted.",
        Some(false) => return why,
        None if acted.requested => {
            "This message set out to interrupt the turn that was in flight; it may have been \
             interrupted."
        }
        None => return why,
    };
    // A refusal about a turn seen after the one acted on says nothing of
    // that one was interrupted; the accounting here is the whole message's.
    let text = format!("{why:#}").replace("Nothing was interrupted or sent.", "Nothing was sent.");
    let sent = if why.downcast_ref::<UnknownTake>().is_some()
        || text.to_lowercase().contains("nothing was sent")
    {
        ""
    } else {
        " Nothing was sent."
    };
    super::brokered::reword(&why, format!("{text}\n  {turn}{sent}"))
}

/// Why the launch whose run `marker` names takes no new message, when it has
/// published that (`launches::Closure`). Unreadable is an error: whether the
/// run would take it cannot then be told before acting on it.
fn launch_closure(
    data: &crate::data::DataDir,
    marker: &inflight::Marker,
) -> std::result::Result<Option<String>, String> {
    let Some(id) = marker
        .launch
        .as_deref()
        .and_then(|l| crate::launches::LaunchId::try_from(l.to_owned()).ok())
    else {
        return Ok(None);
    };
    crate::launches::read_closure(data, &id)
        .map(|closure| closure.map(|c| c.describe(&id)))
        .map_err(|e| {
            format!(
                "launch {id}, which runs session {}: whether it still takes messages cannot be \
                 read: {e}\n  Nothing was interrupted or sent.",
                marker.session_id
            )
        })
}

/// The continuation limit (see its comment in `run_message`), refusing or
/// saying what it found. `reprocessed` is what a cold continuation costs,
/// worded for the session's cache. Whether the session is warm is
/// `launch::warm_by_clock`'s to decide; this adds the wording and `--cold`.
fn continuation_gate(
    session_id: &str,
    clock: Option<sessions::query::CacheClock>,
    now: u64,
    harness_name: harness::Harness,
    reprocessed: &str,
    cold: bool,
) -> Result<Gate> {
    let Some(clock) = clock else {
        // No session to judge: its age is unknown, and an unknown age
        // proceeds.
        return Ok(Gate {
            line: None,
            cold: false,
        });
    };
    let age = sessions::Age::at_epoch(clock.epoch(), now);
    if clock == sessions::query::CacheClock::Unanchored {
        if !cold {
            bail!(
                "session {session_id} has no usable record of when it was opened, and no turn \
                 of it shows the model answering, so there is no window to continue it in.\n  \
                 Start a fresh run with restated context instead, or pass --cold to continue \
                 it anyway."
            );
        }
        return Ok(Gate {
            line: Some(format!(
                "cold: the session's age and cache warmth are unknown (--cold); {reprocessed}"
            )),
            cold: true,
        });
    }
    let warmth_unknown = matches!(clock, sessions::query::CacheClock::Unknown { .. });
    if super::launch::warm_by_clock(clock, now, harness_name) {
        if age.elapsed_secs().is_none() {
            return Ok(Gate {
                line: None,
                cold: false,
            });
        }
        let line = if warmth_unknown {
            format!(
                "session opened {age}; cache warmth: unknown; continuation may reprocess the \
                 session prefix"
            )
        } else {
            format!("session last touched {age}")
        };
        return Ok(Gate {
            line: Some(line),
            cold: false,
        });
    }
    let line = match (warmth_unknown, cold) {
        (true, false) => bail!(
            "session opened {age}, and no turn of it shows the model answering: its window to \
             be continued, the continuation limit for {harness_name}, has passed.\n  \
             Continuing could reprocess the whole session prefix at full cost.\n  \
             Start a fresh run with restated context instead, or pass --cold to continue it \
             anyway."
        ),
        (false, false) => bail!(
            "session last touched {age}, past the continuation limit for {harness_name}, sized \
             to its prompt cache's lifetime.\n  \
             Resuming would reprocess the whole session prefix at full cost.\n  \
             Start a fresh run with restated context instead, or pass --cold to continue it \
             anyway."
        ),
        (true, true) => format!(
            "cold: session opened {age}, cache warmth unknown, past the continuation limit for \
             {harness_name} (--cold); {reprocessed}"
        ),
        (false, true) => format!(
            "cold: session last touched {age}, past the continuation limit for {harness_name} \
             (--cold); {reprocessed}"
        ),
    };
    Ok(Gate {
        line: Some(line),
        cold: true,
    })
}

/// The broker a message to a `nested = "required"` session holds from the
/// moment it learns the requirement, before anything is published to or
/// signalled on the session, so a broker that cannot start costs no turn.
struct NestedBroker<'a> {
    lifecycle: &'a crate::supervisor::Lifecycle,
    broker: Option<crate::broker::Broker>,
    required: bool,
}

impl NestedBroker<'_> {
    /// Hold to the requirement: start the broker now, or say why it cannot.
    /// Once held, every marker and row this command writes carries it.
    fn require(&mut self) -> Result<()> {
        if self.required {
            return Ok(());
        }
        let broker = super::brokered::start(
            crate::data::DataDir::process(),
            self.lifecycle,
            crate::config::Nested::Required,
        )?;
        self.broker = broker;
        self.required = true;
        crate::broker::require_nested();
        Ok(())
    }
}

/// The session a message was verified against: what a row must match to
/// speak for it (`nested_seen`).
struct SessionAnchor<'a> {
    session_id: &'a str,
    /// The project's audit id, verified before anything was interrupted.
    audit: Option<&'a str>,
    harness: &'a str,
    project: &'a std::path::Path,
}

/// Whether the session needs nested calls: its marker in flight says so, or
/// any row of it does. Never lifted by a later row, which an older hrafnar
/// can write without the field. Rows are bound to the session the message
/// was verified against (`anchor`: its audit id, harness, this host and its
/// project), as `session_uses_token_command` binds them, so a row of another
/// audit trail sharing the session id and checkout cannot impose it.
fn nested_seen<T>(
    snapshot: &sessions::query::Snapshot<T>,
    marker: Option<&inflight::Marker>,
    anchor: &SessionAnchor<'_>,
) -> bool {
    if marker.is_some_and(|m| m.nested_required) {
        return true;
    }
    let Some(audit) = anchor.audit.filter(|a| !a.is_empty()) else {
        return false;
    };
    let host = crate::config::hostname();
    // `same_project` per row, as `session_uses_token_command` says why.
    snapshot.find(anchor.session_id).is_some_and(|session| {
        session.rows.iter().any(|row| {
            row.nested_required
                && row.audit_id == audit
                && row.harness == anchor.harness
                && crate::host::Host::new(&row.hostname) == host
                && crate::project::same_project(&row.project, anchor.project)
        })
    })
}

/// `hrafnar message <id>`: deliver stdin to a session whatever it is doing. A
/// turn in flight on an interruptible harness is ended first, exactly as
/// `hrafnar interrupt` ends it, and the message then continues the session as a
/// resume. How the launch lock, marker, interrupt request and handoff keep two
/// messages from running beside each other is in `reference/steering.md`.
///
/// The verb exists for its name. Told to "interrupt the agent", an
/// orchestrating Claude reached for its own task-stop tool instead, killing
/// `hrafnar` rather than the turn, which left a fresh session with no record to
/// resume. "Message the agent" has no such rival.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_message(
    session_id: &str,
    dry_run: bool,
    cold: bool,
    no_continue: bool,
    selector: Option<&str>,
    started: std::time::Instant,
    lifecycle: &crate::supervisor::Lifecycle,
    launch: Option<&crate::launches::Launch>,
) -> Result<crate::exit::CommandExit> {
    // Reject unsafe executable identities before locks or interruption. Rows
    // remain permissive historical evidence and are not changed on disk.
    let validated_id = harness::SessionId::parse(session_id)?;
    // Read before interrupting anything: a missing message must not cost the
    // turn in flight.
    let instructions = input::read_stdin(lifecycle, NOT_SENT).await?;
    // Read on a dry run too: the marker can name the project (a fresh run
    // still in flight has no row yet) or contradict the row, and a preview
    // that skipped it would pass what the real message refuses.
    // Observe first: pending-marker removal follows durable recording. If we
    // see no marker after that removal, history must be acquired afterwards.
    let observation = sessions::query::Observation::capture(None);
    // Without the prompts and response: nothing before steering shows them.
    let snapshot = sessions::query::Snapshot::read_elided();
    let marker = match observation.state(session_id) {
        sessions::query::State::InFlight(m)
        | sessions::query::State::CleanupPending(m)
        | sessions::query::State::HandoffPending(m) => Some(m.clone()),
        sessions::query::State::Ambiguous => {
            bail!("{}", observation.ambiguous_reason(session_id))
        }
        sessions::query::State::Queued | sessions::query::State::Inactive => None,
    };
    let record = snapshot.latest(session_id).cloned();
    if record.is_none()
        && marker.is_none()
        && let Some(pointer) = launch_pointer(session_id, &observation, &snapshot)
    {
        bail!("{pointer}");
    }
    if record.is_none() && marker.is_none() {
        return Err(snapshot.missing(session_id));
    }
    if !no_continue {
        whole_record(session_id, &snapshot)
            .map_err(|e| anyhow::anyhow!("{e}\n  Nothing was interrupted or sent."))?;
    }
    // Under the launch lock, before any signal: a message bound for the wrong
    // project, or one whose project config is broken, must not cost the turn.
    let target = message_target(
        session_id,
        record.as_ref(),
        marker.as_ref().map(|m| m.project.as_str()),
        selector,
    )?;
    if dry_run {
        // A dry run steers nothing, so the session is as read above: the
        // checks a sent message repeats after steering would see the same
        // rows and config. What it would refuse before steering is `plan`'s,
        // previewed as a warning in `prepare`'s order, then what steering
        // would refuse on the run in flight (`preview_steer`); the marker's harness
        // before the row's; a row naming a harness this build does not drive
        // is one of those warnings, not an error of the preview's own.
        let live = marker.as_ref().map(|live| &live.marker);
        match &record {
            Some(_) => errln!("session: {session_id}"),
            None => errln!("session: {session_id} (turn in flight, not yet recorded)"),
        }
        let named = live
            .map(|m| m.harness.as_str())
            .or(record.as_ref().map(|r| r.harness.as_str()));
        if let Some(named) = named {
            errln!("harness: {named}");
        }
        if let Some(record) = &record {
            errln!("archetype: {}", record.archetype);
        }
        let project_root = target.config.require_project_root()?.as_path();
        errln!("project: {}", project_root.display());
        let checks = if no_continue {
            None
        } else {
            warn_unsupported(
                session_id,
                live,
                &snapshot,
                record.as_ref(),
                project_root,
                &target.config,
                lifecycle,
            )
            .await
        };
        // Then what steering would refuse on the run in flight; a
        // `--no-continue` send that would not be delivered is answered as
        // the send answers it.
        if let Some(why) = preview_steer(
            session_id,
            &validated_id,
            &observation,
            project_root,
            no_continue,
            checks,
        )? {
            return Ok(not_delivered(
                &format!("session: {session_id}"),
                false,
                &why,
                started,
            ));
        }
        outln!("{instructions}");
        return Ok(crate::exit::CommandExit::Success);
    }
    let Some(sending) = launch else {
        bail!("a message that is sent is a launch");
    };
    let expected = target.identity()?;
    // The target is verified; before any interrupt, so the launch's journal
    // names what it is about to change.
    sending.resolve(
        target.family(),
        target.config.require_project_root()?.as_path(),
        Some(session_id),
    )?;
    let mut prepared = None;
    let mut acted = Acted::default();
    let mut nested = NestedBroker {
        lifecycle,
        broker: None,
        required: false,
    };
    // Under `no_continue` this command never starts a turn, so nothing
    // it would launch with is checked: the run that takes the message
    // continues in its own environment.
    let (credential, refuse_undeclared) = if no_continue {
        (None, false)
    } else {
        let ready = prepare(
            session_id,
            marker.as_ref().map(|live| &live.marker),
            &snapshot,
            record.as_ref(),
            expected.root.as_path(),
            &target.config,
            lifecycle,
            sending,
        )
        .await?;
        // A session that needs nested calls (`plan` says which) gets its
        // broker before any turn is interrupted: one that cannot start
        // refuses here.
        if ready.nested {
            nested.require().map_err(|e| {
                let text = format!("{e:#}\n  Nothing was sent, and no turn was interrupted.");
                super::brokered::reword(&e, text)
            })?;
        }
        let checks = (ready.credential(), ready.refuse_undeclared);
        prepared = Some(ready);
        checks
    };
    // Until this launch holds the session's claim, interrupting at most
    // one turn on the way. Stop-aware: a relayed message whose caller
    // ended unwinds here and seals, rather than waiting on anything.
    let mut stop = lifecycle.subscribe();
    let mut submission = None;
    let steered = tokio::select! {
        steered = steer(
            session_id,
            &validated_id,
            sending,
            expected.root.as_path(),
            credential,
            refuse_undeclared,
            &instructions,
            no_continue,
            &mut submission,
            &mut acted,
            &mut nested,
            expected.audit.as_ref().map(crate::data::AuditId::as_str),
        ) => Some(steered),
        _ = stop.wait_for(|s| *s) => None,
    };
    // Every failure from here on says what steering did to the turn.
    let note = |e: anyhow::Error| interrupted_note(e, acted);
    // A message still published when steering stopped or failed is
    // settled before anything is reported: a run that took it has it,
    // whatever went wrong on this side.
    if let Some(sub) = submission.take() {
        match sub.settle(crate::data::DataDir::process()) {
            inflight::Settled::Accepted => {
                return Ok(delivered(session_id, None, started));
            }
            inflight::Settled::Withdrawn => {}
            inflight::Settled::Unknown(why) => {
                return Err(note(unknown_take(session_id, &why)));
            }
        }
    }
    match steered {
        Some(steered) => match steered.map_err(note)? {
            Steered::Claimed => {}
            Steered::Delivered { launch: owner } => {
                return Ok(delivered(session_id, owner, started));
            }
            Steered::Refused { interrupted, why } => {
                return Ok(not_delivered(
                    &format!("session: {session_id}"),
                    interrupted,
                    &why,
                    started,
                ));
            }
        },
        None => {
            // A relayed message is stopped when the turn it was sent from
            // ends. If that turn was interrupted by the very session this
            // message steers, the two sessions steered each other at once
            // and neither message lands. Resolving that would need a
            // cross-process wait-for graph; saying so loudly is enough.
            // Not when its own deadline stopped it.
            if crate::broker::relay_context().parent_run.is_some()
                && lifecycle.stop_cause() == StopCause::Signal
            {
                return Err(note(anyhow::anyhow!(
                    "NOT SENT: the turn this message was sent from ended before it \
                         reached session {session_id}. If {session_id} was steering this \
                         session at the same moment, the two interrupted each other and \
                         neither message was delivered; send it again from one side only."
                )));
            }
            return Err(note(stopped_unsent(lifecycle)));
        }
    }
    // Read only now: whatever ran before was recorded before its claim
    // was lifted, and nothing can advance the session while ours stands.
    // Continuation needs the row's settings and evidence, so discard its
    // text while validating the same rows.
    let snapshot = sessions::query::Snapshot::read_elided();
    // Every refusal from here to the spawn follows the claim: when steering
    // interrupted a turn to get it, the refusal says so, since that turn is
    // lost whatever this command does next. The exit stays 1: exit 5 belongs
    // to `--no-continue` and `--launch`, which never get this far, since
    // `steer` never claims a session under `--no-continue`.
    let refuse = |e: anyhow::Error| interrupted_note(e, acted);
    // Looked up once and reused by the cache-age gate and inheritance below.
    whole_record(session_id, &snapshot)
        .map_err(|e| refuse(anyhow::anyhow!("{e}\n  Nothing was sent.")))?;
    let (record, harness_name) = resume_record(session_id, &snapshot).map_err(refuse)?;
    errln!("harness: {harness_name} (from the session record)");
    let archetype = record.archetype.as_str();

    let stdin_instructions = instructions;
    // Checked again on the record as it is now: an interrupted fresh run has
    // only just written its first row, which `run_message` could not see. The
    // config decides whether this resume's rows go to the private log, so one
    // that does not parse is an error, never treated as absent.
    let target = message_target(session_id, Some(record), None, selector).map_err(refuse)?;
    let actual = target.identity().map_err(refuse)?;
    let cfg = target.config;
    let project_root = actual.root.to_path_buf();
    // And it must still be the project validated before the interrupt: the
    // row the interrupted run wrote is checked against its own config above,
    // which on its own would accept a row naming some other valid project.
    if expected != actual {
        return Err(refuse(anyhow::anyhow!(
            "session {session_id} now records {} (audit id {}), not {} as it did before \
             the interrupt\n  Nothing was sent.",
            project_root.display(),
            cfg.audit.id.as_deref().unwrap_or("none"),
            expected.root.as_path().display()
        )));
    }

    // The rows as they are now, the interrupted turn's included: a session
    // that needs nested calls is not continued without its broker.
    if nested_seen(
        &snapshot,
        None,
        &SessionAnchor {
            session_id,
            audit: expected.audit.as_ref().map(crate::data::AuditId::as_str),
            harness: harness_name.as_str(),
            project: &project_root,
        },
    ) {
        nested.require().map_err(|e| {
            let text = format!("{e:#}\n  Nothing was sent.");
            refuse(super::brokered::reword(&e, text))
        })?;
    }

    let Some(prepared) = prepared else {
        bail!("a message that is sent is prepared");
    };
    // Checked again on the record as it is now, before anything is spawned:
    // the turn may have ended while the credential was prepared, and a
    // session's harness and credential source never change, so a mismatch
    // means the observation before the interrupt was not this session's.
    let token_command = harness_name == harness::Harness::Claude
        && token_command_session(None, &snapshot, Some(record), &project_root);
    if harness_name != prepared.harness || token_command != prepared.token_command {
        return Err(refuse(anyhow::anyhow!(
            "session {session_id} now records a different harness or credential source than \
             was prepared before steering it\n  Nothing was sent."
        )));
    }
    let admission = prepared.admission;

    // A recorded quota reset informs advice for an earlier attempt. The row
    // cannot identify its quota pool or establish current entitlement, so an
    // explicit continuation leaves that determination to the provider.
    //
    // Continuation limit. The session's rows say when the model last answered
    // in it (`Session::cache_clock`); past the harness's cutoff
    // (`Harness::stale_cutoff`: 27 min for codex, whose prompt cache lasts ~30
    // min, ~55 min otherwise, sized to claude's default 1-hour cache) its
    // cache has expired, and resuming means reprocessing the whole session
    // prefix at full cost. Resuming is the *warm* follow-up path, so such a
    // resume is refused: do a fresh run with restated context instead. A
    // session no row shows the model answering in is aged from its opener,
    // with a warning: one window to continue an opener that died before the
    // model. A legacy row with no usable timestamp leaves the age unknown, and
    // the resume proceeds rather than blocks.
    //
    // A claude session on a 5-minute prompt cache is not refused sooner; the
    // message says when a rewrite is likely instead.
    //
    // `cold` (`hrafnar message --cold`) lifts these refusals and no other:
    // the operator has judged that reprocessing the history is still cheaper
    // than restating it, as for a long run cut short by a usage limit. It is
    // a per-message waiver, never a setting, so the warm path stays the
    // default. What is said instead follows the evidence the clock has, and
    // never promises a bill. Whether the session is warm is decided once, by
    // `launch::warm_by_clock`, the same rule a run in flight applies before it
    // takes a message (`launch::take_message`): it takes one only when the
    // persisted clock, its own just-ended turn included, allows continuing,
    // and never continues cold. A message it declines after a recorded
    // handoff falls to this gate, where `--cold` can waive the limit;
    // `--no-continue` and `--launch` stop at the decline instead.
    let inherited = harness::InheritedSettings::from_record(Some(record), harness_name);
    let five_minute_ttl = inherited.prompt_cache_ttl == Some(harness::PromptCacheTtl::FiveMinutes);
    let reprocessed = if five_minute_ttl {
        "its prefix is likely written to the cache again, at the 5-minute rate"
    } else {
        "its history is likely reprocessed at the uncached rate"
    };
    let clock = snapshot
        .find(session_id)
        .map(|session| session.cache_clock());
    let now = harness::now_epoch_secs();
    let age = sessions::Age::at_epoch(clock.and_then(sessions::query::CacheClock::epoch), now);
    let gate = continuation_gate(session_id, clock, now, harness_name, reprocessed, cold)
        .map_err(refuse)?;
    if let Some(line) = &gate.line {
        errln!("{line}");
    }
    let went_cold = gate.cold;

    // Global lock: serialize the *launch* against other `hrafnar` invocations,
    // as a fresh run does (it releases the lock after its launch spacing, not
    // when the run finishes).
    //
    // It is deliberately NOT held across the run. The lock exists to space out
    // harness launches, and a resume launches exactly one thing, so there is
    // nothing left to serialize once it is running. Holding it for the turn's
    // duration meant a single wedged resume froze all `hrafnar` traffic on the
    // host indefinitely: every later invocation sat waiting on the lock
    // behind a process that would never return.
    // A hung run should cost you that run, not the tool.
    //
    // It *is* held across the spawn, via the launch handshake: releasing it
    // before calling `invoke` would leave a critical section guarding nothing,
    // letting every queued resume through to spawn simultaneously and defeating the
    // rate limiting the lock exists to provide.
    let Some(host_lock) = crate::lock::HostLock::take(lifecycle)
        .await
        .map_err(refuse)?
    else {
        return Err(refuse(stopped_unsent(lifecycle)));
    };
    // Persist an id before launching so every concurrent resume records the
    // same project identity, and a write failure cannot leave an unidentifiable
    // session behind.
    let local_config_path = cfg
        .files()
        .local
        .clone()
        .unwrap_or_else(|| project_root.join(crate::config::CONFIG_FILENAME));
    let audit_id = config_write::ensure_audit_id(&local_config_path).map_err(refuse)?;
    let scope = crate::data::LogScope::new(audit_id, cfg.audit.private);
    let data = crate::data::DataDir::process().clone();
    // A resumed session calls `hrafnar` like a fresh one, on every turn. A
    // session that needs it already holds its broker; any other starts one
    // only now that it resumes, so a message handed to the run in flight
    // never warns about a broker it had no use for.
    let broker = match nested.broker.take() {
        Some(broker) => Some(broker),
        None => super::brokered::start(&data, lifecycle, crate::config::Nested::Optional)?,
    };
    // Prompt/profile settings are inherited; the current stall safety setting is honoured.
    let mut harness_runtime = harness::HarnessRuntime::from_config(
        lifecycle.clone(),
        cfg.stall_timeout(),
        cfg.claude_token_command(),
        data.clone(),
        &scope,
    );
    harness_runtime.broker = broker.as_ref().map(crate::broker::Broker::handle);
    harness_runtime.launch = launch.cloned();

    // Permissions, model and effort are inherited from the session's own last
    // recorded run rather than defaulted (see `InheritedSettings::from_record`). Each is
    // announced, because the failure this replaced was entirely silent: the
    // resume simply ran on a different model and nothing said so.
    if let Some(level) = inherited
        .sandbox
        .as_ref()
        .and_then(harness::Permissions::selector)
    {
        errln!("sandbox: {level} (inherited from the session record)");
    }
    if let Some(ref m) = inherited.model {
        errln!("model: {m} (inherited from the session record)");
    }
    if let Some(ref e) = inherited.effort {
        errln!("effort: {e} (inherited from the session record)");
    }
    if let Some(files) = &inherited.claudemd {
        let files = if files.is_empty() {
            "none".to_owned()
        } else {
            files.join(", ")
        };
        errln!("claudemd: {files} (inherited from the session record)");
    }
    if let Some(window) = inherited.context_window {
        errln!("context window: {window} (inherited from the session record)");
    }
    if let Some(ttl) = inherited.prompt_cache_ttl {
        errln!("prompt cache ttl: {ttl} (inherited from the session record)");
        // The age gate allows a continuation well past a 5-minute cache. A
        // cold continuation has already said so, in its own line.
        if ttl == harness::PromptCacheTtl::FiveMinutes
            && !went_cold
            && age.elapsed_secs().is_some_and(|secs| secs > 5 * 60)
        {
            errln!(
                "the session's 5-minute prompt cache has likely expired: its prefix may be \
                 written to the cache again, at the 5-minute rate"
            );
        }
    }

    // A codex or grok session must resume against the home it was created
    // under. Older rows have no saved path and keep using the current process
    // environment/default.
    // A token-command session continues as one, on the fetched token or on
    // the one the environment supplies.
    let mut settings = harness::RunSettings::from_inherited(harness_name, inherited, &project_root)
        .map_err(|e| refuse(anyhow::anyhow!("{e}\n  Nothing was sent.")))?;
    if prepared.token_command {
        settings = settings.in_token_command_session();
    }
    if let Some(token) = prepared.token {
        settings = settings.with_claude_token(token);
    }
    // Nothing from here refuses the message, so the broker is now the
    // launch's to settle; an exit above dropped it, which removed its socket.
    if let (Some(launch), Some(_)) = (launch, &broker) {
        launch.serving();
    }
    let spec = harness::LaunchSpec {
        harness: harness_name,
        start: harness::SessionStart::Resume(validated_id),
        settings,
        prompt: stdin_instructions.into(),
        root: project_root.clone(),
    };
    let continuation = spec.clone();
    // As in `launch::run_launch`: a stop closes this launch to messages.
    let _stopping = super::launch::StopWatch::start(&harness_runtime.lifecycle, launch);
    // Held to the end, past the sidecar row: see `run_launch`. Not before
    // this, or a stop would announce a turn to end where none was started;
    // after one it is refused, and so is the spawn.
    let _unrecorded = lifecycle.unrecorded_for(harness_name);
    let (launched_tx, launched_rx) = tokio::sync::oneshot::channel();
    // On a task of its own, so a panic in it is caught here and reconciled
    // (`crate::launches`) rather than unwinding past what it still owes.
    let invoke = {
        let (runtime, admission) = (harness_runtime.clone(), admission.clone());
        tokio::spawn(async move {
            harness::invoke(spec, Some(launched_tx), &runtime, &admission, None).await
        })
    };
    tokio::pin!(invoke);

    // Release the lock as soon as the process is spawned. `launched_rx` also
    // resolves (as an error) if the sender is dropped without sending, i.e. the
    // spawn failed, which is equally a reason to stop holding the lock. The
    // `invoke` arm covers a harness that returns before signalling at all.
    let joined = tokio::select! {
        result = &mut invoke => {
            drop(host_lock);
            result
        }
        _ = launched_rx => {
            drop(host_lock);
            invoke.await
        }
    };

    let ctx = super::launch::RecordCtx {
        project_root,
        data,
        scope,
        archetype: archetype.to_owned(),
        // Manual messages do not restore profile env; record what this launch
        // actually used, never copy names for values it did not inherit.
        env_keys: Vec::new(),
        profile_origin: None,
        // A message relayed from a session is a turn that session delegated.
        parent_run: crate::broker::relay_context().parent_run.clone(),
        launch: launch.cloned(),
    };
    let mut joined = joined;
    let mut taken = 0;
    let result = loop {
        match joined {
            Ok(result) => {
                // A message sent to this turn while it ran continues the
                // session here, as it would in the run it was sent to
                // (`launch::take_message`). Rows, then the message, then the
                // receipt, as in `launch::run_launch`: the age gate must see
                // this turn's row, and the receipt tells the sender the
                // decision is made. A turn whose row was not written is
                // never continued.
                let recorded = ctx.record(&result);
                let next = if recorded.written() {
                    super::launch::take_message(&ctx, &harness_runtime, &result, taken)
                } else {
                    None
                };
                let _ = ctx.publish_single(&result, recorded);
                let Some((sid, message)) = next else {
                    if let (Some(launch), Some(run)) = (launch, &result.run_id) {
                        launch.select(run);
                    }
                    break result;
                };
                taken += 1;
                super::launch::took_message(&ctx, taken);
                let spec = harness::LaunchSpec {
                    start: harness::SessionStart::Resume(sid.clone()),
                    prompt: message.into(),
                    ..continuation.clone()
                };
                let (runtime, admission) = (harness_runtime.clone(), admission.clone());
                let previous = result.run_id.clone();
                let kept = super::launch::answered_run(&result);
                joined = tokio::spawn(async move {
                    let next = harness::invoke(spec, None, &runtime, &admission, previous).await;
                    super::launch::continued_by_message(next, sid.as_str(), kept.as_deref())
                })
                .await;
            }
            Err(err) => {
                let why = format!("task panicked: {err}");
                ctx.reconcile_panic(&why);
                let mut result = super::panicked_result(harness_name, &why);
                result.run_id = launch.and_then(|l| l.run_ids().pop());
                break result;
            }
        }
    };
    // The invocation already settled the nested runs it asked for; this
    // closes the broker and catches any request that outlived a failed one.
    if let Some(broker) = broker {
        let settled = broker.shutdown().await;
        if let Some(launch) = launch {
            launch.set_settled(settled);
        }
    }
    // Every receipt is published and the broker is down: decide the claims,
    // so the result says whether the session can be continued.
    let claims_kept = launch.and_then(crate::launches::Launch::release_claims);
    if result.blocked.is_none()
        && run_exit(&result) == crate::exit::CommandExit::Failed
        && result.output.as_ref().map_or_else(
            |error| error.downcast_ref::<crate::supervisor::Stopped>().is_none(),
            |turn| !turn.outcome.has_answer() && !turn.outcome.interrupted(),
        )
        && matches!(
            record.auth_inputs,
            harness::credentials::AuthInputs::Supplied(_)
        )
        && matches!(
            result.auth_inputs,
            harness::credentials::AuthInputs::Supplied(_)
        )
        && record.auth_inputs != result.auth_inputs
    {
        errln!(
            "Claude credential inputs differ from the previous invocation. Check the supplied variables and inspect the session before sending again."
        );
    }
    let auth = auth_warning(&result.output, session_id, acted.interrupted());
    if result.blocked.is_none()
        && let Some(warning) = &auth
    {
        errln!("{warning}");
    }
    let warnings = super::left_running(lifecycle, launch);
    let left_running = !warnings.is_empty();
    harness::print_result(
        &result,
        claims_kept.as_deref(),
        &harness::NextMove {
            unsettled: left_running,
            interrupted_other_turn: acted.interrupted(),
            recorded_message: auth.as_ref().map(|_| session_id),
            ..Default::default()
        },
    );
    super::print_teardown_warnings(&warnings);
    outln!("\nruntime: {}", format_runtime(started.elapsed()));

    // A stalled or dead resume comes back as `Ok` (so its session id, digest and
    // incident survive), but it is a failure for exit-code purposes: exiting 0
    // on a wedged run lies to scripts and CI, as it would on a fresh run.
    // Anything left running outranks it.
    Ok(run_exit(&result).unless_left_running(left_running))
}

/// What a message whose claude turn could not authenticate says before its
/// result: it is never resent, so the operator is told how to follow up.
/// `interrupted`: steering ended the turn that was in flight to send it.
fn auth_warning(
    output: &Result<harness::Turn>,
    session_id: &str,
    interrupted: bool,
) -> Option<String> {
    if !output
        .as_ref()
        .is_ok_and(|turn| turn.outcome.auth.is_some())
    {
        return None;
    }
    let ended = if interrupted {
        "The turn that was in flight ended interrupted. "
    } else {
        ""
    };
    Some(format!(
        "claude could not authenticate, so the message got no answer. {ended}A message is \
         never resent: the prompt may already be in the session's transcript. Fix claude's \
         credential, check `hrafnar sessions {session_id}`, then send a message that either \
         refers to the pending request or restates it. If claude is logged in through \
         CLAUDE_CODE_OAUTH_TOKEN, Claude Code does not pass it to the commands it runs: send \
         from a terminal, or set claude_token_command in the global config (`hrafnar man \
         claude-token`)."
    ))
}

/// What `steer` refuses on any turn in flight it finds, before it waits on,
/// publishes to or signals it: one running in another project than the one
/// validated, or one this command was itself started under (a relay cycle).
/// One definition for `steer` and the dry run's preview.
fn refuse_marker(
    session_id: &str,
    marker: &inflight::Live,
    project: &std::path::Path,
) -> Result<()> {
    if !crate::project::same_project(&marker.project, project) {
        bail!(
            "session {session_id}: its turn in flight runs in {}, not {}\n  \
             Nothing was interrupted or sent.",
            marker.project,
            project.display()
        );
    }
    by_launch::refuse_cycle(session_id, marker)
}

/// The credential checks on a turn in flight, which guard a turn this
/// command would start itself, so a `--no-continue` send makes none:
/// `credential` is the source the message prepared (`Prepared::credential`),
/// `refuse_undeclared` `Plan`'s. Only a running turn is refused as
/// undeclared; one being recorded is waited for.
fn refuse_credential(
    session_id: &str,
    marker: &inflight::Live,
    credential: Option<&str>,
    refuse_undeclared: bool,
) -> Result<()> {
    if let Some(declared) = marker.credential.as_deref()
        && Some(declared) != credential
    {
        bail!(
            "session {session_id}: its turn in flight declares credential source \
             {declared}, not the one this message prepared\n  \
             Nothing was interrupted or sent."
        );
    }
    if refuse_undeclared
        && marker.credential.is_none()
        && marker.harness == harness::Harness::Claude.as_str()
        && marker.phase == inflight::Phase::Running
    {
        bail!(
            "session {session_id}: its first turn in flight was started by an older \
             hrafnar that does not say whether it runs on a claude_token_command \
             token, and interrupting it could lose that\n  \
             Nothing was interrupted or sent. Send the message once the turn ends."
        );
    }
    Ok(())
}

/// What `steer` makes of a running turn in flight before it publishes.
enum OnRunning {
    /// A `--no-continue` send it can never be handed to: not delivered.
    Refused(String),
    /// A continuing send to a harness it cannot interrupt: `steer` refuses
    /// it, the dry run warns, both in `by_launch::uninterruptible`'s words.
    Uninterruptible(String),
    /// Go on, with the launch's closure (`launch_closure`): a closed launch
    /// is not handed the message, which this command then continues itself.
    Proceed { closed: Option<String> },
}

/// The refusals on a running turn in flight. A `--no-continue` send refuses
/// what `--launch` refuses (`run_refusal`) and a launch closed to messages,
/// since it can only hand the message over; a continuing send refuses only
/// a harness it cannot interrupt, and otherwise interrupts the turn and
/// continues the session itself. Which of several true reasons is named
/// does not matter. One definition for `steer` and the dry run's preview;
/// an `Err` is only a closure that cannot be read, which ends both.
fn on_running(
    data: &crate::data::DataDir,
    marker: &inflight::Live,
    no_continue: bool,
) -> Result<OnRunning> {
    if no_continue {
        if let Some(why) = by_launch::run_refusal(marker) {
            return Ok(OnRunning::Refused(why));
        }
    } else if let Some(why) = by_launch::uninterruptible(marker) {
        return Ok(OnRunning::Uninterruptible(why));
    }
    let closed = launch_closure(data, marker).map_err(|why| anyhow::anyhow!(why))?;
    match closed {
        Some(why) if no_continue => Ok(OnRunning::Refused(why)),
        closed => Ok(OnRunning::Proceed { closed }),
    }
}

#[path = "message_launch.rs"]
mod by_launch;

/// `hrafnar message --launch <ID>`: deliver stdin to a run of that launch
/// only, never continuing a session from here (`by_launch`).
pub(super) async fn run_launch_message(
    target: &str,
    dry_run: bool,
    selector: Option<&str>,
    started: std::time::Instant,
    lifecycle: &crate::supervisor::Lifecycle,
    launch: Option<&crate::launches::Launch>,
) -> Result<crate::exit::CommandExit> {
    let target = crate::launches::LaunchId::try_from(target.to_owned())?;
    let instructions = input::read_stdin(lifecycle, NOT_SENT).await?;
    let data = crate::data::DataDir::process().clone();
    if dry_run {
        return Ok(match by_launch::route(&data, &target)? {
            by_launch::Route::Run { session, marker } => {
                let checked = message_target(
                    &session,
                    sessions::query::Snapshot::read_elided().latest(&session),
                    Some(marker.project.as_str()),
                    selector,
                )?;
                // What the real send refuses on before it publishes, in its
                // order; a run being recorded is only waited for, after which
                // the send routes again, so nothing more is known of it here.
                // Not `plan`'s checks (harness, credential, claudemd, broker):
                // a launch-addressed send never continues a session itself,
                // so it makes none of them, and neither does its preview.
                by_launch::refuse_cycle(&session, &marker)?;
                let recording = marker.phase != inflight::Phase::Running;
                let refused = (!recording)
                    .then(|| by_launch::run_refusal(&marker))
                    .flatten();
                if let Some(why) = refused {
                    return Ok(not_delivered(
                        &format!("launch: {target}"),
                        false,
                        &why,
                        started,
                    ));
                }
                errln!("launch: {target}");
                if recording {
                    errln!(
                        "session: {session} (its run {} is being recorded; a real send would \
                         wait for its handoff and route again)",
                        marker.run_id
                    );
                } else {
                    errln!("session: {session} (its run {} in flight)", marker.run_id);
                }
                errln!(
                    "project: {}",
                    checked.config.require_project_root()?.as_path().display()
                );
                outln!("{instructions}");
                crate::exit::CommandExit::Success
            }
            by_launch::Route::Never(why) => {
                not_delivered(&format!("launch: {target}"), false, &why, started)
            }
            by_launch::Route::NotYet(why) => not_yet(&target, &why, started),
        });
    }
    let Some(launch) = launch else {
        bail!("a message that is sent is a launch");
    };
    let mut stop = lifecycle.subscribe();
    let mut submission = None;
    let mut routed = None;
    let mut acted = Acted::default();
    let steered = tokio::select! {
        steered = by_launch::steer(
            &target,
            launch,
            selector,
            &instructions,
            &mut submission,
            &mut routed,
            &mut acted,
        ) => Some(steered),
        _ = stop.wait_for(|s| *s) => None,
    };
    let note = |e: anyhow::Error| interrupted_note(e, acted);
    // As for a session-addressed message: a message still published when
    // steering stopped or failed is settled before anything is reported.
    if let Some(sub) = submission.take() {
        let session = routed.unwrap_or_default();
        match sub.settle(&data) {
            inflight::Settled::Accepted => {
                return Ok(delivered(&session, Some(target.to_string()), started));
            }
            inflight::Settled::Withdrawn => {}
            inflight::Settled::Unknown(why) => return Err(note(unknown_take(&session, &why))),
        }
    }
    match steered {
        Some(steered) => Ok(match steered.map_err(note)? {
            by_launch::Steered::Delivered { session } => {
                delivered(&session, Some(target.to_string()), started)
            }
            by_launch::Steered::Refused { interrupted, why } => {
                not_delivered(&format!("launch: {target}"), interrupted, &why, started)
            }
            by_launch::Steered::NotYet(why) => not_yet(&target, &why, started),
        }),
        None => Err(note(stopped_unsent(lifecycle))),
    }
}

/// Report a launch-addressed message no run took.
fn not_delivered(
    head: &str,
    interrupted: bool,
    why: &str,
    started: std::time::Instant,
) -> crate::exit::CommandExit {
    outln!("{head}");
    if interrupted {
        outln!("not delivered: {why}; its turn was interrupted and nothing was sent");
    } else {
        outln!("not delivered: {why}; nothing was sent");
    }
    outln!("\nruntime: {}", format_runtime(started.elapsed()));
    if interrupted {
        crate::exit::CommandExit::InterruptedNotDelivered
    } else {
        crate::exit::CommandExit::NotDelivered
    }
}

/// Report a launch with no run to take a message now.
fn not_yet(
    target: &crate::launches::LaunchId,
    why: &str,
    started: std::time::Instant,
) -> crate::exit::CommandExit {
    outln!("launch: {target}");
    outln!("not yet: {why}; nothing was sent");
    outln!("\nruntime: {}", format_runtime(started.elapsed()));
    crate::exit::CommandExit::NotYet
}

/// Report a message the run in flight took.
fn delivered(
    session_id: &str,
    owner: Option<String>,
    started: std::time::Instant,
) -> crate::exit::CommandExit {
    let by = owner.map_or_else(String::new, |l| format!(" (launch {l})"));
    outln!("session: {session_id}");
    outln!(
        "delivered: the run in flight{by} took this message and continues the session with it; \
         its answer goes to that run's caller"
    );
    outln!("\nruntime: {}", format_runtime(started.elapsed()));
    crate::exit::CommandExit::Success
}

/// What publishing a message to a run found.
enum Published {
    /// In the run's slot, until settled.
    Slot(inflight::Submission),
    /// Another message waits for that run.
    Busy,
    /// The run is no longer the one in flight, or the session's lock is
    /// contended: observe again.
    Moved,
    /// `still_open` said no under the lock: route again, and let what is
    /// found then say why.
    Closed,
    /// `still_open` could not tell: a refusal, with nothing published.
    Unknown(String),
}

/// Publish `message` to the run `marker` names, under the session's launch
/// lock and only while that exact run is still observed in flight there, so
/// no settle or take is split by it (`inflight::take_message`). `still_open`
/// is asked under the same lock, last before publishing.
///
/// A contended lock is not waited on here but answered `Moved`: the caller
/// observes again, and a launch-addressed message may by then have to go to
/// another session altogether, whose lock this one would never yield.
fn publish(
    session_id: &str,
    marker: &inflight::Live,
    data: &crate::data::DataDir,
    message: &str,
    still_open: impl Fn() -> std::result::Result<bool, String>,
) -> std::io::Result<Published> {
    let Some(_lock) = inflight::try_lock_session(session_id, data)? else {
        return Ok(Published::Moved);
    };
    let observation = sessions::query::Observation::capture(None);
    let same = matches!(
        observation.state(session_id),
        sessions::query::State::InFlight(m)
            if m.run_id == marker.run_id && m.phase == inflight::Phase::Running
    );
    if !same {
        return Ok(Published::Moved);
    }
    match still_open() {
        Ok(true) => {}
        Ok(false) => return Ok(Published::Closed),
        Err(why) => return Ok(Published::Unknown(why)),
    }
    Ok(match marker.publish(data, message)? {
        Some(sub) => Published::Slot(sub),
        None => Published::Busy,
    })
}

/// A published message whose fate could not be established.
fn unknown_take(session_id: &str, why: &str) -> anyhow::Error {
    UnknownTake(format!(
        "session {session_id}: could not tell whether the run in flight took this message \
         ({why}); it may be continuing the session with it\n  \
         Check `hrafnar sessions {session_id}` before sending it again."
    ))
    .into()
}

/// The last look before a published message's run is interrupted: if its
/// launch has closed to messages since it was published, the message is
/// settled instead, so a run that will not take it is not interrupted for
/// it. `Some(true)`: taken anyway (a take already under way wins);
/// `Some(false)`: withdrawn, with why the launch takes none. A closure that
/// cannot be read withdraws it too, and refuses with nothing interrupted.
fn closed_since_publish(
    data: &crate::data::DataDir,
    submission: &mut Option<inflight::Submission>,
    closure: std::result::Result<Option<String>, String>,
    session_id: &str,
) -> Result<Option<(bool, String)>> {
    let (why, unreadable) = match closure {
        Ok(None) => return Ok(None),
        Ok(Some(why)) => (why, false),
        Err(why) => (why, true),
    };
    let Some(sub) = submission.take() else {
        // Nothing published (a publish that failed): unreadable still
        // refuses, so nothing is interrupted on a guess.
        return if unreadable {
            Err(anyhow::anyhow!("{why}"))
        } else {
            Ok(None)
        };
    };
    match sub.settle(data) {
        inflight::Settled::Accepted => Ok(Some((true, why))),
        inflight::Settled::Withdrawn if unreadable => Err(anyhow::anyhow!("{why}")),
        inflight::Settled::Withdrawn => Ok(Some((false, why))),
        inflight::Settled::Unknown(e) => Err(unknown_take(session_id, &e)),
    }
}

/// How steering a session ended.
enum Steered {
    /// This launch holds the session's claim and continues it; what it did
    /// to the turn on the way is in the caller's `Acted`.
    Claimed,
    /// The run in flight took the message and continues the session itself.
    Delivered { launch: Option<String> },
    /// `--no-continue`: no run took the message, and this command does not
    /// continue the session itself. `interrupted` says the turn it acted on
    /// was recorded as interrupted.
    Refused { interrupted: bool, why: String },
}

/// What one admission transaction found.
enum Step {
    /// The claim is ours: the session may be continued.
    Claimed,
    /// `--no-continue`: nothing holds the session, and no run is in flight.
    Free,
    /// A run of the session is in flight or being recorded.
    Run(Box<inflight::Live>),
    /// Another live launch holds the session without a run in flight: one
    /// about to launch, or one deciding its claim after its last run.
    Held { launch: String, owner: u32 },
}

/// Steer `session_id` until this launch holds its claim (`crate::claims`).
///
/// Each step is one short transaction under the session's launch lock, never
/// held across a wait: the run a message waits for may need that lock to
/// record and release. Exactly one of these per step:
///
/// - a run in flight: interrupt it, or wait for its handoff when it is
///   already being recorded. A message acts on at most one run; seeing a
///   different one afterwards (another message got in first) refuses rather
///   than signalling a second turn, though the recovery of the run it
///   already acted on is waited for.
/// - a live launch holding the claim with no run: wait, bounded.
/// - a claim that will never lift, or unreadable state: refuse.
/// - no claim: take it.
///
/// Before any wait, a run or claim belonging to a command this one runs
/// inside of refuses (`broker::RelayContext`): it cannot hand off until this
/// command has exited. So does a run whose marker declares a credential
/// source other than `credential`, the one the message was prepared for, and
/// with `refuse_undeclared` a claude run whose marker declares none
/// (`Prepared::refuse_undeclared`).
///
/// A run in flight is first handed `message` to continue its session with
/// itself (`launch::take_message`); only when it does not take it does this
/// launch go on to claim the session. With `no_continue` it never claims:
/// where it would, it returns `Steered::Refused` instead.
///
/// A run whose launch has published that it takes no new message
/// (`launches::Closure`) is not handed one: with `no_continue` that refuses
/// before anything is signalled, otherwise this launch interrupts it and
/// continues the session itself, as it would after the run declined.
///
/// A message published to a run lives in `submission` until it is settled,
/// outside this future, so a caller whose wait is cancelled or fails still
/// learns whether the run took it (`inflight::Submission::settle`). What it
/// did to the turn lives in `turn` for the same reason: the caller notes it
/// on every refusal (`interrupted_note`).
#[allow(clippy::too_many_arguments)]
async fn steer(
    session_id: &str,
    sid: &harness::SessionId,
    launch: &crate::launches::Launch,
    project: &std::path::Path,
    credential: Option<&'static str>,
    refuse_undeclared: bool,
    message: &str,
    no_continue: bool,
    submission: &mut Option<inflight::Submission>,
    turn: &mut Acted,
    nested: &mut NestedBroker<'_>,
    audit: Option<&str>,
) -> Result<Steered> {
    let data = crate::data::DataDir::process().clone();
    let lineage = crate::broker::relay_context();
    let mut acted: Option<String> = None;
    let mut held_since: Option<std::time::Instant> = None;
    loop {
        let step = {
            // Taken without blocking, so a stop can always cancel the wait.
            let Some(_lock) = inflight::try_lock_session(session_id, &data)? else {
                tokio::time::sleep(crate::timings::INTERRUPT_PID_POLL).await;
                continue;
            };
            let observation = sessions::query::Observation::capture(None);
            match observation.state(session_id) {
                sessions::query::State::Ambiguous => {
                    bail!("{}", observation.ambiguous_reason(session_id))
                }
                sessions::query::State::CleanupPending(m) => {
                    bail!("{}", interrupt_cmd::cleanup_pending_message(session_id, m))
                }
                sessions::query::State::InFlight(m) | sessions::query::State::HandoffPending(m) => {
                    Step::Run(Box::new(m.clone()))
                }
                _ => match crate::claims::observe(&data, sid, Some(launch.id().as_str())) {
                    // The one place this command would take the session to
                    // continue it itself.
                    crate::claims::Seen::Free if no_continue => Step::Free,
                    crate::claims::Seen::Free => {
                        launch.claim_locked(sid).map_err(|e| {
                            anyhow::anyhow!("session {session_id}: could not claim it: {e}")
                        })?;
                        Step::Claimed
                    }
                    crate::claims::Seen::Held { launch, owner } => Step::Held { launch, owner },
                    crate::claims::Seen::Refused(why) => bail!("{why}"),
                },
            }
        };
        match step {
            Step::Claimed => return Ok(Steered::Claimed),
            Step::Free => {
                return Ok(Steered::Refused {
                    interrupted: false,
                    why: "no run in flight could take it".into(),
                });
            }
            Step::Run(marker) => {
                // Validated before anything is signalled: the run seen now
                // need not be the one whose project was checked at the start.
                refuse_marker(session_id, &marker, project)?;
                if !no_continue {
                    refuse_credential(session_id, &marker, credential, refuse_undeclared)?;
                }
                // A turn that may end with this command continuing the
                // session needs the session's broker first: a requirement
                // seen only now, on a turn that started after the first
                // look, is held to before anything is published or signalled.
                // A marker an older hrafnar wrote says nothing, so the
                // session's rows are read again as they are now: a turn that
                // ended while this command waited may have recorded it, or
                // left a row that cannot be read.
                if !no_continue {
                    let snapshot = sessions::query::Snapshot::read_elided();
                    whole_record(session_id, &snapshot)
                        .map_err(|e| anyhow::anyhow!("{e}\n  Nothing was interrupted or sent."))?;
                    let anchor = SessionAnchor {
                        session_id,
                        audit,
                        harness: &marker.harness,
                        project,
                    };
                    if !nested.required
                        && (marker.nested_required || nested_seen(&snapshot, None, &anchor))
                    {
                        nested.require().map_err(|e| {
                            let text = format!("{e:#}\n  Nothing was interrupted or sent.");
                            super::brokered::reword(&e, text)
                        })?;
                    }
                }
                held_since = None;
                let running = marker.phase == inflight::Phase::Running;
                if !running {
                    // Only a wait: nothing is signalled, so the run counts as
                    // acted on by no one and a turn its owner starts next (a
                    // message it took, a codex recovery) is handed this
                    // message like any turn in flight.
                    errln!("session {session_id} is being recorded; waiting for its handoff");
                    let outcome =
                        interrupt_cmd::interrupt_observed(session_id, &marker, None, true).await?;
                    if let Some(why) = outcome.audit_only_refusal() {
                        return Ok(Steered::Refused {
                            interrupted: false,
                            why: why.into(),
                        });
                    }
                    if !outcome.recorded {
                        bail!("{}", interrupt_cmd::unrecorded_message(session_id));
                    }
                    continue;
                }
                if let Some(done) = &acted {
                    if marker
                        .predecessor
                        .as_ref()
                        .map(crate::sessions::handoff::RunId::as_str)
                        == Some(done.as_str())
                    {
                        tokio::time::sleep(crate::timings::INTERRUPT_POLL).await;
                        continue;
                    }
                    bail!(
                        "session {session_id}: another turn started on it while this message \
                         waited; nothing was sent. Retry to interrupt that one."
                    );
                }
                // A turn in flight is handed the message, so the run that owns
                // the session continues it (`launch::take_message`). One
                // already holding a message for this run is waited out: the
                // run takes that one first, and the turn it starts is then
                // the one to hand this message to. An owner older than the
                // mailbox protocol (`inflight::MAILBOX`) is never handed one:
                // whether it took it could not be told.
                let closed = match on_running(&data, &marker, no_continue)? {
                    OnRunning::Refused(why) => {
                        return Ok(Steered::Refused {
                            interrupted: false,
                            why,
                        });
                    }
                    OnRunning::Uninterruptible(why) => bail!(
                        "session {session_id}: {why}\n  send the message once it has finished"
                    ),
                    OnRunning::Proceed { closed } => closed,
                };
                if marker.mailbox >= inflight::MAILBOX && closed.is_none() {
                    let open = || launch_closure(&data, &marker).map(|c| c.is_none());
                    match publish(session_id, &marker, &data, message, open) {
                        Ok(Published::Slot(sub)) => *submission = Some(sub),
                        Ok(Published::Busy) => {
                            tokio::time::sleep(crate::timings::INTERRUPT_POLL).await;
                            continue;
                        }
                        Ok(Published::Moved | Published::Closed) => continue,
                        Ok(Published::Unknown(why)) => bail!("{why}"),
                        Err(e) if no_continue => bail!(
                            "session {session_id}: could not hand the message to the run in \
                             flight: {e}\n  Nothing was interrupted or sent."
                        ),
                        Err(e) => errln!(
                            "warning: could not hand the message to the run in flight ({e}); \
                             this command will continue the session itself"
                        ),
                    }
                    // Closed since it was published: settled instead of
                    // interrupting a run that will not take it.
                    match closed_since_publish(
                        &data,
                        submission,
                        launch_closure(&data, &marker),
                        session_id,
                    )? {
                        None => {}
                        Some((true, _)) => {
                            return Ok(Steered::Delivered {
                                launch: marker.launch.clone(),
                            });
                        }
                        Some((false, why)) if no_continue => {
                            return Ok(Steered::Refused {
                                interrupted: false,
                                why,
                            });
                        }
                        Some((false, _)) => {}
                    }
                }
                errln!("session {session_id} has a turn in flight; interrupting it first");
                // After publishing: a failure here leaves the message for
                // `run_message` to settle.
                launch.interrupting(session_id, &marker.run_id)?;
                turn.requested = true;
                let outcome =
                    interrupt_cmd::interrupt_observed(session_id, &marker, None, true).await;
                // Before settling, so a failure to settle still says it.
                if let Ok(outcome) = &outcome {
                    turn.outcome = Some(outcome.interrupted);
                    if let Some(kept) = outcome.kept_answer() {
                        errln!("{kept}");
                    }
                }
                // A message the run did not take by its receipt it never will.
                if let Some(sub) = submission.take() {
                    match sub.settle(&data) {
                        inflight::Settled::Accepted => {
                            // Taken: whatever the wait reported, the run has it.
                            if let Ok(outcome) = &outcome {
                                launch.interrupted(session_id, outcome.interrupted);
                            }
                            return Ok(Steered::Delivered {
                                launch: marker.launch.clone(),
                            });
                        }
                        inflight::Settled::Withdrawn => {}
                        inflight::Settled::Unknown(why) => {
                            return Err(unknown_take(session_id, &why));
                        }
                    }
                }
                if let Err(e) = &outcome
                    && e.is::<interrupt_cmd::Finishing>()
                {
                    return Ok(Steered::Refused {
                        interrupted: false,
                        why: e.to_string(),
                    });
                }
                let outcome = outcome?;
                launch.interrupted(session_id, outcome.interrupted);
                if let Some(why) = outcome.audit_only_refusal() {
                    return Ok(Steered::Refused {
                        interrupted: outcome.interrupted,
                        why: why.into(),
                    });
                }
                if !outcome.recorded {
                    bail!("{}", interrupt_cmd::unrecorded_message(session_id));
                }
                if no_continue {
                    return Ok(Steered::Refused {
                        interrupted: outcome.interrupted,
                        why: outcome
                            .delivery
                            .map_or(
                                "the run in flight ended its turn without taking it",
                                crate::sessions::handoff::Delivery::reason,
                            )
                            .into(),
                    });
                }
                if !outcome.interrupted && outcome.delivery.is_none() {
                    errln!(
                        "the turn finished before the interrupt took effect; its answer is in \
                         `hrafnar sessions {session_id}`"
                    );
                }
                acted = Some(marker.run_id.clone());
            }
            Step::Held {
                launch: other,
                owner,
            } => {
                if lineage.claim_cycle(&other) {
                    bail!("{}", interrupt_cmd::cycle_message(session_id));
                }
                let since = *held_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() > crate::timings::CLAIM_WAIT {
                    bail!(
                        "session {session_id} is held by launch {other} (hrafnar pid {owner}), \
                         which has not finished with it in {}s; retry once it has.\n  \
                         Nothing was sent.",
                        crate::timings::CLAIM_WAIT.as_secs()
                    );
                }
                tokio::time::sleep(crate::timings::INTERRUPT_POLL).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_row(harness: &str) -> sessions::SessionRecord {
        record(serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "epoch_secs": 1_767_225_600u64,
            "project": "/w",
            "hostname": "h",
            "audit_id": "a",
            "provider": harness,
            "archetype": "security",
            "session_id": "s",
            "operator_prompt": "p",
            "assembled_prompt": "p",
            "hrafnar_version": "0.0.0",
        }))
    }

    #[test]
    fn a_resume_takes_the_harness_from_the_record() {
        // The session ID came from hrafnar's own output, whose run wrote this
        // row, so the harness is on record and is never asked for.
        let snapshot = sessions::query::Snapshot::of(vec![minimal_row("codex")]);
        let (rec, harness) = resume_record("s", &snapshot).expect("resolved");
        assert_eq!(harness, harness::Harness::Codex);
        assert_eq!(rec.archetype, "security");
        assert_eq!(rec.codex_home, None);
    }

    /// A claude `run` row of this host and audit id, in a real directory.
    fn local_claude_row(credential: Option<&str>) -> sessions::SessionRecord {
        let mut row = minimal_row("claude");
        row.hostname = crate::config::hostname().to_string();
        row.project = env!("CARGO_MANIFEST_DIR").to_owned();
        row.credential = credential.map(str::to_owned);
        row.kind = sessions::SessionKind::Run;
        row
    }

    fn claude_marker(credential: Option<&str>) -> inflight::Marker {
        let mut wire = serde_json::json!({
            "session_id": "s", "provider": "claude", "project": env!("CARGO_MANIFEST_DIR"),
            "started_epoch": 1, "pid": std::process::id(),
        });
        if let Some(c) = credential {
            wire["credential"] = c.into();
        }
        serde_json::from_value(wire).expect("marker")
    }

    /// A codex turn in flight with no row yet: its marker alone says which
    /// home the session is stored under, and the row it will write says the
    /// same. Once there is a row, the row does.
    #[test]
    fn a_codex_continuation_uses_the_markers_home_until_there_is_a_row() {
        let project = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let marker: inflight::Marker = serde_json::from_value(serde_json::json!({
            "session_id": "s", "provider": "codex", "project": "/p",
            "started_epoch": 1, "pid": std::process::id(), "home": "/from/marker",
        }))
        .expect("marker");
        let codex = harness::Harness::Codex;
        let home = |marker, record| {
            harness::home_selector(codex, session_home(codex, marker, record), project)
                .expect("selectable")
                .remove("CODEX_HOME")
        };
        assert_eq!(home(Some(&marker), None).as_deref(), Some("/from/marker"));
        let older = minimal_row("codex");
        let mut row = older.clone();
        row.codex_home = Some(std::path::Path::new("/from/row").into());
        assert_eq!(
            home(Some(&marker), Some(&older)).as_deref(),
            Some("/from/marker"),
            "a row that recorded none does not hide the turn in flight's"
        );
        assert_eq!(
            home(Some(&marker), Some(&row)).as_deref(),
            Some("/from/row")
        );
        assert_eq!(home(None, None), None);
        // Another harness's home is not codex's to select.
        let claude = harness::home_selector(
            harness::Harness::Claude,
            session_home::<String>(harness::Harness::Claude, Some(&marker), None),
            project,
        );
        assert!(claude.expect("nothing to select").is_empty());
    }

    #[test]
    fn a_marker_declaring_the_source_decides_it_before_any_row_exists() {
        // A first turn in flight has no row: only its marker can say the
        // session needs the token before that turn is interrupted.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let empty = sessions::query::Snapshot::<sessions::Elided>::of(Vec::new());
        let token = claude_marker(Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND));
        assert!(token_command_session(Some(&token), &empty, None, root));
        let login = claude_marker(Some(harness::claude_token::CREDENTIAL_LOGIN));
        assert!(!token_command_session(Some(&login), &empty, None, root));
    }

    #[test]
    fn a_marker_without_a_declared_source_falls_back_to_the_run_row() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let row = local_claude_row(Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND));
        let snapshot = sessions::query::Snapshot::of(vec![row.clone()]);
        let old = claude_marker(None);
        assert!(token_command_session(
            Some(&old),
            &snapshot,
            Some(&row),
            root
        ));
        assert!(token_command_session(None, &snapshot, Some(&row), root));
        let plain = local_claude_row(None);
        let snapshot = sessions::query::Snapshot::of(vec![plain.clone()]);
        assert!(!token_command_session(
            Some(&old),
            &snapshot,
            Some(&plain),
            root
        ));
    }

    /// `credential_plan` for session `s` of claude in this checkout, its
    /// refusals ending on `TAIL`.
    fn credential(
        marker: Option<&inflight::Marker>,
        record: Option<&sessions::SessionRecord>,
        configured: TokenConfig<'_>,
        env_token: bool,
    ) -> Result<CredentialPlan> {
        let snapshot = sessions::query::Snapshot::of(record.into_iter().cloned().collect());
        credential_plan(
            "s",
            harness::Harness::Claude,
            marker,
            &snapshot,
            record,
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            configured,
            env_token,
            TAIL,
        )
    }

    const TAIL: &str = "TAIL";

    fn refusal(plan: Result<CredentialPlan>) -> String {
        match plan {
            Ok(_) => panic!("expected a refusal"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn a_turn_in_flight_declaring_the_own_login_of_a_token_command_session_is_refused() {
        let row = local_claude_row(Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND));
        let login = claude_marker(Some(harness::claude_token::CREDENTIAL_LOGIN));
        let text = refusal(credential(
            Some(&login),
            Some(&row),
            TokenConfig::Set("cmd"),
            false,
        ));
        assert!(
            text.contains("declares claude's own login") && text.ends_with(TAIL),
            "{text}"
        );
        // Without the contradicting row the marker decides, and nothing is fetched.
        let plan = credential(Some(&login), None, TokenConfig::Set("cmd"), true).expect("plan");
        assert!(!plan.token_command && plan.fetch.is_none());
    }

    #[test]
    fn a_token_command_session_with_no_command_to_run_is_refused_in_the_configs_own_words() {
        let row = local_claude_row(Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND));
        let unpinned = refusal(credential(
            None,
            Some(&row),
            TokenConfig::Unset { pinned: false },
            false,
        ));
        assert!(
            unpinned.contains("the global config does not set") && unpinned.ends_with(TAIL),
            "{unpinned}"
        );
        let pinned = refusal(credential(
            None,
            Some(&row),
            TokenConfig::Unset { pinned: true },
            false,
        ));
        assert!(
            pinned.contains(crate::project::PIN_ENV)
                && pinned.contains("keeps out of reach")
                && pinned.contains("Set CLAUDE_CODE_OAUTH_TOKEN")
                && pinned.ends_with(TAIL),
            "{pinned}"
        );
        // A token in the environment needs no command.
        let plan =
            credential(None, Some(&row), TokenConfig::Unset { pinned: true }, true).expect("plan");
        assert!(plan.token_command && plan.fetch.is_none());
        let plan = credential(None, Some(&row), TokenConfig::Set("cmd"), false).expect("plan");
        assert_eq!(plan.fetch.as_deref(), Some("cmd"));
    }

    #[test]
    fn a_first_turn_in_flight_with_no_row_is_judged_by_its_marker_alone() {
        let token = claude_marker(Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND));
        let text = refusal(credential(
            Some(&token),
            None,
            TokenConfig::Unset { pinned: false },
            false,
        ));
        assert!(text.contains("the global config does not set"), "{text}");
        let text = refusal(credential(
            Some(&token),
            None,
            TokenConfig::Unset { pinned: true },
            false,
        ));
        assert!(text.contains("keeps out of reach"), "{text}");
        // A marker that declares nothing, with the command configured and no
        // token in the environment, cannot be signalled.
        let undeclared = claude_marker(None);
        let plan =
            credential(Some(&undeclared), None, TokenConfig::Set("cmd"), false).expect("plan");
        assert!(plan.refuse_undeclared && !plan.token_command);
        let plan =
            credential(Some(&undeclared), None, TokenConfig::Set("cmd"), true).expect("plan");
        assert!(!plan.refuse_undeclared);
    }

    #[test]
    fn only_a_turn_that_failed_to_authenticate_gets_the_auth_warning() {
        let turn = |auth| {
            Ok(harness::Turn {
                text: String::new(),
                outcome: harness::Outcome::no_answer().auth(auth),
                model_evidence: None,
            })
        };
        let failed = turn(Some(harness::AuthFailure::Unknown));
        let text = auth_warning(&failed, "s1", false).expect("warned");
        assert!(
            text.starts_with("claude could not authenticate")
                && text.contains("`hrafnar sessions s1`")
                && text.contains("never resent")
                && !text.contains("ended interrupted"),
            "{text}"
        );
        let text = auth_warning(&failed, "s1", true).expect("warned");
        assert!(
            text.contains("The turn that was in flight ended interrupted."),
            "{text}"
        );
        assert!(auth_warning(&turn(None), "s1", true).is_none());
        assert!(auth_warning(&Err(anyhow::anyhow!("died")), "s1", true).is_none());
    }

    #[test]
    fn a_message_continues_a_token_command_session_as_one_whatever_token_it_runs_on() {
        // The ambient token still wins, but the session's recorded source does
        // not change with it: the next message must see the same policy.
        let settings = harness::RunSettings::from_inherited(
            harness::Harness::Claude,
            harness::InheritedSettings::default(),
            std::path::Path::new("/p"),
        )
        .expect("settings");
        assert_eq!(
            settings.credential_policy(harness::Harness::Claude),
            Some(harness::claude_token::CREDENTIAL_LOGIN)
        );
        assert_eq!(
            settings
                .in_token_command_session()
                .credential_policy(harness::Harness::Claude),
            Some(harness::claude_token::CREDENTIAL_TOKEN_COMMAND)
        );
        let codex = harness::RunSettings::from_inherited(
            harness::Harness::Codex,
            harness::InheritedSettings::default(),
            std::path::Path::new("/p"),
        )
        .expect("settings");
        assert_eq!(codex.credential_policy(harness::Harness::Codex), None);
    }

    #[test]
    fn a_refusal_after_steering_says_what_became_of_the_turn_and_never_contradicts_itself() {
        let refusal = || anyhow::anyhow!("held too long");
        let untouched = interrupted_note(refusal(), Acted::default()).to_string();
        assert_eq!(untouched, "held too long");
        let finished = Acted {
            requested: true,
            outcome: Some(false),
        };
        assert_eq!(
            interrupted_note(refusal(), finished).to_string(),
            "held too long"
        );
        let ended = Acted {
            requested: true,
            outcome: Some(true),
        };
        let text = interrupted_note(refusal(), ended).to_string();
        assert!(
            text.contains("was interrupted") && text.ends_with("Nothing was sent."),
            "{text}"
        );
        let unconfirmed = Acted {
            requested: true,
            outcome: None,
        };
        let text = interrupted_note(refusal(), unconfirmed).to_string();
        assert!(text.contains("may have been interrupted"), "{text}");
        let later = interrupted_note(
            anyhow::anyhow!("other turn\n  Nothing was interrupted or sent."),
            ended,
        )
        .to_string();
        assert!(!later.contains("Nothing was interrupted"), "{later}");
        // Already said: not said twice.
        let said = interrupted_note(anyhow::anyhow!("x\n  Nothing was sent."), ended).to_string();
        assert_eq!(said.matches("Nothing was sent").count(), 1, "{said}");
        // A message that may have been taken is never called unsent.
        let unknown = interrupted_note(unknown_take("s", "io"), ended).to_string();
        assert!(
            unknown.contains("was interrupted") && !unknown.contains("Nothing was sent"),
            "{unknown}"
        );
    }

    const NOW: u64 = 2_000_000_000;

    fn gate(clock: Option<sessions::query::CacheClock>, cold: bool) -> Result<Gate> {
        continuation_gate(
            "s",
            clock,
            NOW,
            harness::Harness::Codex,
            "REPROCESSED",
            cold,
        )
    }

    #[test]
    fn the_continuation_limit_ends_exactly_at_the_cutoff() {
        use sessions::query::CacheClock;
        let cutoff = harness::Harness::Codex.stale_cutoff().as_secs();
        let at = gate(Some(CacheClock::Warm(NOW - cutoff)), false).expect("at the cutoff");
        assert!(!at.cold);
        assert!(gate(Some(CacheClock::Warm(NOW - cutoff - 1)), false).is_err());
        let legacy = gate(Some(CacheClock::Unknown { opener: None }), false).expect("unknown age");
        assert!(legacy.line.is_none() && !legacy.cold);
        assert!(gate(None, false).expect("no session").line.is_none());
    }

    #[test]
    fn cold_lifts_the_continuation_limit_and_says_so() {
        use sessions::query::CacheClock;
        let hours_ago = NOW - 5 * 3600;
        let warm = Some(CacheClock::Warm(hours_ago));
        let err = gate(warm, false).err().expect("refused").to_string();
        assert!(err.contains("--cold"), "{err}");
        let ok = gate(warm, true).expect("cold continues");
        assert!(ok.cold);
        let line = ok.line.expect("says how cold");
        assert!(
            line.contains("last touched") && line.contains("REPROCESSED"),
            "{line}"
        );

        let unknown = Some(CacheClock::Unknown {
            opener: Some(hours_ago),
        });
        assert!(gate(unknown, false).is_err());
        let line = gate(unknown, true).expect("cold").line.expect("line");
        assert!(
            line.contains("opened") && line.contains("unknown"),
            "{line}"
        );

        let unanchored = Some(CacheClock::Unanchored);
        assert!(gate(unanchored, false).is_err());
        let ok = gate(unanchored, true).expect("cold");
        assert!(ok.cold && ok.line.expect("line").contains("unknown"));
    }

    #[test]
    fn cold_on_a_warm_session_changes_nothing() {
        let warm = Some(sessions::query::CacheClock::Warm(NOW - 60));
        for cold in [false, true] {
            let ok = gate(warm, cold).expect("within the limit");
            assert!(!ok.cold);
            assert!(!ok.line.expect("line").contains("REPROCESSED"));
        }
    }

    fn resume_error(record: Option<sessions::SessionRecord>) -> String {
        let snapshot = sessions::query::Snapshot::of(record.into_iter().collect());
        match resume_record("s", &snapshot) {
            Ok(_) => panic!("expected the resume to be refused"),
            Err(e) => e.to_string(),
        }
    }

    /// A sidecar row, built the way one is actually read back: from JSON, so a
    /// field this test forgets is exercised as a missing field rather than as a
    /// compile error the struct literal would have caught.
    fn record(json: serde_json::Value) -> sessions::SessionRecord {
        serde_json::from_value(json).expect("valid session record")
    }

    #[test]
    fn grok_resume_prefers_native_selector_and_accepts_old_rows() {
        for native in ["workspace", "none", "hrafnar-ws-abc", "custom"] {
            let mut rec = minimal_row("grok");
            rec.sandbox = Some(native.to_string());
            assert_eq!(
                harness::InheritedSettings::from_record(Some(&rec), harness::Harness::Grok)
                    .sandbox
                    .as_ref()
                    .and_then(harness::Permissions::selector),
                Some(native)
            );
            rec.harness_sandbox = Some(native.to_string());
            rec.sandbox =
                harness::Permissions::restore(harness::Harness::Grok, Some(native), None, &[])
                    .recorded_level()
                    .map(str::to_string);
            assert_eq!(
                harness::InheritedSettings::from_record(Some(&rec), harness::Harness::Grok)
                    .sandbox
                    .as_ref()
                    .and_then(harness::Permissions::selector),
                Some(native)
            );
        }
    }

    #[test]
    fn a_resume_inherits_the_permissions_of_the_run_that_created_the_session() {
        let rec = record(serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "epoch_secs": 1_767_225_600u64,
            "project": "/w",
            "hostname": "h",
            "audit_id": "a",
            "provider": "codex",
            "archetype": "implement",
            "session_id": "s",
            "kind": "run",
            "sandbox": "workspace-write",
            "writable_roots": ["/home/u/.brokkr", "/srv/cache"],
            "model": "gpt-5.6-sol",
            "effort": "low",
            "operator_prompt": "p",
            "assembled_prompt": "p",
            "hrafnar_version": "0.0.0",
        }));
        let got = harness::InheritedSettings::from_record(Some(&rec), harness::Harness::Codex);
        assert_eq!(
            got.sandbox
                .as_ref()
                .and_then(harness::Permissions::selector),
            Some("workspace-write")
        );
        assert_eq!(got.writable_roots, vec!["/home/u/.brokkr", "/srv/cache"]);
        assert_eq!(got.model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(got.effort.as_deref(), Some("low"));
    }

    #[test]
    fn a_row_recording_a_model_but_no_effort_inherits_just_the_model() {
        // Rows written before `effort` was recorded carry a model and nothing
        // else. Inheriting the model is still strictly better than falling back
        // to the harness's default model, so the absent effort must not
        // suppress it.
        let rec = record(serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "epoch_secs": 1_767_225_600u64,
            "project": "/w",
            "hostname": "h",
            "audit_id": "a",
            "provider": "codex",
            "archetype": "implement",
            "session_id": "s",
            "model": "gpt-5.6-sol",
            "operator_prompt": "p",
            "assembled_prompt": "p",
            "hrafnar_version": "0.0.0",
        }));
        let got = harness::InheritedSettings::from_record(Some(&rec), harness::Harness::Codex);
        assert_eq!(got.model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(got.effort, None);
    }

    #[test]
    fn a_row_from_before_permissions_were_recorded_inherits_nothing() {
        // The pre-existing default (read-only, no roots) has to survive an old
        // row, since the fields are simply absent there.
        let rec = record(serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "epoch_secs": 1_767_225_600u64,
            "project": "/w",
            "hostname": "h",
            "audit_id": "a",
            "provider": "codex",
            "archetype": "implement",
            "session_id": "s",
            "operator_prompt": "p",
            "assembled_prompt": "p",
            "hrafnar_version": "0.0.0",
        }));
        let got = harness::InheritedSettings::from_record(Some(&rec), harness::Harness::Codex);
        assert_eq!(
            got.sandbox
                .as_ref()
                .and_then(harness::Permissions::selector),
            Some("read-only")
        );
        assert!(got.writable_roots.is_empty());
        assert_eq!(got.model, None);
        assert_eq!(got.effort, None);
    }

    #[test]
    fn permissions_are_not_inherited_across_harnesses() {
        // `resume_record` takes the harness from the same row, so this cannot
        // happen today, but a grok level fed to codex (or vice versa) is a
        // widening nobody asked for, so the guard is here rather than assumed
        // upstream.
        let rec = record(serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "epoch_secs": 1_767_225_600u64,
            "project": "/w",
            "hostname": "h",
            "audit_id": "a",
            "provider": "grok",
            "archetype": "implement",
            "session_id": "s",
            "sandbox": "none",
            "model": "grok-4",
            "operator_prompt": "p",
            "assembled_prompt": "p",
            "hrafnar_version": "0.0.0",
        }));
        let got = harness::InheritedSettings::from_record(Some(&rec), harness::Harness::Codex);
        assert_eq!(got.sandbox, None);
        assert!(got.writable_roots.is_empty());
        // The model is harness-scoped too: a grok model name handed to codex
        // is not a fallback, it is an invocation that cannot start.
        assert_eq!(got.model, None);
    }

    #[test]
    fn no_record_inherits_nothing() {
        let got = harness::InheritedSettings::from_record::<String>(None, harness::Harness::Codex);
        assert_eq!(got.sandbox, None);
        assert!(got.writable_roots.is_empty());
        assert_eq!(got.model, None);
        assert_eq!(got.effort, None);
    }

    #[test]
    fn a_resume_with_no_record_is_refused_and_points_at_sessions() {
        let err = resume_error(None);
        assert!(err.contains("hrafnar sessions"), "{err}");
    }

    #[test]
    fn a_recorded_harness_review_no_longer_supports_is_refused() {
        // A row naming a harness this build does not drive must not turn into
        // an unrunnable invocation.
        let err = resume_error(Some(minimal_row("opencode")));
        assert!(err.contains("supported"), "{err}");
    }
}
