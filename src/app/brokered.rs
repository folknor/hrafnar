//! Brokered runs: a nested `hrafnar` inside a session asks the outer one to
//! launch for it (`crate::broker`), and this is what the outer runs.
//!
//! It is `app::run`'s fresh launch against the config the outer run loaded,
//! with three differences. Nothing writes `.hrafnar.toml`: the audit id is
//! the outer's. The run is clamped to its caller's delegation, which
//! `harness::invoke` enforces on the plan it launches with. And the result is
//! rendered for the client instead of printed here.

use std::sync::{Arc, OnceLock};

use crate::broker::wire::{Reply, Request};
use crate::broker::{self, Caller, Executor};
use crate::config::{self, HrafnarConfig};
use crate::exit::CommandExit;
use crate::supervisor::Lifecycle;
use crate::{harness, prompt};

use super::launch::{Launch, RecordCtx, run_launch};
use super::{format_runtime, run_failed};

/// What the outer run fixed before launching, shared by every request.
pub(super) struct Ctx {
    pub(super) cfg: Arc<HrafnarConfig>,
    pub(super) project_root: std::path::PathBuf,
    pub(super) data: crate::data::DataDir,
    pub(super) scope: crate::data::LogScope,
    /// The broker's own handle, so a brokered run can serve nested runs in
    /// turn. Set once the listener exists.
    pub(super) broker: OnceLock<broker::Handle>,
}

/// Start the broker for a run, or say why not and run without one: a run
/// works without it, only its nested launches do not.
pub(super) fn start(ctx: Ctx, lifecycle: &Lifecycle) -> Option<broker::Broker> {
    let ctx = Arc::new(ctx);
    let dir = ctx.data.root()?.join("broker");
    let exec: Executor = {
        let ctx = Arc::clone(&ctx);
        Arc::new(move |request, caller, scope| {
            let ctx = Arc::clone(&ctx);
            Box::pin(async move { launch(&ctx, request, &caller, scope).await })
        })
    };
    match broker::Broker::start(&dir, lifecycle, exec) {
        Ok(broker) => {
            let _ = ctx.broker.set(broker.handle());
            Some(broker)
        }
        Err(e) => {
            eprintln!("warning: nested runs unavailable for this run: {e}");
            None
        }
    }
}

/// The host launch lock, or `None` once `scope` is stopped.
async fn take_lock(scope: &Lifecycle) -> anyhow::Result<Option<std::fs::File>> {
    let file = crate::lock::open_lock_file(&std::env::temp_dir().join("hrafnar.lock"))?;
    let mut stop = scope.subscribe();
    loop {
        if *stop.borrow() {
            return Ok(None);
        }
        if crate::lock::try_acquire(&file)? {
            // Rechecked once held: a stop that raced the lock launches
            // nothing; the keeper gate settles any later race.
            return Ok((!*stop.borrow()).then_some(file));
        }
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
            _ = stop.wait_for(|s| *s) => return Ok(None),
        }
    }
}

fn refused(why: impl std::fmt::Display) -> Reply {
    Reply::refused(&why.to_string())
}

async fn launch(ctx: &Ctx, request: Request, caller: &Caller, scope: Lifecycle) -> Reply {
    let started = std::time::Instant::now();
    let hello = &request.hello;
    let cfg = &ctx.cfg;
    let (arch_name, prime) = match cfg.select_archetype(hello.archetype.as_deref()) {
        Ok(selected) => selected,
        Err(e) => return refused(e),
    };
    let Some(profile_name) = hello.profile.as_deref().or_else(|| cfg.default_profile()) else {
        return refused("no profile to run: pass -p <name>");
    };
    let profile_def = match cfg.require_profile(profile_name) {
        Ok(def) => def,
        Err(e) => return refused(e),
    };
    let flag = match hello.harness.as_deref().map(str::parse::<harness::Harness>) {
        None => None,
        Some(Ok(h)) => Some(h),
        Some(Err(e)) => return refused(e),
    };
    let prov_name = match config::choose_harness(
        profile_name,
        profile_def,
        flag,
        cfg.prefer(),
        &harness::is_available,
    ) {
        Ok(h) => h,
        Err(e) => return refused(e),
    };
    let Some(definition) = profile_def.entry(prov_name) else {
        return refused(format!("profile '{profile_name}' has no {prov_name} entry"));
    };
    if !harness::is_available(prov_name) {
        return refused(format!("{prov_name} is not installed on this host"));
    }
    let assembled = prompt::assemble(&prime, &request.prompt);

    // The host launch lock spaces brokered launches like any other. Polled
    // rather than waited on: a blocking flock cannot be cancelled, and a stop
    // while waiting must launch nothing and leave nothing behind.
    let lock = match take_lock(&scope).await {
        Ok(Some(file)) => file,
        Ok(None) => return refused("stopped before launch"),
        Err(e) => return refused(format!("could not take the launch lock: {e}")),
    };

    let mut runtime = harness::HarnessRuntime::from_config(
        scope,
        cfg.stall_timeout(),
        cfg.claude_token_command.as_deref(),
        ctx.data.clone(),
        &ctx.scope,
    );
    runtime.broker = ctx.broker.get().cloned();
    runtime.depth = caller.depth + 1;
    let settings = harness::RunSettings::from_profile(prov_name, Some(&definition))
        .with_ceiling(Arc::clone(&caller.delegation));
    let record = Arc::new(RecordCtx {
        project_root: ctx.project_root.clone(),
        data: ctx.data.clone(),
        scope: ctx.scope.clone(),
        archetype: arch_name,
        env_keys: settings.env_keys(),
        profile_origin: settings.origin().cloned(),
        operator_prompt: request.prompt.clone(),
    });
    let launch = Launch {
        spec: harness::LaunchSpec {
            harness: prov_name,
            start: harness::SessionStart::Fresh { id: None },
            settings,
            prompt: assembled,
            root: ctx.project_root.clone(),
        },
        runtime,
    };
    let mut stop = launch.runtime.lifecycle.subscribe();
    let mut handle = tokio::spawn(run_launch(launch, record));
    let joined = tokio::select! {
        joined = &mut handle => Some(joined),
        () = tokio::time::sleep(crate::timings::LAUNCH_SPACING) => None,
        // A stopped run holds the host's launches up no longer.
        _ = stop.wait_for(|s| *s) => None,
    };
    drop(lock);
    let joined = match joined {
        Some(joined) => joined,
        None => handle.await,
    };
    let result = match joined {
        Ok(outcome) => outcome.into_result(),
        Err(e) => return refused(format!("the nested run's task failed: {e}")),
    };
    let rendered = harness::render_result(&result);
    let left_running = !result.leftovers.is_clean();
    Reply {
        stdout: format!(
            "{}\nruntime: {}\n",
            rendered.stdout,
            format_runtime(started.elapsed())
        ),
        stderr: rendered.stderr,
        code: CommandExit::of_runs(run_failed(&result), left_running).code(),
    }
}
