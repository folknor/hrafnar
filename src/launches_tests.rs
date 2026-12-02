use super::*;

fn scratch() -> (PathBuf, DataDir) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-scratch")
        .join(crate::ids::generate_uuid());
    (root.clone(), DataDir::at(root))
}

fn row(run: &RunId, session: &str) -> crate::sessions::SessionRow {
    let mut row = crate::sessions::SessionRow::blank();
    row.run_id = Some(run.as_str().to_owned());
    row.session_id = session.to_owned();
    row.harness = "codex".into();
    row.model = Some("m".into());
    row.served_model = Some("served".into());
    row.operator_prompt = "secret prompt".into();
    row.assembled_prompt = "secret prompt".into();
    row.response = Some("secret answer".into());
    row
}

fn result(run: &RunId, session: &str) -> crate::harness::HarnessResult {
    crate::harness::HarnessResult {
        credential: None,
        run_id: Some(run.clone()),
        _reservation: None,
        harness: crate::harness::Harness::Codex,
        output: Err(anyhow::anyhow!("x")),
        session_id: Some(session.into()),
        harness_home: None,
        digest: None,
        completed_epoch: 0,
        permissions: None,
        writable_roots: Vec::new(),
        model: None,
        effort: None,
        served: crate::harness::Served::default(),
        grok_trust: None,
        leftovers: crate::contained::Leftovers::default(),
    }
}

fn fresh() -> crate::harness::SessionStart {
    crate::harness::SessionStart::Fresh { id: None }
}

#[test]
fn a_caller_id_is_single_use() {
    let (root, data) = scratch();
    let id = LaunchId::try_from("job-1".to_owned()).expect("id");
    Launch::admit(&data, Some(id.clone()), Verb::Run, None).expect("first");
    let err = Launch::admit(&data, Some(id), Verb::Run, None)
        .err()
        .expect("reuse refused")
        .to_string();
    assert!(err.contains("already used"), "{err}");
    assert!(LaunchId::try_from("../x".to_owned()).is_err());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_launch_refused_before_its_project_reads_ended_not_open() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Message, None).expect("admit");
    let before = tree(&data, launch.id()).expect("tree");
    assert!(before.end.is_none() && !before.complete);
    assert_eq!(before.owner, Liveness::Alive);
    launch.seal(2);
    let after = tree(&data, launch.id()).expect("tree");
    assert_eq!(after.end.as_ref().map(|e| e.exit_code), Some(2));
    assert!(after.complete, "no attempts, nothing relayed: complete");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_tree_holds_attempts_outcomes_and_committed_children_only() {
    let (root, data) = scratch();
    let parent = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    parent
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    let first = RunId::default();
    let second = RunId::default();
    parent
        .attempt(&first, None, &fresh(), None)
        .expect("attempt");
    parent.outcome(&row(&first, "s1"), &result(&first, "s1"));
    parent.settle(Some(&first), Obligation::Audit, State::Done);
    parent
        .attempt(&second, Some(&first), &fresh(), None)
        .expect("attempt");
    // A child relayed by the first attempt, one by the second, and a
    // candidate whose receipt never committed.
    let child = Launch::admit(&data, None, Verb::Run, Some(&first)).expect("child");
    child.seal(0);
    let late = Launch::admit(&data, None, Verb::Message, Some(&second)).expect("child");
    let ghost = children_dir(&data, first.as_str())
        .expect("dir")
        .join("ghost");
    std::fs::write(ghost, "").expect("candidate");
    parent.seal(1);

    let view = tree(&data, parent.id()).expect("tree");
    assert_eq!(view.project.as_deref(), Some("/p"));
    assert_eq!(view.attempts.len(), 2);
    let a = &view.attempts[0];
    assert!(a.recorded);
    assert_eq!(a.served_model.as_deref(), Some("served"));
    assert_eq!(a.session.as_deref(), Some("s1"));
    assert_eq!(a.audit, Some(State::Done));
    assert_eq!(a.children.len(), 1, "the ghost candidate is not a child");
    assert_eq!(a.children[0].launch, child.id().as_str());
    let b = &view.attempts[1];
    assert!(
        !b.recorded,
        "no outcome: it never ended as far as the journal knows"
    );
    assert_eq!(b.predecessor.as_deref(), Some(first.as_str()));
    assert_eq!(b.children[0].launch, late.id().as_str());
    assert!(!view.complete, "a child launch is still open");
    late.seal(0);
    assert!(
        !tree(&data, parent.id()).expect("tree").complete,
        "the second attempt has no outcome"
    );
    parent.outcome(&row(&second, "s2"), &result(&second, "s2"));
    assert!(tree(&data, parent.id()).expect("tree").complete);

    // No prompt or response text reaches the journal.
    let journal =
        std::fs::read_to_string(journal_path(&data, LogFamily::Public, parent.id()).expect("path"))
            .expect("journal");
    assert!(!journal.contains("secret"), "{journal}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_broker_that_never_shut_down_seals_unsettled() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch.serving();
    launch.seal(101);
    assert!(
        !read_seal(&data, launch.id())
            .expect("read")
            .expect("sealed")
            .settled
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_unsettled_seal_is_never_complete() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch.set_settled(false);
    launch.set_settled(true);
    launch.seal(0);
    let view = tree(&data, launch.id()).expect("tree");
    assert!(
        !view.end.expect("sealed").settled,
        "a later true does not undo a false"
    );
    assert!(!view.complete);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_panic_records_each_owed_attempt_fences_and_wakes_waiters_with_a_refusal() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Message, None).expect("admit");
    launch
        .resolve(LogFamily::Private, Path::new("/p"), Some("sess"))
        .expect("resolve");
    let run = RunId::default();
    let reservation = crate::inflight::reserve(&data, &run)
        .expect("reserve")
        .map(Arc::new);
    let resume =
        crate::harness::SessionStart::Resume(crate::harness::SessionId::parse("sess").expect("id"));
    launch
        .attempt(&run, None, &resume, reservation)
        .expect("attempt");
    let audited = std::cell::RefCell::new(Vec::new());
    launch.reconcile_panic("task panicked: boom", &|r| {
        assert!(r.row.is_none(), "it never returned");
        audited.borrow_mut().push((
            r.run.as_str().to_owned(),
            r.session.map(str::to_owned),
            r.why.to_owned(),
        ));
        true
    });
    assert_eq!(
        *audited.borrow(),
        [(
            run.as_str().to_owned(),
            Some("sess".to_owned()),
            "task panicked: boom".to_owned()
        )]
    );
    // The waiter gets a receipt it will refuse, and the session is fenced
    // before it.
    let receipt = handoff::read(&data, &run)
        .expect("read")
        .expect("published");
    assert!(!receipt.sidecar_written && receipt.final_session.is_none());
    let sid = crate::harness::SessionId::parse("sess").expect("id");
    assert!(crate::broker::fence::check(&data, &sid).is_some());
    // The journal, in the private family, says what happened.
    let view = tree(&data, launch.id()).expect("tree");
    let a = &view.attempts[0];
    assert!(a.panicked && a.recorded);
    assert_eq!(a.audit, Some(State::Done));
    assert_eq!(a.sidecar, Some(State::Skipped));
    assert_eq!(a.handoff, Some(State::FailureReceipt));
    // A second reconciliation repeats nothing.
    launch.reconcile_panic("again", &|_| panic!("audited twice"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_panic_during_recovery_keeps_the_returned_attempts_real_outcome() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    let (first, second) = (RunId::default(), RunId::default());
    launch
        .attempt(&first, None, &fresh(), None)
        .expect("attempt");
    // The dead run's outcome is journaled before the auto-resume starts.
    launch.outcome(&row(&first, "s"), &result(&first, "s"));
    launch
        .attempt(&second, Some(&first), &fresh(), None)
        .expect("attempt");
    let rows = std::cell::RefCell::new(Vec::new());
    launch.reconcile_panic("boom", &|r| {
        rows.borrow_mut()
            .push((r.run.clone(), r.row.map(|row| row.model.clone())));
        true
    });
    let rows = rows.into_inner();
    assert_eq!(rows[0], (first.clone(), Some(Some("m".to_owned()))));
    assert_eq!(rows[1], (second.clone(), None));
    let view = tree(&data, launch.id()).expect("tree");
    assert!(!view.attempts[0].panicked, "the first attempt returned");
    assert_eq!(view.attempts[0].model.as_deref(), Some("m"));
    assert!(view.attempts[1].panicked);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_attempt_with_no_outcome_keeps_the_tree_incomplete() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    launch
        .attempt(&RunId::default(), None, &fresh(), None)
        .expect("attempt");
    launch.seal(0);
    assert!(!tree(&data, launch.id()).expect("tree").complete);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_handoff_already_published_before_the_panic_is_not_republished() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    let run = RunId::default();
    launch.attempt(&run, None, &fresh(), None).expect("attempt");
    launch.outcome(&row(&run, "s"), &result(&run, "s"));
    launch.settle(Some(&run), Obligation::Audit, State::Done);
    launch.settle(Some(&run), Obligation::Sidecar, State::Done);
    let payload = handoff::Handoff {
        schema: handoff::PROTOCOL,
        requested: run.clone(),
        interrupted: false,
        final_session: Some("s".into()),
        sidecar_written: true,
    };
    launch.payload(&payload);
    launch.begin(Some(&run), Obligation::Handoff);
    // Published, then the panic struck before the ledger heard of it.
    handoff::publish(&data, &payload).expect("publish");
    launch.reconcile_panic("boom", &|_| panic!("nothing owed"));
    let view = tree(&data, launch.id()).expect("tree");
    assert_eq!(view.attempts[0].handoff, Some(State::Done));
    let sid = crate::harness::SessionId::parse("s").expect("id");
    assert!(
        crate::broker::fence::check(&data, &sid).is_none(),
        "a handoff that landed needs no fence"
    );
    let _ = std::fs::remove_dir_all(root);
}
