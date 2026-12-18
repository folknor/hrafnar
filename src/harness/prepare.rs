//! Prepared adapter context, distinct from requested launch policy and shared
//! effective permission facts. Execution follows this variant, never a second
//! harness selection that could mismatch the prepared context.
use super::*;
use crate::supervisor::{StopCause, Stopped};

pub(super) enum Prepared {
    /// claude or maki, which share one runner.
    ClaudeCompat(Dialect),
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
    ) -> Result<RunOutput> {
        let sandbox = plan.permissions.selector();
        let result = match self {
            Self::ClaudeCompat(dialect) => {
                run_claude_compat(*dialect, launch, launched, runtime, admission).await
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
            Self::ClaudeCompat(_) | Self::Codex | Self::Agy => {}
            Self::Grok(prepared) => prepared.record(result),
        }
    }
}

/// Say why `hrafnar` was told to stop, wherever a runner says that it was.
/// Runners see only the stop, and may call any of them a signal
/// (`StopCause::SIGNAL_TEXT`); this is the one place they all return through,
/// so it names the cause for them.
fn name_stop(result: Result<RunOutput>, cause: StopCause) -> Result<RunOutput> {
    match result {
        Ok(mut run) => {
            run.outcome = run.outcome.stopped_by(cause);
            Ok(run)
        }
        Err(e) if e.is::<Stopped>() => Err(e),
        Err(e) => {
            let text = format!("{e:#}");
            if text.contains(StopCause::SIGNAL_TEXT) {
                let text = text.replace(StopCause::SIGNAL_TEXT, &cause.to_string());
                Err(Stopped::new(cause, text).into())
            } else {
                Err(e)
            }
        }
    }
}
