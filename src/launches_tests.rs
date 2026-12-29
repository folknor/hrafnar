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
        sent: crate::harness::Sent::default(),
        credential: None,
        auth_inputs: Default::default(),
        prompt_cache_ttl: None,
        context_window: None,
        claudemd: None,
        harness_version: None,
        run_id: Some(run.clone()),
        _reservation: None,
        harness: crate::harness::Harness::Codex,
        output: Err(anyhow::anyhow!("x")),
        session_id: Some(session.into()),
        blocked: None,
        harness_home: None,
        transcript_span: None,
        digest: None,
        completed_epoch: 0,
        started_epoch: None,
        permissions: None,
        writable_roots: Vec::new(),
        model: None,
        effort: None,
        served: crate::harness::Served::default(),
        grok_trust: None,
        leftovers: crate::contained::Leftovers::default(),
    }
}

fn spec(start: crate::harness::SessionStart) -> crate::harness::LaunchSpec {
    let harness = crate::harness::Harness::Codex;
    crate::harness::LaunchSpec {
        harness,
        start,
        settings: crate::harness::RunSettings::from_profile(harness, None),
        prompt: "secret prompt".into(),
        root: "/p".into(),
    }
}

fn fresh() -> crate::harness::LaunchSpec {
    spec(crate::harness::SessionStart::Fresh { id: None })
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

/// What the exit status goes by: nothing relayed, a broker still serving, one
/// whose requests did not settle, and an attempt nobody saw end.
#[test]
fn a_launch_says_why_it_cannot_confirm_it_is_over() {
    let (root, data) = scratch();
    let admit = || Launch::admit(&data, None, Verb::Run, None).expect("admit");
    let launch = admit();
    assert_eq!(launch.unsettled(), None);
    launch.serving();
    assert!(launch.unsettled().is_some());
    launch.set_settled(true);
    assert_eq!(launch.unsettled(), None);
    launch.set_settled(false);
    let why = launch.unsettled().expect("unsettled");
    assert!(why.contains("nested runs"), "{why}");

    let launch = admit();
    launch
        .resolve(LogFamily::Public, &root, None)
        .expect("resolve");
    let run = RunId::default();
    launch
        .attempt(&run, None, &fresh(), None, 1)
        .expect("attempt");
    assert!(launch.unsettled().is_some());
    launch.launched_nothing(&run);
    assert_eq!(launch.unsettled(), None);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn labels_are_key_value_with_a_checked_key_each_given_once() {
    let ok = parse_labels(&["item=BUG-717".into(), "role=implementer".into()]).expect("ok");
    assert_eq!(ok["item"], "BUG-717");
    assert_eq!(
        parse_labels(&["a=b=c".into()]).expect("value keeps its =")["a"],
        "b=c"
    );
    for bad in ["item", "=x", "Item=x", "item=", "it em=x"] {
        assert!(parse_labels(&[bad.into()]).is_err(), "{bad}");
    }
    assert!(parse_labels(&["a=1".into(), "a=2".into()]).is_err());
}

#[test]
fn a_launchs_tags_are_on_its_receipt() {
    let (root, data) = scratch();
    let tags = Tags {
        labels: parse_labels(&["item=x".into()]).expect("labels"),
        claude_code_session: Some("orch".into()),
        caller: None,
        submission: Some("nonce".into()),
        origin_host: Some("elsewhere".into()),
    };
    let launch = Launch::admit_tagged(&data, None, Verb::Run, None, tags.clone()).expect("admit");
    assert_eq!(launch.tags(), &tags);
    let receipt = read_receipt(&data, launch.id())
        .expect("read")
        .expect("receipt");
    assert_eq!(receipt.tags, tags);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn admission_takes_its_caller_from_the_hook_observation_of_its_id() {
    let (root, data) = scratch();
    let seen = |agent: Option<&str>| crate::callers::Observation {
        session: "orch".into(),
        tool_use_id: "toolu_1".into(),
        agent_id: agent.map(Into::into),
        agent_type: None,
        run: None,
        observed_epoch: 1,
    };
    crate::callers::record(&data, "by-agent", &seen(Some("a1"))).expect("record");
    crate::callers::record(&data, "relayed", &seen(None)).expect("record");
    let tags = Tags {
        claude_code_session: Some("orch".into()),
        ..Tags::default()
    };
    let id = |s: &str| Some(LaunchId::try_from(s.to_owned()).expect("id"));
    let launch =
        Launch::admit_tagged(&data, id("by-agent"), Verb::Run, None, tags.clone()).expect("admit");
    let expected = Some(crate::callers::Caller::Agent {
        session: "orch".into(),
        agent_id: "a1".into(),
        agent_type: None,
    });
    assert_eq!(launch.tags().caller, expected);
    let receipt = read_receipt(&data, launch.id())
        .expect("read")
        .expect("receipt");
    assert_eq!(receipt.tags.caller, expected);
    // A relayed launch's entry session did not send it: no caller.
    let parent = RunId::default();
    let relayed =
        Launch::admit_tagged(&data, id("relayed"), Verb::Run, Some(&parent), tags.clone())
            .expect("admit");
    assert_eq!(relayed.tags().caller, None);
    // Its parent's worker hook did: an observation scoped to that run.
    let worker = crate::callers::Observation {
        session: "worker".into(),
        run: Some(parent.as_str().to_owned()),
        ..seen(Some("w1"))
    };
    crate::callers::record(&data, "from-worker", &worker).expect("record");
    let from_worker = Launch::admit_tagged(
        &data,
        id("from-worker"),
        Verb::Run,
        Some(&parent),
        tags.clone(),
    )
    .expect("admit");
    assert_eq!(
        from_worker.tags().caller,
        Some(crate::callers::Caller::Agent {
            session: "worker".into(),
            agent_id: "w1".into(),
            agent_type: None,
        })
    );
    // No observation of a minted id: unknown, never main.
    let minted = Launch::admit_tagged(&data, None, Verb::Run, None, tags).expect("admit");
    assert_eq!(minted.tags().caller, None);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_attempts_transcript_is_its_sessions_lookup_over_the_session_log() {
    let (root, data) = scratch();
    let sid = "0b7a4c2e-1111-4222-8333-944455556699";
    // Config a holds the transcript; config b's projects cannot be listed.
    let (a, b) = (root.join("config-a"), root.join("config-b"));
    let file = a.join("projects/-p").join(format!("{sid}.jsonl"));
    std::fs::create_dir_all(file.parent().expect("dir")).expect("a");
    std::fs::write(&file, "{}\n").expect("transcript");
    std::fs::create_dir_all(&b).expect("b");
    std::fs::write(b.join("projects"), "not a directory").expect("b projects");
    let claude_row = |run: &RunId, config: &Path| {
        let mut r = row(run, sid);
        r.harness = "claude".into();
        r.project = root.to_string_lossy().into_owned();
        r.claude_config_dir = Some(config.into());
        r
    };
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    let run = RunId::default();
    launch
        .attempt(&run, None, &fresh(), None, 7)
        .expect("attempt");
    launch.outcome(&claude_row(&run, &a), &result(&run, sid));
    // Not in the session log yet: the journal row alone is no session.
    let view = tree(&data, launch.id()).expect("tree");
    assert!(view.attempts[0].transcript.is_none());
    // The session ran under both directories: one copy seen beside a
    // directory that could not be searched is not found.
    let scope =
        crate::data::LogScope::new(crate::data::AuditId::from_record("x").expect("id"), false);
    assert!(crate::sessions::append(
        &data,
        &scope,
        &claude_row(&RunId::default(), &b)
    ));
    assert!(crate::sessions::append(
        &data,
        &scope,
        &claude_row(&run, &a)
    ));
    let view = tree(&data, launch.id()).expect("tree");
    let transcript = view.attempts[0].transcript.as_ref().expect("transcript");
    assert_eq!(transcript.status, "unreadable");
    assert_eq!(transcript.paths, vec![file.to_string_lossy().into_owned()]);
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
fn an_attempt_carries_its_own_usage_ledger_from_the_outcome() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    let run = RunId::default();
    launch
        .attempt(&run, None, &fresh(), None, 7)
        .expect("attempt");
    let mut with_ledger = row(&run, "s1");
    let ledger = crate::harness::UsageLedger {
        complete: true,
        partial_reasons: Default::default(),
        models: std::collections::BTreeMap::from([(
            "gpt".to_owned(),
            crate::harness::ModelUsage {
                input: 7,
                output: 3,
                ..Default::default()
            },
        )]),
    };
    with_ledger.usage_ledger = Some(ledger.clone());
    launch.outcome(&with_ledger, &result(&run, "s1"));
    let view = tree(&data, launch.id()).expect("tree");
    assert_eq!(view.attempts[0].usage_ledger.as_ref(), Some(&ledger));
    let json = serde_json::to_value(&view).expect("json");
    assert_eq!(
        json["attempts"][0]["usage_ledger"]["models"]["gpt"]["input"],
        7
    );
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
        .attempt(&first, None, &fresh(), None, 7)
        .expect("attempt");
    parent.outcome(&row(&first, "s1"), &result(&first, "s1"));
    parent.settle(Some(&first), Obligation::Audit, State::Done);
    parent
        .attempt(&second, Some(&first), &fresh(), None, 7)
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
    // Both attempts saw their keepers end clean.
    parent.verdict(&first, Ok(()), Vec::new());
    parent.verdict(&second, Ok(()), Vec::new());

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
    assert!(
        !view.complete,
        "the parent and a child launch are still open"
    );
    late.seal(0);
    // Sealed only once its children are: a seal made while one was open
    // could not certify the subtree, and would never read complete.
    parent.seal(1);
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
fn a_panic_records_each_owed_attempt_keeps_its_claim_and_wakes_waiters_with_a_refusal() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Message, None).expect("admit");
    launch
        .resolve(LogFamily::Private, Path::new("/p"), Some("sess"))
        .expect("resolve");
    let sid = crate::harness::SessionId::parse("sess").expect("id");
    // Claimed before the resume could launch, as `Run::spawn` does.
    launch.claim(&sid).expect("claim");
    let run = RunId::default();
    let reservation = crate::inflight::reserve(&data, &run)
        .expect("reserve")
        .map(Arc::new);
    let resume = spec(crate::harness::SessionStart::Resume(sid.clone()));
    launch
        .attempt(&run, None, &resume, reservation, 7)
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
    // The waiter gets a receipt it will refuse, and the claim is kept: the
    // attempt never reported its teardown.
    let receipt = handoff::read(&data, &run)
        .expect("read")
        .expect("published");
    assert!(!receipt.sidecar_written && receipt.final_session.is_none());
    let why = launch.release_claims().expect("kept");
    assert!(why.contains("panic"), "{why}");
    assert!(matches!(
        crate::claims::observe(&data, &sid, None),
        crate::claims::Seen::Refused(_)
    ));
    // The journal, in the private family, says what happened.
    let view = tree(&data, launch.id()).expect("tree");
    let a = &view.attempts[0];
    assert!(a.panicked && a.recorded);
    assert_eq!(a.harness.as_deref(), Some("codex"));
    assert_eq!(a.kind.as_deref(), Some("session"), "a resume, not a run");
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
        .attempt(&first, None, &fresh(), None, 7)
        .expect("attempt");
    // The dead run's outcome is journaled before the auto-resume starts.
    launch.outcome(&row(&first, "s"), &result(&first, "s"));
    // The recovery began later than its launch did.
    launch
        .attempt(&second, Some(&first), &fresh(), None, 9)
        .expect("attempt");
    let rows = std::cell::RefCell::new(Vec::new());
    launch.reconcile_panic("boom", &|r| {
        rows.borrow_mut().push((
            r.run.clone(),
            r.row.map(|row| row.model.clone()),
            r.started_epoch,
        ));
        true
    });
    let rows = rows.into_inner();
    assert_eq!(rows[0], (first.clone(), Some(Some("m".to_owned())), 7));
    assert_eq!(rows[1], (second.clone(), None, 9), "its own start");
    let view = tree(&data, launch.id()).expect("tree");
    assert!(!view.attempts[0].panicked, "the first attempt returned");
    assert_eq!(view.attempts[0].model.as_deref(), Some("m"));
    assert_eq!(view.attempts[0].started_epoch, Some(7));
    assert!(view.attempts[1].panicked);
    assert_eq!(view.attempts[1].started_epoch, Some(9));
    // The prompts each attempt was admitted with stay out of the journal.
    let path = journal_path(&data, LogFamily::Public, launch.id()).expect("path");
    let journal = std::fs::read_to_string(path).expect("journal");
    assert!(!journal.contains("secret"), "{journal}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_attempt_with_no_outcome_keeps_the_tree_incomplete() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    let run = RunId::default();
    launch
        .attempt(&run, None, &fresh(), None, 7)
        .expect("attempt");
    // Its processes are confirmed over, so the seal certifies: what keeps
    // the tree incomplete is the missing outcome alone.
    launch.verdict(&run, Ok(()), Vec::new());
    launch.seal(0);
    assert!(
        read_seal(&data, launch.id())
            .expect("read")
            .expect("sealed")
            .certifies()
    );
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
    launch
        .attempt(&run, None, &fresh(), None, 7)
        .expect("attempt");
    launch.outcome(&row(&run, "s"), &result(&run, "s"));
    launch.settle(Some(&run), Obligation::Audit, State::Done);
    launch.settle(Some(&run), Obligation::Sidecar, State::Done);
    let payload = handoff::Handoff {
        schema: handoff::PROTOCOL,
        requested: run.clone(),
        interrupted: false,
        answered: false,
        final_session: Some("s".into()),
        sidecar_written: true,
        final_run: None,
        audit_only: false,
        delivery: None,
    };
    launch.payload(&payload);
    launch.begin(Some(&run), Obligation::Handoff);
    // Published, then the panic struck before the ledger heard of it.
    handoff::publish(&data, &payload).expect("publish");
    launch.reconcile_panic("boom", &|_| panic!("nothing owed"));
    let view = tree(&data, launch.id()).expect("tree");
    assert_eq!(view.attempts[0].handoff, Some(State::Done));
    let _ = std::fs::remove_dir_all(root);
}

/// An attempt that ran in session `s`, fully recorded.
fn recorded_attempt(launch: &Launch, sid: &crate::harness::SessionId) -> RunId {
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    launch.claim(sid).expect("claim");
    let run = RunId::default();
    launch
        .attempt(&run, None, &fresh(), None, 7)
        .expect("attempt");
    launch.settle(Some(&run), Obligation::Audit, State::Done);
    launch.settle(Some(&run), Obligation::Sidecar, State::Done);
    launch.settle(Some(&run), Obligation::Handoff, State::Done);
    run
}

#[test]
fn claims_lift_only_on_a_clean_recorded_launch() {
    let (root, data) = scratch();
    let sid = crate::harness::SessionId::parse("s").expect("id");
    let clean = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    let run = recorded_attempt(&clean, &sid);
    clean.verdict(&run, Ok(()), Vec::new());
    assert_eq!(clean.release_claims(), None);
    assert!(matches!(
        crate::claims::observe(&data, &sid, None),
        crate::claims::Seen::Free
    ));

    // Survivors: kept, and the reason is what refuses the next message.
    let dirty = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    let run = recorded_attempt(&dirty, &sid);
    dirty.verdict(&run, Err("a keeper left survivors".into()), Vec::new());
    let why = dirty.release_claims().expect("kept");
    assert!(why.contains("survivors"), "{why}");
    match crate::claims::observe(&data, &sid, None) {
        crate::claims::Seen::Refused(why) => assert!(why.contains("survivors"), "{why}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&root);

    // Clean teardown, but its row never landed: kept all the same.
    let (root, data) = scratch();
    let unrecorded = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    let run = recorded_attempt(&unrecorded, &sid);
    unrecorded.settle(Some(&run), Obligation::Sidecar, State::Failed);
    unrecorded.verdict(&run, Ok(()), Vec::new());
    let why = unrecorded.release_claims().expect("kept");
    assert!(why.contains("not recorded"), "{why}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_fresh_id_that_is_already_recorded_is_never_bound() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    let scope = crate::data::LogScope::new(
        crate::data::AuditId::from_record("audit").expect("id"),
        false,
    );
    let mut old = row(&RunId::default(), "old");
    old.project = "/p".into();
    assert!(crate::sessions::append(&data, &scope, &old));
    let err = launch.bind_fresh("old").expect_err("already recorded");
    assert!(err.contains("already recorded"), "{err}");
    assert!(launch.may_record("old").is_err(), "and never recorded");
    let sid = crate::harness::SessionId::parse("old").expect("id");
    assert!(launch.claim(&sid).is_err(), "nor resumed");
    launch.bind_fresh("new").expect("a new id binds");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_launch_closes_to_messages_once_and_keeps_its_first_reason() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    assert!(read_closure(&data, launch.id()).expect("read").is_none());
    launch.close_mailbox(Declines::Cap);
    launch.close_mailbox(Declines::Stopping);
    let closure = read_closure(&data, launch.id())
        .expect("read")
        .expect("closed");
    assert_eq!(closure.declines, Declines::Cap);
    assert!(closure.describe(launch.id()).contains("as many messages"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_refusal_is_recorded_on_the_seal() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("launch");
    let refusal = Refusal {
        reason: RefusalReason::RequiredNestedBrokerUnavailable,
        detail: Some(RefusalDetail::SocketPathTooLong),
        harness_version: None,
    };
    launch.seal_with(1, Some(refusal.clone()));
    let seal = read_seal(&data, launch.id())
        .expect("read")
        .expect("sealed");
    assert_eq!(seal.refusal, Some(refusal));
    assert!(seal.certifies(), "a refusal settles like any other end");
    let json = serde_json::to_value(&seal).expect("encode");
    assert_eq!(
        json["refusal"],
        serde_json::json!({
            "reason": "required_nested_broker_unavailable",
            "detail": "socket_path_too_long",
        })
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_recovery_is_journaled_and_the_normal_seal_names_the_selected_attempt() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    // Nothing resolved: the intent cannot be written, so no replacement may
    // be admitted.
    let (first, second) = (RunId::default(), RunId::default());
    assert!(
        launch
            .recovery_intent(&first, RecoveryKind::ClaudeToken)
            .is_err()
    );
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    launch
        .recovery_intent(&first, RecoveryKind::ClaudeToken)
        .expect("intent");
    launch
        .recovery_outcome(&first, Some(&second), Some(Entry::Uncertain), false)
        .expect("outcome");
    let path = journal_path(&data, LogFamily::Public, launch.id()).expect("path");
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(path)
        .expect("journal")
        .lines()
        .map(|l| serde_json::from_str(l).expect("line"))
        .collect();
    assert_eq!(lines[1]["event"], "recovery_intent");
    assert_eq!(lines[1]["kind"], "claude_token");
    assert_eq!(lines[2]["event"], "recovery_outcome");
    assert_eq!(lines[2]["entry"], "uncertain");
    assert_eq!(lines[2]["replacement"], second.as_str());
    assert_eq!(lines[2]["selected"], false);
    assert!(
        tree(&data, launch.id())
            .expect("tree")
            .unreadable
            .is_empty(),
        "this build reads its own recovery events"
    );
    launch.select(&second);
    launch.select(&first);
    launch.seal_with(8, None);
    let seal = read_seal(&data, launch.id())
        .expect("read")
        .expect("sealed");
    assert_eq!(
        seal.selected.as_deref(),
        Some(first.as_str()),
        "the last stands"
    );
    // A panic seal never knows what the command would have reported.
    let panicked = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    panicked.select(&first);
    panicked.seal(101);
    let seal = read_seal(&data, panicked.id())
        .expect("read")
        .expect("sealed");
    assert_eq!(seal.selected, None);
    let _ = std::fs::remove_dir_all(root);
}

fn check(harness: crate::harness::Harness, printed: &str) -> crate::harness::VersionCheck {
    let found = crate::harness::HarnessVersion::read(harness, printed).expect("a version");
    crate::harness::VersionCheck::of(harness, &found, 7)
}

/// A version refusal carries its whole check, so a reader needs nothing but
/// the seal to explain it.
#[test]
fn a_version_refusal_carries_its_check() {
    use crate::harness::Harness;
    let (root, data) = scratch();
    for (printed, reason) in [
        ("2.1.351 (Claude Code)", "harness_version_below_minimum"),
        ("2.2.0 (Claude Code)", "harness_version_not_yet_supported"),
    ] {
        let launch = Launch::admit(&data, None, Verb::Run, None).expect("launch");
        let found = check(Harness::Claude, printed);
        launch.seal_with(1, Some(Refusal::of_version(found.clone())));
        let view = serde_json::to_value(tree(&data, launch.id()).expect("tree")).expect("json");
        let refusal = &view["end"]["refusal"];
        assert_eq!(refusal["reason"], reason);
        let carried: crate::harness::VersionCheck =
            serde_json::from_value(refusal["harness_version"].clone()).expect("the check");
        assert_eq!(carried, found);
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_attempt_carries_its_version_check_from_the_outcome() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    let run = RunId::default();
    launch
        .attempt(&run, None, &fresh(), None, 7)
        .expect("attempt");
    let mut with_version = row(&run, "s1");
    let found = check(crate::harness::Harness::Claude, "2.1.352 (Claude Code)");
    with_version.harness_version = Some(found.clone());
    with_version.reported_version = Some("2.1.353".into());
    launch.outcome(&with_version, &result(&run, "s1"));
    let view = tree(&data, launch.id()).expect("tree");
    assert_eq!(view.attempts[0].harness_version.as_ref(), Some(&found));
    assert_eq!(
        view.attempts[0].reported_version.as_deref(),
        Some("2.1.353"),
        "what claude said of itself stays apart"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// The journal attempt keeps the verdict its row carried, and an outcome
/// line without one reads as none.
#[test]
fn an_attempt_outcome_keeps_its_blocked_verdict() {
    let (root, data) = scratch();
    let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    launch
        .resolve(LogFamily::Public, Path::new("/p"), None)
        .expect("resolve");
    let verdict = crate::harness::Blocked {
        auth_reason: None,
        kind: crate::harness::BlockKind::Auth,
        text: "Not logged in".into(),
        reset: None,
    };
    let (first, second) = (RunId::default(), RunId::default());
    launch
        .attempt(&first, None, &fresh(), None, 7)
        .expect("attempt");
    let mut refused = row(&first, "s1");
    refused.blocked = Some(verdict.clone());
    launch.outcome(&refused, &result(&first, "s1"));
    launch
        .attempt(&second, None, &fresh(), None, 8)
        .expect("attempt");
    launch.outcome(&row(&second, "s2"), &result(&second, "s2"));
    let mut unreadable = Vec::new();
    let blocked: Vec<_> = read_events(&data, launch.id(), &mut unreadable)
        .into_iter()
        .filter_map(|event| match event {
            Event::Outcome { row, .. } => Some(row.blocked),
            _ => None,
        })
        .collect();
    assert!(unreadable.is_empty(), "{unreadable:?}");
    assert_eq!(blocked, vec![Some(verdict), None]);
    let _ = std::fs::remove_dir_all(root);
}

/// A preflight belongs to its launch from before it spawns: until its
/// teardown is known to be clean, the launch cannot certify.
#[test]
fn a_launch_answers_for_its_preflights() {
    let (root, data) = scratch();
    let admitted = || {
        let launch = Launch::admit(&data, None, Verb::Run, None).expect("admit");
        launch
            .resolve(LogFamily::Public, Path::new("/p"), None)
            .expect("resolve");
        launch
    };
    let certified = |launch: &Launch| {
        launch.seal(1);
        read_seal(&data, launch.id())
            .expect("read")
            .expect("sealed")
            .certifies()
    };
    let clean = admitted();
    for what in [Preflight::VersionCheck, Preflight::ClaudeTokenCommand] {
        clean.begin_preflight(what).expect("journaled").over(Ok(()));
    }
    assert!(certified(&clean));
    let unclean = admitted();
    unclean
        .begin_preflight(Preflight::ClaudeTokenCommand)
        .expect("journaled")
        .over(Err("it left survivors".into()));
    assert!(!certified(&unclean));
    let unseen = admitted();
    drop(
        unseen
            .begin_preflight(Preflight::VersionCheck)
            .expect("journaled"),
    );
    assert!(!certified(&unseen), "nobody saw it end");
    // A preflight is neither an attempt nor something a reader trips over.
    let view = tree(&data, clean.id()).expect("tree");
    assert!(view.complete && view.attempts.is_empty() && view.unreadable.is_empty());
    // With nowhere to record it, it is not begun.
    let unresolved = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    assert!(unresolved.begin_preflight(Preflight::VersionCheck).is_err());
    assert!(certified(&unresolved), "and nothing is owed for it");
    let _ = std::fs::remove_dir_all(root);
}

/// A seal a newer hrafnar wrote, with a refusal this one does not know,
/// still reads and still certifies its launch: an unreadable seal would
/// keep its parent from ever settling.
#[test]
fn a_seal_with_an_unknown_refusal_still_certifies() {
    let (root, data) = scratch();
    let parent = RunId::default();
    let child = Launch::admit(&data, None, Verb::Run, Some(&parent)).expect("child");
    let bytes = serde_json::to_vec(&serde_json::json!({
        "schema": SEAL_SCHEMA,
        "exit_code": 1,
        "settled": true,
        "ended_epoch": 0,
        "refusal": {"reason": "some_future_reason", "detail": "some_future_detail"},
    }))
    .expect("encode");
    publish_new(
        &ids_dir(&data)
            .expect("dir")
            .join(format!("{}.end", child.id().as_str())),
        &bytes,
    )
    .expect("seal");
    let seal = read_seal(&data, child.id()).expect("read").expect("sealed");
    assert_eq!(
        seal.refusal,
        Some(Refusal {
            reason: RefusalReason::Unknown,
            detail: Some(RefusalDetail::Unknown),
            harness_version: None,
        })
    );
    assert!(children_settled(&data, std::slice::from_ref(&parent)));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_child_launch_settles_its_parent_only_when_certified_or_empty() {
    let (root, data) = scratch();
    let parent = RunId::default();
    assert!(children_settled(&data, std::slice::from_ref(&parent)));
    // Admitted, owner alive, no seal: open.
    let child = Launch::admit(&data, None, Verb::Message, Some(&parent)).expect("child");
    assert!(!children_settled(&data, std::slice::from_ref(&parent)));
    child.seal(0);
    assert!(
        children_settled(&data, std::slice::from_ref(&parent)),
        "sealed with nothing started: certified"
    );
    // A seal of the old schema certified only the broker.
    let legacy = Launch::admit(&data, None, Verb::Run, Some(&parent)).expect("child");
    let seal = Seal {
        schema: 1,
        exit_code: 0,
        settled: true,
        ended_epoch: 0,
        refusal: None,
        selected: None,
    };
    publish_new(
        &ids_dir(&data)
            .expect("dir")
            .join(format!("{}.end", legacy.id().as_str())),
        &serde_json::to_vec(&seal).expect("encode"),
    )
    .expect("legacy seal");
    assert!(!children_settled(&data, std::slice::from_ref(&parent)));
    let _ = std::fs::remove_dir_all(root);

    // An owner gone without sealing: settled only if it journaled nothing.
    let (root, data) = scratch();
    let me = std::process::id();
    let start = crate::process::stat_ppid_start(me).map(|(_, s)| s);
    let gone = |data: &DataDir, journal: Option<&str>| {
        let id = LaunchId::mint();
        let edge = children_dir(data, parent.as_str()).expect("dir");
        std::fs::create_dir_all(&edge).expect("mkdir");
        std::fs::write(edge.join(id.as_str()), "").expect("edge");
        let receipt = Receipt {
            schema: SCHEMA,
            launch: id.clone(),
            verb: Verb::Message,
            hostname: "h".into(),
            // Our pid with another start time: a reused pid, so gone.
            owner: crate::process::ProcessIdentity::recorded(me, start.map(|s| s + 1))
                .expect("owner"),
            started_epoch: 0,
            parent_run: Some(parent.as_str().to_owned()),
            tags: Tags::default(),
        };
        publish_new(
            &ids_dir(data).expect("dir").join(id.as_str()),
            &serde_json::to_vec(&receipt).expect("encode"),
        )
        .expect("receipt");
        if let Some(line) = journal {
            let path = journal_path(data, LogFamily::Public, &id).expect("path");
            crate::fsutil::append_jsonl(&path, line.as_bytes()).expect("journal");
        }
    };
    let encoded = |event: &Event| serde_json::to_string(event).expect("encode");
    let resolved = encoded(&Event::Resolved {
        project: "/p".into(),
        session: None,
        harness: None,
        profile: None,
    });
    let preflight = |what| encoded(&Event::PreflightStarted { what, epoch: 0 });
    let attempt = encoded(&Event::Attempt {
        run_id: RunId::default().as_str().to_owned(),
        predecessor: None,
        start: "resume".into(),
        session: None,
        started_epoch: None,
    });
    gone(&data, None);
    gone(&data, Some(&resolved));
    assert!(
        children_settled(&data, std::slice::from_ref(&parent)),
        "reaped having started nothing: settled"
    );
    let _ = std::fs::remove_dir_all(root);
    for (line, why) in [
        (attempt, "reaped mid-attempt without a seal"),
        (
            preflight(Preflight::VersionCheck),
            "its version probe may still be running",
        ),
        (
            preflight(Preflight::ClaudeTokenCommand),
            "its token command may still be running",
        ),
        (
            r#"{"event":"some_future_event"}"#.to_owned(),
            "an event this build does not know could be a spawn",
        ),
    ] {
        let (root, data) = scratch();
        gone(&data, Some(&line));
        assert!(
            !children_settled(&data, std::slice::from_ref(&parent)),
            "not settled: {why}"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn open_lists_unsealed_launches_of_a_live_owner_with_their_journal() {
    let (root, data) = scratch();
    assert!(
        open(&data).launches.is_empty(),
        "no store yet: nothing open"
    );
    let tags = Tags {
        labels: parse_labels(&["item=86".into()]).expect("labels"),
        ..Tags::default()
    };
    let running = Launch::admit_tagged(&data, None, Verb::Run, None, tags).expect("admit");
    let origin = crate::harness::ProfileOrigin {
        layer: "global".into(),
        table: "[profiles.review.codex]".into(),
    };
    running
        .resolve_selected(
            LogFamily::Private,
            Path::new("/p"),
            None,
            Some((crate::harness::Harness::Codex, Some(&origin))),
        )
        .expect("resolve");
    let first = RunId::default();
    running
        .attempt(&first, None, &fresh(), None, 7)
        .expect("attempt");
    running.outcome(&row(&first, "s1"), &result(&first, "s1"));
    let second = RunId::default();
    running
        .attempt(&second, Some(&first), &fresh(), None, 9)
        .expect("attempt");
    let queued = Launch::admit(&data, None, Verb::Message, None).expect("admit");
    let ended = Launch::admit(&data, None, Verb::Run, None).expect("admit");
    ended.seal(0);
    // Another host's receipt names a pid that means nothing here.
    let foreign = LaunchId::mint();
    let receipt = Receipt {
        schema: SCHEMA,
        launch: foreign.clone(),
        verb: Verb::Run,
        hostname: format!("not-{}", crate::config::hostname()),
        owner: crate::process::ProcessIdentity::observe(std::process::id()).expect("me"),
        started_epoch: 0,
        parent_run: None,
        tags: Tags::default(),
    };
    publish_new(
        &ids_dir(&data).expect("dir").join(foreign.as_str()),
        &serde_json::to_vec(&receipt).expect("encode"),
    )
    .expect("receipt");

    let scan = open(&data);
    assert!(scan.unreadable.is_empty(), "{:?}", scan.unreadable);
    let ids: std::collections::BTreeSet<&str> =
        scan.launches.iter().map(|l| l.launch.as_str()).collect();
    assert_eq!(
        ids,
        [running.id().as_str(), queued.id().as_str()]
            .into_iter()
            .collect()
    );
    let listed = scan
        .launches
        .iter()
        .find(|l| l.launch == running.id().as_str())
        .expect("running");
    assert_eq!(listed.project.as_deref(), Some("/p"));
    assert_eq!(listed.harness.as_deref(), Some("codex"));
    assert_eq!(listed.profile.as_ref(), Some(&origin));
    assert_eq!(listed.tags.labels["item"], "86");
    assert_eq!(listed.owner, Liveness::Alive);
    assert_eq!(listed.attempts.len(), 2);
    assert!(listed.attempts[0].outcome);
    assert_eq!(listed.attempts[0].session.as_deref(), Some("s1"));
    assert!(!listed.attempts[1].outcome);
    assert_eq!(
        listed.attempts[1].predecessor.as_deref(),
        Some(first.as_str())
    );
    let message = scan
        .launches
        .iter()
        .find(|l| l.launch == queued.id().as_str())
        .expect("queued");
    assert!(message.project.is_none() && message.attempts.is_empty());
    running.seal(0);
    queued.seal(0);
    assert!(open(&data).launches.is_empty(), "sealed: nothing open");
    let _ = std::fs::remove_dir_all(root);
}
