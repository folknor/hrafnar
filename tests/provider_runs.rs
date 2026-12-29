//! End-to-end tests for all harness runners, driven by stub harnesses.
//!
//! An integration test rather than a unit test because every harness runs
//! under a keeper, and the keeper is the built `hrafnar` binary: Cargo hands an
//! integration test its path (`CARGO_BIN_EXE_hrafnar`) and gives a unit test
//! nothing of the kind, so only here do the runners run under exactly the
//! keeper that ships.
//!
//! # Why a stub rather than mocks
//!
//! The behaviour under test is a *process* behaviour: codex finishing its work
//! and then refusing to exit, or wedging mid-turn, or leaving a descendant that
//! holds the stdout pipe open and ignores `SIGTERM`. None of that can be
//! exercised by faking a return value: it needs a real child process, a real
//! pipe, a real process group and a real kill. So these tests run the actual
//! `invoke` against a shell script that reproduces each hang shape
//! deterministically.
//!
//! This matters because the watchdog *kills a live codex*; this file is where
//! the kill path runs against a real process.
//!
//! # How it stays fast
//!
//! `HarnessRuntime` makes the binary, the watchdog timings, the drain grace and
//! the keeper's teardown graces injectable, so a hang that takes 3 minutes to
//! detect and 10 seconds to escalate in production resolves in under a second
//! here. Nothing about the code path itself changes.
//!
//! # Isolation
//!
//! Scratch files live under `target/test-scratch/<uuid>/` (per the project rule
//! that data lives in the repo rather than `/tmp`) and are removed on success.
//!
//! `HarnessRuntime::data` is also redirected there, and that is load-bearing
//! rather than tidiness: `CODEX_HOME` only redirects the *child*, so without
//! it `hrafnar`'s own data paths resolve from the test process's real
//! `HOME`/`XDG_DATA_HOME` and stub incident bundles land in the operator's
//! real incident directory.
//!
//! Any process a stub deliberately leaves running records its pid to
//! `$LINGER_PID`, so the test can assert on it and clean it up rather than
//! leaking it into the rest of the suite.
//!
//! The generated stub is passed as data to `/bin/sh`; it is never exec'd
//! directly. In a parallel test process, another thread can fork while
//! `write_stub` still has a write descriptor open, and that child inherits the
//! descriptor until its own exec. Directly exec'ing the freshly-written stub in
//! that window fails with `ETXTBSY`. Exec'ing the system shell avoids the race
//! by construction while preserving the real child/process-group behaviour.
//!
//! # Versions
//!
//! A harness is run only once its version was admitted, stubs included, so
//! every stub answers `--version` first (`support/version.rs`) and `invoke`
//! here admits before it runs, as the commands do.

#[path = "support/codex.rs"]
mod fixtures;
#[path = "support/version.rs"]
mod version;

use anyhow::Result;
use hrafnar::harness::{
    Admission, Candidate, Cause, Checked, Digest, Harness, HarnessCommand, HarnessCommands,
    HarnessResult, HarnessRuntime, LaunchSpec, NoTurn, NotAdmitted, Verdict, VersionCheck,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Retain the invocation reservation through receipt publication and assertions.
/// Assertion fields may be moved independently; the owner stays in this scope.
struct FixtureRun {
    text: String,
    outcome: hrafnar::harness::Outcome,
    session_id: Option<String>,
    digest: Option<Digest>,
    leftovers: hrafnar::contained::Leftovers,
    owner: HarnessResult,
}

fn fixture_run(mut owner: HarnessResult) -> Result<FixtureRun> {
    let turn = std::mem::replace(
        &mut owner.output,
        Err(anyhow::anyhow!("fixture extracted turn")),
    )?;
    Ok(FixtureRun {
        text: turn.text,
        outcome: turn.outcome,
        session_id: owner.session_id.take(),
        digest: owner.digest.take(),
        leftovers: std::mem::take(&mut owner.leftovers),
        owner,
    })
}

/// The flat persisted form of a run: its outcome over its forensics (or
/// none), which is what the assertions below read the outcome facts from.
fn summary_of(run: &FixtureRun) -> hrafnar::harness::DigestSummary {
    match &run.digest {
        Some(d) => d.summary(&run.outcome),
        None => Digest::default().summary(&run.outcome),
    }
}

/// A stub session id. Fixed rather than random so the stub script and the
/// assertions can both name the rollout file.
const STUB_SESSION: &str = "01920000-0000-7000-8000-000000000001";

/// Per-test scratch directory, removed when the test finishes.
///
/// `Drop` also SIGKILLs any process a stub deliberately left running, unless the
/// test disarmed it by cleaning up itself. That belt-and-braces matters because
/// these fixtures leave processes alive for 30-300 seconds: if `run_stub` or any
/// assertion before the cleanup line panics, an explicit kill at the end of the
/// test body never runs, and the leftover process leaks into the rest of the
/// suite. `Drop` runs on unwind, so it covers every failure path.
struct Scratch {
    root: PathBuf,
    /// Set once a test has cleaned up its own lingering process. Suppresses the
    /// kill in `Drop`, which would otherwise be a signal aimed at a pid that has
    /// already been reaped, and could therefore hit an unrelated process that
    /// reused the number.
    linger_disarmed: std::cell::Cell<bool>,
}

impl Scratch {
    fn new() -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(hrafnar::config::generate_uuid());
        std::fs::create_dir_all(root.join("codex-home")).expect("create scratch dirs");
        std::fs::create_dir_all(root.join("project")).expect("create project dir");
        Self {
            root,
            linger_disarmed: std::cell::Cell::new(false),
        }
    }

    /// Take responsibility for the lingering process: `Drop` will not signal it.
    /// Call only after confirming it is gone.
    fn disarm_linger(&self) {
        self.linger_disarmed.set(true);
    }

    fn codex_home(&self) -> PathBuf {
        self.root.join("codex-home")
    }

    fn project(&self) -> PathBuf {
        self.root.join("project")
    }

    /// Isolated XDG data root for in-flight markers and incident bundles.
    ///
    /// Redirecting `CODEX_HOME` only redirects the *child process*; `hrafnar`'s
    /// own data paths resolve from this process's real `HOME`/`XDG_DATA_HOME`.
    /// Without this override the suite wrote stub incident bundles straight into
    /// the operator's real `~/.local/share/hrafnar/incidents`.
    fn data_root(&self) -> PathBuf {
        self.root.join("data")
    }

    /// Pid a stub recorded for a process it deliberately left running, so the
    /// test can assert on it and clean it up.
    fn linger_pid(&self) -> Option<i32> {
        std::fs::read_to_string(self.root.join("linger.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// Incident bundles written by a run under this scratch root.
    fn incident_dirs(&self) -> Vec<PathBuf> {
        let base = self.data_root().join("hrafnar").join("incidents");
        match std::fs::read_dir(base) {
            Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Write a stub shell script and return its path.
    ///
    /// The harness passes this path to `/bin/sh` as data; it must not exec the
    /// freshly-written file directly (see the module-level `ETXTBSY` note). The
    /// executable mode is retained only so a failed fixture is convenient to
    /// invoke by hand while debugging.
    fn write_stub(&self, body: &str) -> String {
        let path = self.root.join("codex-stub.sh");
        let script = format!("#!/bin/sh\n{body}\n");
        std::fs::write(&path, script).expect("write stub");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub");
        path.to_string_lossy().into_owned()
    }

    /// Path the stub is expected to write its rollout to, matching the real
    /// codex layout (`sessions/YYYY/MM/DD/rollout-<ts>-<id>.jsonl`) that
    /// `transcript::find_codex_rollout` walks.
    fn rollout_path(&self) -> PathBuf {
        self.codex_home()
            .join("sessions/2026/01/01")
            .join(format!("rollout-2026-01-01T00-00-00-{STUB_SESSION}.jsonl"))
    }

    /// Seed one completed prior turn and a rate-limit snapshot for resume tests.
    fn seed_previous_rollout(&self) {
        let rollout = self.rollout_path();
        std::fs::create_dir_all(rollout.parent().expect("rollout parent"))
            .expect("create rollout directory");
        std::fs::write(
            rollout,
            format!("{}\n{}\n{}\n{}\n{}\n",
                fixtures::metadata(STUB_SESSION),
                fixtures::event(Some("event_msg"), "task_started"),
                fixtures::assistant_message("OLD PREVIOUS ANSWER", "final_answer"),
                fixtures::event(Some("event_msg"), "task_complete"),
                r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":99.0}}}}"#,
            ),
        )
        .expect("seed previous rollout turn");
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Reap a lingering fixture process the test did not get to clean up
        // (a panic before its cleanup line, including inside `run_stub`).
        if !self.linger_disarmed.get()
            && let Some(pid) = self.linger_pid()
        {
            // SAFETY: a pid this fixture's stub spawned and recorded. Only
            // reached when the test did *not* disarm, so it has not been reaped
            // by us and the number cannot have been recycled behind our back.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Shell fragment: emit `thread.started` on stdout and create the rollout with
/// a `task_started`. Shared by every stub.
fn stub_preamble() -> String {
    let metadata = fixtures::metadata(STUB_SESSION);
    let started = fixtures::event(Some("event_msg"), "task_started");
    let message = fixtures::assistant_message("MESSAGE_PLACEHOLDER", "PHASE_PLACEHOLDER");
    format!(
        r#"
# Record our own pid so a test that deliberately leaves this process unreaped
# can kill its process group afterwards.
printf '%s\n' "$$" > "$CODEX_HOME/pid"
# Drain the prompt so hrafnar's stdin write completes rather than seeing EPIPE.
cat > /dev/null
ROLL_DIR="$CODEX_HOME/sessions/2026/01/01"
mkdir -p "$ROLL_DIR"
ROLL="$ROLL_DIR/rollout-2026-01-01T00-00-00-{STUB_SESSION}.jsonl"
rollout_started() {{ printf '%s\n' '{started}' >> "$ROLL"; }}
rollout_message() {{
    printf '%s\n' '{message}' | sed "s/MESSAGE_PLACEHOLDER/$1/;s/PHASE_PLACEHOLDER/$2/" >> "$ROLL"
}}
if [ ! -s "$ROLL" ]; then printf '%s\n' '{metadata}' > "$ROLL"; fi
printf '%s\n' '{{"type":"thread.started","thread_id":"{STUB_SESSION}"}}'
rollout_started
"#
    )
}

/// Fast timings: the whole watchdog cycle completes in well under a second,
/// while preserving the ordering the production values encode (poll interval
/// comfortably shorter than the quiet grace).
fn fast_runtime(scratch: &Scratch) -> Rig {
    // Execute the stable system shell, not the fixture file another test
    // thread may still have open for writing. The script path is argv[0]
    // from the shell's perspective; see `run_stub_with`.
    let mut commands = HarnessCommands::default();
    commands.set(
        Harness::Codex,
        HarnessCommand {
            program: "/bin/sh".to_string(),
            leading_args: Vec::new(),
        },
    );
    let runtime = HarnessRuntime {
        claude_token: None,
        broker: None,
        depth: 0,
        settlements: std::sync::Arc::default(),
        evidence: hrafnar::contained::Evidence::default(),
        launch: None,
        run_id: hrafnar::sessions::handoff::RunId::default(),
        reservation: None,
        predecessor: None,
        timings: hrafnar::watchdog::Timings {
            poll_interval: std::time::Duration::from_millis(50),
            quiet_grace: std::time::Duration::from_millis(250),
            // Mirrors the production ordering (3 min vs 15 min) for realism.
            // It is *not* required for correctness: the two verdicts are
            // mutually exclusive on whether an answer exists, so a shorter
            // stall grace cannot steal an answered run; see
            // `an_answered_run_is_stranded_even_with_a_shorter_stall_grace`.
            stall_grace: Some(std::time::Duration::from_millis(600)),
        },
        agy_stall_grace: hrafnar::timings::AGY_STALL_GRACE,
        drain_grace: std::time::Duration::from_millis(300),
        data: hrafnar::data::DataDir::at(scratch.data_root()),
        log_family: hrafnar::data::LogFamily::Public,
        // One domain per fixture, shared by its turns.
        lifecycle: hrafnar::supervisor::Lifecycle::default(),
        teardown: fast_teardown(),
    };
    Rig { runtime, commands }
}

/// What a run here needs: the runtime, and the stub each harness is.
#[derive(Clone)]
struct Rig {
    runtime: HarnessRuntime,
    commands: HarnessCommands,
}

impl std::ops::Deref for Rig {
    type Target = HarnessRuntime;
    fn deref(&self) -> &HarnessRuntime {
        &self.runtime
    }
}

impl std::ops::DerefMut for Rig {
    fn deref_mut(&mut self) -> &mut HarnessRuntime {
        &mut self.runtime
    }
}

/// Admit the stub `launch` would run, as a command does before its run.
async fn admit(launch: &LaunchSpec, rig: &Rig) -> Result<Admission, NotAdmitted> {
    let candidate = Candidate {
        harness: launch.harness,
        command: rig.commands.get(launch.harness),
        cwd: &launch.root,
        env: launch.settings.env(),
        // Its own domain: some runs here are stopped before they start, after
        // their admission.
        lifecycle: &hrafnar::supervisor::Lifecycle::default(),
        teardown: &rig.teardown,
    };
    hrafnar::harness::admit(&candidate, None).await
}

/// `hrafnar::harness::invoke` on the admitted stub.
async fn invoke(
    launch: LaunchSpec,
    launched: Option<hrafnar::harness::LaunchSignal>,
    rig: &Rig,
    predecessor: Option<hrafnar::sessions::handoff::RunId>,
) -> HarnessResult {
    let admission = match admit(&launch, rig).await {
        Ok(admission) => admission,
        Err(why) => panic!("the stub was not admitted: {why:?}"),
    };
    hrafnar::harness::invoke(launch, launched, rig, &admission, predecessor).await
}

/// The real keeper, paced for tests: graces short enough to keep the suite
/// fast, long enough that a cooperative process still gets a real chance to
/// honour SIGTERM first.
fn fast_teardown() -> hrafnar::contained::Settings {
    hrafnar::contained::Settings {
        keeper: PathBuf::from(env!("CARGO_BIN_EXE_hrafnar")),
        schedule: hrafnar::keeper::TeardownSchedule {
            leftover_grace: std::time::Duration::from_millis(200),
            terminate_grace: std::time::Duration::from_millis(400),
            kill_phase: std::time::Duration::from_millis(600),
            beat: std::time::Duration::from_millis(20),
            flush: std::time::Duration::from_secs(2),
        },
        startup: std::time::Duration::from_secs(10),
        probe_timeout: std::time::Duration::from_secs(10),
        token_timeout: std::time::Duration::from_secs(10),
    }
}

/// Run the stub through the real codex path as a fresh (oneshot) run, with the
/// default fast timings.
async fn run_stub(scratch: &Scratch, script: String) -> Result<FixtureRun> {
    let runtime = fast_runtime(scratch);
    run_stub_with(scratch, &script, &runtime).await
}

/// As `run_stub`, but with an explicit runtime, for tests that vary the
/// timings themselves.
async fn run_stub_with(scratch: &Scratch, script: &str, runtime: &Rig) -> Result<FixtureRun> {
    run_codex_stub(scratch, script, runtime, None, None).await
}

// This prefix learns the output path from the real adapter argv, rather than
// manufacturing a second launch specification in the test.
const CODEX_STUB_ARGS: &str = r#"
printf '%s\n' "$@" > "$CODEX_HOME/args"
LAST_MSG=
expect_output=0
output_flags=0
for a in "$@"; do
    if [ "$expect_output" = 1 ]; then
        LAST_MSG=$a
        expect_output=0
    elif [ "$a" = -o ]; then
        output_flags=$((output_flags+1))
        expect_output=1
    fi
done
[ "$expect_output" = 0 ] && [ "$output_flags" = 1 ] && [ -n "$LAST_MSG" ] || exit 92
export LAST_MSG
"#;

async fn run_codex_stub(
    scratch: &Scratch,
    script: &str,
    runtime: &Rig,
    resume: Option<&str>,
    launched: Option<hrafnar::harness::LaunchSignal>,
) -> Result<FixtureRun> {
    fixture_run(codex_stub_result(scratch, script, runtime, resume, launched).await?)
}

/// As `run_codex_stub`, keeping the whole result: a run that established no
/// turn is an `Err` whose digest and verdict ride beside it.
async fn codex_stub_result(
    scratch: &Scratch,
    script: &str,
    runtime: &Rig,
    resume: Option<&str>,
    launched: Option<hrafnar::harness::LaunchSignal>,
) -> Result<HarnessResult> {
    let shim = scratch.root.join("codex-argv.sh");
    let answer = version::answer(Harness::Codex);
    std::fs::write(
        &shim,
        format!("{answer}{CODEX_STUB_ARGS}\n. \"$STUB_BODY\"\n"),
    )
    .expect("write argv shim");
    let mut runtime = runtime.clone();
    let mut command = runtime.commands.get(Harness::Codex).clone();
    // This scenario helper accepts a bare shell. Arbitrary prefixes are
    // exercised separately through invoke.
    assert!(
        command.leading_args.is_empty(),
        "scenario helper needs a bare interpreter"
    );
    command
        .leading_args
        .push(shim.to_string_lossy().into_owned());
    runtime.commands.set(Harness::Codex, command);
    let env = BTreeMap::from([
        (
            "CODEX_HOME".into(),
            scratch.codex_home().to_string_lossy().into_owned(),
        ),
        ("STUB_BODY".into(), script.to_owned()),
        (
            "LINGER_PID".into(),
            scratch
                .root
                .join("linger.pid")
                .to_string_lossy()
                .into_owned(),
        ),
    ]);
    let start = match resume {
        Some(id) => hrafnar::harness::SessionStart::Resume(hrafnar::harness::SessionId::parse(id)?),
        None => hrafnar::harness::SessionStart::Fresh { id: None },
    };
    Ok(invoke(
        hrafnar::harness::LaunchSpec {
            harness: Harness::Codex,
            start,
            settings: fixture_settings(
                Harness::Codex,
                hrafnar::config::Profile {
                    env: Some(env),
                    ..Default::default()
                },
            ),
            prompt: if resume.is_some() {
                "continue hrafnar"
            } else {
                "review this"
            }
            .into(),
            root: scratch.project(),
        },
        launched,
        &runtime,
        None,
    )
    .await)
}

/// Resume with the real pre-launch rollout baseline and production argv.
async fn run_resume_stub(scratch: &Scratch, script: &str) -> Result<FixtureRun> {
    run_codex_stub(
        scratch,
        script,
        &fast_runtime(scratch),
        Some(STUB_SESSION),
        None,
    )
    .await
}

/// Is `pid` in the zombie state, i.e. dead, but not yet reaped by its parent?
///
/// `/proc/<pid>/stat` is `pid (comm) state ...`, and `comm` may itself contain
/// spaces and parentheses, so the state is the first token *after the last*
/// `)`, not the third whitespace-separated field.
fn is_zombie(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(after_comm) = stat.rsplit_once(')') else {
        return false;
    };
    after_comm.1.split_whitespace().next() == Some("Z")
}

/// Is `pid` still running? Used to assert that group escalation actually reaped
/// a deliberately stubborn descendant, rather than trusting that it did.
///
/// A zombie counts as terminated. `kill(pid, 0)` succeeds against zombies, and
/// these fixtures create them by design: killing the stub makes its stubborn
/// child an orphan, and whether that orphan is reaped promptly depends on
/// whether the environment's PID 1 does so. In a container that does not, the
/// SIGKILL would have worked perfectly and the test would still have failed.
fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 delivers nothing; it only reports existence.
    let exists = unsafe { libc::kill(pid, 0) == 0 };
    exists && !is_zombie(pid)
}

/// 1. Stranded completion: codex writes a real final answer, then hangs
///    forever. The watchdog must kill the group, recovery must surface the
///    answer, and the digest must record that *we* ended the run.
#[tokio::test]
async fn stranded_completion_is_killed_and_recovered() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
rollout_message "STRANDED ANSWER" "final_answer"
printf '%s\n' '{{"type":"event_msg","payload":{{"type":"task_complete"}}}}' >> "$ROLL"
# Finished the work, now refuse to exit: the 0.147.0 hang.
sleep 3600
"#,
        preamble = stub_preamble()
    ));

    let run = run_stub(&scratch, stub).await.expect("run completes");

    assert_eq!(
        run.text, "STRANDED ANSWER",
        "the answer on disk must be recovered and reported"
    );
    let summary = summary_of(&run);
    assert!(run.digest.is_some(), "codex runs carry a digest");
    assert!(
        summary.recovered_from_transcript,
        "answer came from the rollout, not the -o backstop"
    );
    assert!(
        summary
            .terminated_by_hrafnar
            .as_deref()
            .is_some_and(|why| why.contains("watchdog")),
        "digest must record the watchdog kill, got {:?}",
        summary.terminated_by_hrafnar
    );
    assert_eq!(
        run.session_id.as_deref(),
        Some(STUB_SESSION),
        "session id must survive the kill"
    );
}

/// A real trailing turn resets the summary, but must not erase the answer
/// that licensed the watchdog kill or make the result eligible for auto-resume.
#[tokio::test]
async fn stranded_answer_survives_a_trailing_turn_with_content() {
    for trailing in [
        r#"{"type":"event_msg","payload":{"type":"user_message","message":"continue"}}"#,
        r#"{"type":"response_item","payload":{"type":"reasoning"}}"#,
        r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#,
        r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{}","call_id":"tail"}}"#,
    ] {
        let scratch = Scratch::new();
        let stub = scratch.write_stub(&format!(
            r#"{preamble}
rollout_message "STRANDED ANSWER" "final_answer"
printf '%s\n' '{{"type":"event_msg","payload":{{"type":"task_complete"}}}}' >> "$ROLL"
rollout_started
printf '%s\n' '{trailing}' >> "$ROLL"
printf '%s\n' '{{"type":"event_msg","payload":{{"type":"task_complete"}}}}' >> "$ROLL"
sleep 3600
"#,
            preamble = stub_preamble()
        ));
        let run = run_stub(&scratch, stub).await.expect("run completes");
        assert_eq!(run.text, "STRANDED ANSWER", "trailing event: {trailing}");
        let summary = summary_of(&run);
        let digest = run.digest.expect("digest");
        assert!(!summary.captured);
        assert!(summary.recovered_from_transcript);
        assert!(!summary.interrupted);
        assert!(
            summary
                .terminated_by_hrafnar
                .as_deref()
                .is_some_and(|why| why.contains("stranded"))
        );
        assert!(
            digest
                .codex()
                .expect("codex")
                .transcript
                .as_ref()
                .expect("summary")
                .final_answer
                .is_none(),
            "the current-turn summary must still reflect the trailing turn"
        );
    }
}

/// The two verdicts are mutually exclusive on whether an answer exists, so
/// `stall_grace` shorter than `quiet_grace` is not a misconfiguration: an
/// answered run matches neither branch until `quiet_grace` and is then
/// `Stranded`, with its answer recovered. Pinned because the alternative
/// (the stall branch stealing an answered run and reporting a recovered result
/// as a failure) is silent and plausible-looking, the worst kind of wrong.
#[tokio::test]
async fn an_answered_run_is_stranded_even_with_a_shorter_stall_grace() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
rollout_message "ANSWER" "final_answer"
sleep 3600
"#,
        preamble = stub_preamble()
    ));

    let mut runtime = fast_runtime(&scratch);
    // Inverted relative to production: the stall grace elapses first.
    runtime.timings.quiet_grace = std::time::Duration::from_millis(500);
    runtime.timings.stall_grace = Some(std::time::Duration::from_millis(100));

    let run = run_stub_with(&scratch, &stub, &runtime)
        .await
        .expect("run completes");

    let summary = summary_of(&run);

    assert!(run.digest.is_some(), "digest");
    let why = summary.terminated_by_hrafnar.unwrap_or_default();
    assert!(
        why.contains("stranded"),
        "an answered run must be stranded, not stalled; got {why:?}"
    );
    assert!(
        !why.contains("stall timeout"),
        "the stall branch must not claim a run that produced an answer"
    );
    assert_eq!(run.text, "ANSWER", "the answer must still be recovered");
}

/// 2. Mid-turn wedge: codex goes silent having written only interim commentary,
///    never a final answer. The stall timeout must kill it, leave an incident
///    bundle, record the silence duration and last event, and, critically,
///    recover *no* answer, so the run reads as the failure it is.
#[tokio::test]
async fn a_mid_turn_wedge_trips_the_stall_timeout() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
# An interim note only. codex tags these "commentary"; treating one as a result
# would report "I am now doing X" as the review.
rollout_message "I am now regenerating the pilot." "commentary"
printf '%s\n' '{{"type":"response_item","payload":{{"type":"custom_tool_call","name":"exec","call_id":"c1","input":"{{}}"}}}}' >> "$ROLL"
# Wedged mid-tool-call: silent from here, exactly like the field rollout that
# stopped dead with a background cell still running.
sleep 3600
"#,
        preamble = stub_preamble()
    ));

    let run = run_stub(&scratch, stub).await.expect("run completes");

    let summary = summary_of(&run);

    let digest = run.digest.expect("digest");
    assert!(
        summary
            .terminated_by_hrafnar
            .as_deref()
            .is_some_and(|why| why.contains("stall timeout")),
        "the stall timeout must be what ended this run, got {:?}",
        summary.terminated_by_hrafnar
    );
    // The whole point of the answer gate: nothing was produced, so nothing may
    // be reported as a result.
    assert!(
        !summary.captured && !summary.recovered_from_transcript,
        "a wedged run must not report an answer (captured={}, recovered={})",
        summary.captured,
        summary.recovered_from_transcript
    );
    assert!(
        !run.text.contains("regenerating the pilot"),
        "interim commentary must not be surfaced as the result, got {:?}",
        run.text
    );
    // Forensics that make a misfire on a healthy run diagnosable.
    assert!(
        digest.codex().expect("codex").quiet_secs.is_some(),
        "the observed silence duration must be recorded"
    );
    assert_eq!(
        digest
            .codex()
            .expect("codex")
            .last_rollout_event
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("response_item/custom_tool_call"),
        "the last thing codex was doing must be recorded"
    );
    assert_eq!(
        scratch.incident_dirs().len(),
        1,
        "a stalled run must leave exactly one forensic bundle"
    );
}

/// A model at capacity: codex prints a retry notice and keeps writing
/// `token_count` refreshes whose totals never change, so the rollout grows
/// forever while nothing happens. The stall timeout must still end the run,
/// with the notice in the report and not taken for a turn error.
#[tokio::test]
async fn a_capacity_retry_loop_trips_the_stall_timeout() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
printf '%s\n' '{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":7}}}}}}}}' >> "$ROLL"
printf '%s\n' '{{"type":"error","message":"Reconnecting... 1/5 (Selected model is at capacity. Please try a different model.)"}}'
while true; do
  printf '%s\n' '{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":7}}}},"rate_limits":{{}}}}}}' >> "$ROLL"
  printf '%s\n' '{{"type":"event_msg","payload":{{"type":"token_count","info":null,"rate_limits":{{}}}}}}' >> "$ROLL"
  sleep 0.05
done
"#,
        preamble = stub_preamble()
    ));

    let run = run_stub(&scratch, stub).await.expect("run completes");
    let summary = summary_of(&run);
    assert!(
        summary
            .terminated_by_hrafnar
            .as_deref()
            .is_some_and(|why| why.contains("stall timeout")),
        "a retry loop must end in the stall timeout, got {:?}",
        summary.terminated_by_hrafnar
    );
    assert_eq!(
        summary.turn_error, None,
        "a retry notice is not the turn failing"
    );
    assert!(
        summary.retry_notice.as_deref().is_some_and(
            |notice| notice.starts_with("Reconnecting... 1/5 (Selected model is at capacity")
        ),
        "the report must name the retry, got {:?}",
        summary.retry_notice
    );
}

/// A retry codex recovers from is not a failure: the answer stands and no
/// turn error is recorded, though the notice is kept as evidence.
#[tokio::test]
async fn a_recovered_retry_is_not_a_turn_failure() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
printf '%s\n' '{{"type":"error","message":"Reconnecting... 4/5 (Selected model is at capacity. Please try a different model.)"}}'
rollout_message "ANSWER" "final_answer"
printf '%s\n' '{{"type":"event_msg","payload":{{"type":"task_complete"}}}}' >> "$ROLL"
printf 'ANSWER' > "$LAST_MSG"
printf '%s\n' '{{"type":"turn.completed","usage":{{"input_tokens":1}}}}'
exit 0
"#,
        preamble = stub_preamble()
    ));

    let run = run_stub(&scratch, stub).await.expect("run completes");
    assert_eq!(run.text, "ANSWER");
    let summary = summary_of(&run);
    assert!(summary.captured);
    assert_eq!(summary.turn_error, None);
    assert!(summary.terminated_by_hrafnar.is_none());
}

/// A fresh run that never says which session it is cannot be watched through
/// its rollout, and must still be bounded.
#[tokio::test]
async fn a_run_that_never_names_its_session_is_bounded() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(
        r#"
cat > /dev/null
printf '%s\n' '{"type":"error","message":"Reconnecting... 2/5 (Selected model is at capacity. Please try a different model.)"}'
sleep 3600
"#,
    );

    let run = run_stub(&scratch, stub).await.expect("run completes");
    let summary = summary_of(&run);
    assert!(
        summary
            .terminated_by_hrafnar
            .as_deref()
            .is_some_and(|why| why.contains("stall timeout")),
        "got {:?}",
        summary.terminated_by_hrafnar
    );
    assert_eq!(summary.turn_error, None);
}

/// Codex without a login, as codex-cli prints it: nothing on stdout, the
/// error then a backtrace on stderr, exit 1.
const CODEX_LOGGED_OUT: &str = r#"
cat > /dev/null
printf '%s\n' 'Error: Not logged in. Run `codex login` or set CODEX_API_KEY.' '' 'Stack backtrace:' '   0: anyhow::error::object_drop' >&2
exit 1
"#;

/// A codex without a login establishes no turn, fresh or resumed: an `Err`
/// with a confirmed no-turn digest, blocked on auth in codex's words, and no
/// incident. The prompt went as an explicit `-`.
#[tokio::test]
async fn a_codex_without_a_login_is_blocked_on_auth_before_any_turn() {
    for resume in [None, Some(STUB_SESSION)] {
        let scratch = Scratch::new();
        let result = codex_stub_result(
            &scratch,
            &scratch.write_stub(CODEX_LOGGED_OUT),
            &fast_runtime(&scratch),
            resume,
            None,
        )
        .await
        .expect("ran");
        assert!(result.output.is_err(), "resume={resume:?}");
        // A resume's audit attempt keeps the session it asked for.
        assert_eq!(result.session_id.as_deref(), resume);
        let blocked = result.blocked.as_ref().expect("blocked");
        assert_eq!(blocked.kind, hrafnar::harness::BlockKind::Auth);
        assert_eq!(
            blocked.text,
            "Not logged in. Run `codex login` or set CODEX_API_KEY."
        );
        assert_eq!(blocked.reset, None);
        let summary = result.summary().expect("digest");
        assert_eq!(summary.no_turn, Some(NoTurn::Confirmed));
        assert_eq!(summary.turns, Some(0));
        assert_eq!(summary.exit_code, Some(1));
        assert!(summary.turn_error.is_none());
        assert!(scratch.incident_dirs().is_empty(), "no incident");
        let args = std::fs::read_to_string(scratch.codex_home().join("args")).expect("args");
        assert_eq!(args.lines().last(), Some("-"), "{args}");
    }
}

/// A codex that died before its thread without a recognised refusal is still
/// an `Err` with a confirmed no turn, and not blocked; printing anything on
/// stdout leaves a turn possible and the turn path in charge.
#[tokio::test]
async fn a_codex_dead_before_its_thread_is_not_established_and_not_blocked() {
    let scratch = Scratch::new();
    let stub =
        scratch.write_stub("cat > /dev/null\nprintf 'Error: something else\\n' >&2\nexit 1\n");
    let result = codex_stub_result(&scratch, &stub, &fast_runtime(&scratch), None, None)
        .await
        .expect("ran");
    assert!(result.output.is_err());
    assert_eq!(result.blocked, None);
    let summary = result.summary().expect("digest");
    assert_eq!(summary.no_turn, Some(NoTurn::Confirmed));
    assert_eq!(summary.stderr.as_deref(), Some("Error: something else"));

    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        "cat > /dev/null\nprintf 'not json\\n'\nprintf '%s\\n' '{}' >&2\nexit 1\n",
        "Error: Not logged in. Run `codex login` or set CODEX_API_KEY."
    ));
    let result = codex_stub_result(&scratch, &stub, &fast_runtime(&scratch), None, None)
        .await
        .expect("ran");
    assert!(result.output.is_err());
    assert_eq!(result.blocked, None, "only a confirmed no turn is matched");
    assert_eq!(
        result.summary().expect("digest").no_turn,
        Some(NoTurn::Unknown)
    );
}

/// The quota refusal codex records only on its rollout's terminal record,
/// with a stale retry notice on stdout and no `turn.failed`: blocked on
/// quota with codex's text, no reset borrowed from an earlier snapshot, and
/// no incident. The Dec 8 order: a window with a reset, then the `premium`
/// snapshot with none, then the record.
#[tokio::test]
async fn a_codex_quota_refusal_on_the_rollout_alone_is_blocked() {
    const QUOTA: &str = "You\u{2019}ve hit your usage limit. Try again later.";
    let scratch = Scratch::new();
    let rollout = [
        fixtures::turn_started("T1", "T1"),
        serde_json::json!({
            "type": "token_usage_record",
            "payload": {
                "response_id": "r1", "model": "m",
                "usage": {"input_tokens": 11, "cached_input_tokens": 3, "output_tokens": 4},
            },
        })
        .to_string(),
        fixtures::rate_limits("codex", Some(1_796_888_996)),
        fixtures::rate_limits("premium", None),
        fixtures::turn_complete("T1", "T1", Some((QUOTA, "usage_limit_exceeded"))),
    ]
    .iter()
    .map(|line| format!("printf '%s\\n' '{line}' >> \"$ROLL\"\n"))
    .collect::<String>();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
printf '%s\n' '{{"type":"error","message":"Reconnecting... 1/5 (stream disconnected)"}}'
{rollout}exit 1
"#,
        preamble = stub_preamble(),
    ));
    let result = codex_stub_result(&scratch, &stub, &fast_runtime(&scratch), None, None)
        .await
        .expect("ran");
    let blocked = result.blocked.clone().expect("blocked");
    assert_eq!(blocked.kind, hrafnar::harness::BlockKind::Quota);
    assert_eq!(blocked.text, QUOTA);
    assert_eq!(blocked.reset, None);
    assert!(scratch.incident_dirs().is_empty(), "no incident");
    let run = fixture_run(result).expect("a turn ran");
    assert_eq!(run.session_id.as_deref(), Some(STUB_SESSION));
    assert!(!run.outcome.has_answer());

    // The rollout recorded spend before the refusal, while exec reported
    // neither a completed turn nor whole-invocation usage.
    let summary = summary_of(&run);
    assert_eq!(summary.turns, Some(0));
    assert!(summary.usage_unreported);
    let ledger = run
        .owner
        .served
        .ledger
        .expect("sealed rollout usage ledger");
    assert!(!ledger.complete, "the refusal leaves only a lower bound");
    let usage = &ledger.models["m"];
    assert_eq!((usage.input, usage.cache_read, usage.output), (8, 3, 4));
}

/// A codex that recorded its quota refusal and then hung until the stall
/// watchdog reaped it: the refusal stands, since the watchdog is not a stop
/// of `hrafnar`'s, so the run is blocked on quota (exit 9) with the reap
/// recorded beside it, and no incident is filed. A deadline during the
/// keeper's teardown leaves that refusal intact.
#[tokio::test]
async fn a_codex_refusal_the_watchdog_reaped_stays_blocked() {
    const QUOTA: &str = "You\u{2019}ve hit your usage limit. Try again later.";
    let scratch = Scratch::new();
    let rollout = [
        fixtures::turn_started("T1", "T1"),
        fixtures::turn_complete("T1", "T1", Some((QUOTA, "usage_limit_exceeded"))),
    ]
    .iter()
    .map(|line| format!("printf '%s\\n' '{line}' >> \"$ROLL\"\n"))
    .collect::<String>();
    let leader = scratch.root.join("leader");
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
setsid sh -c 'trap "" TERM; echo $$ > "$LINGER_PID"; while :; do sleep 1; done' &
while [ ! -s "$LINGER_PID" ]; do sleep 0.01; done
{rollout}echo $$ > '{leader}'
sleep 3600
"#,
        preamble = stub_preamble(),
        leader = leader.display(),
    ));
    let runtime = fast_runtime(&scratch);
    let stopper = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&leader)
                    && let Ok(pid) = pid.trim().parse::<i32>()
                    && !Path::new(&format!("/proc/{pid}")).exists()
                {
                    assert!(scratch.linger_pid().is_some_and(pid_alive));
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the watchdog reaped the leader before teardown finished");
        runtime
            .lifecycle
            .stop_for(hrafnar::supervisor::StopCause::Deadline { secs: 5 });
    };
    let (result, ()) = tokio::join!(
        codex_stub_result(&scratch, &stub, &runtime, None, None),
        stopper
    );
    let result = result.expect("ran");
    let blocked = result.blocked.clone().expect("blocked");
    assert_eq!(blocked.kind, hrafnar::harness::BlockKind::Quota);
    assert_eq!(blocked.text, QUOTA);
    assert!(scratch.incident_dirs().is_empty(), "no incident");
    let run = fixture_run(result).expect("a turn ran");
    assert!(!run.outcome.has_answer());
    assert!(!run.outcome.interrupted());
    assert!(
        matches!(
            run.outcome.termination(),
            Some(hrafnar::harness::Termination::Watchdog(_))
        ),
        "the watchdog must be what ended it, got {:?}",
        run.outcome.termination()
    );
}

/// An answer codex kept beside a post-turn quota error is the run's answer,
/// and the run is not blocked.
#[tokio::test]
async fn a_codex_answer_beside_a_quota_error_is_not_blocked() {
    let scratch = Scratch::new();
    let rollout = [
        fixtures::turn_started("T1", "T1"),
        fixtures::turn_complete("T1", "T1", Some(("limit", "usage_limit_exceeded"))),
    ]
    .iter()
    .map(|line| format!("printf '%s\\n' '{line}' >> \"$ROLL\"\n"))
    .collect::<String>();
    let stub = scratch.write_stub(&format!(
        "{preamble}\n{rollout}printf 'the answer' > \"$LAST_MSG\"\nexit 0\n",
        preamble = stub_preamble(),
    ));
    let result = codex_stub_result(&scratch, &stub, &fast_runtime(&scratch), None, None)
        .await
        .expect("ran");
    assert_eq!(result.blocked, None);
    let run = fixture_run(result).expect("a turn ran");
    assert_eq!(run.text, "the answer");
}

/// A resumed run's incident excerpt and metadata must use the same byte scope
/// and final-answer recognizer as recovery. Previous turns must not leak into
/// this bundle, commentary is not an answer, and a trailing aborted turn must
/// not erase a real answer from the current run.
#[tokio::test]
async fn incident_bundle_scopes_resumed_rollout_and_uses_phase_aware_answers() {
    let cases = [
        (
            "commentary-only",
            r#"rollout_message "CURRENT COMMENTARY" "commentary"
printf '%s\n' '{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"CURRENT COMMENTARY"}}' >> "$ROLL"
"#,
            false,
            "CURRENT COMMENTARY",
        ),
        (
            "answer-before-an-aborted-turn",
            r#"rollout_message "CURRENT FINAL" "final_answer"
printf '%s\n' '{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"CURRENT FINAL"}}' >> "$ROLL"
rollout_started
printf '%s\n' '{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"<turn_aborted>"}]}}' >> "$ROLL"
printf '%s\n' '{"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}' >> "$ROLL"
"#,
            true,
            "CURRENT FINAL",
        ),
    ];

    for (case, current_events, expected_answer, current_marker) in cases {
        let scratch = Scratch::new();
        scratch.seed_previous_rollout();
        let stub = scratch.write_stub(&format!(
            "{preamble}\n{current_events}\nsleep 3600\n",
            preamble = stub_preamble(),
        ));

        let run = run_resume_stub(&scratch, &stub)
            .await
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        let summary = summary_of(&run);
        assert!(run.digest.is_some(), "codex digest");
        if expected_answer {
            assert!(
                summary.recovered_from_transcript,
                "{case}: answer recovered"
            );
        } else {
            assert!(
                !summary.recovered_from_transcript,
                "{case}: no answer recovered"
            );
        }

        let dirs = scratch.incident_dirs();
        assert_eq!(dirs.len(), 1, "{case}: one incident bundle");
        let meta: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dirs[0].join("meta.json")).expect("read meta.json"),
        )
        .expect("parse meta.json");
        assert_eq!(
            meta["final_answer_present"].as_bool(),
            Some(expected_answer),
            "{case}: answer classification belongs to the resumed run"
        );
        assert!(
            meta["rate_limits"].is_null(),
            "{case}: old rate-limit data must not be copied into this run"
        );
        let tail = std::fs::read_to_string(dirs[0].join("transcript.tail.jsonl"))
            .expect("read transcript tail");
        assert!(
            tail.contains(current_marker),
            "{case}: current lines retained"
        );
        assert!(
            !tail.contains("OLD PREVIOUS ANSWER"),
            "{case}: previous turn must not appear in the excerpt"
        );
    }
}

/// With two rollouts naming the session, nothing says which codex goes on
/// in: the run keeps its captured answer, and neither file's bytes are
/// attributed to it.
#[tokio::test]
async fn a_resume_of_a_session_with_two_rollouts_attributes_neither() {
    let scratch = Scratch::new();
    scratch.seed_previous_rollout();
    let rollout = scratch.rollout_path();
    std::fs::copy(
        &rollout,
        rollout.with_file_name(format!(
            "rollout-2026-01-02T00-00-00-{STUB_SESSION}_01920000-0000-7000-8000-00000000000a.jsonl"
        )),
    )
    .expect("second rollout");
    let stub = scratch.write_stub(&format!(
        "{preamble}\nrollout_message \"ANSWER\" \"final_answer\"\nprintf 'ANSWER' > \"$LAST_MSG\"\n",
        preamble = stub_preamble(),
    ));
    let run = run_resume_stub(&scratch, &stub)
        .await
        .expect("resume completes");
    assert_eq!(run.text, "ANSWER");
    assert!(summary_of(&run).captured);
    assert!(run.owner.transcript_span.is_none());
}

#[tokio::test]
async fn incident_bundle_excludes_previous_turn_when_resume_adds_no_rollout_bytes() {
    let scratch = Scratch::new();
    scratch.seed_previous_rollout();
    let stub = scratch.write_stub(&format!(
        r#"
cat > /dev/null
printf '%s\n' '{{"type":"thread.started","thread_id":"{STUB_SESSION}"}}'
sleep 3600
"#
    ));

    let run = run_resume_stub(&scratch, &stub)
        .await
        .expect("resume completes after watchdog kill");
    let summary = summary_of(&run);
    assert!(run.digest.is_some(), "codex digest");
    assert!(!summary.recovered_from_transcript);

    let dirs = scratch.incident_dirs();
    assert_eq!(dirs.len(), 1, "one incident bundle");
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dirs[0].join("meta.json")).expect("read meta.json"))
            .expect("parse meta.json");
    assert_eq!(meta["final_answer_present"].as_bool(), Some(false));
    assert!(meta["rate_limits"].is_null());
    assert_eq!(
        std::fs::read_to_string(dirs[0].join("transcript.tail.jsonl"))
            .expect("read transcript tail"),
        ""
    );
}

/// The stall timeout is disableable, because it rests on an empirical codex
/// property rather than a documented contract. With it off, the same wedge must
/// hang rather than be killed, proving the switch actually reaches the poller.
#[tokio::test]
async fn a_disabled_stall_timeout_never_fires() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
rollout_message "working" "commentary"
sleep 3600
"#,
        preamble = stub_preamble()
    ));

    let mut runtime = fast_runtime(&scratch);
    runtime.timings.stall_grace = None;

    // Give the poller many times the stall grace it *would* have used. The run
    // must still be going: with the branch disabled, nothing can end it.
    let outcome = tokio::time::timeout(
        std::time::Duration::from_millis(2_000),
        run_stub_with(&scratch, &stub, &runtime),
    )
    .await;
    assert!(
        outcome.is_err(),
        "with the stall timeout disabled, a wedged run must not be killed"
    );

    // Nothing reaped the stub, so clean it up via its own process group. The
    // pid is the group leader (`process_group(0)` at spawn).
    let stub_pid = std::fs::read_to_string(scratch.codex_home().join("pid"))
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok());
    if let Some(pid) = stub_pid {
        // SAFETY: negative pid addresses the group this test's stub leads.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
}

/// 3. A run that keeps writing to its rollout must never be touched, however
///    long it goes on.
///
///    The stub writes its final answer *early* and then keeps working for well
///    past the quiet grace. That is the important shape: the answer gate alone
///    would happily kill this run, so the only thing protecting it is the
///    advancement check. It also mirrors real codex, which appends trailing
///    micro-turns after the substantive answer.
#[tokio::test]
async fn an_advancing_rollout_is_never_killed() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
# The answer exists from here on, so the answer gate is satisfied for the whole
# remainder of the run.
rollout_message "REAL ANSWER" "final_answer"
# Now keep working, well past quiet_grace, exactly as a live codex does (it
# cannot stay silent for long). Killing here would be a false positive.
i=0
while [ $i -lt 12 ]; do
  printf '%s\n' '{{"type":"event_msg","payload":{{"type":"token_count","info":{{}}}}}}' >> "$ROLL"
  sleep 0.1
  i=$((i+1))
done
printf '%s\n' '{{"type":"event_msg","payload":{{"type":"task_complete"}}}}' >> "$ROLL"
printf 'REAL ANSWER' > "$LAST_MSG"
exit 0
"#,
        preamble = stub_preamble()
    ));

    let run = run_stub(&scratch, stub).await.expect("run completes");

    let summary = summary_of(&run);

    let digest = run.digest.expect("digest");
    assert!(
        summary.terminated_by_hrafnar.is_none(),
        "an active run must never be killed even once its answer exists, got {:?}",
        summary.terminated_by_hrafnar
    );
    assert_eq!(
        digest.exit.code(),
        Some(0),
        "stub must have exited on its own, not been killed"
    );
    assert!(
        digest.exit.signal_name().is_none(),
        "no signal: nothing killed this run, got {:?}",
        digest.exit
    );
    assert!(
        summary.captured,
        "the stub wrote the -o backstop, so this is a clean capture"
    );
    assert_eq!(run.text, "REAL ANSWER");
}

/// 4a. Pipe retention *only*: a descendant outlives its parent and holds the
///     stdout pipe open, so EOF never arrives. The parent exits normally, so
///     nothing is killed. This isolates "reaping is authoritative, and output
///     captured before the drain grace expired is preserved" from any question
///     of signal handling.
///
///     The descendant is killed explicitly at the end rather than left to time
///     out, so the test does not leak a process into the rest of the suite.
#[tokio::test]
async fn a_pipe_retaining_child_does_not_block_reaping_or_lose_output() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
rollout_message "PARTIAL" "final_answer"
# A non-JSON stdout line, which the digest surfaces as a log line. It is written
# *before* the pipe is stranded, so it is the evidence that output captured
# ahead of the drain-grace expiry is preserved rather than discarded.
printf '%s\n' 'ERROR: codex log line before the hang'
# A grandchild that keeps stdout open well past the drain grace. It inherits
# stdout, so EOF cannot arrive while it lives. Its pid is recorded so the test
# can clean it up instead of leaking it into the rest of the suite.
sleep 30 &
echo $! > "$LINGER_PID"
# Parent exits at once: hrafnar reaps it while the pipe is still held open.
exit 0
"#,
        preamble = stub_preamble()
    ));

    let started = std::time::Instant::now();
    let run = run_stub(&scratch, stub).await.expect("run completes");
    let elapsed = started.elapsed();

    // The run must not block on the grandchild's 30s sleep.
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "reaping must not wait for pipe EOF; took {elapsed:?}"
    );
    let digest = run.digest.expect("digest");
    assert_eq!(
        digest.exit.code(),
        Some(0),
        "the stub itself exited cleanly"
    );
    // The heart of this test: stdout never reached EOF, so the reader was
    // aborted on the grace expiry. What it had already buffered must survive.
    // An earlier version returned an empty buffer here, silently discarding the
    // NDJSON stream, the log lines and the forensic `stdout.jsonl`, in exactly
    // the scenario the code exists to diagnose.
    assert!(
        digest
            .codex()
            .expect("codex")
            .log_lines
            .iter()
            .any(|l| l.contains("codex log line before the hang")),
        "output captured before the drain grace expired must be preserved, got {:?}",
        digest.codex().expect("codex").log_lines
    );
    // The answer was written to the rollout before the hang, so recovery still
    // works even though the stream was cut short.
    assert_eq!(run.text, "PARTIAL");
    assert!(
        scratch.rollout_path().exists(),
        "sanity: the stub wrote its rollout"
    );

    // The pipe-holder is a leftover: the keeper ended it before the run
    // returned, and it is recorded, not reported.
    let lingering = scratch
        .linger_pid()
        .expect("stub recorded its background pid");
    let gone = !pid_alive(lingering);
    if gone {
        scratch.disarm_linger();
    }
    assert!(
        gone,
        "the keeper must end the pipe-holder before the run returns"
    );
    assert!(run.leftovers.is_clean(), "{:?}", run.leftovers);
    assert!(
        run.leftovers
            .killed
            .iter()
            // By pid: its recorded command line is whatever it was when last
            // seen alive, and a keeper that catches it between fork and exec
            // ends it there, still a copy of the stub shell (or `[sleep]`
            // mid-exec).
            .any(|p| u32::try_from(lingering).is_ok_and(|l| l == p.pid)),
        "the killed leftover is named in the record: {:?}",
        run.leftovers
    );
}

/// 4b. Escalation: a descendant that ignores `SIGTERM` while its parent hangs
///     after producing an answer. The watchdog fires, the keeper SIGTERMs the
///     run (which the descendant ignores) and escalates to `SIGKILL`. Asserts
///     the descendant is actually gone when the run returns, rather than
///     assuming the signal landed.
///
///     Split from 4a deliberately: that test exercises a leftover that dies on
///     its first SIGTERM after the harness exited on its own, this one a
///     terminate that has to escalate.
#[tokio::test]
async fn group_escalation_kills_a_sigterm_ignoring_descendant() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
rollout_message "ANSWER" "final_answer"
# A descendant that refuses SIGTERM outright. Only the keeper's SIGKILL
# escalation can reap it.
sh -c 'trap "" TERM; echo $$ > "$LINGER_PID"; sleep 300' &
# Parent hangs too, so the watchdog is what ends this run.
sleep 300
"#,
        preamble = stub_preamble()
    ));

    let run = run_stub(&scratch, stub).await.expect("run completes");

    let summary = summary_of(&run);

    assert!(run.digest.is_some(), "digest");
    assert!(
        summary
            .terminated_by_hrafnar
            .as_deref()
            .is_some_and(|why| why.contains("watchdog")),
        "the watchdog must be what ended this run, got {:?}",
        summary.terminated_by_hrafnar
    );

    // The keeper is reaped only after its teardown, so the descendant is gone
    // by the time the run returns.
    let stubborn = scratch
        .linger_pid()
        .expect("stub recorded its background pid");
    let reaped = !pid_alive(stubborn);
    // Disarm before asserting: if the escalation did *not* work, this process is
    // still alive with a 300-second sleep ahead of it, and the assertion below
    // would unwind past any cleanup written after it. `Scratch::drop` kills it
    // on the way out, which is exactly the case the drop guard exists for, so
    // the guard must stay armed here.
    if reaped {
        scratch.disarm_linger();
    }
    assert!(
        reaped,
        "a SIGTERM-ignoring descendant must be reaped by the SIGKILL escalation"
    );
    assert!(run.leftovers.is_clean(), "{:?}", run.leftovers);

    // A killed run is suspicious, so it must leave a forensic bundle in the
    // scratch data root, never the operator's real one.
    assert_eq!(
        scratch.incident_dirs().len(),
        1,
        "a watchdog kill must write exactly one incident bundle"
    );
}

/// 5. A refused turn: codex states why it stopped and exits non-zero, having
///    produced only interim commentary. The real shape, from a run whose
///    recursion-depth hardening tripped the upstream cybersecurity classifier:
///    two `agent_message`s of working commentary, then `error` + `turn.failed`
///    carrying the same message, then exit 1 with no `final_answer` on disk.
///
///    Before `turn_error`, both events were dropped on the floor: the run was
///    reported as "died without a final answer", filed as a mystery death, and
///    auto-resumed straight into the identical refusal, which is why every
///    occurrence in the field left *two* incident bundles seconds apart.
#[tokio::test]
async fn a_stated_turn_failure_is_surfaced_not_reported_as_a_mystery_death() {
    let scratch = Scratch::new();
    const REFUSAL: &str = "This content was flagged for possible cybersecurity risk. \
If this seems wrong, try rephrasing your request.";
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
# Interim commentary only; no final_answer is ever written to the rollout,
# which is what makes this indistinguishable from a mid-turn death without the
# error events.
printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"I am now mapping the parser tests."}}}}'
rollout_message "I am now mapping the parser tests." "commentary"
# Codex says why it is stopping, as a pair of events carrying the same message.
printf '%s\n' '{{"type":"error","message":"{refusal}"}}'
printf '%s\n' '{{"type":"turn.failed","error":{{"message":"{refusal}"}}}}'
exit 1
"#,
        preamble = stub_preamble(),
        refusal = REFUSAL
    ));

    let run = run_stub(&scratch, stub).await.expect("run completes");
    let summary = summary_of(&run);
    let digest = run.digest.expect("digest");

    // The point of the fix: codex's stated reason is carried, not discarded.
    assert_eq!(
        summary.turn_error.as_deref(),
        Some(REFUSAL),
        "the turn.failed / error message must be captured"
    );
    // The surrounding failure signature is unchanged: this still *is* a run
    // that produced no answer, and must keep reporting as one.
    assert_eq!(digest.exit.code(), Some(1));
    assert!(!summary.captured, "no -o file was written");
    assert!(
        !summary.recovered_from_transcript,
        "there is no final_answer to recover: a refusal is not a truncation"
    );
    // It is persisted, so refusals stay greppable in the sidecar and audit logs.
    assert_eq!(summary.turn_error.as_deref(), Some(REFUSAL));

    // The interim note is still returned (it is all there is), but the reported
    // text must not be the bare "died without a final answer" fabrication.
    assert!(
        run.text.contains("mapping the parser tests"),
        "the interim commentary is still surfaced, got {:?}",
        run.text
    );

    // A refusal is still suspicious enough to bundle (the evidence is worth
    // keeping), but the bundle now carries the reason on its face, so
    // `hrafnar incidents` can say what happened instead of guessing "died".
    let dirs = scratch.incident_dirs();
    assert_eq!(dirs.len(), 1, "a refused run still writes one bundle");
    let meta = std::fs::read_to_string(dirs[0].join("meta.json")).expect("meta.json");
    assert!(
        meta.contains("This content was flagged"),
        "meta.json must record the stated reason, got {meta}"
    );
}

/// A stub that answers `SIGINT` the way `codex exec` does: it aborts the turn
/// and exits 1. `before` runs first, e.g. writing a final answer.
fn interruptible_stub(scratch: &Scratch, before: &str) -> String {
    scratch.write_stub(&format!(
        r#"{preamble}
rollout_message "I am now working." "commentary"
{before}
trap 'printf "%s\n" "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"turn_aborted\",\"reason\":\"interrupted\"}}}}" >> "$ROLL"; exit 1' INT
# Short sleeps, so the trap runs promptly: sh defers it until the foreground
# command returns.
while :; do sleep 0.05; done
"#,
        preamble = stub_preamble()
    ))
}

/// Run `stub` as the owner and `interrupt_cmd::interrupt` against it, the way
/// `hrafnar interrupt` would from another process. The owner's sidecar row
/// (which `invoke` does not write itself) is appended when its run
/// returns, as the fan-out task does.
fn publish_stub_handoff(runtime: &Rig, run: &FixtureRun) {
    // These tests drive invoke without the app recording layer. Model the app's durable append
    // before publishing the exact invocation handoff, rather than fake a log
    // polling closure; app recording itself has an injected-domain test.
    let path = runtime
        .data
        .sessions(hrafnar::data::LogFamily::Public)
        .expect("sessions path");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let row = serde_json::json!({
        "timestamp": "t", "epoch_secs": 1, "project": "/p", "hostname": "h",
        "audit_id": "a", "provider": run.owner.harness.as_str(), "archetype": "bare",
        "session_id": run.session_id, "operator_prompt": "", "assembled_prompt": "", "hrafnar_version": "0",
    });
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("log")
        .write_all(format!("{row}\n").as_bytes())
        .expect("append");
    hrafnar::sessions::handoff::publish(
        &runtime.data,
        &hrafnar::sessions::handoff::Handoff {
            schema: hrafnar::sessions::handoff::PROTOCOL,
            requested: run.owner.run_id.clone().expect("invoke run id"),
            interrupted: run.outcome.interrupted(),
            answered: run.outcome.interrupted() && run.outcome.has_answer(),
            final_run: run.owner.run_id.clone(),
            final_session: run.session_id.clone(),
            sidecar_written: true,
            audit_only: false,
            delivery: None,
        },
    )
    .expect("publish handoff");
}

async fn interrupt_stub(
    scratch: &Scratch,
    stub: &str,
) -> (FixtureRun, Result<hrafnar::interrupt_cmd::Outcome>) {
    let mut runtime = fast_runtime(scratch);
    // The stub is silent while it waits to be interrupted; the stall timeout
    // must not be what ends it.
    runtime.timings.stall_grace = None;
    let data_root = scratch.data_root();

    let owner = async {
        let run = run_stub_with(scratch, stub, &runtime)
            .await
            .expect("run completes");
        publish_stub_handoff(&runtime, &run);
        run
    };
    let interrupter = async {
        // `hrafnar interrupt` refuses a run whose pid is not offered yet, so
        // wait for it the way an operator would retry.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while hrafnar::inflight::live_marker(STUB_SESSION, Some(&data_root))
            .filter(|m| m.signal_ready)
            .and_then(|m| m.keeper.map(hrafnar::process::ProcessIdentity::pid))
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "codex's pid never offered"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        hrafnar::interrupt_cmd::interrupt(STUB_SESSION, Some(&data_root)).await
    };
    tokio::join!(owner, interrupter)
}

/// `hrafnar interrupt` end to end, against a run that has no answer yet. From
/// the exit status alone this is a mid-turn death; the request is what must
/// turn it into an interrupt: flagged on the digest (so the fan-out does not
/// auto-resume past it), no incident bundle, the request consumed, and the verb
/// reporting an interrupted session.
#[tokio::test]
async fn an_operator_interrupt_is_not_reported_as_a_death() {
    let scratch = Scratch::new();
    let stub = interruptible_stub(&scratch, "");
    let (run, outcome) = interrupt_stub(&scratch, &stub).await;
    let outcome = outcome.expect("the verb succeeds");
    assert!(outcome.interrupted, "the verb reports the interrupt");
    let summary = summary_of(&run);
    let digest = run.digest.expect("digest");

    assert!(summary.interrupted, "the digest must record the interrupt");
    assert!(summary.interrupted, "and persist it");
    assert!(
        summary
            .terminated_by_hrafnar
            .as_deref()
            .is_some_and(|why| why.contains("operator interrupt")),
        "got {:?}",
        summary.terminated_by_hrafnar
    );
    assert_eq!(digest.exit.code(), Some(1));
    assert_eq!(run.session_id.as_deref(), Some(STUB_SESSION));
    assert!(
        scratch.incident_dirs().is_empty(),
        "an interrupt is explained, so it is not an incident"
    );
    assert!(
        !hrafnar::inflight::take_interrupt_request(STUB_SESSION, Some(&scratch.data_root())),
        "the run consumed the request"
    );
}

/// A signalled `hrafnar` (an orchestrator stopping its background task) ends the
/// turn the way `hrafnar interrupt` does instead of killing codex: the run comes
/// back interrupted, with its session id, so it can be recorded and continued.
#[tokio::test]
async fn a_stop_signal_ends_the_turn_as_an_interrupt() {
    let scratch = Scratch::new();
    let stub = interruptible_stub(&scratch, "");
    let mut runtime = fast_runtime(&scratch);
    runtime.timings.stall_grace = None;
    let data_root = scratch.data_root();

    let stopper = async {
        // As in production, the SIGINT path is only taken once codex has
        // spoken; before that the group is killed instead.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while hrafnar::inflight::live_marker(STUB_SESSION, Some(&data_root))
            .filter(|m| m.signal_ready)
            .and_then(|m| m.keeper.map(hrafnar::process::ProcessIdentity::pid))
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "codex's pid never offered"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        runtime.lifecycle.request_stop();
    };
    let (run, ()) = tokio::join!(run_stub_with(&scratch, &stub, &runtime), stopper);
    let run = run.expect("run completes");
    let summary = summary_of(&run);
    let digest = run.digest.expect("digest");

    assert!(summary.interrupted, "the digest must record the interrupt");
    assert_eq!(
        digest.exit.code(),
        Some(1),
        "codex answered SIGINT, not a kill"
    );
    assert!(
        summary
            .terminated_by_hrafnar
            .as_deref()
            .is_some_and(|why| why.contains("signalled")),
        "got {:?}",
        summary.terminated_by_hrafnar
    );
    assert_eq!(run.session_id.as_deref(), Some(STUB_SESSION));
    assert!(scratch.incident_dirs().is_empty());

    // Once stopped, nothing new launches.
    let refused = run_stub_with(&scratch, &stub, &runtime).await;
    assert!(
        refused.is_err_and(|e| e.to_string().contains("signalled to stop")),
        "a launch after the stop must be refused"
    );
}

/// A request is not an interrupt when the run already has its answer: codex
/// finished before the signal landed, or answered and then took the signal.
/// Calling that interrupted would report a completed run as cut short.
#[tokio::test]
async fn a_run_that_already_answered_is_not_marked_interrupted() {
    let scratch = Scratch::new();
    let stub = interruptible_stub(&scratch, r#"printf '%s' 'THE ANSWER' > "$LAST_MSG""#);
    let (run, outcome) = interrupt_stub(&scratch, &stub).await;

    let summary = summary_of(&run);

    assert!(run.digest.is_some(), "digest");
    assert!(summary.captured, "the answer was written before the signal");
    assert!(!summary.interrupted, "so the run is not an interrupt");
    assert!(summary.terminated_by_hrafnar.is_none());
    assert_eq!(run.text, "THE ANSWER");
    assert!(
        !outcome.expect("the verb succeeds").interrupted,
        "and the verb says the run ended first"
    );
}

// ---------------------------------------------------------------------------
// claude runner, against a stub `claude`
//
// The same process behaviours as codex (signals, process groups, the in-flight
// marker, interrupt requests), driven through `invoke`. The stub
// speaks claude's `stream-json`: an `init` event, then a `result`.
// ---------------------------------------------------------------------------

/// Shell fragment every claude stub starts with. Records its pid, environment
/// and arguments under `$STUB_DIR`, learns the session id from its argv as
/// claude does (`--session-id` fresh, `--resume` otherwise), and drains the
/// prompt. Prints nothing: each stub decides when claude "starts".
const CLAUDE_STUB_PREAMBLE: &str = r#"
printf '%s\n' "$$" > "$STUB_DIR/pid"
env > "$STUB_DIR/env"
printf '%s\n' "$*" > "$STUB_DIR/args"
SID=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then SID="$a"; fi
  prev="$a"
done
cat > /dev/null
"#;

/// Shell line printing claude's first event, which carries the session id.
/// maki's `init` has the same shape.
const CLAUDE_STUB_INIT: &str =
    r#"printf '%s\n' "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$SID\"}""#;

/// Shell line printing a result event for this session.
fn claude_stub_result(is_error: bool, extra: &str) -> String {
    format!(
        r#"printf '%s\n' "{{\"type\":\"result\",\"is_error\":{is_error},\"session_id\":\"$SID\",\"num_turns\":1{extra}}}""#
    )
}

/// The Claude-compatible harnesses, which share one runner and therefore
/// every lifecycle scenario below; only their wire fixtures differ.
const CLAUDE_COMPAT: [Harness; 2] = [Harness::Claude, Harness::Maki];

/// Shell line printing `harness`'s answer `text`. maki answers only with
/// `stop_reason: "end_turn"`.
fn stub_answer(harness: Harness, text: &str) -> String {
    match harness {
        Harness::Maki => claude_stub_result(
            false,
            &format!(r#",\"result\":\"{text}\",\"stop_reason\":\"end_turn\""#),
        ),
        _ => claude_stub_result(false, &format!(r#",\"result\":\"{text}\""#)),
    }
}

/// Shell line printing `harness`'s stated failure `text`. maki's harness
/// failures carry `stop_reason: null` (probed: an API 402).
fn stub_failure(harness: Harness, text: &str) -> String {
    match harness {
        Harness::Maki => claude_stub_result(
            true,
            &format!(r#",\"subtype\":\"error\",\"result\":\"{text}\",\"stop_reason\":null"#),
        ),
        _ => claude_stub_result(true, &format!(r#",\"result\":\"{text}\""#)),
    }
}

/// The exit status `harness` ends with after answering SIGINT itself:
/// claude exits 0, maki 128+SIGINT.
fn sigint_exit(harness: Harness) -> i32 {
    match harness {
        Harness::Maki => 130,
        _ => 0,
    }
}

/// Shell fragment: on SIGINT, end the turn as `harness` does (print its
/// aborted result and exit), then wait for it.
fn stub_await_sigint(harness: Harness) -> String {
    let result = match harness {
        Harness::Maki => claude_stub_result(
            true,
            r#",\"subtype\":\"error\",\"stop_reason\":\"cancelled\""#,
        ),
        _ => claude_stub_result(
            true,
            r#",\"subtype\":\"error_during_execution\",\"terminal_reason\":\"aborted_tools\""#,
        ),
    };
    // A function, since the line has quotes of its own that a trap's would end.
    format!(
        "aborted() {{ {result}; exit {code}; }}\ntrap aborted INT\nwhile :; do sleep 0.05; done",
        code = sigint_exit(harness)
    )
}

/// Run `body` as claude through `invoke`: a fresh run, or a resume
/// of `resume`.
async fn run_claude_stub(
    scratch: &Scratch,
    body: &str,
    runtime: &Rig,
    resume: Option<&str>,
) -> Result<FixtureRun> {
    run_compat_stub(Harness::Claude, scratch, body, runtime, resume).await
}

/// Run `body` as `harness` (claude or maki) through `invoke`.
async fn run_compat_stub(
    harness: Harness,
    scratch: &Scratch,
    body: &str,
    runtime: &Rig,
    resume: Option<&str>,
) -> Result<FixtureRun> {
    run_compat_stub_as(harness, scratch, body, runtime, resume, false).await
}

/// `run_compat_stub`, in a token-command session when `token_command`.
async fn run_compat_stub_as(
    harness: Harness,
    scratch: &Scratch,
    body: &str,
    runtime: &Rig,
    resume: Option<&str>,
    token_command: bool,
) -> Result<FixtureRun> {
    fixture_run(invoke_compat_stub(harness, scratch, body, runtime, resume, token_command).await?)
}

/// `run_compat_stub_as`, keeping the whole result, a failed one included.
async fn invoke_compat_stub(
    harness: Harness,
    scratch: &Scratch,
    body: &str,
    runtime: &Rig,
    resume: Option<&str>,
    token_command: bool,
) -> Result<HarnessResult> {
    let settings = fixture_settings(
        harness,
        hrafnar::config::Profile {
            env: Some(BTreeMap::from([(
                "STUB_DIR".to_string(),
                scratch.root.to_string_lossy().into_owned(),
            )])),
            ..Default::default()
        },
    );
    let settings = if token_command {
        settings.in_token_command_session()
    } else {
        settings
    };
    let answer = version::answer(harness);
    let script = scratch.write_stub(&format!("{answer}{CLAUDE_STUB_PREAMBLE}\n{body}"));
    let mut runtime = runtime.clone();
    runtime.commands.set(
        harness,
        HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: vec![script],
        },
    );
    Ok(invoke(
        hrafnar::harness::LaunchSpec {
            harness,
            start: {
                match resume {
                    Some(id) => hrafnar::harness::SessionStart::Resume(
                        hrafnar::harness::SessionId::parse(id)?,
                    ),
                    None => hrafnar::harness::SessionStart::Fresh { id: None },
                }
            },
            settings,
            prompt: "review this".into(),
            root: scratch.project(),
        },
        None,
        &runtime,
        None,
    )
    .await)
}

#[tokio::test]
async fn a_claude_resume_reports_the_session_id_it_was_given() {
    let scratch = Scratch::new();
    let sid = "01920000-0000-7000-8000-000000000002";
    let body = format!(
        "{CLAUDE_STUB_INIT}\nprintf '%s\\n' '{{\"type\":\"result\",\"is_error\":false,\"result\":\"continued\"}}'"
    );
    let run = run_claude_stub(&scratch, &body, &fast_runtime(&scratch), Some(sid))
        .await
        .expect("resume completes");
    assert_eq!(run.session_id.as_deref(), Some(sid));
}

/// The session id of the one `harness` run in flight under `scratch`, once
/// its pid is offered for signalling, which is what `hrafnar interrupt` waits
/// for.
async fn compat_signalable(harness: Harness, scratch: &Scratch) -> String {
    let data_root = scratch.data_root();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(m) = hrafnar::inflight::read_live(Some(&data_root))
            .into_iter()
            .find(|m| m.harness == harness.as_str() && m.signal_ready)
        {
            return m.session_id.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{harness}'s pid never offered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Run `body` as the owner and `hrafnar interrupt` against it from "another
/// process", appending the owner's sidecar row when its run returns, as the
/// fan-out task does. The interrupt is sent once the harness's pid is offered.
async fn compat_interrupt_stub(
    harness: Harness,
    scratch: &Scratch,
    body: &str,
) -> (FixtureRun, Result<hrafnar::interrupt_cmd::Outcome>) {
    compat_interrupt_stub_at(harness, scratch, body, true).await
}

/// As `compat_interrupt_stub`, but `after_pid: false` sends the interrupt as
/// soon as the run is marked in flight, before the first event, as a second
/// `hrafnar message` does when its launch lock hands over.
async fn compat_interrupt_stub_at(
    harness: Harness,
    scratch: &Scratch,
    body: &str,
    after_pid: bool,
) -> (FixtureRun, Result<hrafnar::interrupt_cmd::Outcome>) {
    let runtime = fast_runtime(scratch);
    let data_root = scratch.data_root();
    let owner = async {
        let run = run_compat_stub(harness, scratch, body, &runtime, None)
            .await
            .expect("run completes");
        publish_stub_handoff(&runtime, &run);
        run
    };
    let interrupter = async {
        let sid = if after_pid {
            compat_signalable(harness, scratch).await
        } else {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if let Some(m) = hrafnar::inflight::read_live(Some(&data_root)).pop() {
                    assert!(!m.signal_ready, "the stub has not spoken yet");
                    break m.session_id.clone();
                }
                assert!(std::time::Instant::now() < deadline, "no marker");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        hrafnar::interrupt_cmd::interrupt(&sid, Some(&data_root)).await
    };
    tokio::join!(owner, interrupter)
}

#[tokio::test]
async fn a_claude_run_launches_with_background_off_and_reports_its_answer() {
    let scratch = Scratch::new();
    let body = format!(
        "{CLAUDE_STUB_INIT}\n{}",
        claude_stub_result(false, r#",\"result\":\"THE ANSWER\""#)
    );
    let run = run_claude_stub(&scratch, &body, &fast_runtime(&scratch), None)
        .await
        .expect("run completes");
    assert_eq!(run.text, "THE ANSWER");
    let digest = run
        .digest
        .as_ref()
        .expect("a clean answer still records its digest");
    assert!(digest.exit.success());
    assert!(
        digest.usage.is_none(),
        "a result without usage leaves the totals unknown, not zero"
    );
    let args = std::fs::read_to_string(scratch.root.join("args")).expect("args");
    let sid = run.session_id.expect("a fresh run reports its session");
    assert!(
        args.contains(&format!("--session-id {sid}")),
        "the id recorded is the one claude was given: {args}"
    );
    assert!(
        args.contains("--output-format stream-json --verbose"),
        "{args}"
    );
    let env = std::fs::read_to_string(scratch.root.join("env")).expect("env");
    for var in [
        "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1",
        "BASH_DEFAULT_TIMEOUT_MS=1200000",
        "BASH_MAX_TIMEOUT_MS=1200000",
    ] {
        assert!(env.lines().any(|l| l == var), "{var} must reach claude");
    }
    assert!(
        hrafnar::inflight::read_live(Some(&scratch.data_root()))
            .iter()
            .all(|m| m.phase == hrafnar::inflight::Phase::HandoffPending),
        "invoke retains pending evidence until recording or result drop"
    );
}

#[tokio::test]
async fn review_interrupt_ends_a_claude_compatible_turn_and_keeps_its_session() {
    for harness in CLAUDE_COMPAT {
        let scratch = Scratch::new();
        let body = format!("{CLAUDE_STUB_INIT}\n{}", stub_await_sigint(harness));
        let (run, outcome) = compat_interrupt_stub(harness, &scratch, &body).await;
        let outcome = outcome.expect("the verb succeeds");
        assert!(
            outcome.interrupted,
            "{harness}: the verb reports the interrupt"
        );
        assert_eq!(outcome.harness, harness);
        let summary = summary_of(&run);
        let digest = run.digest.expect("digest");
        assert!(summary.interrupted, "{harness}");
        assert!(
            summary.turn_error.is_none(),
            "{harness}'s complaint about the abort is not a stated failure"
        );
        assert_eq!(
            digest.exit.code(),
            Some(sigint_exit(harness)),
            "{harness} answered SIGINT itself"
        );
        assert!(
            summary
                .terminated_by_hrafnar
                .as_deref()
                .is_some_and(|why| why.contains("operator interrupt")),
            "{harness}: got {:?}",
            summary.terminated_by_hrafnar
        );
        assert!(
            run.text.contains("interrupted"),
            "{harness}: got {:?}",
            run.text
        );
        let sid = run.session_id.expect("the session survives the interrupt");
        assert!(
            !hrafnar::inflight::take_interrupt_request(&sid, Some(&scratch.data_root())),
            "{harness}: the run consumed the request"
        );
    }
}

#[tokio::test]
async fn an_interrupted_token_command_turn_declares_and_keeps_its_credential_source() {
    // `hrafnar message` must know a first turn in flight is a token-command
    // session before it interrupts it (its marker says so), and the turn's
    // record must still say so after the interrupt left it without an answer.
    let scratch = Scratch::new();
    let runtime = fast_runtime(&scratch);
    let data_root = scratch.data_root();
    let body = format!("{CLAUDE_STUB_INIT}\n{}", stub_await_sigint(Harness::Claude));
    let owner = async {
        let run = run_compat_stub_as(Harness::Claude, &scratch, &body, &runtime, None, true)
            .await
            .expect("run completes");
        publish_stub_handoff(&runtime, &run);
        run
    };
    let interrupter = async {
        let sid = compat_signalable(Harness::Claude, &scratch).await;
        let marker = hrafnar::inflight::read_live(Some(&data_root))
            .into_iter()
            .find(|m| m.session_id == sid)
            .expect("marker");
        assert_eq!(
            marker.credential.as_deref(),
            Some(hrafnar::harness::claude_token::CREDENTIAL_TOKEN_COMMAND),
            "the marker declares the source before any row exists"
        );
        hrafnar::interrupt_cmd::interrupt(&sid, Some(&data_root)).await
    };
    let (run, outcome) = tokio::join!(owner, interrupter);
    assert!(outcome.expect("interrupt").interrupted);
    assert!(run.outcome.interrupted());
    assert_eq!(
        run.owner.credential,
        Some(hrafnar::harness::claude_token::CREDENTIAL_TOKEN_COMMAND),
        "an interrupted turn with no answer keeps the session's source"
    );
}

#[tokio::test]
async fn review_interrupt_waits_for_a_claude_compatible_run_that_has_not_spoken_yet() {
    // A second `hrafnar message` meets a run in the second after it launched,
    // before the first event offers its pid. Refusing then lost the message;
    // the verb waits for the pid instead.
    for harness in CLAUDE_COMPAT {
        let scratch = Scratch::new();
        let body = format!(
            "sleep 1\n{CLAUDE_STUB_INIT}\n{}",
            stub_await_sigint(harness)
        );
        let (run, outcome) = compat_interrupt_stub_at(harness, &scratch, &body, false).await;
        assert!(
            outcome
                .expect("the verb waits rather than refusing")
                .interrupted,
            "{harness}: and then interrupts"
        );
        assert!(run.outcome.interrupted(), "{harness}");
    }
}

#[tokio::test]
async fn a_claude_compatible_answer_that_beats_the_interrupt_stands() {
    for harness in CLAUDE_COMPAT {
        let scratch = Scratch::new();
        let body = format!(
            "{CLAUDE_STUB_INIT}\n{}\ntrap 'exit 0' INT\nwhile :; do sleep 0.05; done",
            stub_answer(harness, "THE ANSWER")
        );
        let (run, outcome) = compat_interrupt_stub(harness, &scratch, &body).await;
        assert_eq!(run.text, "THE ANSWER", "{harness}");
        assert!(!run.outcome.interrupted(), "{harness}");
        assert!(
            !outcome.expect("the verb succeeds").interrupted,
            "{harness}: the verb says the run ended first"
        );
    }
}

/// A claude that finished its reply and sits in a Stop hook: a SIGINT ends
/// the hook and prints a result with no text (claude 2.1.358).
fn stub_in_stop_hook() -> String {
    let result = claude_stub_result(
        false,
        r#",\"subtype\":\"success\",\"result\":\"\",\"stop_reason\":\"end_turn\",\"terminal_reason\":\"stop_hook_prevented\""#,
    );
    format!(
        "cut_short() {{ {result}; exit 0; }}\ntrap cut_short INT\n{}\n{CLAUDE_STUB_INIT}\n",
        r#"printf '%s\n' "{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",\"model\":\"m\",\"content\":[{\"type\":\"text\",\"text\":\"THE ANSWER\"}]},\"parent_tool_use_id\":null}""#
    )
}

#[tokio::test]
async fn an_answer_whose_stop_hook_the_interrupt_cut_short_is_kept() {
    let scratch = Scratch::new();
    let body = format!("{}while :; do sleep 0.05; done", stub_in_stop_hook());
    let (run, outcome) = compat_interrupt_stub(Harness::Claude, &scratch, &body).await;
    assert_eq!(run.text, "THE ANSWER");
    assert!(run.outcome.has_answer() && !run.outcome.failed());
    let summary = summary_of(&run);
    assert!(summary.captured && summary.interrupted, "both are true");
    let outcome = outcome.expect("the verb succeeds");
    assert!(outcome.interrupted, "the interrupt did end the hook");
    assert!(
        outcome.kept_answer().is_some(),
        "and says the answer stands"
    );
}

#[tokio::test]
async fn a_stop_hook_cut_short_by_someone_else_fails_the_run_and_keeps_the_text() {
    let scratch = Scratch::new();
    let body = format!("{}kill -INT $$\nsleep 5", stub_in_stop_hook());
    let run = run_claude_stub(&scratch, &body, &fast_runtime(&scratch), None)
        .await
        .expect("run completes");
    assert_eq!(run.text, "THE ANSWER");
    assert!(run.outcome.failed() && !run.outcome.interrupted());
    assert!(
        run.outcome
            .unverified
            .as_deref()
            .is_some_and(|why| why.contains("not by hrafnar")),
        "{:?}",
        run.outcome
    );
}

/// claude ended its turn with a successful result and waits for background
/// work. A SIGINT there ends it with exit 0 and no further result (claude
/// 2.1.353), so only its task list says the reply was not the answer.
#[tokio::test]
async fn a_claude_interrupted_while_it_waits_for_background_work_has_no_answer() {
    let scratch = Scratch::new();
    let tasks = |list: &str| {
        format!(
            r#"printf "%s\n" "{{\"type\":\"system\",\"subtype\":\"background_tasks_changed\",\"tasks\":[{list}]}}""#
        )
    };
    // The stub acts on the signal only once its result is out, however early
    // it comes.
    let body = format!(
        "STOP=''\ntrap 'STOP=1' INT\n{CLAUDE_STUB_INIT}\n{}\n{}\n\
         while [ -z \"$STOP\" ]; do sleep 0.05; done\n{}\nexit 0",
        tasks(r#"{\"task_id\":\"b1\"}"#),
        stub_answer(Harness::Claude, "I WILL REPORT BACK"),
        tasks("")
    );
    let (run, outcome) = compat_interrupt_stub(Harness::Claude, &scratch, &body).await;
    assert!(outcome.expect("the verb succeeds").interrupted);
    assert!(run.outcome.interrupted(), "{:?}", run.outcome);
    assert_eq!(
        run.outcome.unverified, None,
        "the interrupt explains the missing answer"
    );
    assert_eq!(run.text, "I WILL REPORT BACK", "the reply is still shown");
    assert!(run.session_id.is_some());
}

#[tokio::test]
async fn a_stop_signal_ends_a_started_claude_compatible_turn_as_an_interrupt() {
    for harness in CLAUDE_COMPAT {
        let scratch = Scratch::new();
        let runtime = fast_runtime(&scratch);
        let body = format!("{CLAUDE_STUB_INIT}\n{}", stub_await_sigint(harness));
        let stopper = async {
            compat_signalable(harness, &scratch).await;
            runtime.lifecycle.request_stop();
        };
        let (run, ()) = tokio::join!(
            run_compat_stub(harness, &scratch, &body, &runtime, None),
            stopper
        );
        let run = run.expect("run completes");
        let summary = summary_of(&run);
        let digest = run.digest.expect("digest");
        assert!(summary.interrupted, "{harness}");
        assert_eq!(
            digest.exit.code(),
            Some(sigint_exit(harness)),
            "{harness}: SIGINT, not a group kill"
        );
        assert!(
            summary
                .terminated_by_hrafnar
                .as_deref()
                .is_some_and(|why| why.contains("signalled")),
            "{harness}"
        );
        assert!(run.session_id.is_some(), "{harness}");

        // Once stopped, nothing new launches: a run waiting on the launch
        // lock must not start only to be killed.
        let refused = run_compat_stub(harness, &scratch, &body, &runtime, None).await;
        assert!(
            refused.is_err_and(|e| e.to_string().contains("not launched")),
            "{harness}: a launch after the stop must be refused"
        );
    }
}

#[tokio::test]
async fn a_claude_compatible_run_stopped_before_its_first_event_names_no_session() {
    // Killed before the harness could have written a session: recording one
    // would print a resume command for a session that does not exist.
    for harness in CLAUDE_COMPAT {
        let scratch = Scratch::new();
        let runtime = fast_runtime(&scratch);
        let data_root = scratch.data_root();
        let stopper = async {
            // The marker goes up at spawn; the stub never speaks, so no pid is
            // offered.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while hrafnar::inflight::read_live(Some(&data_root)).is_empty() {
                assert!(std::time::Instant::now() < deadline, "no marker");
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            runtime.lifecycle.request_stop();
        };
        let body = "while :; do sleep 0.05; done";
        let (result, ()) = tokio::join!(
            invoke_compat_stub(harness, &scratch, body, &runtime, None, false),
            stopper
        );
        let result = result.expect("invoked");
        let Err(err) = &result.output else {
            panic!("{harness}: a run stopped before it started has no session to report");
        };
        assert!(err.to_string().contains("not started"), "{harness}: {err}");
        assert!(
            err.to_string().contains(harness.as_str()),
            "{harness}: {err}"
        );
        assert!(result.session_id.is_none(), "{harness}");
        // hrafnar's stop is recorded as what ended it, never as the harness
        // dying on a signal, and as a kill: there was no turn to interrupt.
        let summary = result.summary().expect("digest");
        assert!(summary.terminated_by_hrafnar.is_some(), "{harness}");
        assert!(!summary.interrupted, "{harness}");
        assert!(summary.no_turn.is_some(), "{harness}");
        // The result holds the invocation's reservation until it goes.
        drop(result);
        assert!(hrafnar::inflight::read_live(Some(&data_root)).is_empty());
    }
}

#[tokio::test]
async fn a_claude_compatible_run_that_dies_after_starting_keeps_its_session() {
    // Killed from outside or crashed after its first event: no result, but the
    // session may exist and is the turn most worth resuming.
    for harness in CLAUDE_COMPAT {
        let scratch = Scratch::new();
        let body = format!("{CLAUDE_STUB_INIT}\nexit 3");
        let run = run_compat_stub(harness, &scratch, &body, &fast_runtime(&scratch), None)
            .await
            .expect("a death after starting is not a launch failure");
        let summary = summary_of(&run);
        let digest = run.digest.expect("digest");
        assert!(!summary.captured, "{harness}");
        assert!(!summary.interrupted, "{harness}");
        assert!(
            summary.turn_error.is_none(),
            "{harness} stated no reason, so this is a death, not a stated failure"
        );
        assert_eq!(digest.exit.code(), Some(3), "{harness}");
        assert!(
            run.session_id.is_some(),
            "{harness}: the session id is kept"
        );
        assert!(
            run.text
                .contains(&format!("{harness} ended without a result")),
            "got {:?}",
            run.text
        );
        assert!(digest.stderr.is_none(), "{harness}: it printed none");

        // What it printed on stderr is the death's account: on the digest,
        // never in the text.
        let scratch = Scratch::new();
        let body = format!("{CLAUDE_STUB_INIT}\necho 'panic: boom' >&2\nexit 3");
        let run = run_compat_stub(harness, &scratch, &body, &fast_runtime(&scratch), None)
            .await
            .expect("a death after starting is not a launch failure");
        let digest = run.digest.expect("digest");
        assert_eq!(digest.stderr.as_deref(), Some("panic: boom"), "{harness}");
        assert_eq!(run.text, format!("({harness} ended without a result)"));
    }
}

#[tokio::test]
async fn output_before_init_is_not_a_claude_compatible_start() {
    // A stray byte or diagnostic, then a crash, before the `init` event: the
    // harness never reached the point of having a session, so none is kept.
    for harness in CLAUDE_COMPAT {
        let scratch = Scratch::new();
        let body = "printf 'booting'\nexit 1";
        let result = invoke_compat_stub(
            harness,
            &scratch,
            body,
            &fast_runtime(&scratch),
            None,
            false,
        )
        .await
        .expect("invoked");
        assert!(
            result.output.is_err(),
            "{harness}: no init event, no session: a launch failure, not a death"
        );
        assert!(result.session_id.is_none(), "{harness}");
        // The process's evidence is kept. It printed a line that is no
        // event, which could have been part of a turn: not confirmed.
        let summary = result.summary().expect("a spawned process has a digest");
        assert_eq!(summary.exit_code, Some(1), "{harness}");
        assert_eq!(summary.no_turn, Some(NoTurn::Unknown), "{harness}");
        assert_eq!(summary.turns, None, "{harness}");
        assert!(summary.usage_unreported, "{harness}");
        assert!(!summary.captured, "{harness}");
        assert!(
            summary.turn_error.is_none(),
            "{harness}: the error is the row's"
        );
    }
}

#[tokio::test]
async fn a_claude_compatible_process_that_printed_nothing_confirms_no_turn() {
    // Refused before it printed a line, its reason on stderr: no turn, and
    // that is known, so its turn count is a known zero.
    for harness in CLAUDE_COMPAT {
        let scratch = Scratch::new();
        let body = "printf 'Not logged in\\nPlease run /login\\n' >&2\nexit 1";
        let result = invoke_compat_stub(
            harness,
            &scratch,
            body,
            &fast_runtime(&scratch),
            None,
            false,
        )
        .await
        .expect("invoked");
        let error = result.output.as_ref().expect_err("no turn is an Err");
        assert!(
            error.to_string().contains("Not logged in"),
            "{harness}: {error}"
        );
        let summary = result.summary().expect("digest");
        assert_eq!(summary.no_turn, Some(NoTurn::Confirmed), "{harness}");
        assert_eq!(summary.turns, Some(0), "{harness}");
        assert_eq!(summary.turns_known(Some(harness)), Some(0), "{harness}");
        assert_eq!(summary.exit_code, Some(1), "{harness}");
        assert_eq!(
            summary.stderr.as_deref(),
            Some("Not logged in\nPlease run /login"),
            "{harness}"
        );
        assert!(summary.terminated_by_hrafnar.is_none(), "{harness}");
        assert!(!summary.interrupted, "{harness}");
        // The row reads it back as no turn, never as a death.
        let lines =
            hrafnar::harness::Outcome::interpret_summary(&summary).lines(&summary.status_facts());
        let shown = lines.join("\n");
        assert!(
            shown.contains("no turn was established"),
            "{harness}: {shown}"
        );
        assert!(!shown.contains("run died"), "{harness}: {shown}");
    }
}

#[tokio::test]
async fn a_stale_interrupt_request_does_not_mark_a_claude_compatible_resume_interrupted() {
    // Left by a `hrafnar` killed before it consumed it. A resume that then fails
    // for its own reason must report that reason, not an interrupt.
    for harness in CLAUDE_COMPAT {
        let scratch = Scratch::new();
        let sid = "0c1a0000-0000-4000-8000-000000000001";
        std::fs::create_dir_all(scratch.data_root().join("hrafnar/inflight")).expect("dir");
        hrafnar::inflight::request_interrupt(sid, Some(&scratch.data_root())).expect("request");
        let body = format!(
            "{CLAUDE_STUB_INIT}\n{}\nexit 1",
            stub_failure(harness, "rate limited")
        );
        let run = run_compat_stub(harness, &scratch, &body, &fast_runtime(&scratch), Some(sid))
            .await
            .expect("run completes");
        let summary = summary_of(&run);
        assert!(run.digest.is_some(), "{harness}: digest");
        assert!(
            !summary.interrupted,
            "{harness}: the request was not aimed at this run"
        );
        assert!(
            summary
                .turn_error
                .as_deref()
                .is_some_and(|e| e.contains("rate limited")),
            "{harness}'s reason is kept: {:?}",
            summary.turn_error
        );
    }
}

#[tokio::test]
async fn a_maki_error_result_with_exit_zero_is_a_stated_failure() {
    // Probed: maki exits 0 when its result says `is_error: true` (an API 402).
    // The exit code says nothing; the result decides.
    let scratch = Scratch::new();
    let body = format!(
        "{CLAUDE_STUB_INIT}\n{}\nexit 0",
        stub_failure(Harness::Maki, "API error (402): no credits")
    );
    let run = run_compat_stub(
        Harness::Maki,
        &scratch,
        &body,
        &fast_runtime(&scratch),
        None,
    )
    .await
    .expect("an error result is a turn");
    let summary = summary_of(&run);
    assert!(!summary.captured);
    assert!(
        summary
            .turn_error
            .as_deref()
            .is_some_and(|e| e.contains("API error (402)")),
        "{:?}",
        summary.turn_error
    );
    assert_eq!(run.digest.expect("digest").exit.code(), Some(0));
    assert!(run.session_id.is_some());
}

#[tokio::test]
async fn a_maki_cancelled_by_someone_else_is_a_stated_cancellation() {
    // A SIGTERM delivered to maki directly, not through hrafnar: maki prints a
    // `cancelled` result and exits 143. With no interrupt request, that is
    // maki's stated cancellation, not an interrupt by the operator.
    let scratch = Scratch::new();
    let body = format!(
        "{CLAUDE_STUB_INIT}\n{}\nexit 143",
        claude_stub_result(
            true,
            r#",\"subtype\":\"error\",\"stop_reason\":\"cancelled\""#
        )
    );
    let run = run_compat_stub(
        Harness::Maki,
        &scratch,
        &body,
        &fast_runtime(&scratch),
        None,
    )
    .await
    .expect("a cancelled result is a turn");
    let summary = summary_of(&run);
    assert!(!summary.interrupted);
    assert!(
        summary
            .turn_error
            .as_deref()
            .is_some_and(|e| e.contains("stop_reason: cancelled")),
        "{:?}",
        summary.turn_error
    );
    assert_eq!(run.digest.expect("digest").exit.code(), Some(143));
    assert!(run.session_id.is_some());
}

#[tokio::test]
async fn a_truncated_maki_answer_is_not_an_answer() {
    let scratch = Scratch::new();
    let body = format!(
        "{CLAUDE_STUB_INIT}\n{}",
        claude_stub_result(
            false,
            r#",\"result\":\"half an answ\",\"stop_reason\":\"max_tokens\""#
        )
    );
    let run = run_compat_stub(
        Harness::Maki,
        &scratch,
        &body,
        &fast_runtime(&scratch),
        None,
    )
    .await
    .expect("a truncated result is a turn");
    let summary = summary_of(&run);
    assert!(
        !summary.captured,
        "max_tokens with is_error false is not an answer"
    );
    assert!(
        summary
            .turn_error
            .as_deref()
            .is_some_and(|e| e.contains("max_tokens")),
        "{:?}",
        summary.turn_error
    );
    assert_eq!(run.text, "half an answ", "the partial text is kept");
}

/// Whether `session_id`'s marker is readable once this task sees `launched`
/// fire. `hrafnar message` releases its session launch lock on that signal, so
/// a marker written any later leaves a window in which a second message sees
/// no turn in flight and launches beside this one.
///
/// What this can and cannot catch: it runs when the test task is next
/// scheduled after the signal, not at the signal itself. It reliably catches
/// a marker written from a task spawned after launch (the shape the runners
/// had, which failed it 5 times in 5), but not one written synchronously just
/// after the signal, before the runner yields. That the marker is written
/// before the spawn is stated where each runner writes it; this test guards
/// against the realistic regression, not every conceivable one.
async fn marked_at_launch(
    launched: tokio::sync::oneshot::Receiver<()>,
    session_id: &str,
    data_root: &std::path::Path,
) -> bool {
    launched.await.expect("the run signals its launch");
    hrafnar::inflight::live_marker(session_id, Some(data_root)).is_some()
}

#[tokio::test]
async fn a_claude_resume_is_marked_in_flight_before_it_launches() {
    let scratch = Scratch::new();
    let sid = "0c1a0000-0000-4000-8000-000000000002";
    let body = format!(
        "{}{CLAUDE_STUB_PREAMBLE}\n{CLAUDE_STUB_INIT}\n{}",
        version::answer(Harness::Claude),
        claude_stub_result(false, r#",\"result\":\"ok\""#)
    );
    let mut runtime = fast_runtime(&scratch);
    runtime.commands.set(
        Harness::Claude,
        HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: vec![scratch.write_stub(&body)],
        },
    );
    let mut env = BTreeMap::new();
    env.insert(
        "STUB_DIR".to_string(),
        scratch.root.to_string_lossy().into_owned(),
    );
    let (tx, rx) = tokio::sync::oneshot::channel();
    let data_root = scratch.data_root();
    let project = scratch.project();
    let start = hrafnar::harness::SessionStart::Resume(
        hrafnar::harness::SessionId::parse(sid).expect("test id"),
    );
    let selection =
        hrafnar::harness::ModelSpec::new(hrafnar::harness::Harness::Claude, None, None, &[]);
    let launch = hrafnar::harness::LaunchSpec {
        harness: Harness::Claude,
        start: start.clone(),
        settings: fixture_settings(
            Harness::Claude,
            hrafnar::config::Profile {
                model: selection.model().map(str::to_owned),
                effort: selection.effort().map(str::to_owned),
                env: Some(env.clone()),
                ..Default::default()
            },
        ),
        prompt: "more".into(),
        root: project.clone(),
    };
    let (run, marked) = tokio::join!(
        invoke(launch, Some(tx), &runtime, None),
        marked_at_launch(rx, sid, &data_root)
    );
    assert!(run.output.is_ok_and(|r| r.text == "ok"));
    assert!(marked, "the marker must exist when the launch is signalled");
}

#[tokio::test]
async fn a_codex_resume_is_marked_in_flight_before_it_launches() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        "{}\nprintf '%s' 'ok' > \"$LAST_MSG\"",
        stub_preamble()
    ));
    let runtime = fast_runtime(&scratch);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let data_root = scratch.data_root();
    let (run, marked) = tokio::join!(
        run_codex_stub(&scratch, &stub, &runtime, Some(STUB_SESSION), Some(tx)),
        marked_at_launch(rx, STUB_SESSION, &data_root)
    );
    assert!(run.is_ok());
    assert!(marked, "the marker must exist when the launch is signalled");
}

/// The ticket's case: the agent started a hung script in a session of its own
/// (codex's sandbox runs bwrap with `--new-session`), and codex finished. The
/// script escaped every process group `hrafnar` knew about, so without the
/// keeper it would run for hours after `hrafnar` reported the run over. The keeper adopts it as a
/// subreaper and ends it (SIGKILL, since it ignores SIGTERM) before the run
/// returns, and the record names it.
#[tokio::test]
async fn a_hung_process_in_its_own_session_is_ended_when_the_run_ends() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
setsid sh -c 'trap "" TERM; echo $$ > "$LINGER_PID"; while :; do sleep 1; done' &
# Wait until it has recorded itself, so the test can find it.
while [ ! -s "$LINGER_PID" ]; do sleep 0.01; done
rollout_message "DONE" "final_answer"
printf '%s' 'DONE' > "$LAST_MSG"
exit 0
"#,
        preamble = stub_preamble()
    ));
    let run = run_stub(&scratch, stub).await.expect("run completes");
    assert_eq!(run.text, "DONE");
    // The teardown takes longer than the stub's quiet grace (the script needs
    // the SIGKILL rounds), and must not read as codex refusing to exit.
    let summary = summary_of(&run);
    assert!(run.digest.is_some(), "codex digest");
    assert_eq!(summary.terminated_by_hrafnar, None);
    assert!(
        scratch.incident_dirs().is_empty(),
        "a clean run is no incident"
    );
    let hung = scratch.linger_pid().expect("stub recorded the hung script");
    let gone = !pid_alive(hung);
    if gone {
        scratch.disarm_linger();
    }
    assert!(gone, "the run must not return while the hung script lives");
    assert!(run.leftovers.is_clean(), "{:?}", run.leftovers);
    assert!(
        run.leftovers
            .killed
            .iter()
            .any(|p| u32::try_from(hung).is_ok_and(|h| h == p.pid)),
        "the killed script is recorded: {:?}",
        run.leftovers
    );
}

/// A daemonising double fork reparents to the nearest subreaper, which is the
/// keeper, so it is torn down like any other leftover.
#[tokio::test]
async fn a_double_forked_daemon_is_ended_when_the_run_ends() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
( setsid sleep 300 & echo $! > "$LINGER_PID" )
while [ ! -s "$LINGER_PID" ]; do sleep 0.01; done
printf '%s' 'DONE' > "$LAST_MSG"
exit 0
"#,
        preamble = stub_preamble()
    ));
    let run = run_stub(&scratch, stub).await.expect("run completes");
    let daemon = scratch.linger_pid().expect("stub recorded the daemon");
    let gone = !pid_alive(daemon);
    if gone {
        scratch.disarm_linger();
    }
    assert!(gone, "the daemon must be ended before the run returns");
    assert!(run.leftovers.is_clean(), "{:?}", run.leftovers);
}

/// A keeper that dies cannot vouch for anything: the run's teardown outcome is
/// unknown, which goes in the ledger (failing the command) and never reads as
/// clean. The run itself is still `Ok`, so its session survives to be
/// inspected or continued, as for any death.
#[tokio::test]
async fn a_keeper_that_dies_leaves_the_outcome_unknown() {
    let scratch = Scratch::new();
    let stub = scratch.write_stub(&format!(
        r#"{preamble}
echo $$ > "$LINGER_PID"
# This shell's parent is its keeper.
kill -9 $PPID
sleep 1
"#,
        preamble = stub_preamble()
    ));
    let runtime = fast_runtime(&scratch);
    let run = run_stub_with(&scratch, &stub, &runtime)
        .await
        .expect("the run is still Ok");
    assert_eq!(
        run.session_id.as_deref(),
        Some(STUB_SESSION),
        "the session survives"
    );
    assert!(run.leftovers.unknown.is_some(), "{:?}", run.leftovers);
    let digest = run.digest.as_ref().expect("digest");
    assert_eq!(
        digest.exit.code(),
        None,
        "an unreported status is not invented"
    );
    assert!(
        runtime
            .lifecycle
            .unresolved()
            .iter()
            .any(|u| u.leftovers.unknown.is_some() && u.label.contains("codex")),
        "the ledger records the unknown outcome"
    );
    assert!(
        fast_runtime(&scratch).lifecycle.unresolved().is_empty(),
        "another runtime cannot inherit the unknown teardown"
    );
}

/// A harness that cannot be executed is not admitted; one gone since its
/// admission fails the launch, with the reason.
#[tokio::test]
async fn a_harness_that_cannot_exec_fails_the_launch() {
    let scratch = Scratch::new();
    let mut runtime = fast_runtime(&scratch);
    let codex = scratch.root.join("codex");
    let stub = scratch.write_stub(&version::answer(Harness::Codex));
    runtime.commands.set(
        Harness::Codex,
        HarnessCommand {
            program: codex.to_string_lossy().into_owned(),
            leading_args: vec![stub],
        },
    );
    let launch = || LaunchSpec {
        harness: Harness::Codex,
        start: hrafnar::harness::SessionStart::Fresh { id: None },
        settings: fixture_settings(Harness::Codex, hrafnar::config::Profile::default()),
        prompt: "unused".into(),
        root: scratch.project(),
    };
    assert_eq!(
        refused(admit(&launch(), &runtime).await).cause,
        Some(Cause::CouldNotStart)
    );
    std::os::unix::fs::symlink("/bin/sh", &codex).expect("the harness, for now");
    let admission = admit(&launch(), &runtime).await.expect("admitted");
    std::fs::remove_file(&codex).expect("gone again");
    let result = hrafnar::harness::invoke(launch(), None, &runtime, &admission, None).await;
    let err = result.output.expect_err("a missing binary").to_string();
    assert!(err.contains("failed to launch"), "{err}");
    // The keeper passes an absolute path through to exec, so ENOENT comes
    // from the forked child and its wait status is available for audit.
    let digest = result.digest.expect("forked process evidence");
    assert_eq!(digest.exit.code(), Some(127));
    assert_eq!(digest.no_turn, Some(NoTurn::Unknown));
    assert_eq!(digest.turns, None);
}

/// The check a refused admission carries.
fn refused(admitted: Result<Admission, NotAdmitted>) -> VersionCheck {
    refused_saying(admitted).check
}

/// The same, with what the probe printed.
fn refused_saying(admitted: Result<Admission, NotAdmitted>) -> Checked {
    match admitted {
        Err(NotAdmitted::Refused(checked)) => *checked,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Every way a probe can fail to give a version is refused as unavailable,
/// with its own cause. `tests/preflight.rs` covers what a probe leaves
/// running.
#[tokio::test]
async fn a_version_that_cannot_be_established_is_refused_with_its_cause() {
    let supported = version::line(Harness::Claude, &version::supported(Harness::Claude));
    let launch = |root: PathBuf| LaunchSpec {
        harness: Harness::Claude,
        start: hrafnar::harness::SessionStart::Fresh { id: None },
        settings: fixture_settings(Harness::Claude, hrafnar::config::Profile::default()),
        prompt: "unused".into(),
        root,
    };
    for (body, cause, code) in [
        (
            format!("echo '{supported}'; echo 'no such library' >&2; exit 1"),
            Cause::NonzeroExit,
            Some(1),
        ),
        ("kill -9 $$".to_owned(), Cause::NonzeroExit, None),
        (
            "echo fixture-version".to_owned(),
            Cause::MalformedOutput,
            None,
        ),
        (
            format!("echo 'node v22.11.0'; echo '{supported}'"),
            Cause::MalformedOutput,
            None,
        ),
        ("exit 0".to_owned(), Cause::MalformedOutput, None),
        (
            "i=0; while [ $i -lt 400 ]; do echo 0123456789abcdef; i=$((i+1)); done".to_owned(),
            Cause::OutputTooLong,
            None,
        ),
        ("sleep 300".to_owned(), Cause::Timeout, None),
        // Its keeper is killed under it: nobody can say what is left.
        (
            format!("echo '{supported}'; kill -9 $PPID; sleep 1"),
            Cause::TeardownUnknown,
            None,
        ),
    ] {
        let scratch = Scratch::new();
        let mut rig = fast_runtime(&scratch);
        rig.teardown.probe_timeout = std::time::Duration::from_secs(2);
        let script = scratch.write_stub(&body);
        rig.commands.set(
            Harness::Claude,
            HarnessCommand {
                program: "/bin/sh".into(),
                leading_args: vec![script],
            },
        );
        let Checked { check, printed } =
            refused_saying(admit(&launch(scratch.project()), &rig).await);
        assert_eq!(check.verdict, Verdict::Unavailable, "{body}");
        assert_eq!(check.cause, Some(cause), "{body}");
        assert_eq!(check.exit_code, code, "{body}");
        assert_eq!(check.version, None, "{body}");
        if code == Some(1) {
            assert_eq!(printed.as_deref(), Some("no such library"));
        }
    }
}

/// What a failed probe printed is shown without the secrets hrafnar can
/// tell by their name, and is in no record, which is what holds for the
/// rest: a short one, or one under a name that says nothing.
#[tokio::test]
async fn what_a_failed_probe_printed_is_redacted_where_it_can_be_and_never_recorded() {
    let scratch = Scratch::new();
    let mut rig = fast_runtime(&scratch);
    let script = scratch.write_stub("echo \"key is $SOME_API_KEY, pin is $DOOR\"; exit 3");
    rig.commands.set(
        Harness::Claude,
        HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: vec![script],
        },
    );
    let secret = "made-up-0123456789abcdef";
    let launch = LaunchSpec {
        harness: Harness::Claude,
        start: hrafnar::harness::SessionStart::Fresh { id: None },
        settings: fixture_settings(
            Harness::Claude,
            hrafnar::config::Profile {
                env: Some(BTreeMap::from([
                    ("SOME_API_KEY".into(), secret.into()),
                    ("DOOR".into(), "4711".into()),
                ])),
                ..Default::default()
            },
        ),
        prompt: "unused".into(),
        root: scratch.project(),
    };
    let Checked { check, printed } = refused_saying(admit(&launch, &rig).await);
    assert_eq!(
        printed.as_deref(),
        Some("key is <redacted>, pin is 4711"),
        "shown to the operator only"
    );
    let recorded = serde_json::to_string(&check).expect("json") + &check.describe();
    for private in [secret, "4711", "key is"] {
        assert!(!recorded.contains(private), "{private}: {recorded}");
    }
}

/// A harness that updates itself after it was admitted still runs, as
/// what it was admitted on and not as what it now is.
#[tokio::test]
async fn an_admission_outlives_a_version_change() {
    let scratch = Scratch::new();
    let (launch, rig) = protocol_fixture(&scratch, Harness::Agy, false, None, "denied");
    let admission = admit(&launch, &rig).await.expect("admitted");
    let supported = version::supported(Harness::Agy);
    let stub = scratch.root.join("codex-stub.sh");
    let now = std::fs::read_to_string(&stub)
        .expect("stub")
        .replace(&supported, &version::too_old(Harness::Agy));
    std::fs::write(&stub, now).expect("downgraded");
    assert_eq!(
        refused(admit(&launch, &rig).await).verdict,
        Verdict::BelowMinimum
    );
    let before = version_probes(&scratch);
    let result = hrafnar::harness::invoke(launch, None, &rig, &admission, None).await;
    let digest = result.digest.as_ref().expect("digest");
    assert_eq!(digest.denials.continued, 1, "two processes of one run");
    assert_eq!(
        version_probes(&scratch),
        before,
        "neither the run nor its continuation probes again"
    );
    let check = result.harness_version.as_ref().expect("the check");
    assert_eq!(check.version.as_deref(), Some(supported.as_str()));
}

/// How often the protocol stub was asked for its version.
fn version_probes(scratch: &Scratch) -> usize {
    std::fs::read_to_string(scratch.root.join("version-probes"))
        .unwrap_or_default()
        .lines()
        .count()
}

#[tokio::test]
async fn claude_answer_with_nonzero_exit_keeps_answer_and_all_turn_usage() {
    let scratch = Scratch::new();
    let body = format!(
        "{CLAUDE_STUB_INIT}\n{}\n{}\nexit 7",
        claude_stub_result(
            false,
            r#",\"result\":\"LAUNCHED\",\"usage\":{\"input_tokens\":11,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":13}"#,
        ),
        claude_stub_result(
            false,
            r#",\"result\":\"THE ANSWER\",\"usage\":{\"input_tokens\":17,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":19}"#,
        ),
    );
    let run = run_claude_stub(&scratch, &body, &fast_runtime(&scratch), None)
        .await
        .expect("the answer survives the exit");
    assert_eq!(run.text, "THE ANSWER");
    assert!(run.session_id.is_some());
    let summary = summary_of(&run);
    let digest = run.digest.expect("nonzero status is recorded");
    assert!(summary.captured);
    assert_eq!(digest.exit.code(), Some(7));
    assert!(summary.turn_error.is_none());
    assert!(summary.hrafnar_error.is_none());
    assert!(!run.outcome.failed());
    assert_eq!(digest.turns, Some(2));
    let usage = digest.usage.expect("every result carried usage");
    assert_eq!(usage.total_input, 28);
    assert_eq!(usage.output, 32);
}

#[tokio::test]
async fn model_selection_arguments_and_record_share_the_prepared_spec() {
    use hrafnar::harness::{Harness, SessionStart};
    let scratch = Scratch::new();
    let script = scratch.write_stub(&format!(
        "{}{CLAUDE_STUB_PREAMBLE}\n{CLAUDE_STUB_INIT}\n{}",
        version::answer(Harness::Claude),
        claude_stub_result(false, r#",\"result\":\"ok\""#)
    ));
    let mut runtime = fast_runtime(&scratch);
    runtime.commands.set(
        Harness::Claude,
        HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: vec![script],
        },
    );
    let env = BTreeMap::from([(
        "STUB_DIR".into(),
        scratch.root.to_string_lossy().into_owned(),
    )]);
    let result = invoke(
        hrafnar::harness::LaunchSpec {
            harness: Harness::Claude,
            start: SessionStart::Fresh { id: None },
            settings: fixture_settings(
                Harness::Claude,
                hrafnar::config::Profile {
                    model: Some("chosen-model".into()),
                    effort: Some("high".into()),
                    env: Some(env.clone()),
                    ..Default::default()
                },
            ),
            prompt: "review this".into(),
            root: scratch.project(),
        },
        None,
        &runtime,
        None,
    )
    .await;
    assert_eq!(result.output.expect("answer").text, "ok");
    assert_eq!(result.model.as_deref(), Some("chosen-model"));
    assert_eq!(result.effort.as_deref(), Some("high"));
    let args = std::fs::read_to_string(scratch.root.join("args")).expect("stub args");
    assert!(
        args.contains("--model chosen-model --effort high"),
        "{args}"
    );
}

#[tokio::test]
async fn invalid_model_selection_is_refused_before_a_session_launches() {
    use hrafnar::harness::{Harness, SessionStart};
    let scratch = Scratch::new();
    let mut runtime = fast_runtime(&scratch);
    runtime
        .commands
        .set(Harness::Codex, version_only(&scratch, Harness::Codex));
    let result = invoke(
        hrafnar::harness::LaunchSpec {
            harness: Harness::Codex,
            start: SessionStart::Fresh { id: None },
            settings: fixture_settings(
                Harness::Codex,
                hrafnar::config::Profile {
                    model: Some("chosen".into()),
                    effort: Some("high".into()),
                    env: None,
                    config: vec!["model_reasoning_effort=123".into()],
                    context_window: Some(hrafnar::harness::ContextWindow::new(400_000)),
                    ..Default::default()
                },
            ),
            prompt: "review this".into(),
            root: scratch.project(),
        },
        None,
        &runtime,
        None,
    )
    .await;
    let error = result
        .output
        .expect_err("invalid config refused")
        .to_string();
    assert!(error.contains("must be a string"), "{error}");
    assert!(result.session_id.is_none());
    assert!(result.permissions.is_none());
    assert!(result.model.is_none());
    assert!(result.effort.is_none());
    assert!(
        result.context_window.is_none(),
        "nothing was launched with the window"
    );
    assert!(!scratch.codex_home().join("pid").exists());
}

#[test]
fn command_prefix_defaults_and_replacement_cover_every_harness() {
    let mut commands = HarnessCommands::default();
    for &harness in Harness::all() {
        assert_eq!(commands.get(harness).program, harness.binary());
        assert!(commands.get(harness).leading_args.is_empty());
    }
    let original = commands.clone();
    commands.set(
        Harness::Codex,
        HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: vec!["fixture with spaces".into()],
        },
    );
    assert_eq!(commands.get(Harness::Claude), original.get(Harness::Claude));
    assert_eq!(commands.get(Harness::Grok), original.get(Harness::Grok));
    assert_eq!(
        commands.get(Harness::Codex).leading_args,
        ["fixture with spaces"]
    );
}

#[tokio::test]
async fn codex_prefix_is_preserved_in_spawn_probe_and_replay_metadata() {
    let scratch = Scratch::new();
    let script = scratch.root.join("provider with spaces.sh");
    let version = version::line(Harness::Codex, "0.180.0-alpha.7");
    std::fs::write(&script, r#"
[ "$1" = 'prefix with spaces' ] || exit 61
shift
if [ "$1" = --version ]; then
    [ "$#" = 1 ] || exit 62
    printf 'VERSION_LINE\n'
    exit 0
fi
[ "$1" = exec ] || exit 63
printf '%s\n' "$@" > "$CODEX_HOME/args"
cat >/dev/null
printf '%s\n' '{"type":"error","message":"fixture refusal"}' '{"type":"turn.failed","error":{"message":"fixture refusal"}}'
exit 1
"#.replace("VERSION_LINE", &version)).expect("write prefix fixture");
    let prefix = vec![
        script.to_string_lossy().into_owned(),
        "prefix with spaces".into(),
    ];
    let mut runtime = fast_runtime(&scratch);
    runtime.commands.set(
        Harness::Codex,
        HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: prefix.clone(),
        },
    );
    let run = fixture_run(
        invoke(
            hrafnar::harness::LaunchSpec {
                harness: Harness::Codex,
                start: hrafnar::harness::SessionStart::Fresh { id: None },
                settings: fixture_settings(
                    Harness::Codex,
                    hrafnar::config::Profile {
                        env: Some(BTreeMap::from([(
                            "CODEX_HOME".into(),
                            scratch.codex_home().to_string_lossy().into_owned(),
                        )])),
                        ..Default::default()
                    },
                ),
                prompt: "prompt".into(),
                root: scratch.project(),
            },
            None,
            &runtime,
            None,
        )
        .await,
    )
    .expect("fixture ran");
    let args: Vec<String> = std::fs::read_to_string(scratch.codex_home().join("args"))
        .expect("observed argv")
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        run.outcome
            .stated
            .expect("stated failure")
            .contains("fixture refusal")
    );
    let dirs = scratch.incident_dirs();
    assert_eq!(dirs.len(), 1);
    let meta: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dirs[0].join("meta.json")).expect("metadata"),
    )
    .expect("metadata json");
    assert_eq!(
        meta["codex_version"], "0.180.0-alpha.7",
        "the version the run was admitted on"
    );
    let expected: Vec<String> = std::iter::once("/bin/sh".to_string())
        .chain(prefix)
        .chain(args)
        .collect();
    assert_eq!(meta["argv"], serde_json::json!(expected));
    assert!(
        meta["command"]
            .as_str()
            .expect("replay command")
            .contains("'prefix with spaces'")
    );
}

#[tokio::test]
async fn empty_command_program_is_never_admitted() {
    let scratch = Scratch::new();
    let mut runtime = fast_runtime(&scratch);
    runtime.commands.set(
        Harness::Codex,
        HarnessCommand {
            program: String::new(),
            leading_args: Vec::new(),
        },
    );
    let launch = LaunchSpec {
        harness: Harness::Codex,
        start: hrafnar::harness::SessionStart::Fresh { id: None },
        settings: fixture_settings(Harness::Codex, hrafnar::config::Profile::default()),
        prompt: "unused".into(),
        root: scratch.project(),
    };
    assert_eq!(
        refused(admit(&launch, &runtime).await).cause,
        Some(Cause::CouldNotStart)
    );
}

#[tokio::test]
async fn grok_prefix_drives_fresh_resume_and_stated_failure_through_invoke() {
    use hrafnar::harness::{SessionId, SessionStart};
    let scratch = Scratch::new();
    let script = scratch.write_stub(&r#"
[ "$1" = 'prefix with spaces' ] || exit 71
shift
ANSWER_VERSION
printf '%s\n' "$@" > "$STUB_DIR/args"
prompt= sid= mode=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --session-id|--resume)
            [ "$#" -ge 2 ] && [ -z "$sid" ] && [ -n "$2" ] || exit 73
            mode=$1; sid=$2; shift 2 ;;
        --prompt-file)
            [ "$#" -ge 2 ] && [ -z "$prompt" ] && [ -n "$2" ] || exit 74
            prompt=$2; shift 2 ;;
        *) shift ;;
    esac
done
[ -n "$sid" ] && [ -f "$prompt" ] || exit 72
cat "$prompt" > "$STUB_DIR/prompt"
printf '%s\n' "$PWD" > "$STUB_DIR/cwd"
printf '%s\n' "$mode" "$sid" > "$STUB_DIR/session"
printf '%s %s\n' "$mode" "$sid" >> "$STUB_DIR/trace"
mkdir -p "$GROK_HOME/sessions/fixture/$sid"
: > "$GROK_HOME/sessions/fixture/$sid/updates.jsonl"
if [ "$STUB_WAKE" = 1 ] && [ "$mode" = --session-id ]; then
    printf '%s\n' \
      '{"params":{"update":{"sessionUpdate":"turn_completed"}}}' \
      '{"params":{"update":{"sessionUpdate":"task_completed","task_snapshot":{"task_id":"fixture-task","command":"fixture build","exit_code":0,"output":"fixture build passed"}}}}' \
      > "$GROK_HOME/sessions/fixture/$sid/updates.jsonl"
fi
printf '{"text":"fixture answer","stopReason":"%s","sessionId":"%s","numTurns":1}\n' "$STUB_STOP" "$sid"
"#.replace("ANSWER_VERSION", &version::answer(Harness::Grok)));
    let mut runtime = fast_runtime(&scratch);
    runtime.commands.set(
        Harness::Grok,
        HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: vec![script, "prefix with spaces".into()],
        },
    );
    let sid = "grok-prefix-session";
    let mut env = BTreeMap::from([
        (
            "GROK_HOME".into(),
            scratch
                .root
                .join("grok-home")
                .to_string_lossy()
                .into_owned(),
        ),
        (
            "STUB_DIR".into(),
            scratch.root.to_string_lossy().into_owned(),
        ),
        ("STUB_STOP".into(), "end_turn".into()),
    ]);
    let assert_args = |mode: &str, expected_sid: &str| {
        let args = std::fs::read_to_string(scratch.root.join("args")).expect("args");
        let lines: Vec<_> = args.lines().collect();
        for (flag, value) in [
            (mode, expected_sid),
            ("--sandbox", "read-only"),
            ("-m", "chosen-model"),
            ("--reasoning-effort", "high"),
            ("--permission-mode", "dontAsk"),
            ("--output-format", "json"),
        ] {
            assert_eq!(
                lines.iter().filter(|arg| **arg == flag).count(),
                1,
                "{args}"
            );
            let at = lines.iter().position(|arg| *arg == flag).expect("flag");
            assert_eq!(lines[at + 1], value, "{args}");
        }
        assert_eq!(
            lines
                .iter()
                .filter(|arg| **arg == "--session-id" || **arg == "--resume")
                .count(),
            1,
            "one session mode: {args}"
        );
        assert_eq!(
            lines.iter().filter(|arg| **arg == "--prompt-file").count(),
            1,
            "{args}"
        );
        assert!(
            !args.contains("prefix with spaces"),
            "prefix consumed exactly once"
        );
        let prompt_at = lines
            .iter()
            .position(|s| *s == "--prompt-file")
            .expect("prompt flag");
        assert!(
            !std::path::Path::new(lines[prompt_at + 1]).exists(),
            "prompt removed on return"
        );
        assert!(
            hrafnar::inflight::live_marker(expected_sid, Some(&scratch.data_root()))
                .is_some_and(|m| m.phase == hrafnar::inflight::Phase::HandoffPending),
            "provider return keeps handoff pending until the app records and publishes"
        );
    };
    for (start, mode, stop) in [
        (
            SessionStart::Fresh {
                id: Some(SessionId::parse(sid).expect("id")),
            },
            "--session-id",
            "end_turn",
        ),
        (
            SessionStart::Resume(SessionId::parse(sid).expect("id")),
            "--resume",
            "end_turn",
        ),
        (
            SessionStart::Resume(SessionId::parse(sid).expect("id")),
            "--resume",
            "cancelled",
        ),
    ] {
        env.insert("STUB_STOP".into(), stop.into());
        let result = invoke(
            hrafnar::harness::LaunchSpec {
                harness: Harness::Grok,
                start,
                settings: fixture_settings(
                    Harness::Grok,
                    hrafnar::config::Profile {
                        model: Some("chosen-model".into()),
                        effort: Some("high".into()),
                        env: Some(env.clone()),
                        ..Default::default()
                    },
                ),
                prompt: "inspect this prompt".into(),
                root: scratch.project(),
            },
            None,
            &runtime,
            None,
        )
        .await;
        assert!(result.output.is_ok(), "fixture ran");
        assert_eq!(result.session_id.as_deref(), Some(sid));
        let turn = result.output.expect("fixture ran");
        assert_eq!(turn.text, "fixture answer");
        if stop == "cancelled" {
            let summary = turn
                .summary(result.digest.as_ref())
                .expect("failure summary");
            let digest = result.digest.expect("failure digest");
            assert_eq!(digest.exit.code(), Some(0));
            assert!(turn.outcome.failed());
            assert!(
                summary
                    .turn_error
                    .expect("stated stop")
                    .contains("cancelled")
            );
            assert!(
                summary.hrafnar_error.is_none(),
                "background verification succeeded"
            );
        } else {
            assert!(
                result.digest.is_none(),
                "successful answer needs no diagnostic digest"
            );
        }
        assert_eq!(
            std::fs::read_to_string(scratch.root.join("session")).expect("session"),
            format!("{mode}\n{sid}\n")
        );
        assert_eq!(
            std::fs::read_to_string(scratch.root.join("prompt")).expect("prompt"),
            "inspect this prompt"
        );
        // `PWD` is set to the project root as given (a logical spelling, as a
        // shell's own `PWD` may be), so compare the directories it names.
        let pwd = std::fs::read_to_string(scratch.root.join("cwd")).expect("cwd");
        assert_eq!(
            Path::new(pwd.trim()).canonicalize().expect("canonical PWD"),
            scratch.project().canonicalize().expect("canonical project")
        );
        assert_args(mode, sid);
    }

    // The wake is a second contained launch inside one invoke, using the same
    // configured prefix and checked session rather than a real Grok executable.
    std::fs::write(scratch.root.join("trace"), "").expect("clear trace");
    env.insert("STUB_WAKE".into(), "1".into());
    env.insert("STUB_STOP".into(), "end_turn".into());
    let wake_sid = "grok-wake-session";
    let result = invoke(
        hrafnar::harness::LaunchSpec {
            harness: Harness::Grok,
            start: SessionStart::Fresh {
                id: Some(SessionId::parse(wake_sid).expect("id")),
            },
            settings: fixture_settings(
                Harness::Grok,
                hrafnar::config::Profile {
                    model: Some("chosen-model".into()),
                    effort: Some("high".into()),
                    env: Some(env.clone()),
                    ..Default::default()
                },
            ),
            prompt: "start background work".into(),
            root: scratch.project(),
        },
        None,
        &runtime,
        None,
    )
    .await;
    assert_eq!(result.session_id.as_deref(), Some(wake_sid));
    assert!(result.digest.is_none(), "wake verification succeeded");
    assert!(
        result
            .output
            .expect("wake answer")
            .text
            .contains("grok woken 1 time(s)")
    );
    assert_eq!(
        std::fs::read_to_string(scratch.root.join("trace")).expect("launch trace"),
        format!("--session-id {wake_sid}\n--resume {wake_sid}\n")
    );
    assert!(
        std::fs::read_to_string(scratch.root.join("prompt"))
            .expect("wake prompt")
            .contains("fixture build passed")
    );
    assert_args("--resume", wake_sid);
}

/// A harness that answers `--version` and would fail at anything else.
fn version_only(scratch: &Scratch, harness: Harness) -> HarnessCommand {
    HarnessCommand {
        program: "/bin/sh".into(),
        leading_args: vec![scratch.write_stub(&format!("{}exit 90", version::answer(harness)))],
    }
}

// Fixture settings go through the same profile constructor as production.
fn fixture_settings(
    harness: Harness,
    profile: hrafnar::config::Profile,
) -> hrafnar::harness::RunSettings {
    hrafnar::harness::RunSettings::from_profile(
        harness,
        Some(&hrafnar::config::HarnessEntry {
            harness,
            profile,
            layer: hrafnar::config::Layer::Local,
            table: "[fixture]".into(),
        }),
    )
}

/// Durable grants belong to adapter post-processing, including when Grok emits
/// a pre-turn error. A merely requested or process-local grant is never a fact.
#[tokio::test]
async fn grok_prepared_trust_is_verified_even_after_returned_error() {
    use hrafnar::harness::SessionStart;
    for durable in [false, true] {
        let scratch = Scratch::new();
        let base = std::fs::canonicalize(&scratch.root).expect("canonical scratch");
        let home = base.join("grok-home");
        let script = scratch.write_stub(
            &r#"
ANSWER_VERSION
seen_trust=0
for arg in "$@"; do
    [ "$arg" != --trust ] || seen_trust=1
done
[ "$seen_trust" = 1 ] || exit 81
printf '%s\n' launched > "$STUB_DIR/launched"
if [ "$DURABLE" = 1 ]; then
    printf '[folders."%s"]\ntrusted = true\n' "$TRUST_KEY" > "$GROK_HOME/trusted_folders.toml"
fi
printf '%s\n' '{"type":"error","message":"fixture auth failure after trust"}'
"#
            .replace("ANSWER_VERSION", &version::answer(Harness::Grok)),
        );
        let mut runtime = fast_runtime(&scratch);
        runtime.commands.set(
            Harness::Grok,
            HarnessCommand {
                program: "/bin/sh".into(),
                leading_args: vec![script],
            },
        );
        // Give this fixture its own repository boundary, independent of the
        // target directory's symlink or any enclosing repository.
        std::fs::create_dir(scratch.project().join(".git")).expect("fixture git root");
        let key = std::fs::canonicalize(scratch.project()).expect("project root");
        let env = BTreeMap::from([
            ("GROK_HOME".into(), home.to_string_lossy().into_owned()),
            ("HOME".into(), "/home/nobody-here".into()),
            ("STUB_DIR".into(), base.to_string_lossy().into_owned()),
            ("TRUST_KEY".into(), key.to_string_lossy().into_owned()),
            ("DURABLE".into(), if durable { "1" } else { "0" }.into()),
        ]);
        let result = invoke(
            LaunchSpec {
                harness: Harness::Grok,
                start: SessionStart::Fresh { id: None },
                settings: fixture_settings(
                    Harness::Grok,
                    hrafnar::config::Profile {
                        sandbox: Some(hrafnar::config::SandboxLevel::WorkspaceWrite),
                        env: Some(env),
                        ..Default::default()
                    },
                ),
                prompt: "test".into(),
                root: scratch.project(),
            },
            None,
            &runtime,
            None,
        )
        .await;
        assert!(base.join("launched").exists());
        let error = result.output.expect_err("typed pre-turn failure");
        assert!(
            error.to_string().contains("fixture auth failure"),
            "{error:#}"
        );
        assert_eq!(
            result.grok_trust,
            durable.then(|| key.to_string_lossy().into_owned())
        );
        assert!(
            result
                .permissions
                .expect("prepared permissions")
                .native_to_record()
                .expect("native selector")
                .starts_with("hrafnar-ws-")
        );
        assert!(home.join("sandbox.toml").exists());
    }
}

/// One grok process that appends `$STUB_EVENTS` to its session's event log,
/// writes `$STUB_UPDATES` as its update log, waits for the file `$STUB_HOLD`
/// if named, and prints `$STUB_OUT`. With `$STUB_WAKE` set, the first process
/// ends with an unread background result and the second, its wake, logs
/// `$STUB_WAKE_EVENTS` and prints `$STUB_WAKE`.
fn grok_logging(
    scratch: &Scratch,
    start: hrafnar::harness::SessionStart,
    vars: &[(&str, &str)],
) -> (LaunchSpec, Rig) {
    let script = scratch.write_stub(
        &r#"
ANSWER_VERSION
sid= prev=
for a in "$@"; do
    case "$prev" in --session-id|--resume) sid=$a ;; esac
    prev=$a
done
dir="$GROK_HOME/sessions/fixture/$sid"
mkdir -p "$dir"
if [ -f "$dir/first" ]; then
    [ -z "$STUB_WAKE_EVENTS" ] || printf '%s\n' "$STUB_WAKE_EVENTS" >> "$dir/events.jsonl"
    [ "$STUB_WAKE" = silent ] || printf '%s\n' "$STUB_WAKE"
    exit 1
fi
[ -z "$STUB_EVENTS" ] || printf '%s\n' "$STUB_EVENTS" >> "$dir/events.jsonl"
printf '%s' "$STUB_UPDATES" > "$dir/updates.jsonl"
[ -z "$STUB_WAKE" ] || : > "$dir/first"
while [ -n "$STUB_HOLD" ] && [ ! -f "$STUB_HOLD" ]; do sleep 0.01; done
[ -z "$STUB_OUT" ] || printf '%s\n' "$STUB_OUT"
exit "$STUB_EXIT"
"#
        .replace("ANSWER_VERSION", &version::answer(Harness::Grok)),
    );
    let mut runtime = fast_runtime(scratch);
    runtime.commands.set(
        Harness::Grok,
        HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: vec![script],
        },
    );
    let home = scratch.root.join("grok-home");
    let mut env = BTreeMap::from([
        ("GROK_HOME".to_string(), home.to_string_lossy().into_owned()),
        ("STUB_EXIT".to_string(), "1".to_string()),
    ]);
    for unset in [
        "STUB_EVENTS",
        "STUB_UPDATES",
        "STUB_HOLD",
        "STUB_OUT",
        "STUB_WAKE",
        "STUB_WAKE_EVENTS",
    ] {
        env.insert(unset.to_string(), String::new());
    }
    env.extend(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let launch = LaunchSpec {
        harness: Harness::Grok,
        start,
        settings: fixture_settings(
            Harness::Grok,
            hrafnar::config::Profile {
                env: Some(env),
                ..Default::default()
            },
        ),
        prompt: "test".into(),
        root: scratch.project(),
    };
    (launch, runtime)
}

async fn grok_run_logging(
    scratch: &Scratch,
    start: hrafnar::harness::SessionStart,
    vars: &[(&str, &str)],
) -> hrafnar::harness::HarnessResult {
    let (launch, runtime) = grok_logging(scratch, start, vars);
    invoke(launch, None, &runtime, None).await
}

const GROK_UNREAD: &str = r#"{"params":{"update":{"sessionUpdate":"turn_completed"}}}
{"params":{"update":{"sessionUpdate":"task_completed","task_snapshot":{"task_id":"t","exit_code":0,"output":"built"}}}}
"#;

const GROK_TURN_STARTED: &str = r#"{"type":"turn_started","turn_number":0}"#;

/// Grok prints the same typed error for a failure before the turn and one
/// during it, with no session id either way. The event log tells them apart,
/// and a turn that ran keeps its session, its spend and grok's reason.
#[tokio::test]
async fn a_grok_failure_keeps_its_session_exactly_when_a_turn_ran() {
    use hrafnar::harness::{SessionId, SessionStart};
    let sid = "grok-failed-session";
    let fresh = || SessionStart::Fresh {
        id: Some(SessionId::parse(sid).expect("id")),
    };
    let resume = || SessionStart::Resume(SessionId::parse(sid).expect("id"));
    let bare = r#"{"type":"error","message":"Rate limited"}"#;
    let billed = r#"{"type":"error","message":"balance exhausted","num_turns":49,"total_cost_usd":1.5,"usage":{"input_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":2,"output_tokens":3,"reasoning_tokens":1}}"#;
    let log = |events: &[&str]| events.join("\n");
    let ended = r#"{"type":"turn_ended","outcome":"error"}"#;
    let token = r#"{"type":"first_token"}"#;

    // Refused on its first request: a turn, but no model work and no bill.
    // Its torn update log is not a second diagnosis.
    let scratch = Scratch::new();
    let events = log(&[GROK_TURN_STARTED, ended]);
    let result = grok_run_logging(
        &scratch,
        fresh(),
        &[
            ("STUB_EVENTS", &events),
            ("STUB_OUT", bare),
            ("STUB_UPDATES", "{"),
        ],
    )
    .await;
    assert_eq!(result.session_id.as_deref(), Some(sid));
    let turn = result.output.expect("the turn ran");
    let stated = turn.outcome.stated_failure().expect("grok stated it");
    assert!(stated.contains("Rate limited"), "{stated}");
    assert_eq!(turn.outcome.unverified, None, "one diagnosis, grok's");
    assert_eq!(turn.model_evidence, None);
    let digest = result.digest.expect("digest");
    assert_eq!((digest.turns, digest.exit.code()), (None, Some(1)));

    // Died of the same error after 49 model calls.
    let scratch = Scratch::new();
    let events = log(&[GROK_TURN_STARTED, token, ended]);
    let result = grok_run_logging(
        &scratch,
        fresh(),
        &[("STUB_EVENTS", &events), ("STUB_OUT", billed)],
    )
    .await;
    assert_eq!(result.session_id.as_deref(), Some(sid));
    assert_eq!(result.served.cost_usd, Some(1.5));
    let digest = result.digest.expect("digest");
    assert_eq!(digest.turns, Some(49));
    assert_eq!(digest.usage.expect("usage").total_input, 7);
    assert!(
        result
            .output
            .expect("the turn ran")
            .model_evidence
            .is_some()
    );

    // The bill alone proves a turn where the log shows none.
    let scratch = Scratch::new();
    let result = grok_run_logging(&scratch, fresh(), &[("STUB_OUT", billed)]).await;
    assert_eq!(result.session_id.as_deref(), Some(sid));
    assert!(result.output.is_ok());

    // Killed mid-turn: nothing printed, and only the log shows the work. A
    // death is not woken for the background result it left.
    let scratch = Scratch::new();
    let events = log(&[GROK_TURN_STARTED, token]);
    let result = grok_run_logging(
        &scratch,
        fresh(),
        &[("STUB_EVENTS", &events), ("STUB_UPDATES", GROK_UNREAD)],
    )
    .await;
    assert_eq!(result.session_id.as_deref(), Some(sid));
    let turn = result.output.expect("the turn ran");
    assert!(turn.outcome.failed() && turn.outcome.stated.is_none());
    assert!(turn.model_evidence.is_some());
    assert!(!turn.text.contains("woken"), "{}", turn.text);

    // A turn whose result object is not one: hrafnar's diagnosis.
    let scratch = Scratch::new();
    let result = grok_run_logging(
        &scratch,
        fresh(),
        &[
            ("STUB_EVENTS", GROK_TURN_STARTED),
            ("STUB_OUT", r#"{"unexpected":"shape"}"#),
        ],
    )
    .await;
    assert_eq!(result.session_id.as_deref(), Some(sid));
    let outcome = result.output.expect("the turn ran").outcome;
    assert!(outcome.unverified.is_some() && outcome.stated.is_none());

    // Nor is one whose text cannot be read, and naming its session is proof
    // of the turn with no log at all.
    let scratch = Scratch::new();
    let unreadable = format!(r#"{{"text":null,"stopReason":"end_turn","sessionId":"{sid}"}}"#);
    let result = grok_run_logging(&scratch, fresh(), &[("STUB_OUT", &unreadable)]).await;
    assert_eq!(result.session_id.as_deref(), Some(sid));
    let outcome = result.output.expect("the turn ran").outcome;
    assert!(outcome.unverified.is_some() && !outcome.has_answer());

    // The session opened, and the model could not be set: no turn.
    let scratch = Scratch::new();
    let result = grok_run_logging(
        &scratch,
        fresh(),
        &[
            ("STUB_EVENTS", r#"{"type":"mcp_init_completed"}"#),
            ("STUB_OUT", bare),
        ],
    )
    .await;
    assert!(result.session_id.is_none());
    // Every sign was read whole and showed none: confirmed, a known zero,
    // and the process's exit kept.
    let summary = result.summary().expect("a spawned process has a digest");
    assert_eq!(summary.no_turn, Some(NoTurn::Confirmed));
    assert_eq!((summary.turns, summary.exit_code), (Some(0), Some(1)));
    assert!(summary.turn_error.is_none(), "the error is the row's own");
    let error = result.output.expect_err("no turn ran").to_string();
    assert!(error.contains("Rate limited"), "{error}");

    // A torn log line could have been the turn's start: no turn is seen,
    // but none is confirmed either.
    let torn = Scratch::new();
    let result = grok_run_logging(
        &torn,
        fresh(),
        &[("STUB_EVENTS", r#"{"type":"turn_sta"#), ("STUB_OUT", bare)],
    )
    .await;
    assert!(result.output.is_err());
    let summary = result.summary().expect("digest");
    assert_eq!(
        (summary.no_turn, summary.turns),
        (Some(NoTurn::Unknown), None)
    );

    // A resume whose log already holds a turn, and whose load closes it.
    let dir = scratch.root.join("grok-home/sessions/fixture").join(sid);
    std::fs::write(
        dir.join("events.jsonl"),
        format!("{GROK_TURN_STARTED}\n{token}\n"),
    )
    .expect("an earlier turn");
    let result = grok_run_logging(
        &scratch,
        resume(),
        &[
            (
                "STUB_EVENTS",
                r#"{"type":"turn_ended","outcome":"interrupted"}"#,
            ),
            ("STUB_OUT", bare),
        ],
    )
    .await;
    assert!(result.output.is_err(), "the earlier turn is not this run's");
    let summary = result.summary().expect("digest");
    assert_eq!(summary.no_turn, Some(NoTurn::Confirmed));
}

/// `--max-turns` reads `cancelled` in the result; the log of this process,
/// and not of an earlier one, makes it a turn limit.
#[tokio::test]
async fn grok_max_turns_is_a_turn_limit_only_for_the_process_that_hit_it() {
    use hrafnar::harness::{SessionId, SessionStart, StopKind};
    let scratch = Scratch::new();
    let sid = "grok-max-turns";
    let out = format!(r#"{{"text":"so far","stopReason":"cancelled","sessionId":"{sid}"}}"#);
    let hit = format!(
        "{GROK_TURN_STARTED}\n{}",
        r#"{"type":"turn_ended","outcome":"cancelled","cancellation_context":{"reason":"max_turns_reached","limit":1}}"#
    );
    for (events, kind, word) in [
        (hit.as_str(), StopKind::TurnLimit, "max_turns_reached"),
        // The next process logs nothing that explains its cancellation.
        ("", StopKind::Cancelled, "cancelled"),
    ] {
        let id = SessionId::parse(sid).expect("id");
        let start = if kind == StopKind::TurnLimit {
            SessionStart::Fresh { id: Some(id) }
        } else {
            SessionStart::Resume(id)
        };
        let result = grok_run_logging(
            &scratch,
            start,
            &[("STUB_EVENTS", events), ("STUB_OUT", &out)],
        )
        .await;
        let turn = result.output.expect("a turn");
        assert_eq!(turn.text, "so far");
        let stopped = turn.outcome.stopped.expect("stated stop");
        assert_eq!((stopped.kind, stopped.raw.as_str()), (kind, word));
    }

    // The log read is the minted session's: a result naming another session
    // is not explained by it.
    let result = grok_run_logging(
        &Scratch::new(),
        SessionStart::Fresh {
            id: Some(SessionId::parse("grok-minted").expect("id")),
        },
        &[("STUB_EVENTS", &hit), ("STUB_OUT", &out)],
    )
    .await;
    assert_eq!(result.session_id.as_deref(), Some(sid));
    let outcome = result.output.expect("a turn").outcome;
    assert_eq!(outcome.stopped.expect("stop").kind, StopKind::Cancelled);
}

/// A signal to hrafnar ends grok through its keeper, with nothing printed: an
/// interruption of a turn that ran, and no session where none did.
#[tokio::test]
async fn a_signalled_silent_grok_is_interrupted_only_if_its_turn_ran() {
    use hrafnar::harness::{SessionId, SessionStart};
    for ran in [true, false] {
        let scratch = Scratch::new();
        let hold = scratch.root.join("release");
        let (launch, runtime) = grok_logging(
            &scratch,
            SessionStart::Fresh {
                id: Some(SessionId::parse("grok-signalled").expect("id")),
            },
            &[
                ("STUB_EVENTS", if ran { GROK_TURN_STARTED } else { "" }),
                ("STUB_HOLD", hold.to_str().expect("path")),
            ],
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        let signal = async {
            rx.await.expect("launched");
            runtime.lifecycle.request_stop();
            std::fs::write(&hold, "go").expect("release");
        };
        let (result, ()) = tokio::join!(invoke(launch, Some(tx), &runtime, None), signal);
        assert_eq!(result.session_id.is_some(), ran);
        match result.output {
            Ok(turn) => {
                assert!(ran && turn.outcome.interrupted());
                assert!(turn.text.contains("interrupted"), "{}", turn.text);
            }
            Err(error) => {
                assert!(!ran);
                assert!(error.to_string().contains("not started"), "{error}");
            }
        }
    }
}

/// A wake that fails under way is how the run ended: its reason and exit, the
/// spend of both turns, and the first turn's text marked as earlier. One that
/// never started leaves the first turn's answer, unverified.
#[tokio::test]
async fn a_failed_grok_wake_is_the_runs_outcome_exactly_when_it_ran() {
    use hrafnar::harness::{HarnessResult, SessionId, SessionStart};
    const USAGE: &str = r#""usage":{"input_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":3,"reasoning_tokens":0}"#;
    const MARK: &str = "(written before that wake-up)";
    async fn run(wake: &str, wake_events: &str) -> HarnessResult {
        let first = format!(
            r#"{{"text":"the report so far","stopReason":"end_turn","sessionId":"grok-wake","num_turns":2,{USAGE}}}"#
        );
        let result = grok_run_logging(
            &Scratch::new(),
            SessionStart::Fresh {
                id: Some(SessionId::parse("grok-wake").expect("id")),
            },
            &[
                ("STUB_EVENTS", GROK_TURN_STARTED),
                ("STUB_UPDATES", GROK_UNREAD),
                ("STUB_OUT", &first),
                ("STUB_EXIT", "0"),
                ("STUB_WAKE", wake),
                ("STUB_WAKE_EVENTS", wake_events),
            ],
        )
        .await;
        assert_eq!(result.session_id.as_deref(), Some("grok-wake"));
        result
    }

    let billed =
        format!(r#"{{"type":"error","message":"balance exhausted","num_turns":1,{USAGE}}}"#);
    let result = run(&billed, GROK_TURN_STARTED).await;
    let turn = result.output.expect("both turns ran");
    let stated = turn.outcome.stated_failure().expect("the wake's reason");
    assert!(stated.contains("balance exhausted"), "{stated}");
    let (_, before) = turn.text.split_once(MARK).expect("marked");
    assert!(before.contains("the report so far"), "{}", turn.text);
    let digest = result.digest.expect("digest");
    assert_eq!((digest.turns, digest.exit.code()), (Some(3), Some(1)));
    assert_eq!(digest.usage.expect("both known").total_input, 10);

    // Died printing nothing: its spend, and so the run's, is unknown.
    let result = run("silent", GROK_TURN_STARTED).await;
    let turn = result.output.expect("both turns ran");
    assert!(!turn.outcome.has_answer() && turn.outcome.stated.is_none());
    assert!(turn.text.contains(MARK), "{}", turn.text);
    let digest = result.digest.expect("digest");
    assert_eq!((digest.turns, digest.usage), (None, None));

    // A wake refused for a missing login, in grok's own words: the earlier
    // answer stands, so the run is not blocked.
    let result = run(&grok_missing_login(), "").await;
    assert_eq!(result.blocked, None);
    let turn = result.output.expect("the first turn stands");
    assert!(turn.outcome.has_answer() && turn.outcome.failed());
    assert!(
        turn.outcome
            .unverified
            .is_some_and(|why| why.contains("Not signed in"))
    );
    assert_eq!(turn.text, "the report so far", "no wake ran to speak of");
}

/// What grok's headless mode prints on stdout for a missing login when stdin
/// is not a terminal (grok-build `headless.rs`, `auth_required_message`).
fn grok_missing_login() -> String {
    serde_json::json!({
        "type": "error",
        "message": "Not signed in. To authenticate without a browser, run:\n  grok login --device-code\n\nAlternatively, set the XAI_API_KEY environment variable or run `grok login` on a machine with a browser.",
    })
    .to_string()
}

/// grok without a login refuses before any turn: no session, and the run is
/// blocked on auth in grok's words. A rate limit printed in the same typed
/// error is not.
#[tokio::test]
async fn a_grok_without_a_login_is_blocked_on_auth_before_any_turn() {
    use hrafnar::harness::{BlockKind, SessionId, SessionStart};
    let fresh = || SessionStart::Fresh {
        id: Some(SessionId::parse("grok-logged-out").expect("id")),
    };
    let refusal = grok_missing_login();
    let result = grok_run_logging(&Scratch::new(), fresh(), &[("STUB_OUT", &refusal)]).await;
    assert!(result.output.is_err() && result.session_id.is_none());
    let blocked = result.blocked.as_ref().expect("blocked");
    assert_eq!(blocked.kind, BlockKind::Auth);
    assert!(
        blocked.text.starts_with("Not signed in. To authenticate"),
        "{}",
        blocked.text
    );
    assert_eq!(blocked.reset, None);
    let summary = result.summary().expect("digest");
    assert_eq!(summary.no_turn, Some(NoTurn::Confirmed));

    let limited = r#"{"type":"error","message":"Rate limited"}"#;
    let result = grok_run_logging(&Scratch::new(), fresh(), &[("STUB_OUT", limited)]).await;
    assert!(result.output.is_err());
    assert_eq!(result.blocked, None);
}

#[tokio::test]
async fn grok_invalid_home_is_refused_before_even_a_read_only_launch() {
    use hrafnar::harness::SessionStart;
    let scratch = Scratch::new();
    let mut runtime = fast_runtime(&scratch);
    runtime
        .commands
        .set(Harness::Grok, version_only(&scratch, Harness::Grok));
    let result = invoke(
        LaunchSpec {
            harness: Harness::Grok,
            start: SessionStart::Fresh { id: None },
            settings: fixture_settings(
                Harness::Grok,
                hrafnar::config::Profile {
                    env: Some(BTreeMap::from([(
                        "GROK_HOME".into(),
                        "relative-home".into(),
                    )])),
                    ..Default::default()
                },
            ),
            prompt: "test".into(),
            root: scratch.project(),
        },
        None,
        &runtime,
        None,
    )
    .await;
    assert!(
        result
            .output
            .expect_err("invalid home")
            .to_string()
            .contains("relative")
    );
    assert!(result.session_id.is_none());
    assert!(result.grok_trust.is_none());
    assert_eq!(
        result
            .permissions
            .expect("requested permissions")
            .selector(),
        Some("read-only")
    );
}

/// One fixture per wire protocol, sharing only process observation/transport.
/// Every adapter still builds its entire argv and permission plan in invoke.
fn protocol_fixture(
    scratch: &Scratch,
    harness: Harness,
    resume: bool,
    level: Option<hrafnar::config::SandboxLevel>,
    mode: &str,
) -> (hrafnar::harness::LaunchSpec, Rig) {
    let protocol = match harness {
        Harness::Codex => {
            r#"
printf '%s\n' '{"type":"thread.started","thread_id":"01920000-0000-7000-8000-000000000001"}'
[ "$STUB_MODE" != death ] || exit 7
printf '%s' 'fixture answer' > "$out"
"#
        }
        Harness::Claude => {
            r#"
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$sid"
[ "$STUB_MODE" != death ] || exit 7
printf '{"type":"result","is_error":false,"result":"fixture answer","session_id":"%s","num_turns":1}\n' "$sid"
"#
        }
        // maki's stream is claude's shape, but only `end_turn` is an answer.
        Harness::Maki => {
            r#"
printf '{"type":"system","subtype":"init","session_id":"%s","model":"m"}\n' "$sid"
[ "$STUB_MODE" != death ] || exit 7
printf '{"type":"result","subtype":"success","is_error":false,"result":"fixture answer","stop_reason":"end_turn","session_id":"%s","num_turns":1,"total_cost_usd":0.0}\n' "$sid"
"#
        }
        // Grok has a single result, not an init stream: what establishes a turn
        // before that is `turn_started` in its event log.
        Harness::Grok => {
            r#"
mkdir -p "$GROK_HOME/sessions/fixture/$sid"
printf '%s\n' '{"type":"turn_started"}' >> "$GROK_HOME/sessions/fixture/$sid/events.jsonl"
[ "$STUB_MODE" != death ] || exit 7
: > "$GROK_HOME/sessions/fixture/$sid/updates.jsonl"
printf '{"text":"fixture answer","stopReason":"end_turn","sessionId":"%s","numTurns":1}\n' "$sid"
"#
        }
        // agy picks a fresh conversation's id itself and names it in `init`;
        // the prompt arrives as one stream-json line on stdin.
        Harness::Agy => {
            r#"
[ -n "$sid" ] || sid=01920000-0000-7000-8000-000000000001
printf '%s\n' "$AGY_CLI_DISABLE_AUTO_UPDATE" > "$STUB_DIR/auto-update-off"
# A continuation starts slowly: a SIGINT before its init, with the default
# disposition, kills it silently, as one in agy's first moments does.
if [ "$STUB_MODE" = denied-then-await ] && [ -f "$STUB_DIR/denied-once" ]; then sleep 0.3; fi
# agy's answer to SIGINT mid-turn: the interrupted result, exit 1. Its
# handler is in place by `init`.
interrupted() {
    printf '{"event":"result","result":{"conversation_id":"%s","status":"ERROR","error":"interrupted","finished_reason":"interrupted","response":"partial","usage":{"input_tokens":5,"output_tokens":3}}}\n' "$sid"
    printf 'error: interrupted\n' >&2
    exit 1
}
case "$STUB_MODE" in
    await-interrupt|denied-then-await) trap interrupted INT ;;
    quota-db|stall|quiet-tool) trap interrupted TERM ;;
esac
# agy without a login, in agy 1.6.1's words: refused on stderr before
# `init`, nothing on stdout. `denied-then-logged-out` is refused so on the
# continuation after a denial.
if [ "$STUB_MODE" = logged-out ] || { [ "$STUB_MODE" = denied-then-logged-out ] && [ -f "$STUB_DIR/denied-once" ]; }; then
    printf '%s\n' "Error: authentication required. Run 'agy' to log in, then retry." 'error: authentication failed or timed out' >&2
    exit 1
fi
printf '{"event":"init","conversation_id":"%s","init":{}}\n' "$sid"
if [ "$STUB_MODE" = quota-db ]; then
    printf '%s' "$sid" > "$STUB_DIR/quota-db-sid"
    : > "$STUB_DIR/quota-db-ready"
    while :; do sleep 0.05; done
fi
if [ "$STUB_MODE" = stall ]; then
    mkdir -p "$HOME/.gemini/antigravity-cli/log"
    printf '%s\n' 'agent executor error: RESOURCE_EXHAUSTED (code 429)' >&2
    i=0
    while :; do
        i=$((i + 1))
        printf '{"event":"step_update","step_update":{"conversation_id":"%s","step_index":%s,"state":"DONE","step_type":"system_message"}}\n' "$sid" "$i"
        printf '%s\n' fetchAvailableModels loadCodeAssist >> "$HOME/.gemini/antigravity-cli/log/cli.log"
        sleep 0.05
    done
fi
if [ "$STUB_MODE" = quiet-tool ]; then
    printf '{"event":"step_update","step_update":{"conversation_id":"%s","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"run_command"}}\n' "$sid"
    sleep 1
    printf '{"event":"step_update","step_update":{"conversation_id":"%s","step_index":1,"state":"DONE","step_type":"tool","tool_name":"run_command"}}\n' "$sid"
fi
# Out of quota mid-turn, as agy 1.6.1 recorded it: the result's error, the
# payload on stderr, exit 3.
if [ "$STUB_MODE" = quota ]; then
    printf '{"event":"result","result":{"conversation_id":"%s","status":"ERROR","error":"Individual quota reached.","finished_reason":"error"}}\n' "$sid"
    printf '%s\n' 'AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h50m40s.","status":"RESOURCE_EXHAUSTED","error_code":429,"code_kind":"http","retryable":true,"error_id":"c91a9221"}' >&2
    exit 3
fi
[ "$STUB_MODE" != death ] || exit 7
logs="$HOME/.gemini/antigravity-cli/brain/$sid/.system_generated/logs"
mkdir -p "$logs"
printf '{"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"turn"}\n' >> "$logs/transcript_full.jsonl"
cat "$STUB_DIR/prompt" >> "$STUB_DIR/prompts"
if { [ "$STUB_MODE" = denied ] || [ "$STUB_MODE" = denied-then-await ] || [ "$STUB_MODE" = denied-then-logged-out ]; } && [ ! -f "$STUB_DIR/denied-once" ]; then
    : > "$STUB_DIR/denied-once"
    printf '{"event":"step_update","step_update":{"conversation_id":"%s","step_index":1,"state":"DONE","step_type":"tool","tool_name":"edit_file","tool_info":{"name":"edit_file","parameters":{"Path":"/outside/file.txt"}}}}\n' "$sid"
    printf '{"event":"result","result":{"conversation_id":"%s","status":"SUCCESS","response":"","num_turns":1,"denied_actions":[{"action":"write_file","display_name":"Edit"}]}}\n' "$sid"
    : > "$STUB_DIR/cut-done"
    exit 0
fi
case "$STUB_MODE" in
    await-interrupt|denied-then-await) while :; do sleep 0.05; done ;;
esac
[ "$STUB_MODE" != always-denied ] || {
    printf '{"event":"result","result":{"conversation_id":"%s","status":"SUCCESS","response":"","num_turns":1,"denied_actions":[{"action":"command","display_name":"Bash"}]}}\n' "$sid"
    exit 0
}
printf '{"event":"step_update","step_update":{"conversation_id":"%s","step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"fixture answer","usage":{"input_tokens":3,"output_tokens":2,"cache_read_tokens":1}}}\n' "$sid"
printf '{"event":"result","result":{"conversation_id":"%s","status":"SUCCESS","response":"fixture answer","num_turns":1,"usage":{"input_tokens":3,"output_tokens":2,"cache_read_tokens":1}}}\n' "$sid"
"#
        }
    };
    let answer = if mode == "quota-db" {
        "if [ \"$1\" = --version ]; then echo 1.6.1; exit 0; fi".to_owned()
    } else {
        version::answer(harness)
    };
    let script = scratch.write_stub(&format!(
        r#"
[ "$1" = 'prefix with spaces' ] || exit 81
shift
[ "$1" != --version ] || echo probed >> "$STUB_DIR/version-probes"
{answer}
printf '%s\n' "$@" > "$STUB_DIR/argv"
printf '%s\n' "$PWD" > "$STUB_DIR/pwd"
pwd > "$STUB_DIR/cwd"
printf '%s\n' "$$" > "$STUB_DIR/child-pid"
out= prompt= sid=
prev=
for a in "$@"; do
    case "$prev" in
        -o) [ -z "$out" ] || exit 82; out=$a ;;
        --prompt-file) [ -z "$prompt" ] || exit 83; prompt=$a ;;
        --session-id|--resume|--conversation) sid=$a ;;
    esac
    prev=$a
done
if [ -n "$prompt" ]; then cat "$prompt" > "$STUB_DIR/prompt"; else cat > "$STUB_DIR/prompt"; fi
if [ "$STUB_MODE" = barrier ]; then
    n=0
    while [ ! -f "$STUB_DIR/release" ]; do
        n=$((n+1)); [ "$n" -lt "$STUB_BARRIER_POLLS" ] || exit 84
        sleep "$STUB_BARRIER_BEAT"
    done
fi
{protocol}
"#
    ));
    let mut runtime = fast_runtime(scratch);
    runtime.commands.set(
        harness,
        HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: vec![script, "prefix with spaces".into()],
        },
    );
    let external = scratch.root.join("external root");
    std::fs::create_dir_all(&external).expect("external root");
    // A separate automatic derivation input, independent of configured roots
    // and ambient HOME/CARGO_TARGET_DIR. Keep its native target observable.
    let automatic = scratch.root.join("automatic target");
    std::fs::create_dir_all(&automatic).expect("automatic target");
    std::os::unix::fs::symlink(
        std::fs::canonicalize(&automatic).expect("native target"),
        scratch.project().join("target"),
    )
    .expect("project target symlink");
    let mut env = BTreeMap::from([
        (
            "STUB_DIR".into(),
            scratch.root.to_string_lossy().into_owned(),
        ),
        (
            "CODEX_HOME".into(),
            scratch.codex_home().to_string_lossy().into_owned(),
        ),
        (
            "GROK_HOME".into(),
            std::fs::canonicalize(&scratch.root)
                .expect("native scratch path")
                .join("grok-home")
                .to_string_lossy()
                .into_owned(),
        ),
        ("STUB_MODE".into(), mode.into()),
        ("STUB_BARRIER_POLLS".into(), "1000".into()),
        ("STUB_BARRIER_BEAT".into(), "0.01".into()),
        ("PWD".into(), "/wrong-profile-pwd".into()),
    ]);
    // agy keeps its conversations under HOME, and the stub writes one.
    if harness == Harness::Agy {
        env.insert(
            "HOME".into(),
            scratch.root.join("agy-home").to_string_lossy().into_owned(),
        );
    }
    let config = match harness {
        Harness::Codex if mode != "derived" => vec![
            "model=\"raw-model\"".into(),
            "model_reasoning_effort=\"low\"".into(),
            "sandbox_workspace_write.network_access=false".into(),
            format!(
                "sandbox_workspace_write.writable_roots={}",
                toml::Value::Array(vec![toml::Value::String(
                    external.to_string_lossy().into_owned()
                )])
            ),
        ],
        Harness::Codex | Harness::Claude | Harness::Grok | Harness::Maki | Harness::Agy => {
            Vec::new()
        }
    };
    // maki refuses an effort it cannot honour, and a launch carrying one never
    // starts; every other adapter renders the profile's.
    // agy fuses the effort into its model id and offers three models.
    let effort = match harness {
        Harness::Maki | Harness::Agy => None,
        Harness::Codex | Harness::Claude | Harness::Grok => Some("high".into()),
    };
    let model = match harness {
        Harness::Agy => "gemini-4-neon-medium",
        Harness::Codex | Harness::Claude | Harness::Grok | Harness::Maki => "chosen-model",
    };
    let launch = hrafnar::harness::LaunchSpec {
        harness,
        start: if resume {
            hrafnar::harness::SessionStart::Resume(
                hrafnar::harness::SessionId::parse(STUB_SESSION).expect("id"),
            )
        } else {
            hrafnar::harness::SessionStart::Fresh { id: None }
        },
        settings: fixture_settings(
            harness,
            hrafnar::config::Profile {
                model: Some(model.into()),
                effort,
                sandbox: level,
                env: Some(env),
                config,
                writable_roots: vec![external.to_string_lossy().into_owned()],
                prompt_cache_ttl: None,
                context_window: hrafnar::harness::ContextWindow::honoured_by(harness)
                    .then(|| hrafnar::harness::ContextWindow::new(400_000)),
                claudemd: None,
            },
        ),
        prompt: "prompt with spaces\nand a second line".into(),
        root: scratch.project(),
    };
    (launch, runtime)
}

fn observed_args(scratch: &Scratch) -> Vec<String> {
    std::fs::read_to_string(scratch.root.join("argv"))
        .expect("argv")
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Normalize only nondeterministic transport values, preserving every flag,
/// argument boundary, duplication and precedence position in the oracle.
fn normalized_args(scratch: &Scratch, result: &HarnessResult) -> Vec<String> {
    let mut args = observed_args(scratch);
    let mut previous = String::new();
    for arg in &mut args {
        let flag = arg.clone();
        if previous == "-o" || previous == "--prompt-file" {
            assert!(!Path::new(arg).exists(), "transport file removed on return");
            *arg = "<file>".into();
        } else if previous == "--session-id"
            || previous == "--resume"
            || previous == "--conversation"
        {
            assert_eq!(Some(arg.as_str()), result.session_id.as_deref());
            *arg = "<session>".into();
        }
        previous = flag;
    }
    args
}

#[tokio::test]
async fn codex_launch_argv_table_covers_permissions_overrides_and_resume_output() {
    use hrafnar::config::SandboxLevel;
    for requested in std::iter::once(None).chain(SandboxLevel::NAMED.into_iter().map(Some)) {
        let level = requested.clone().unwrap_or_default();
        for resume in [false, true] {
            let scratch = Scratch::new();
            let (launch, runtime) = protocol_fixture(
                &scratch,
                Harness::Codex,
                resume,
                requested.clone(),
                "answer",
            );
            assert!(
                launch.settings.origin().is_some(),
                "fixture selects a real profile"
            );
            let result = invoke(launch, None, &runtime, None).await;
            if resume {
                assert_eq!(result.session_id.as_deref(), Some(STUB_SESSION));
            }
            assert_eq!(result.output.as_ref().expect("turn").text, "fixture answer");
            assert_eq!(result.model.as_deref(), Some("chosen-model"));
            assert_eq!(result.effort.as_deref(), Some("low"));
            assert_eq!(
                result.permissions.as_ref().and_then(|p| p.selector()),
                Some(level.as_str())
            );
            let external = scratch
                .root
                .join("external root")
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                result.writable_roots.as_slice(),
                std::slice::from_ref(&external)
            );
            let mut expected: Vec<String> = [
                "exec",
                "--skip-git-repo-check",
                "-c",
                "approval_policy=\"never\"",
                "--ignore-rules",
                "--ignore-user-config",
                "-c",
                "model_reasoning_summary=\"detailed\"",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            match level {
                SandboxLevel::ReadOnly => expected.extend(
                    [
                        "-c",
                        "permissions.hrafnar-read-only.extends=\":read-only\"",
                        "-c",
                        "permissions.hrafnar-read-only.network.enabled=true",
                        "-c",
                        "default_permissions=\"hrafnar-read-only\"",
                    ]
                    .into_iter()
                    .map(str::to_owned),
                ),
                SandboxLevel::WorkspaceWrite | SandboxLevel::DangerFullAccess => {
                    expected.extend(["--sandbox".into(), level.as_str().into()]);
                }
                SandboxLevel::Custom(_) => panic!("named levels only"),
            }
            expected.extend(
                [
                    "-m",
                    "chosen-model",
                    "-c",
                    "model_reasoning_effort=\"high\"",
                ]
                .into_iter()
                .map(str::to_owned),
            );
            // The generated effective roots and original raw override both reach
            // the process. The independent literal pins their order/spelling.
            let roots = format!("sandbox_workspace_write.writable_roots=[\"{external}\"]");
            expected.extend(["-c".into(), roots]);
            if level == SandboxLevel::WorkspaceWrite {
                expected.extend([
                    "-c".into(),
                    "sandbox_workspace_write.network_access=true".into(),
                ]);
            }
            // The profile's context window, on the fresh run and the resume.
            expected.extend(["-c".into(), "model_context_window=400000".into()]);
            expected.extend(
                [
                    "-c",
                    "model=\"raw-model\"",
                    "-c",
                    "model_reasoning_effort=\"low\"",
                    "-c",
                    "sandbox_workspace_write.network_access=false",
                ]
                .into_iter()
                .map(str::to_owned),
            );
            expected.extend([
                "-c".into(),
                format!(
                    "sandbox_workspace_write.writable_roots={}",
                    toml::Value::Array(vec![toml::Value::String(external)])
                ),
            ]);
            if resume {
                expected.extend([
                    "-C".into(),
                    scratch.project().to_string_lossy().into_owned(),
                    "resume".into(),
                    STUB_SESSION.into(),
                ]);
            }
            // `-` last: the prompt is read from stdin as codex is told to,
            // with no "Reading prompt from stdin..." notice before an error.
            expected.extend(
                ["--json", "-o", "<file>", "-"]
                    .into_iter()
                    .map(str::to_owned),
            );
            assert_eq!(
                normalized_args(&scratch, &result),
                expected,
                "{level:?} resume={resume}"
            );
            assert_eq!(
                std::fs::read_to_string(scratch.root.join("prompt")).expect("prompt"),
                "prompt with spaces\nand a second line"
            );
        }
    }
}

#[tokio::test]
async fn claude_launch_argv_table_keeps_permissions_and_session_modes_explicit() {
    for requested in
        std::iter::once(None).chain(hrafnar::config::SandboxLevel::NAMED.into_iter().map(Some))
    {
        for resume in [false, true] {
            let scratch = Scratch::new();
            let (launch, runtime) = protocol_fixture(
                &scratch,
                Harness::Claude,
                resume,
                requested.clone(),
                "answer",
            );
            let result = invoke(launch, None, &runtime, None).await;
            if resume {
                assert_eq!(result.session_id.as_deref(), Some(STUB_SESSION));
            }
            assert_eq!(result.output.as_ref().expect("turn").text, "fixture answer");
            assert_eq!(result.model.as_deref(), Some("chosen-model"));
            assert_eq!(result.effort.as_deref(), Some("high"));
            assert_eq!(result.permissions.as_ref().and_then(|p| p.selector()), None);
            assert!(result.writable_roots.is_empty());
            let expected: Vec<_> = [
                if resume { "--resume" } else { "--session-id" },
                "<session>",
                "--print",
                "--permission-mode",
                "dontAsk",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "chosen-model",
                "--effort",
                "high",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            let mut args = normalized_args(&scratch, &result);
            // Last, hrafnar's caller hook (`app::hook`): this attempt's run,
            // exec form, on every claude start.
            let settings: serde_json::Value =
                serde_json::from_str(&args.pop().expect("settings")).expect("settings json");
            assert_eq!(args.pop().as_deref(), Some("--settings"));
            let group = &settings["hooks"]["PreToolUse"][0];
            assert_eq!(group["matcher"], "Bash");
            let hook_args = &group["hooks"][0]["args"];
            assert_eq!(hook_args[0], "hook");
            assert_eq!(hook_args[1], "claude-pretooluse");
            assert_eq!(hook_args[2], "--run");
            assert_eq!(
                hook_args[3].as_str(),
                result
                    .run_id
                    .as_ref()
                    .map(hrafnar::sessions::handoff::RunId::as_str)
            );
            assert_eq!(hook_args[4], "--data");
            assert_eq!(args, expected);
            assert_eq!(
                std::fs::read_to_string(scratch.root.join("prompt")).expect("prompt"),
                "prompt with spaces\nand a second line"
            );
        }
    }
}

#[tokio::test]
async fn maki_launch_argv_table_carries_no_permission_or_effort_flags() {
    for requested in
        std::iter::once(None).chain(hrafnar::config::SandboxLevel::NAMED.into_iter().map(Some))
    {
        for resume in [false, true] {
            let scratch = Scratch::new();
            let (launch, runtime) =
                protocol_fixture(&scratch, Harness::Maki, resume, requested.clone(), "answer");
            let result = invoke(launch, None, &runtime, None).await;
            if resume {
                assert_eq!(result.session_id.as_deref(), Some(STUB_SESSION));
            }
            assert_eq!(result.output.as_ref().expect("turn").text, "fixture answer");
            assert_eq!(result.model.as_deref(), Some("chosen-model"));
            assert_eq!(result.effort, None);
            assert_eq!(result.permissions.as_ref().and_then(|p| p.selector()), None);
            assert!(result.writable_roots.is_empty());
            assert_eq!(
                result.served,
                hrafnar::harness::Served::default(),
                "an unpriced zero and the requested model are not served facts"
            );
            let expected: Vec<_> = [
                if resume { "--resume" } else { "--session-id" },
                "<session>",
                "-p",
                "--output-format",
                "stream-json",
                "--model",
                "chosen-model",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            assert_eq!(normalized_args(&scratch, &result), expected);
            assert_eq!(
                std::fs::read_to_string(scratch.root.join("prompt")).expect("prompt"),
                "prompt with spaces\nand a second line"
            );
        }
    }
}

/// A turn agy cuts short on a denial is continued on the same session with a
/// message naming the refused call; the answer stands, never as a clean one.
/// A model that keeps being refused fails the run at the cap.
#[tokio::test]
async fn agy_continues_a_turn_cut_short_on_a_denial_and_reports_it() {
    for resume in [false, true] {
        let scratch = Scratch::new();
        let (launch, runtime) = protocol_fixture(&scratch, Harness::Agy, resume, None, "denied");
        let home = scratch.root.join("agy-home/.gemini/antigravity-cli");
        let transcript = home
            .join("brain")
            .join(STUB_SESSION)
            .join(".system_generated/logs/transcript_full.jsonl");
        let earlier = "{\"earlier\":true}\n";
        if resume {
            std::fs::create_dir_all(transcript.parent().expect("logs")).expect("logs");
            std::fs::write(&transcript, earlier).expect("earlier turn");
        }
        let result = invoke(launch, None, &runtime, None).await;
        assert_eq!(result.session_id.as_deref(), Some(STUB_SESSION));
        // Both processes' records are this one run's, and nothing before it.
        assert_eq!(result.harness_home.as_deref(), Some(home.as_path()));
        let span = result.transcript_span.as_ref().expect("a sealed span");
        let bytes = std::fs::read(&transcript).expect("transcript");
        assert_eq!(span.path.as_path(), transcript);
        assert_eq!(span.start, if resume { earlier.len() as u64 } else { 0 });
        assert_eq!(span.end, bytes.len() as u64);
        assert!(span.verifies(&bytes));
        let turn = result.output.as_ref().expect("turn");
        assert!(
            turn.outcome.has_answer() && !turn.outcome.failed(),
            "{turn:?}"
        );
        assert!(
            turn.text.starts_with("(agy refused 1 tool call;"),
            "{}",
            turn.text
        );
        assert!(turn.text.ends_with("fixture answer"), "{}", turn.text);
        let digest = result.digest.as_ref().expect("digest");
        assert_eq!(digest.turns, Some(2));
        assert_eq!(digest.denials.count, 1);
        assert_eq!(digest.denials.continued, 1);
        let prompts = std::fs::read_to_string(scratch.root.join("prompts")).expect("prompts");
        let lines: Vec<&str> = prompts.lines().collect();
        assert_eq!(lines.len(), 2, "{prompts}");
        assert!(lines[1].contains("edit_file"), "{}", lines[1]);
        assert!(lines[1].contains("/outside/file.txt"), "{}", lines[1]);
        assert!(lines[1].contains("Do not retry"), "{}", lines[1]);
        let argv = std::fs::read_to_string(scratch.root.join("argv")).expect("argv");
        assert!(
            argv.contains(&format!("--conversation\n{STUB_SESSION}\n")),
            "{argv}"
        );
    }

    let scratch = Scratch::new();
    let (launch, runtime) = protocol_fixture(&scratch, Harness::Agy, false, None, "always-denied");
    let result = invoke(launch, None, &runtime, None).await;
    let turn = result.output.as_ref().expect("turn");
    assert!(turn.outcome.failed());
    let stated = turn.outcome.stated_failure().expect("the last denial");
    assert!(
        stated.contains("permission denial: command (Bash)"),
        "{stated}"
    );
    assert!(stated.contains("stops there"), "{stated}");
    let digest = result.digest.as_ref().expect("digest");
    assert_eq!(digest.denials.count, 6);
    assert_eq!(digest.denials.continued, 5);
    assert_eq!(digest.turns, Some(6));
}

/// agy refused before `init`, its reason on stderr and nothing on stdout:
/// no turn, confirmed, with the process's exit and stderr kept for the
/// record, and the reason in the error, never as a stated turn failure.
#[tokio::test]
async fn an_agy_refused_before_init_records_a_confirmed_no_turn_digest() {
    let scratch = Scratch::new();
    let (launch, runtime) = protocol_fixture(&scratch, Harness::Agy, false, None, "logged-out");
    let result = invoke(launch, None, &runtime, None).await;
    let error = result.output.as_ref().expect_err("no turn").to_string();
    assert!(error.contains("agy did not start a turn"), "{error}");
    assert!(error.contains("authentication required"), "{error}");
    assert!(result.session_id.is_none());
    let summary = result.summary().expect("a spawned process has a digest");
    assert_eq!(summary.no_turn, Some(NoTurn::Confirmed));
    assert_eq!((summary.turns, summary.exit_code), (Some(0), Some(1)));
    assert!(summary.usage_unreported && !summary.captured);
    assert!(summary.turn_error.is_none());
    assert_eq!(
        summary.stderr.as_deref(),
        Some(
            "Error: authentication required. Run 'agy' to log in, then retry.\n\
             error: authentication failed or timed out"
        )
    );
    let row = serde_json::to_value(&summary).expect("serializes");
    assert_eq!(row["no_turn"], "confirmed");
    let blocked = result.blocked.as_ref().expect("blocked");
    assert_eq!(blocked.kind, hrafnar::harness::BlockKind::Auth);
    assert_eq!(
        blocked.text,
        "Error: authentication required. Run 'agy' to log in, then retry."
    );
}

/// agy out of quota mid-turn: the turn's stated failure as before, and the
/// run blocked on quota with agy's text and a reset estimated from its
/// duration, anchored when hrafnar read the line.
#[tokio::test]
async fn an_agy_quota_refusal_is_blocked_with_an_estimated_reset() {
    use hrafnar::harness::{Basis, BlockKind};
    let scratch = Scratch::new();
    let (launch, runtime) = protocol_fixture(&scratch, Harness::Agy, false, None, "quota");
    let before = hrafnar::harness::now_epoch_secs();
    let result = invoke(launch, None, &runtime, None).await;
    let after = hrafnar::harness::now_epoch_secs();
    let turn = result.output.as_ref().expect("a turn ran");
    assert!(!turn.outcome.has_answer());
    assert!(result.session_id.is_some());
    let blocked = result.blocked.as_ref().expect("blocked");
    assert_eq!(blocked.kind, BlockKind::Quota);
    assert!(
        blocked.text.contains("Individual quota reached."),
        "{}",
        blocked.text
    );
    let reset = blocked.reset.expect("a duration was printed");
    assert_eq!(reset.basis, Basis::Estimated);
    let secs = 2 * 3600 + 50 * 60 + 40;
    assert!(
        (before + secs..=after + secs).contains(&reset.at),
        "{} not in {before}..{after} + {secs}",
        reset.at
    );
}

/// An executor refusal persisted only in agy's conversation database.
#[tokio::test]
async fn an_agy_quota_database_refusal_ends_the_hung_process() {
    use hrafnar::harness::{Basis, BlockKind, Termination, WatchdogTermination};
    use prost::encoding::{bytes, uint64};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let scratch = Scratch::new();
    let (launch, runtime) = protocol_fixture(&scratch, Harness::Agy, false, None, "quota-db");
    let publish = async {
        while !scratch.root.join("quota-db-ready").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let sid = std::fs::read_to_string(scratch.root.join("quota-db-sid")).expect("agy id");
        let dir = scratch
            .root
            .join("agy-home/.gemini/antigravity-cli/conversations");
        std::fs::create_dir_all(&dir).expect("conversation directory");
        let db = rusqlite::Connection::open(dir.join(format!("{sid}.db"))).expect("database");
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER,
                 status INTEGER, step_format INTEGER, step_payload BLOB);",
        )
        .expect("schema");
        db.execute(
            "INSERT INTO trajectory_meta VALUES ('trajectory', ?1)",
            [&sid],
        )
        .expect("metadata");

        let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock");
        let mut stamp = Vec::new();
        uint64::encode(1, &now.as_secs(), &mut stamp);
        uint64::encode(2, &u64::from(now.subsec_nanos()), &mut stamp);
        let mut reference = Vec::new();
        bytes::encode(1, &b"trajectory".to_vec(), &mut reference);
        uint64::encode(2, &79, &mut reference);
        bytes::encode(4, &sid.into_bytes(), &mut reference);
        let mut metadata = Vec::new();
        bytes::encode(1, &stamp, &mut metadata);
        bytes::encode(20, &reference, &mut metadata);
        let mut status = Vec::new();
        let error = b"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 2h32m11s.";
        bytes::encode(2, &error.to_vec(), &mut status);
        uint64::encode(7, &429, &mut status);
        let mut provider_error = Vec::new();
        bytes::encode(3, &status, &mut provider_error);
        let mut step = Vec::new();
        uint64::encode(1, &17, &mut step);
        uint64::encode(4, &3, &mut step);
        bytes::encode(5, &metadata, &mut step);
        bytes::encode(24, &provider_error, &mut step);
        db.execute("INSERT INTO steps VALUES (79, 17, 3, 0, ?1)", [&step])
            .expect("refusal");
        (db, now.as_secs())
    };
    // Keep the writer open, so the refusal lives in the WAL when observed.
    let (result, (_db, created)) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(invoke(launch, None, &runtime, None), publish)
    })
    .await
    .expect("agy was reaped within seconds of publication");
    let turn = result.output.expect("a turn ran");
    assert!(!turn.outcome.has_answer());
    assert_eq!(
        turn.outcome.termination(),
        Some(&Termination::Watchdog(WatchdogTermination::QuotaRefusal)),
    );
    let blocked = result.blocked.expect("blocked");
    assert_eq!(blocked.kind, BlockKind::Quota);
    assert_eq!(
        blocked.text.as_bytes(),
        b"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 2h32m11s."
    );
    let reset = blocked.reset.expect("estimated reset");
    assert_eq!(reset.basis, Basis::Estimated);
    assert_eq!(reset.at, created + 2 * 3600 + 32 * 60 + 11);
}

#[tokio::test]
async fn agy_stall_ignores_refreshes_retry_wakes_and_unattributed_errors() {
    use hrafnar::harness::{Termination, WatchdogTermination};
    use std::time::Duration;

    let scratch = Scratch::new();
    let (launch, mut runtime) = protocol_fixture(&scratch, Harness::Agy, false, None, "stall");
    runtime.agy_stall_grace = Duration::from_millis(400);
    let result = tokio::time::timeout(Duration::from_secs(8), invoke(launch, None, &runtime, None))
        .await
        .expect("the watchdog reaped agy");
    let turn = result.output.expect("a turn ran");
    assert!(!turn.outcome.has_answer());
    assert!(!turn.outcome.interrupted());
    assert!(matches!(
        turn.outcome.termination(),
        Some(Termination::Watchdog(WatchdogTermination::Stalled { .. }))
    ));
    assert!(result.session_id.is_some());
    assert!(result.blocked.is_none());
}

#[tokio::test]
async fn agy_stall_spares_a_quiet_active_tool() {
    use std::time::Duration;

    let scratch = Scratch::new();
    let (launch, mut runtime) = protocol_fixture(&scratch, Harness::Agy, false, None, "quiet-tool");
    runtime.agy_stall_grace = Duration::from_millis(400);
    let result = invoke(launch, None, &runtime, None).await;
    let turn = result.output.expect("a turn ran");
    assert!(turn.outcome.has_answer(), "{:?}", turn.outcome);
    assert!(turn.outcome.termination().is_none());
}

/// A denial continuation refused for a missing login: the run keeps the
/// session the first process established, and the refusal is its verdict.
#[tokio::test]
async fn a_refused_agy_continuation_keeps_the_session_and_its_own_verdict() {
    let scratch = Scratch::new();
    let (launch, runtime) = protocol_fixture(
        &scratch,
        Harness::Agy,
        false,
        None,
        "denied-then-logged-out",
    );
    let result = invoke(launch, None, &runtime, None).await;
    let turn = result
        .output
        .as_ref()
        .expect("the first process ran a turn");
    assert!(!turn.outcome.has_answer());
    assert!(result.session_id.is_some(), "the session survives");
    let blocked = result.blocked.as_ref().expect("blocked");
    assert_eq!(blocked.kind, hrafnar::harness::BlockKind::Auth);
}

/// Run the agy stub in `mode` as the owner and `hrafnar interrupt` against
/// it once `ready_file` exists under the scratch root (or, with `None`, once
/// agy's keeper is offered), publishing the owner's handoff as the fan-out
/// does.
async fn agy_interrupt_stub(
    scratch: &Scratch,
    resume: bool,
    mode: &str,
    ready_file: Option<&str>,
) -> (FixtureRun, Result<hrafnar::interrupt_cmd::Outcome>) {
    let (launch, mut runtime) = protocol_fixture(scratch, Harness::Agy, resume, None, mode);
    runtime.timings.stall_grace = None;
    let data_root = scratch.data_root();
    let owner = async {
        let run = fixture_run(invoke(launch, None, &runtime, None).await).expect("run completes");
        publish_stub_handoff(&runtime, &run);
        run
    };
    let interrupter = async {
        match ready_file {
            None => {
                compat_signalable(Harness::Agy, scratch).await;
            }
            Some(file) => {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !scratch.root.join(file).exists() {
                    assert!(std::time::Instant::now() < deadline, "{file} never written");
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
        }
        hrafnar::interrupt_cmd::interrupt(STUB_SESSION, Some(&data_root)).await
    };
    tokio::join!(owner, interrupter)
}

/// agy answers SIGINT with an `interrupted` result and exit 1: the run is an
/// operator interrupt, not agy's stated failure, and keeps its session.
#[tokio::test]
async fn review_interrupt_ends_an_agy_turn_and_keeps_its_session() {
    let scratch = Scratch::new();
    let (run, outcome) = agy_interrupt_stub(&scratch, false, "await-interrupt", None).await;
    assert!(outcome.expect("the verb succeeds").interrupted);
    let summary = summary_of(&run);
    assert!(summary.interrupted);
    assert!(summary.turn_error.is_none(), "{:?}", summary.turn_error);
    assert!(
        summary
            .terminated_by_hrafnar
            .as_deref()
            .is_some_and(|why| why.contains("operator interrupt")),
        "{:?}",
        summary.terminated_by_hrafnar
    );
    let digest = run.digest.as_ref().expect("digest");
    assert_eq!(digest.exit.code(), Some(1));
    // A fresh conversation's interrupted result carries its whole spend.
    let usage = digest.usage.as_ref().expect("a fresh total is exact");
    assert_eq!(usage.total_input, 5);
    assert_eq!(usage.output, 3);
    assert!(!summary.usage_unreported);
    assert_eq!(run.session_id.as_deref(), Some(STUB_SESSION));
    assert!(!hrafnar::inflight::take_interrupt_request(
        STUB_SESSION,
        Some(&scratch.data_root())
    ));
}

/// A resumed agy turn cut short by an interrupt: its result's usage is the
/// conversation's running total, which cannot be told apart from what this
/// turn spent, so the usage is unknown while the result count stays known,
/// and the persisted row writes zeros beside `usage_unreported`.
#[tokio::test]
async fn an_interrupted_resumed_agy_turn_reports_its_usage_unreported() {
    let scratch = Scratch::new();
    let (run, outcome) = agy_interrupt_stub(&scratch, true, "await-interrupt", None).await;
    assert!(outcome.expect("the verb succeeds").interrupted);
    assert!(run.outcome.interrupted(), "{:?}", run.outcome);
    assert_eq!(run.session_id.as_deref(), Some(STUB_SESSION));
    let digest = run.digest.as_ref().expect("digest");
    assert_eq!(digest.turns, Some(1));
    assert_eq!(digest.usage, None);
    let summary = summary_of(&run);
    assert!(summary.usage_unreported);
    assert_eq!(summary.turns, Some(1));
    assert_eq!((summary.input_tokens, summary.output_tokens), (0, 0));
}

/// An interrupt sent as a denial-cut process ends, in the gap before its
/// continuation or in that continuation's first moments, ends the run
/// interrupted: never a continuation killed before its `init` and reported
/// as unverified, and never a wait through the rest of the recovery loop.
#[tokio::test]
async fn an_interrupt_during_agy_denial_recovery_ends_the_run_interrupted() {
    let scratch = Scratch::new();
    let (run, outcome) =
        agy_interrupt_stub(&scratch, false, "denied-then-await", Some("cut-done")).await;
    assert!(outcome.expect("the verb succeeds").interrupted);
    assert!(run.outcome.interrupted(), "{:?}", run.outcome);
    assert!(run.outcome.unverified.is_none(), "{:?}", run.outcome);
    assert_eq!(run.session_id.as_deref(), Some(STUB_SESSION));
    assert_eq!(run.digest.as_ref().expect("digest").denials.count, 1);
}

/// A signalled `hrafnar` ends a started agy turn with SIGINT, as an
/// interrupt, rather than tearing agy down.
#[tokio::test]
async fn a_stop_signal_ends_a_started_agy_turn_as_an_interrupt() {
    let scratch = Scratch::new();
    let (launch, mut runtime) =
        protocol_fixture(&scratch, Harness::Agy, false, None, "await-interrupt");
    runtime.timings.stall_grace = None;
    let stopper = async {
        compat_signalable(Harness::Agy, &scratch).await;
        runtime.lifecycle.request_stop();
    };
    let (result, ()) = tokio::join!(invoke(launch, None, &runtime, None), stopper);
    let run = fixture_run(result).expect("run completes");
    let summary = summary_of(&run);
    assert!(summary.interrupted);
    assert_eq!(
        run.digest.as_ref().expect("digest").exit.code(),
        Some(1),
        "agy answered SIGINT, not a group kill"
    );
    assert_eq!(run.session_id.as_deref(), Some(STUB_SESSION));
}

#[tokio::test]
async fn agy_launch_argv_table_learns_fresh_ids_and_sends_the_prompt_on_stdin() {
    for requested in
        std::iter::once(None).chain(hrafnar::config::SandboxLevel::NAMED.into_iter().map(Some))
    {
        for resume in [false, true] {
            let scratch = Scratch::new();
            let (launch, runtime) =
                protocol_fixture(&scratch, Harness::Agy, resume, requested.clone(), "answer");
            let result = invoke(launch, None, &runtime, None).await;
            let recorded = result
                .permissions
                .as_ref()
                .and_then(|p| p.recorded_level())
                .map(str::to_owned);
            assert_eq!(
                recorded.as_deref(),
                requested
                    .as_ref()
                    .map(hrafnar::config::SandboxLevel::as_str)
            );
            // agy has no read-only sandbox: the launch is refused, never
            // relaxed to agy's own settings.
            if requested == Some(hrafnar::config::SandboxLevel::ReadOnly) {
                let error = result.output.as_ref().expect_err("refused").to_string();
                assert!(error.contains("no 'read-only' sandbox"), "{error}");
                assert!(!scratch.root.join("argv").exists(), "agy never started");
                continue;
            }
            assert_eq!(result.session_id.as_deref(), Some(STUB_SESSION));
            let turn = result.output.as_ref().expect("turn");
            assert_eq!(turn.text, "fixture answer");
            assert!(turn.outcome.is_clean());
            assert!(turn.model_evidence.is_some());
            assert_eq!(result.model.as_deref(), Some("gemini-4-neon-medium"));
            assert_eq!(result.effort, None);
            let digest = result.digest.as_ref().expect("digest");
            assert_eq!(digest.turns, Some(1));
            let usage = digest.usage.as_ref().expect("usage");
            assert_eq!(usage.total_input, 4);
            assert_eq!(usage.cached_input, 1);
            let mut expected: Vec<String> = Vec::new();
            match requested {
                Some(hrafnar::config::SandboxLevel::WorkspaceWrite) => {
                    // The argv carries exactly the recorded roots, the
                    // profile's among them.
                    let external = scratch.root.join("external root");
                    assert!(
                        result
                            .writable_roots
                            .contains(&external.to_string_lossy().into_owned()),
                        "{:?}",
                        result.writable_roots
                    );
                    expected.extend(
                        [
                            "--mode",
                            "accept-edits",
                            "--sandbox",
                            "--settings",
                            r#"{"toolPermission":"proceed-in-sandbox"}"#,
                        ]
                        .map(str::to_owned),
                    );
                    for root in &result.writable_roots {
                        expected.extend(["--add-dir".to_owned(), root.clone()]);
                    }
                }
                Some(hrafnar::config::SandboxLevel::DangerFullAccess) => {
                    assert!(result.writable_roots.is_empty());
                    expected.extend(
                        ["--mode", "auto", "--dangerously-skip-permissions"].map(str::to_owned),
                    );
                }
                _ => assert!(result.writable_roots.is_empty()),
            }
            if resume {
                expected.extend(["--conversation".into(), "<session>".into()]);
            }
            expected.extend(
                [
                    "--no-server",
                    "--output-format",
                    "stream-json",
                    "--input-format",
                    "stream-json",
                    "--model",
                    "gemini-4-neon-medium",
                    "-p=",
                ]
                .into_iter()
                .map(str::to_owned),
            );
            assert_eq!(normalized_args(&scratch, &result), expected);
            let update = std::fs::read_to_string(scratch.root.join("auto-update-off"));
            assert_eq!(update.expect("agy ran"), "true\n", "agy reads only `true`");
            let line: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(scratch.root.join("prompt")).expect("prompt"),
            )
            .expect("one json line");
            assert_eq!(line["event"], "user");
            assert_eq!(
                line["message"]["content"],
                "prompt with spaces\nand a second line"
            );
        }
    }
}

#[tokio::test]
async fn grok_launch_argv_table_checks_generated_policy_and_prompt_transport() {
    use hrafnar::config::SandboxLevel;
    for requested in std::iter::once(None).chain(SandboxLevel::NAMED.into_iter().map(Some)) {
        let level = requested.clone().unwrap_or_default();
        for resume in [false, true] {
            let scratch = Scratch::new();
            let (launch, runtime) =
                protocol_fixture(&scratch, Harness::Grok, resume, requested.clone(), "answer");
            let result = invoke(launch, None, &runtime, None).await;
            if resume {
                assert_eq!(result.session_id.as_deref(), Some(STUB_SESSION));
            }
            assert_eq!(result.output.as_ref().expect("turn").text, "fixture answer");
            let selector = result
                .permissions
                .as_ref()
                .and_then(|p| p.selector())
                .expect("selector");
            match level {
                SandboxLevel::ReadOnly => {
                    assert_eq!(selector, "read-only");
                    assert!(result.writable_roots.is_empty());
                }
                SandboxLevel::DangerFullAccess => {
                    assert_eq!(selector, "none");
                    assert!(result.writable_roots.is_empty());
                }
                SandboxLevel::WorkspaceWrite => {
                    assert!(selector.starts_with("hrafnar-ws-"));
                    let automatic = std::fs::canonicalize(scratch.root.join("automatic target"))
                        .expect("automatic grant");
                    assert!(
                        result
                            .writable_roots
                            .iter()
                            .any(|p| Path::new(p) == automatic)
                    );
                    assert!(
                        result.writable_roots.contains(
                            &std::fs::canonicalize(scratch.root.join("external root"))
                                .expect("resolved grant")
                                .to_string_lossy()
                                .into_owned()
                        )
                    );
                    let profiles: toml::Table =
                        std::fs::read_to_string(scratch.root.join("grok-home/sandbox.toml"))
                            .expect("generated profiles")
                            .parse()
                            .expect("profiles TOML");
                    assert_eq!(
                        profiles["profiles"][selector]["extends"].as_str(),
                        Some("workspace")
                    );
                    let actual = profiles["profiles"][selector]["read_write"]
                        .as_array()
                        .expect("roots");
                    assert_eq!(
                        actual
                            .iter()
                            .map(|v| v.as_str().expect("path"))
                            .collect::<Vec<_>>(),
                        result
                            .writable_roots
                            .iter()
                            .map(String::as_str)
                            .collect::<Vec<_>>()
                    );
                }
                SandboxLevel::Custom(_) => panic!("named levels only"),
            }
            let mut expected: Vec<String> = [
                if resume { "--resume" } else { "--session-id" },
                "<session>",
                "--prompt-file",
                "<file>",
                "--output-format",
                "json",
                "--permission-mode",
                "dontAsk",
                "--sandbox",
                selector,
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            if level == SandboxLevel::WorkspaceWrite {
                expected.push("--trust".into());
            }
            expected.extend(
                [
                    "-m",
                    "chosen-model",
                    "--reasoning-effort",
                    "high",
                    "--background-wait-timeout",
                    "1200",
                ]
                .into_iter()
                .map(str::to_owned),
            );
            assert_eq!(normalized_args(&scratch, &result), expected);
            assert_eq!(result.model.as_deref(), Some("chosen-model"));
            assert_eq!(result.effort.as_deref(), Some("high"));
            assert_eq!(
                std::fs::read_to_string(scratch.root.join("prompt")).expect("prompt"),
                "prompt with spaces\nand a second line"
            );
            assert!(
                result.grok_trust.is_none(),
                "a flag alone proves no durable grant"
            );
        }
    }
}

#[tokio::test]
async fn every_adapter_shares_launch_stop_pending_and_death_contracts() {
    use hrafnar::config::SandboxLevel;
    for harness in Harness::all() {
        // agy has no read-only level and refuses one; its own settings stand
        // in as the narrowest it runs.
        let level = (*harness != Harness::Agy).then_some(SandboxLevel::ReadOnly);
        let scratch = Scratch::new();
        let (launch, runtime) =
            protocol_fixture(&scratch, *harness, true, level.clone(), "barrier");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let observer = async {
            rx.await.expect("launch handshake");
            let marker = hrafnar::inflight::live_marker(STUB_SESSION, Some(&scratch.data_root()))
                .expect("resume marked by launch notification");
            assert_eq!(marker.phase, hrafnar::inflight::Phase::Running);
            std::fs::write(scratch.root.join("release"), "go").expect("release fixture");
        };
        let (result, ()) = tokio::join!(invoke(launch, Some(tx), &runtime, None), observer);
        assert!(
            !result
                .output
                .as_ref()
                .expect("established turn")
                .outcome
                .failed(),
            "{harness}"
        );
        let marker = hrafnar::inflight::live_marker(STUB_SESSION, Some(&scratch.data_root()))
            .expect("pending");
        assert_eq!(
            marker.run_id,
            result.run_id.as_ref().expect("run id").as_str()
        );
        assert_eq!(marker.phase, hrafnar::inflight::Phase::HandoffPending);
        for file in ["pwd", "cwd"] {
            assert_eq!(
                std::fs::read_to_string(scratch.root.join(file))
                    .expect("cwd observation")
                    .trim(),
                scratch.project().to_str().expect("project")
            );
        }
        let pid = std::fs::read_to_string(scratch.root.join("child-pid"))
            .expect("pid")
            .trim()
            .parse()
            .expect("numeric pid");
        assert!(!pid_alive(pid), "keeper reaped {harness}");
        assert!(result.leftovers.is_clean());
        assert!(runtime.lifecycle.unresolved().is_empty());
        drop(result);
        assert!(hrafnar::inflight::read_live(Some(&scratch.data_root())).is_empty());

        let scratch = Scratch::new();
        let (launch, runtime) =
            protocol_fixture(&scratch, *harness, false, level.clone(), "answer");
        runtime.lifecycle.request_stop();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let result = invoke(launch, Some(tx), &runtime, None).await;
        assert!(
            result.output.is_err(),
            "stopped {harness} must refuse before spawn"
        );
        assert!(rx.await.is_err());
        assert!(!scratch.root.join("child-pid").exists());
        drop(result);
        assert!(hrafnar::inflight::read_live(Some(&scratch.data_root())).is_empty());

        let scratch = Scratch::new();
        let (launch, runtime) = protocol_fixture(&scratch, *harness, false, level.clone(), "death");
        let result = invoke(launch, None, &runtime, None).await;
        let turn = result
            .output
            .as_ref()
            .expect("initial event established the turn");
        assert!(!turn.outcome.has_answer());
        assert!(turn.outcome.failed());
        assert_eq!(
            result.digest.as_ref().expect("death digest").exit.code(),
            Some(7)
        );
        assert!(result.session_id.is_some());
        assert!(runtime.lifecycle.unresolved().is_empty());
        drop(result);
        assert!(hrafnar::inflight::read_live(Some(&scratch.data_root())).is_empty());
    }
}

#[tokio::test]
async fn codex_derived_roots_reach_both_the_process_and_record_projection() {
    let scratch = Scratch::new();
    let (launch, runtime) = protocol_fixture(
        &scratch,
        Harness::Codex,
        false,
        Some(hrafnar::config::SandboxLevel::WorkspaceWrite),
        "derived",
    );
    let result = invoke(launch, None, &runtime, None).await;
    assert_eq!(result.output.as_ref().expect("turn").text, "fixture answer");
    let external =
        std::fs::canonicalize(scratch.root.join("external root")).expect("canonical root");
    assert!(
        result
            .writable_roots
            .iter()
            .any(|p| Path::new(p) == external)
    );
    let automatic =
        std::fs::canonicalize(scratch.root.join("automatic target")).expect("automatic grant");
    assert!(
        result
            .writable_roots
            .iter()
            .any(|p| Path::new(p) == automatic)
    );
    let args = observed_args(&scratch);
    let overrides: Vec<_> = args
        .iter()
        .filter(|s| s.starts_with("sandbox_workspace_write.writable_roots="))
        .collect();
    assert_eq!(overrides.len(), 1, "no raw override in this case");
    let parsed: toml::Table = overrides[0].parse().expect("generated TOML");
    let roots = parsed["sandbox_workspace_write"]["writable_roots"]
        .as_array()
        .expect("array");
    assert_eq!(
        roots
            .iter()
            .map(|s| s.as_str().expect("path"))
            .collect::<Vec<_>>(),
        result
            .writable_roots
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
    assert_eq!(result.effort.as_deref(), Some("high"));
}
