//! Admitting the harness this command is about to run
//! (`harness::admission`), with the command line's wording and types around
//! it. The commands are the ones on this host's PATH; which of them a
//! profile picks is settled before, and an unsupported one is refused by
//! name, never replaced by another.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, bail};

use super::brokered::Refused;
use crate::contained::Settings;
use crate::harness::{self, Harness, HarnessCommands, NotAdmitted};
use crate::supervisor::Lifecycle;

/// Where and with what the harness will run.
pub(super) struct Target<'a> {
    pub harness: Harness,
    pub project: &'a Path,
    pub env: Option<&'a BTreeMap<String, String>>,
    pub lifecycle: &'a Lifecycle,
}

/// Admit `target`'s harness for this process. `nothing` says what a refusal
/// left undone, as the caller's other refusals do. Call it outside the host
/// launch lock and every session lock: a harness can take its time.
pub(super) async fn admit(
    target: &Target<'_>,
    launch: Option<&crate::launches::Launch>,
    nothing: &str,
) -> Result<harness::Admission> {
    let commands = HarnessCommands::default();
    let teardown = Settings::default();
    match harness::admit(&target.candidate(&commands, &teardown), launch).await {
        Ok(admission) => Ok(admission),
        Err(NotAdmitted::Refused(checked)) => {
            say_printed(&checked);
            Err(Refused::version(checked.check, nothing).into())
        }
        Err(NotAdmitted::Stopped) => Err(target
            .lifecycle
            .stopped(|cause| format!("{cause}.\n  {nothing}"))),
        Err(NotAdmitted::Unrecorded(why)) => bail!(
            "could not record the version check of {} in its launch: {why}\n  {nothing}",
            target.harness
        ),
    }
}

/// For a dry run, which runs no harness: warn when a real one would be
/// refused, as for a harness that is not installed.
pub(super) async fn warn_unsupported(target: &Target<'_>) {
    let commands = HarnessCommands::default();
    let teardown = Settings::default();
    let Some(checked) = harness::check(&target.candidate(&commands, &teardown)).await else {
        return;
    };
    if !checked.check.supported() {
        say_printed(&checked);
        errln!(
            "warning: {}\n  The real command would be refused.",
            checked.check.describe()
        );
    }
}

/// What a failed probe printed, straight to stderr: never in the error
/// itself, which could be recorded (`harness::Checked::printed`).
fn say_printed(checked: &harness::Checked) {
    if let Some(printed) = &checked.printed {
        errln!("{} --version printed: {printed}", checked.check.harness);
    }
}

impl<'a> Target<'a> {
    fn candidate(
        &self,
        commands: &'a HarnessCommands,
        teardown: &'a Settings,
    ) -> harness::Candidate<'a> {
        harness::Candidate {
            harness: self.harness,
            command: commands.get(self.harness),
            cwd: self.project,
            env: self.env,
            lifecycle: self.lifecycle,
            teardown,
        }
    }
}
