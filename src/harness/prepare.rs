//! Prepared adapter context, distinct from requested launch policy and shared
//! effective permission facts. Execution follows this variant, never a second
//! harness selection that could mismatch the prepared context.
use super::*;
use crate::supervisor::{StopCause, Stopped};

pub(super) enum Prepared {
    /// claude or maki, which share one runner, with the text of the run's
    /// `claudemd` files as `harness::vet` read it.
    ClaudeCompat(Dialect, Option<String>),
    Codex,
    Grok(grok::Prepared),
    Agy,
}

impl Prepared {
    pub async fn run(
        &mut self,
        launch: &LaunchSpec,
        plan: &permissions::PermissionPlan,
        launched: Option<LaunchSignal>,
        runtime: &HarnessRuntime,
        admission: &Admission,
    ) -> Result<RunOutput, NotEstablished> {
        let sandbox = plan.permissions.selector();
        let result = match self {
            Self::ClaudeCompat(dialect, claudemd) => {
                run_claude_compat(
                    *dialect,
                    claudemd.take(),
                    launch,
                    launched,
                    runtime,
                    admission,
                )
                .await
            }
            Self::Codex => {
                run_codex(
                    launch,
                    sandbox.expect("codex permission plan always resolves a selector"),
                    &plan.paths,
                    launched,
                    runtime,
                    admission,
                )
                .await
            }
            Self::Grok(prepared) => {
                prepared
                    .run(launch, sandbox, launched, runtime, admission)
                    .await
            }
            Self::Agy => agy::run_agy(launch, plan, launched, runtime, admission).await,
        };
        if runtime.lifecycle.stop_requested() {
            name_stop(result, runtime.lifecycle.stop_cause())
        } else {
            result
        }
    }

    pub fn record(&self, result: &mut HarnessResult) {
        match self {
            Self::ClaudeCompat(..) | Self::Codex | Self::Agy => {}
            Self::Grok(prepared) => prepared.record(result),
        }
    }
}

/// Say why `hrafnar` was told to stop, wherever a runner says that it was.
/// Runners see only the stop, and may call any of them a signal
/// (`StopCause::SIGNAL_TEXT`); this is the one place they all return through,
/// so it names the cause for them. Only the error is renamed: a stopped
/// process's evidence is kept.
fn name_stop(
    result: Result<RunOutput, NotEstablished>,
    cause: StopCause,
) -> Result<RunOutput, NotEstablished> {
    match result {
        Ok(mut run) => {
            run.outcome = run.outcome.stopped_by(cause);
            Ok(run)
        }
        Err(failed) if failed.error.is::<Stopped>() => Err(failed),
        Err(mut failed) => {
            let text = format!("{:#}", failed.error);
            if text.contains(StopCause::SIGNAL_TEXT) {
                let text = text.replace(StopCause::SIGNAL_TEXT, &cause.to_string());
                failed.error = Stopped::new(cause, text).into();
            }
            Err(failed)
        }
    }
}
