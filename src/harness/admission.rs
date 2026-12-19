//! Admitting a harness: its version is checked before it is first run.
//!
//! One executing launch, one harness admission. A `hrafnar` process admits
//! its harness the first time it is about to run it (`admit`) and holds that
//! `Admission` for its lifetime: automatic recoveries, the claude token
//! retry, agy's denial continuations, grok's wakes and the messages an owner
//! takes from its mailbox all reuse it, and none is ever refused on version,
//! so nothing already started or accepted is refused because a harness
//! updated itself meanwhile.
//!
//! An `Admission` owns the command it was given for, and every adapter takes
//! the program it runs from one (`ProcessSpec::new`), so no harness can be
//! run without it. The environment may differ between its uses.
//!
//! The probe, `<command> --version`, is a preflight of its launch
//! (`preflight`): contained like a run, but never a session's interrupt
//! target or an attempt.
//!
//! The check always belongs to the process that runs the harness, against the
//! binaries of its own host; what it found travels as data (`VersionCheck`).
//! What a failed probe printed does not: it can hold anything, so it is
//! handed to the caller to show on the live stderr (`Checked::printed`) and
//! is in no record.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;

use super::preflight::{Preflight, Ran, Void};
use super::version::{Cause, HarnessVersion, VersionCheck, excerpt_of};
use super::{Harness, HarnessCommand};
use crate::contained::Settings;
use crate::supervisor::Lifecycle;

/// A harness whose version was checked and is supported, and the command
/// that was checked: the one its runs execute. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Admission(Arc<Admitted>);

#[derive(Debug)]
struct Admitted {
    harness: Harness,
    command: HarnessCommand,
    check: VersionCheck,
}

impl Admission {
    pub fn harness(&self) -> Harness {
        self.0.harness
    }

    pub fn command(&self) -> &HarnessCommand {
        &self.0.command
    }

    pub fn check(&self) -> &VersionCheck {
        &self.0.check
    }

    /// An admission nobody checked, for unit tests of what runs on one.
    #[cfg(test)]
    pub(crate) fn unchecked(harness: Harness, command: HarnessCommand) -> Self {
        Self(Arc::new(Admitted {
            harness,
            command,
            check: VersionCheck::unavailable(harness, Cause::CouldNotStart, None, 0),
        }))
    }
}

/// A harness this process is about to run, as it would run it.
pub struct Candidate<'a> {
    pub harness: Harness,
    pub command: &'a HarnessCommand,
    /// Where the run will start the harness: a wrapper can pick a version by
    /// directory.
    pub cwd: &'a Path,
    /// The profile's variables, over what the harness gets of this
    /// process's environment (`Harness::withheld_env`).
    pub env: Option<&'a BTreeMap<String, String>>,
    pub lifecycle: &'a Lifecycle,
    pub teardown: &'a Settings,
}

/// A check, and what a probe that established no version printed.
#[derive(Debug)]
pub struct Checked {
    pub check: VersionCheck,
    /// The start of it, bounded, escaped and with the secrets hrafnar can
    /// recognise removed. It can still hold one it cannot: print it to the
    /// operator, never record it.
    pub printed: Option<String>,
}

/// Why a harness was not admitted. Nothing of it ran but the probe.
#[derive(Debug)]
pub enum NotAdmitted {
    /// Its version is out of bounds, or could not be established.
    Refused(Box<Checked>),
    /// `hrafnar` was told to stop: the check says nothing.
    Stopped,
    /// The launch could not record that the probe was about to start, so it
    /// was not started.
    Unrecorded(String),
}

/// Check `candidate`'s version and admit it. `launch` records the probe and
/// answers for what it started; `None` outside a launch (tests).
pub async fn admit(
    candidate: &Candidate<'_>,
    launch: Option<&crate::launches::Launch>,
) -> Result<Admission, NotAdmitted> {
    let checked = examine(candidate, launch).await?;
    if checked.check.supported() {
        return Ok(Admission(Arc::new(Admitted {
            harness: candidate.harness,
            command: candidate.command.clone(),
            check: checked.check,
        })));
    }
    Err(NotAdmitted::Refused(Box::new(checked)))
}

/// Check `candidate`'s version without admitting it: for a dry run and
/// `hrafnar list`, which run no harness. `None` when `hrafnar` was told to
/// stop.
pub async fn check(candidate: &Candidate<'_>) -> Option<Checked> {
    examine(candidate, None).await.ok()
}

/// `check` for each of `harnesses` at once, on this host's own commands, run
/// from `cwd` in this process's environment: a profile's `env` can make a run
/// find another. One that a stop cut short is left out.
pub async fn check_all(
    harnesses: &[Harness],
    cwd: &Path,
    lifecycle: &Lifecycle,
) -> BTreeMap<Harness, VersionCheck> {
    let mut checks = tokio::task::JoinSet::new();
    for &harness in harnesses {
        let (cwd, lifecycle) = (cwd.to_path_buf(), lifecycle.clone());
        checks.spawn(async move {
            let checked = check(&Candidate {
                harness,
                command: super::HarnessCommands::default().get(harness),
                cwd: &cwd,
                env: None,
                lifecycle: &lifecycle,
                teardown: &Settings::default(),
            })
            .await?;
            Some((harness, checked.check))
        });
    }
    checks.join_all().await.into_iter().flatten().collect()
}

/// The most a probe's output may hold: a version is one short line.
const OUTPUT_MAX: usize = 4 << 10;

/// Run the probe and judge what it printed.
async fn examine(
    candidate: &Candidate<'_>,
    launch: Option<&crate::launches::Launch>,
) -> Result<Checked, NotAdmitted> {
    let harness = candidate.harness;
    let failed = |cause, code, printed: &[u8]| Checked {
        check: VersionCheck::unavailable(harness, cause, code, super::now_epoch_secs()),
        printed: shown(candidate, printed),
    };
    let Ok(process) = process(candidate) else {
        return Ok(failed(Cause::CouldNotStart, None, b""));
    };
    let ran = super::preflight::run(
        Preflight {
            what: crate::launches::Preflight::VersionCheck,
            process,
            label: &format!("the version check of {harness}"),
            deadline: candidate.teardown.probe_timeout,
            output_max: OUTPUT_MAX,
            stderr_inherited: false,
            lifecycle: candidate.lifecycle,
            teardown: candidate.teardown,
        },
        launch,
    )
    .await;
    let (status, stdout, stderr) = match ran {
        // A stop wins over the probe whatever it printed.
        Err(Void::Stopped(_)) => return Err(NotAdmitted::Stopped),
        Err(Void::Unrecorded(why)) => return Err(NotAdmitted::Unrecorded(why)),
        // Outranks whatever it printed: nothing may run beside it.
        Err(Void::TeardownUnknown) => return Ok(failed(Cause::TeardownUnknown, None, b"")),
        Ok(Ran::NotStarted) => return Ok(failed(Cause::CouldNotStart, None, b"")),
        Ok(Ran::Timeout) => return Ok(failed(Cause::Timeout, None, b"")),
        Ok(Ran::Exited {
            status,
            stdout,
            stderr,
        }) => (status, stdout, stderr),
    };
    if !status.success() {
        let said = if stderr.kept.is_empty() {
            &stdout.kept
        } else {
            &stderr.kept
        };
        return Ok(failed(Cause::NonzeroExit, status.code(), said));
    }
    if stdout.over {
        return Ok(failed(Cause::OutputTooLong, None, &stdout.kept));
    }
    let version = std::str::from_utf8(&stdout.kept)
        .ok()
        .filter(|_| stdout.whole)
        .and_then(|output| HarnessVersion::read(harness, output));
    Ok(match version {
        Some(version) => Checked {
            check: VersionCheck::of(harness, &version, super::now_epoch_secs()),
            printed: None,
        },
        None => failed(Cause::MalformedOutput, None, &stdout.kept),
    })
}

/// `<command> --version`, where and with what the run would start it.
fn process(candidate: &Candidate<'_>) -> std::io::Result<crate::keeper::Launch> {
    let command = candidate.command;
    let mut env = candidate.harness.withheld_env();
    env.extend(
        candidate
            .env
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), Some(v.clone()))),
    );
    crate::keeper::Launch::new(
        OsStr::new(&command.program),
        command
            .leading_args
            .iter()
            .map(OsString::from)
            .chain([OsString::from("--version")]),
        candidate.cwd,
        crate::keeper::Environment::Inherit(
            env.into_iter()
                .map(|(k, v)| (k.into(), v.map(Into::into)))
                .collect(),
        ),
    )
}

/// What a failed probe printed, as it may be shown (`Checked::printed`). A
/// wrapper can print its environment, so what looks like a secret there by
/// its name goes; a short value, or one under a name that says nothing, is
/// not recognised, which is why this is never recorded.
fn shown(candidate: &Candidate<'_>, output: &[u8]) -> Option<String> {
    let printed = String::from_utf8_lossy(output);
    let mut text = super::claude_token::Redactor::for_child(candidate.env).redact_cut(&printed);
    let given = candidate
        .env
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.clone()));
    let inherited = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
    for (_, secret) in given.chain(inherited).filter(|(name, value)| {
        crate::incident::looks_secret(name) && value.len() >= crate::incident::SECRET_MIN
    }) {
        text = crate::incident::redact_cut(&text, &secret, "<redacted>");
    }
    excerpt_of(&text)
}
