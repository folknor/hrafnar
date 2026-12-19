use super::*;
use crate::harness::{Harness, HarnessRuntime};

fn control() -> Arc<Control> {
    Arc::new(Control(
        std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .expect("null")
            .into(),
    ))
}

fn unknown() -> Leftovers {
    Leftovers {
        unknown: Some("unconfirmed teardown".to_string()),
        ..Leftovers::default()
    }
}

#[test]
fn runtime_clones_share_a_domain_but_new_runtimes_are_isolated() {
    let first = HarnessRuntime::default();
    let cloned = first.clone();
    let other = HarnessRuntime::default();
    let ctl = control();
    first
        .lifecycle
        .0
        .registry
        .lock()
        .expect("registry")
        .live
        .insert(7, Arc::clone(&ctl));
    first.lifecycle.complete("abandoned", 7, &ctl, &unknown());
    first.lifecycle.request_stop();
    assert!(cloned.lifecycle.stop_requested());
    assert_eq!(cloned.lifecycle.unresolved().len(), 1);
    assert!(other.lifecycle.unresolved().is_empty());
    assert!(!other.lifecycle.stop_requested());
    assert!(other.lifecycle.live_keepers().is_empty());
}

#[test]
fn recording_guard_survives_completion_and_stop_but_no_new_guard_is_admitted() {
    let lifecycle = Lifecycle::default();
    let cloned = lifecycle.clone();
    let guard = lifecycle.unrecorded_for(Harness::Codex).expect("guard");
    assert!(lifecycle.unrecorded_for(Harness::Grok).is_none());
    let ctl = control();
    lifecycle.complete("finished before recording", 7, &ctl, &Leftovers::default());
    assert_eq!(
        cloned.unrecorded(),
        1,
        "teardown does not release recording"
    );
    lifecycle.request_stop();
    assert!(cloned.unrecorded_for(Harness::Claude).is_none());
    assert_eq!(cloned.unrecorded(), 1);
    drop(guard);
    assert_eq!(cloned.unrecorded(), 0);
    assert!(
        *cloned.subscribe().borrow(),
        "late subscriber sees latched stop"
    );
}

#[tokio::test]
async fn stopping_refuses_spawn_in_the_same_domain_only() {
    let lifecycle = Lifecycle::default();
    let ctl = control();
    lifecycle.request_stop();
    // The nonexistent executable distinguishes admission refusal from exec
    // failure without starting any uncontained test process.
    let mut command = Command::new("/hrafnar-nonexistent-test-command");
    let error = lifecycle
        .spawn(&mut command, &ctl, std::time::Duration::from_secs(7))
        .expect_err("refused");
    assert!(error.to_string().contains("not launched"), "{error:#}");
    assert!(lifecycle.live_keepers().is_empty());
    let other = Lifecycle::default();
    let error = other
        .spawn(&mut command, &ctl, std::time::Duration::from_secs(7))
        .expect_err("exec fails");
    assert!(error.to_string().contains("failed to spawn"), "{error:#}");
}

/// A brokered run's scope stops on its own without closing the command that
/// serves it, while sharing that command's ledger and recording count.
#[tokio::test]
async fn a_scope_stops_alone_and_shares_accounting() {
    let root = Lifecycle::default();
    let scope = root.scope();
    let guard = scope.unrecorded_for(Harness::Codex).expect("guard");
    assert_eq!(
        root.unrecorded(),
        1,
        "the root waits for a scope's recording"
    );
    drop(guard);
    scope.complete("a brokered run", 7, &control(), &unknown());
    assert_eq!(
        root.unresolved().len(),
        1,
        "a scope's leftovers are the root's"
    );
    scope.request_stop();
    assert!(scope.stop_requested());
    assert!(!root.stop_requested());
    assert!(scope.unrecorded_for(Harness::Codex).is_none());
    assert!(root.unrecorded_for(Harness::Codex).is_some());
    assert!(scope.admit_go(|| Ok(())).is_err());
    assert!(root.admit_go(|| Ok(())).is_ok());
}

/// Stopping the root closes every scope at once, under the same lock, and
/// tells their turns to end.
#[tokio::test]
async fn stopping_the_root_stops_every_scope() {
    let root = Lifecycle::default();
    let scope = root.scope();
    root.request_stop();
    assert!(
        scope.admit_go(|| Ok(())).is_err(),
        "admission closes at once"
    );
    let mut stop = scope.subscribe();
    tokio::time::timeout(std::time::Duration::from_secs(5), stop.wait_for(|s| *s))
        .await
        .expect("forwarded in time")
        .expect("stop channel open");
}

/// Closing a scope closes everything under it at once, without waiting for
/// the stop to be forwarded: a grandchild's `go` is refused the moment its
/// grandparent's scope closes. A sibling subtree is untouched.
#[tokio::test]
async fn closing_a_scope_closes_its_whole_subtree_at_once() {
    let root = Lifecycle::default();
    let caller = root.scope();
    let request = caller.scope();
    let grandchild = request.scope();
    let sibling = root.scope();
    assert!(grandchild.within(&caller) && grandchild.within(&root));
    assert!(!sibling.within(&caller));
    assert!(grandchild.admit(|| ()).is_some());
    caller.request_stop();
    assert!(grandchild.admit(|| ()).is_none());
    assert!(grandchild.admit_go(|| Ok(())).is_err());
    assert!(request.admit_go(|| Ok(())).is_err());
    assert!(sibling.admit_go(|| Ok(())).is_ok());
    assert!(root.admit_go(|| Ok(())).is_ok());
}

/// The launch byte is sent only while the domain admits; refused, the
/// keeper never hears `go`.
#[test]
fn go_is_not_sent_after_admission_closes() {
    let lifecycle = Lifecycle::default();
    let mut sent = false;
    lifecycle
        .admit_go(|| {
            sent = true;
            Ok(())
        })
        .expect("admitted");
    assert!(sent);
    lifecycle.request_stop();
    let mut late = false;
    assert!(
        lifecycle
            .admit_go(|| {
                late = true;
                Ok(())
            })
            .is_err()
    );
    assert!(!late);
}

#[test]
fn completion_cannot_remove_another_registration_that_reused_the_pid() {
    let lifecycle = Lifecycle::default();
    let old = control();
    let new = control();
    lifecycle
        .0
        .registry
        .lock()
        .expect("registry")
        .live
        .insert(7, Arc::clone(&new));
    lifecycle
        .0
        .registry
        .lock()
        .expect("registry")
        .bounds
        .insert(7, std::time::Duration::from_secs(17));
    lifecycle.complete("old run", 7, &old, &unknown());
    assert_eq!(
        lifecycle
            .0
            .registry
            .lock()
            .expect("registry")
            .bounds
            .get(&7),
        Some(&std::time::Duration::from_secs(17))
    );
    assert_eq!(lifecycle.live_keepers(), vec![7]);
    assert_eq!(lifecycle.unresolved().len(), 1);
    lifecycle.complete("new run", 7, &new, &Leftovers::default());
    assert!(lifecycle.live_keepers().is_empty());
    assert!(
        lifecycle
            .0
            .registry
            .lock()
            .expect("registry")
            .bounds
            .is_empty()
    );
    assert_eq!(
        lifecycle.unresolved().len(),
        1,
        "later clean run cannot erase evidence"
    );
}

#[tokio::test]
async fn poisoned_registry_refuses_admission_and_preserves_accounting() {
    let lifecycle = Lifecycle::default();
    let ctl = control();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut registry = lifecycle.0.registry.lock().expect("registry");
        registry.live.insert(7, Arc::clone(&ctl));
        panic!("poison test");
    }));
    let error = lifecycle
        .spawn(
            &mut Command::new("/hrafnar-nonexistent-test-command"),
            &ctl,
            std::time::Duration::from_secs(7),
        )
        .expect_err("poison refuses admission");
    assert!(error.to_string().contains("registry unavailable"));
    lifecycle.request_stop();
    assert!(lifecycle.stop_requested());
    assert_eq!(lifecycle.live_keepers(), vec![7]);
    lifecycle.complete("poisoned owner", 7, &ctl, &unknown());
    assert!(lifecycle.live_keepers().is_empty());
    assert_eq!(lifecycle.unresolved().len(), 1);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ledger = lifecycle.0.ledger.lock().expect("ledger");
        panic!("poison ledger");
    }));
    assert_eq!(
        lifecycle.unresolved().len(),
        1,
        "never substitute an empty ledger"
    );
}

#[test]
fn concurrent_guard_registration_and_stop_leave_no_late_obligations() {
    for _ in 0..32 {
        let lifecycle = Lifecycle::default();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        std::thread::scope(|scope| {
            let other = lifecycle.clone();
            let start = Arc::clone(&barrier);
            let register = scope.spawn(move || {
                start.wait();
                other.unrecorded_for(Harness::Claude)
            });
            barrier.wait();
            lifecycle.request_stop();
            let count_after_stop = lifecycle.unrecorded();
            let guard = register.join().expect("register thread");
            assert_eq!(count_after_stop, usize::from(guard.is_some()));
            assert!(lifecycle.unrecorded_for(Harness::Claude).is_none());
            drop(guard);
            assert_eq!(lifecycle.unrecorded(), 0);
        });
    }
}

/// A deadline the command does not finish by: whoever fixed the status first
/// has it, and the seal says the same.
#[tokio::test]
async fn an_overdue_command_ends_with_the_status_fixed_first() {
    use crate::exit::CommandExit;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-scratch")
        .join(crate::ids::generate_uuid());
    let data = crate::data::DataDir::at(root.clone());
    let cause = StopCause::Deadline { secs: 1 };
    let overdue = std::time::Duration::from_millis(50);
    let signalled = CommandExit::Signalled(libc::SIGTERM);
    for (end, expected) in [
        (None, CommandExit::LeftRunning),
        (Some(End::Signal(signalled)), signalled),
        (
            Some(End::Command(CommandExit::DeadlinePassed)),
            CommandExit::DeadlinePassed,
        ),
    ] {
        let launch = crate::launches::Launch::admit(&data, None, crate::launches::Verb::Run, None)
            .expect("admit");
        let lifecycle = Lifecycle::default();
        if let Some(end) = end {
            assert!(lifecycle.0.signal.end.set(end).is_ok());
        }
        let settled = matches!(end, Some(End::Command(_)));
        if settled {
            launch.seal(expected.code());
        }
        let exit = run_out(&lifecycle, Some(&launch), cause, overdue).await;
        assert_eq!(exit, expected);
        assert!(lifecycle.stop_requested());
        assert_eq!(lifecycle.stop_cause(), cause);
        let seal = crate::launches::read_seal(&data, launch.id())
            .expect("read")
            .expect("sealed");
        assert_eq!((seal.exit_code, seal.settled), (expected.code(), settled));
        // The command getting there after all cannot change it.
        let late = lifecycle.settle(CommandExit::Success);
        assert_eq!(late, (!settled).then_some(expected));
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_stop_keeps_its_first_cause_and_refuses_with_it() {
    let deadline = StopCause::Deadline { secs: 1 };
    let lifecycle = Lifecycle::default();
    lifecycle.stop_for(deadline);
    lifecycle.stop_for(StopCause::Signal);
    assert_eq!(lifecycle.stop_cause(), deadline);
    let refused = lifecycle.admit_go(|| Ok(())).expect_err("closed");
    let stopped = refused.downcast_ref::<Stopped>().expect("typed");
    assert_eq!(stopped.cause(), deadline);
}

#[test]
fn graceful_stop_notifies_without_sending_forced_termination() {
    use std::io::Read;
    let lifecycle = Lifecycle::default();
    let (write, mut read) = std::os::unix::net::UnixStream::pair().expect("pair");
    read.set_nonblocking(true).expect("nonblocking");
    let ctl = Arc::new(Control(write.into()));
    lifecycle
        .0
        .registry
        .lock()
        .expect("registry")
        .live
        .insert(7, Arc::clone(&ctl));
    lifecycle.request_stop();
    let mut byte = [0];
    assert_eq!(
        read.read(&mut byte)
            .expect_err("no forced termination")
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(lifecycle.terminate_all(), 1);
    assert_eq!(read.read(&mut byte).expect("termination byte"), 1);
    assert_eq!(byte[0], keeper::Control::Terminate.byte());
    lifecycle.complete("cleanly ended", 7, &ctl, &Leftovers::default());
    assert!(lifecycle.live_keepers().is_empty());
}
