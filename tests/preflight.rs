//! What a launch runs outside any attempt, under the real keeper: the
//! harness's version probe and `claude_token_command`. Neither may leave
//! anything running behind a launch that certifies as over, whatever ends it.
//!
//! In a test binary of its own, because admitting a launch names it for the
//! whole process (`launches::current`).

#[path = "support/version.rs"]
mod version;

use hrafnar::contained::Settings;
use hrafnar::harness::claude_token::TokenSource;
use hrafnar::harness::{Candidate, Harness, HarnessCommand, NotAdmitted};
use hrafnar::launches::{Launch, Verb, read_seal, tree};
use hrafnar::supervisor::Lifecycle;
use std::path::PathBuf;
use std::time::Duration;

struct Rig {
    root: PathBuf,
    data: hrafnar::data::DataDir,
    launch: Launch,
    lifecycle: Lifecycle,
    teardown: Settings,
}

impl Rig {
    fn new() -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-scratch")
            .join(hrafnar::config::generate_uuid());
        std::fs::create_dir_all(&root).expect("scratch");
        let data = hrafnar::data::DataDir::at(root.join("data"));
        let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
        launch
            .resolve(hrafnar::data::LogFamily::Public, &root, None)
            .expect("resolve");
        Self {
            root,
            data,
            launch,
            lifecycle: Lifecycle::default(),
            teardown: Settings {
                keeper: PathBuf::from(env!("CARGO_BIN_EXE_hrafnar")),
                schedule: hrafnar::keeper::TeardownSchedule {
                    leftover_grace: Duration::from_millis(200),
                    terminate_grace: Duration::from_millis(400),
                    kill_phase: Duration::from_millis(600),
                    beat: Duration::from_millis(20),
                    flush: Duration::from_secs(2),
                },
                startup: Duration::from_secs(10),
                probe_timeout: Duration::from_secs(10),
                token_timeout: Duration::from_secs(10),
            },
        }
    }

    /// Shell that starts a process in a session of its own, which ignores
    /// SIGTERM, and goes on once it has recorded itself.
    fn daemon(&self) -> String {
        let pid = self.root.join("pid");
        format!(
            "setsid sh -c 'trap \"\" TERM; echo $$ > \"{0}\"; while :; do sleep 0.2; done' \
             >/dev/null 2>&1 &\nwhile [ ! -s \"{0}\" ]; do sleep 0.01; done\n",
            pid.display()
        )
    }

    fn daemon_pid(&self) -> Option<i32> {
        std::fs::read_to_string(self.root.join("pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn daemon_alive(&self) -> bool {
        let pid = self.daemon_pid().expect("the daemon recorded itself");
        // SAFETY: signal 0 delivers nothing.
        let exists = unsafe { libc::kill(pid, 0) == 0 };
        exists
            && std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                stat.rsplit_once(')')
                    .is_some_and(|(_, rest)| rest.split_whitespace().next() != Some("Z"))
            })
    }

    async fn fetch(&self, source: &TokenSource) -> Result<(), String> {
        source
            .fetch(&self.lifecycle, &self.teardown, Some(&self.launch))
            .await
            .map(|_| ())
            .map_err(|why| why.to_string())
    }

    /// Whether the launch, ended now, certifies that all it started is over.
    fn certifies(&self) -> bool {
        self.launch.seal(1);
        read_seal(&self.data, self.launch.id())
            .expect("read")
            .expect("sealed")
            .certifies()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(pid) = self.daemon_pid()
            && self.daemon_alive()
        {
            // SAFETY: a process this test's own command started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const TOKEN: &str = "tok-0123456789abcdefghijklmnopqrstuvwxyz";

#[tokio::test]
async fn the_token_command_runs_once_from_home_with_stdin_closed() {
    let rig = Rig::new();
    let runs = rig.root.join("runs");
    let source = TokenSource::new(format!("pwd >> '{}'; cat; echo {TOKEN}", runs.display()));
    for _ in 0..2 {
        rig.fetch(&source).await.expect("token");
    }
    let home = std::env::var("HOME").expect("HOME");
    let ran = std::fs::read_to_string(&runs).expect("runs");
    let ran: Vec<&str> = ran.lines().collect();
    assert_eq!(ran.len(), 1, "{ran:?}");
    assert_eq!(
        std::fs::canonicalize(ran[0]).expect("cwd"),
        std::fs::canonicalize(home).expect("home")
    );
    assert!(rig.certifies());
}

#[tokio::test]
async fn a_failed_token_command_is_explained_without_its_output() {
    for (command, said) in [
        (format!("echo {TOKEN}; exit 3"), "exited with status 3"),
        (format!("echo {TOKEN}; kill -9 $$"), "exited on SIGKILL"),
        (format!("echo {TOKEN} {TOKEN}"), "more than one token"),
        (
            format!("while :; do echo {TOKEN}; done | head -c 100000"),
            "far more than a token",
        ),
    ] {
        let rig = Rig::new();
        let why = rig
            .fetch(&TokenSource::new(command))
            .await
            .expect_err("no token");
        assert!(why.contains(said), "{said}: {why}");
        assert!(!why.contains("tok-"), "{why}");
        assert!(rig.certifies(), "it is over all the same");
    }
}

/// A daemon the command leaves behind is ended with it, whether it gave its
/// token or ran into its deadline, so the launch may say it is over.
#[tokio::test]
async fn nothing_the_token_command_started_outlives_it() {
    let rig = Rig::new();
    let source = TokenSource::new(format!("{}echo {TOKEN}", rig.daemon()));
    rig.fetch(&source).await.expect("token");
    assert!(!rig.daemon_alive());
    assert!(rig.certifies());

    let mut rig = Rig::new();
    rig.teardown.token_timeout = Duration::from_millis(700);
    let source = TokenSource::new(format!("{}echo {TOKEN}; sleep 300", rig.daemon()));
    let why = rig.fetch(&source).await.expect_err("too slow");
    assert!(why.contains("did not finish"), "{why}");
    assert!(!why.contains("tok-"), "{why}");
    assert!(!rig.daemon_alive());
    assert!(rig.certifies());
}

/// Its keeper is killed under it, so nobody can say what is left: no token,
/// and a launch that does not certify.
#[tokio::test]
async fn a_token_command_nobody_saw_end_keeps_its_launch_unsettled() {
    let rig = Rig::new();
    let source = TokenSource::new(format!("echo {TOKEN}; kill -9 $PPID; sleep 1"));
    let why = rig.fetch(&source).await.expect_err("unconfirmed");
    assert!(why.contains("could not be confirmed over"), "{why}");
    assert!(!rig.certifies());
}

/// A deadline that ends the token command is why there is no token, kept as
/// the stop and its cause rather than worded as the command's own failure:
/// the recovery it was fetching for reports the deadline's status.
#[tokio::test]
async fn a_token_command_the_deadline_ends_gives_the_stop_not_a_failure() {
    use hrafnar::harness::claude_token::NoToken;
    use hrafnar::supervisor::StopCause;
    let rig = Rig::new();
    let ready = rig.root.join("ready");
    let source = TokenSource::new(format!(
        ": > '{}'\nwhile :; do sleep 0.02; done\n",
        ready.display()
    ));
    let cause = StopCause::Deadline { secs: 5 };
    let stopper = async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        rig.lifecycle.stop_for(cause);
    };
    let (got, ()) = tokio::join!(
        source.fetch(&rig.lifecycle, &rig.teardown, Some(&rig.launch)),
        stopper
    );
    assert_eq!(got.map(|_| ()), Err(NoToken::Stopped(cause)));
    assert!(rig.certifies());
}

/// A stop wins over the probe whatever it prints: the harness is not
/// admitted, nor called unsupported, and all the probe started is gone.
#[tokio::test]
async fn a_stop_during_the_probe_admits_nothing_and_leaves_nothing() {
    for version in [
        version::supported(Harness::Claude),
        version::too_old(Harness::Claude),
    ] {
        let rig = Rig::new();
        let ready = rig.root.join("ready");
        let script = rig.root.join("claude.sh");
        std::fs::write(
            &script,
            format!(
                "{}trap \"echo '{}'; exit 0\" TERM\n: > '{}'\nwhile :; do sleep 0.02; done\n",
                rig.daemon(),
                version::line(Harness::Claude, &version),
                ready.display()
            ),
        )
        .expect("stub");
        let command = HarnessCommand {
            program: "/bin/sh".into(),
            leading_args: vec![script.to_string_lossy().into_owned()],
        };
        let candidate = Candidate {
            harness: Harness::Claude,
            command: &command,
            cwd: &rig.root,
            env: None,
            lifecycle: &rig.lifecycle,
            teardown: &rig.teardown,
        };
        let stopper = async {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            rig.lifecycle.request_stop();
        };
        let (admitted, ()) = tokio::join!(
            hrafnar::harness::admit(&candidate, Some(&rig.launch)),
            stopper
        );
        assert!(
            matches!(admitted, Err(NotAdmitted::Stopped)),
            "{admitted:?}"
        );
        assert!(!rig.daemon_alive());
        assert!(rig.certifies());
        let view = tree(&rig.data, rig.launch.id()).expect("tree");
        assert!(view.attempts.is_empty() && view.complete);
        assert!(view.end.expect("sealed").refusal.is_none());
    }
}
