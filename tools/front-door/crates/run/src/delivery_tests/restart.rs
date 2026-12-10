use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestartMode {
    Pending,
    Retryable,
    UncertainAbsent,
    UncertainPresent,
    UncertainOther,
    AmbiguousError,
    UncertainBindingMismatch,
    Cancelled,
    LateCancel,
    DefiniteFailed,
    BindingMismatch,
    HeadMismatch,
    WriterBusy,
    EffectsBusy,
}

#[derive(Clone, Copy, Debug)]
enum ExpectedReceipt {
    Done,
    Cancelled,
    Failed,
}

macro_rules! delivery_restart_cases {
    ($($name:ident: $mode:ident => $receipt:ident),+ $(,)?) => {$(
        #[test]
        fn $name() -> std::result::Result<(), Box<dyn std::error::Error>> {
            delivery_restart_case(RestartMode::$mode, ExpectedReceipt::$receipt)
        }
    )+};
}

delivery_restart_cases! {
    delivery_restart_pending: Pending => Done,
    delivery_restart_retryable: Retryable => Done,
    delivery_restart_uncertain_absent: UncertainAbsent => Done,
    delivery_restart_uncertain_present: UncertainPresent => Done,
    delivery_restart_uncertain_other: UncertainOther => Done,
    delivery_restart_ambiguous_error: AmbiguousError => Done,
    delivery_restart_uncertain_binding_mismatch: UncertainBindingMismatch => Failed,
    delivery_restart_cancelled: Cancelled => Cancelled,
    delivery_restart_late_cancel: LateCancel => Done,
    delivery_restart_definite_failed: DefiniteFailed => Failed,
    delivery_restart_binding_mismatch: BindingMismatch => Failed,
    delivery_restart_head_mismatch: HeadMismatch => Failed,
    delivery_restart_writer_busy: WriterBusy => Done,
    delivery_restart_effects_busy: EffectsBusy => Done,
}

fn delivery_restart_case(
    mode: RestartMode,
    expected_receipt: ExpectedReceipt,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let mut fixture = PrepareFixture::new()?;
    let execution = registered_landed_writer_fixture(&fixture)?;
    if mode == RestartMode::AmbiguousError {
        let git = provenant_os::git::git_executable().ok_or("git")?;
        let wrapper = fixture.root.join("ambiguous-git");
        fixture.executable(&wrapper, &format!("#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = push ]; then '{}' \"$@\" || exit $?; exit 1; fi\ndone\nexec '{}' \"$@\"\n", git.display(), git.display()))?;
        fixture
            .environment
            .push(("PROVENANT_GIT".into(), wrapper.into_os_string()));
    }
    let host = fixture.prepare()?;
    let base = host.head(&fixture.writer)?;
    fixture.commit(&fixture.writer.worktree, "writer change")?;
    let head = host.head(&fixture.writer)?;
    let (clock, cancel) = (tests::clock(), provenant_core::CancelToken::new());
    let call = tests::call(&clock, &cancel);
    let store = RunStore::open(&execution, &call)?;
    let mut input = tests::input();
    input.request.task.writer = Some(fixture.writer.clone());
    input.request.task.deliver = Some(fixture.request.clone());
    store.create(&input, &call)?;
    let id = input.attempt_id;
    let attempt = store.attempt_dir(id, false)?;
    let scope = RunStore::scope(&store.record(id, &call)?);
    let mut driver = crate::settlement::Guard::claim(&attempt, scope, &clock)?.ok_or("driver")?;
    driver.set_base(base)?;
    driver.set_head(head)?;
    driver.advance(crate::settlement::Phase::Record)?;
    drop(driver);
    host.seal_launch_binding(&attempt, scope)?;
    if matches!(
        mode,
        RestartMode::BindingMismatch | RestartMode::UncertainBindingMismatch
    ) {
        let other = fixture.root.join("other.git");
        fixture.git(&["init", "--bare", "-q", other.to_str().ok_or("other")?])?;
        fixture.git(&[
            "remote",
            "set-url",
            "--push",
            "origin",
            other.to_str().ok_or("other")?,
        ])?;
    }
    if mode == RestartMode::HeadMismatch {
        fixture.commit(&fixture.writer.worktree, "after the sealed head")?;
    }
    artifacts::seal(
        &attempt,
        "writer-terminal.json",
        &db::bytes(&writer::WriterTerminal {
            schema_version: 1,
            head,
            pushed_head: None,
            stop_work: None,
            warnings: Vec::new(),
        })?,
        RECORD_LIMIT,
    )?;
    let initial = if mode == RestartMode::Retryable {
        EffectDisposition::Failed {
            reason: "prepare failed before start".into(),
            retryable: true,
        }
    } else {
        EffectDisposition::Pending
    };
    artifacts::seal(
        &attempt,
        "terminal-effects.json",
        &db::bytes(&store::TerminalEffects {
            schema_version: 1,
            scope,
            effects: vec![
                (SettlementEffect::GitImport, EffectDisposition::Done),
                (SettlementEffect::ManifestConflict, EffectDisposition::Done),
                (SettlementEffect::Delivery, initial),
            ],
        })?,
        RECORD_LIMIT,
    )?;
    let lock = attempt.try_lock(
        std::ffi::OsStr::new("custody.lock"),
        provenant_os::fs::LockMode::Exclusive,
    )?;
    drop(lock);
    let observed = tests::exit();
    let publication = tests::publication();
    dispatch_tests::seal_exit(&store, &observed)?;
    let record = store.publish_terminal(id, 1, &publication, &observed, &call)?;
    let decision =
        artifacts::read_sealed(&attempt, "terminal-pending.json", RECORD_LIMIT)?.unwrap();
    if matches!(
        mode,
        RestartMode::UncertainAbsent
            | RestartMode::UncertainPresent
            | RestartMode::UncertainOther
            | RestartMode::UncertainBindingMismatch
    ) {
        if matches!(
            mode,
            RestartMode::UncertainPresent | RestartMode::UncertainOther
        ) {
            let remote_head = if mode == RestartMode::UncertainPresent {
                head
            } else {
                base
            };
            fixture.lane_git(&[
                "push",
                "origin",
                &format!("{remote_head}:refs/heads/{}", fixture.request.branch),
            ])?;
        }
        let hook = fixture.root.join("remote.git/hooks/pre-receive");
        fixture.executable(
            &hook,
            &format!(
                "#!/bin/sh\nprintf 'push\\n' >> '{}'\n",
                fixture.root.join("pushes").display()
            ),
        )?;
        artifacts::seal(
            &attempt,
            "delivery-started.json",
            &db::bytes(&WriterDeliveryReceipt {
                extra: Default::default(),
                schema_version: 1,
                remote: fixture.request.remote.clone(),
                branch: fixture.request.branch.clone(),
                head: Some(head),
                review_acceptance: None,
                state: WriterDeliveryState::Failed {
                    reason: None,
                    extra: Default::default(),
                    stage: WriterDeliveryStage::Interrupted,
                },
                integration: None,
            })?,
            RECORD_LIMIT,
        )?;
    } else if mode == RestartMode::AmbiguousError {
        let hook = fixture.root.join("remote.git/hooks/pre-receive");
        fixture.executable(
            &hook,
            &format!(
                "#!/bin/sh\nprintf 'push\\n' >> '{}'\n",
                fixture.root.join("pushes").display()
            ),
        )?;
        assert!(matches!(
            deliver_once(
                &host,
                &fixture.writer,
                &fixture.request,
                &attempt,
                &format!("Run {}\nAttempt {id}", input.attempt_id)
            ),
            Err(RunError::Delivery {
                stage: WriterDeliveryStage::Push,
                ..
            })
        ));
        assert!(artifacts::read_sealed(&attempt, "delivery.json", RECORD_LIMIT)?.is_none());
    } else if mode == RestartMode::DefiniteFailed {
        artifacts::seal(
            &attempt,
            "delivery.json",
            &db::bytes(&WriterDeliveryReceipt {
                extra: Default::default(),
                schema_version: 1,
                remote: fixture.request.remote.clone(),
                branch: fixture.request.branch.clone(),
                head: Some(head),
                review_acceptance: None,
                state: WriterDeliveryState::Failed {
                    reason: None,
                    extra: Default::default(),
                    stage: WriterDeliveryStage::Push,
                },
                integration: None,
            })?,
            RECORD_LIMIT,
        )?;
    } else if mode == RestartMode::Cancelled {
        let token = provenant_core::CancelToken::new();
        token.cancel();
        deliver_once(
            &host.cancellable(&token),
            &fixture.writer,
            &fixture.request,
            &attempt,
            "cancelled",
        )?;
    } else if mode == RestartMode::LateCancel {
        let completed = deliver_once(
            &host,
            &fixture.writer,
            &fixture.request,
            &attempt,
            "completed",
        )?;
        let token = provenant_core::CancelToken::new();
        token.cancel();
        assert_eq!(
            deliver_once(
                &host.cancellable(&token),
                &fixture.writer,
                &fixture.request,
                &attempt,
                "late cancel"
            )?,
            completed
        );
    }
    drop(store);
    let store = RunStore::open(&execution, &call)?;
    assert!(
        store
            .pending_effect_attempts(input.attempt_id, &call)?
            .contains(&id)
    );
    if matches!(mode, RestartMode::WriterBusy | RestartMode::EffectsBusy) {
        // A busy lock leaves the effect pending without an error.
        let slot = store.writer_custody_directory(&record, &fixture.writer)?;
        let (directory, name) = if mode == RestartMode::WriterBusy {
            (&slot, "writer.lock")
        } else {
            (&attempt, "terminal-effects.lock")
        };
        let held = directory.try_lock(
            std::ffi::OsStr::new(name),
            provenant_os::fs::LockMode::Exclusive,
        )?;
        store.reconcile_terminal_effects(&record, &call)?;
        assert!(matches!(
            store
                .record(id, &call)?
                .settlement_receipts
                .unwrap()
                .delivery,
            EffectDisposition::Pending
        ));
        assert!(
            !fixture
                .root
                .join("remote.git/refs/heads/published/lane")
                .exists(),
            "{mode:?}: nothing is delivered while the lock is busy"
        );
        drop(held);
    }
    store.reconcile_terminal_effects(&record, &call)?;
    let recovered = store.record(id, &call)?;
    assert_eq!(recovered.head, Some(head));
    assert_eq!(recovered.state, record.state);
    assert_eq!(
        artifacts::read_sealed(&attempt, "terminal-pending.json", RECORD_LIMIT)?.unwrap(),
        decision
    );
    let receipts = recovered.settlement_receipts.unwrap();
    match (expected_receipt, &receipts.delivery) {
        (ExpectedReceipt::Done, EffectDisposition::Done) => {}
        (
            ExpectedReceipt::Cancelled,
            EffectDisposition::Cancelled {
                retryable: true, ..
            },
        ) => {}
        (
            ExpectedReceipt::Failed,
            EffectDisposition::Failed {
                retryable: false, ..
            },
        ) => {}
        _ => panic!("{mode:?}: unexpected receipt state {:?}", receipts.delivery),
    }
    if matches!(expected_receipt, ExpectedReceipt::Done) {
        assert_ne!(
            receipts.cancellation,
            Some(CancellationDisposition::DeliveryEffective)
        );
        fixture.git(&[
            "--git-dir",
            fixture.root.join("remote.git").to_str().ok_or("remote")?,
            "show-ref",
            "--verify",
            &format!("refs/heads/{}", fixture.request.branch),
        ])?;
        if matches!(
            mode,
            RestartMode::UncertainAbsent
                | RestartMode::UncertainPresent
                | RestartMode::UncertainOther
                | RestartMode::AmbiguousError
        ) {
            let receipt = artifacts::read_sealed(&attempt, "delivery.json", RECORD_LIMIT)?
                .ok_or("receipt")?;
            let receipt: WriterDeliveryReceipt = db::decode(&receipt)?;
            assert_eq!(receipt.head, Some(head));
            assert!(matches!(
                receipt.state,
                WriterDeliveryState::Delivered { .. }
            ));
            let mut react = |reaction: &mut Reaction, _: &mut crate::reactions::Saver<'_>| {
                reaction.graph_done = true;
                reaction.notice_done = true;
                reaction.log_done = true;
                reaction.ledger_done = true;
                Ok(())
            };
            store.drain_reactions(input.attempt_id, &clock, &cancel, &mut react)?;
            store.reconcile_terminal_effects(&store.record(id, &call)?, &call)?;
            store.drain_reactions(input.attempt_id, &clock, &cancel, &mut react)?;
            let reaction = store.reaction(id, &call)?.ok_or("reaction")?;
            assert!(reaction.graph_done && reaction.notice_done);
            assert!(reaction.log_done && reaction.ledger_done);
        }
    } else {
        assert!(
            !fixture
                .root
                .join("remote.git/refs/heads/published/lane")
                .exists(),
            "uncertain delivery must not repeat"
        );
        if matches!(expected_receipt, ExpectedReceipt::Cancelled) {
            assert_eq!(
                receipts.cancellation,
                Some(CancellationDisposition::DeliveryEffective)
            );
            let pickup = store.deliver(
                id,
                None,
                HostDeliveryContext::new(fixture.environment.clone()),
                false,
                &call,
            )?;
            assert!(matches!(
                pickup.state,
                WriterDeliveryState::Delivered { .. }
            ));
            store.reconcile_terminal_effects(&store.record(id, &call)?, &call)?;
            assert!(matches!(
                store
                    .record(id, &call)?
                    .settlement_receipts
                    .unwrap()
                    .delivery,
                EffectDisposition::Done
            ));
        }
    }
    Ok(())
}

#[test]
fn prepare_reports_missing_git_with_git_code() -> std::result::Result<(), Box<dyn std::error::Error>>
{
    let fixture = PrepareFixture::new()?;
    let mut environment = fixture.environment.clone();
    environment.retain(|(key, _)| key != "PROVENANT_GIT");
    environment.push((
        "PROVENANT_GIT".into(),
        fixture.root.join("missing-git").into_os_string(),
    ));
    let error = HostDeliveryContext::new(environment)
        .prepare(&fixture.writer, &fixture.request)
        .err()
        .ok_or("expected missing Git error")?;
    assert!(matches!(error, RunError::GitUnavailable));
    assert_eq!(error.code(), "GIT");
    Ok(())
}

#[test]
fn prepare_reports_common_git_dir_discovery_failure()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = PrepareFixture::new()?;
    let git = fixture.root.join("failing-git");
    fixture.executable(
        &git,
        "#!/bin/sh\nprintf '%s\\n' 'fatal: https://user:secret@example.com/repo' >&2\nexit 1\n",
    )?;
    let mut environment = fixture.environment.clone();
    environment.push(("PROVENANT_GIT".into(), git.into_os_string()));
    match HostDeliveryContext::new(environment).prepare(&fixture.writer, &fixture.request) {
        Err(RunError::DeliveryPrepare { step, reason, .. }) => {
            assert_eq!(step, DeliveryPrepareStep::Head);
            assert!(reason.contains("example.com"), "{reason}");
            assert!(reason.contains("secret"), "{reason}");
        }
        other => panic!("expected a prepare failure, got {other:?}"),
    }
    Ok(())
}

#[test]
fn reconcile_settles_exhausted_writer_import_after_durable_exit()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use provenant_supervisor::custody::WriterBinding;
    let fixture = PrepareFixture::new()?;
    let execution = registered_landed_writer_fixture(&fixture)?;
    let (clock, cancel) = (tests::clock(), provenant_core::CancelToken::new());
    let call = tests::call(&clock, &cancel);
    let store = RunStore::open(&execution, &call)?;
    let mut input = tests::input();
    input.request.task.writer = Some(fixture.writer.clone());
    store.create(&input, &call)?;
    let id = input.attempt_id;
    let record = store.mark_starting(
        &store.record(id, &call)?,
        &tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let scope = RunStore::scope(&record);
    let attempt = store.attempt_dir(id, false)?;
    let mut launch = crate::prepare_writer(
        &fixture.writer,
        &store.writer_registry,
        execution.project_id,
    )?;
    let binding = WriterBinding::from_verified(
        launch.worktree.repo().root_dir(),
        launch.worktree.repo().private_dir(),
        launch.branch.as_str(),
        launch.base,
    )?;
    let directory = launch.custody.take().ok_or("writer custody")?.0;
    drop(provenant_supervisor::fixture::acquire_writer_with_binding(
        directory,
        scope,
        binding,
        call.lock_budget(),
        &cancel,
        &clock,
    )?);
    let reservation = store
        .writer_registry
        .join("worktrees")
        .join(execution.project_id.to_string())
        .join(provenant_confinement::worktrees::state_dir_name(
            &fixture.writer.worktree,
        ))
        .join(scope.attempt.to_string())
        .join("reservation.json");
    let mut value: serde_json::Value = serde_json::from_slice(&std::fs::read(&reservation)?)?;
    let metadata = attempt.metadata()?;
    value["launch_state"] = "settling".into();
    value["guardian"] = serde_json::json!({
        "boot": value["boot"],
        "pid": 123,
        "native_start": 1,
        "group_id": 123,
        "session_id": 123
    });
    value["unresolved_cleanup"] = false.into();
    value["census_incomplete"] = false.into();
    value["attempt_device"] = metadata.device.into();
    value["attempt_inode"] = metadata.inode.into();
    std::fs::write(&reservation, serde_json::to_vec(&value)?)?;
    artifacts::seal(
        &attempt,
        "launch.json",
        &serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "scope": scope,
            "requester": execution.actor_id
        }))?,
        RECORD_LIMIT,
    )?;
    let mut settlement_clock = tests::clock();
    for index in 0..3 {
        let mut driver = crate::settlement::Guard::claim(&attempt, scope, &settlement_clock)?
            .ok_or("settlement owner")?;
        driver.begin_import()?;
        drop(driver);
        if index < 2 {
            settlement_clock.advance(provenant_core::DurationMicros::from_micros(1_000_000_000))?;
        }
    }
    let mut exit = tests::exit();
    exit.scope = scope;
    dispatch_tests::seal_exit(&store, &exit)?;
    let found = store.reconcile_with_observer(
        input.attempt_id,
        &dispatch_tests::Fake::default(),
        &call,
        &provenant_supervisor::census::SystemProcessObserver,
    )?;
    assert!(matches!(
        found.as_slice(),
        [(attempt, Reconciled::WriterLeaseReleased { locks })]
            if *attempt == id && locks.iter().any(|lock| lock.ends_with("writer.lock"))
    ));
    let refusal =
        crate::holder::object_import_refused(&attempt, scope)?.ok_or("refusal evidence")?;
    assert!(matches!(
        store.record(id, &call)?.state,
        AttemptState::Terminal { outcome: Outcome::Failed, reason: Some(reason), .. } if reason == refusal
    ));
    assert!(!reservation.exists());
    Ok(())
}

// Spec: docs/specs/run-settlement.md#settlement
#[test]
fn terminal_names_and_retains_an_unfinished_cherry_pick_in_the_lane_git()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = PrepareFixture::new()?;
    std::fs::write(
        fixture.writer.worktree.join("AGENTS.md"),
        b"base instructions\n",
    )?;
    fixture.lane_git(&["add", "AGENTS.md"])?;
    fixture.commit(&fixture.writer.worktree, "instruction baseline")?;
    crate::writer::GIT_OPERATION_WARNINGS.with(|warnings| warnings.borrow_mut().clear());
    let marker = fixture
        .writer
        .project
        .join(".git/worktrees/lane/CHERRY_PICK_HEAD");
    let result = fixture.terminal(|| {
        std::fs::write(
            fixture.writer.worktree.join("AGENTS.md"),
            b"changed instructions\n",
        )?;
        std::fs::write(&marker, b"fixture sequencer state")?;
        Ok(())
    });
    assert_eq!(result.as_ref().ok(), Some(&false), "{result:?}");
    assert!(
        marker.is_file(),
        "settlement must leave the unfinished operation in place"
    );
    let tip = fixture.git_text(&["rev-parse", "refs/heads/lane"])?;
    let warnings = crate::writer::GIT_OPERATION_WARNINGS.with(|warnings| warnings.borrow().clone());
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains(&tip.to_string())
                && warning.contains("cherry-pick")
                && warning.contains("worktrees/lane")),
        "{warnings:?}"
    );
    Ok(())
}

#[test]
fn writer_revalidation_refusal_settles_before_deferred_pin_cleanup()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = PrepareFixture::new()?;
    let execution = registered_landed_writer_fixture(&fixture)?;
    let (clock, cancel) = (tests::clock(), provenant_core::CancelToken::new());
    let call = tests::call(&clock, &cancel);
    let store = RunStore::open(&execution, &call)?;
    let mut input = tests::input();
    input.request.task.writer = Some(fixture.writer.clone());
    store.create(&input, &call)?;
    let id = input.attempt_id;
    let temporary = store.temporary_path(id, &call)?;
    let launch = crate::prepare_writer(
        &fixture.writer,
        execution.state_root.as_path(),
        execution.project_id,
    )?;
    let attempt = store.attempt_dir(id, false)?;
    store.mark_starting(
        &store.record(id, &call)?,
        &tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let scope = RunStore::scope(&store.record(id, &call)?);
    launch.snapshot(
        execution.state_root.as_path(),
        &attempt,
        scope,
        &provenant_records::policy::Policy::default(),
    )?;
    let pin = format!("refs/provenant/lane-base/{id}");
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    assert_eq!(
        crate::objects::resolve_ref(&git, launch.worktree.repo(), &pin)?,
        launch.base
    );
    let marker = fixture.writer.worktree.join(".git");
    let original = std::fs::read(&marker)?;
    std::fs::write(&marker, b"gitdir: /nonexistent\n")?;
    let error = launch
        .worktree
        .repo()
        .revalidate()
        .expect_err("changed gitdir must refuse");
    let reason = provenant_confinement::permissions::PermissionError::from(error).to_string();
    let terminal = store
        .withdraw(
            id,
            AttemptState::Starting {
                extra: Default::default(),
            },
            Outcome::Rejected,
            &reason,
            provenant_core::WallTime::from_micros(150)?,
            &call,
        )?
        .ok_or("refusal missing")?;
    assert!(matches!(
        terminal.state,
        AttemptState::Terminal {
            outcome: Outcome::Rejected,
            ..
        }
    ));
    assert!(store.open_attempts(100, &call)?.contains(&input.attempt_id));
    std::fs::write(&marker, original)?;

    // A failed cleanup must retain its retry marker and the pin.
    let common = fixture.writer.project.join(".git");
    let unavailable = fixture.writer.project.join("git-unavailable");
    std::fs::rename(&common, &unavailable)?;
    let observer = provenant_supervisor::census::SystemProcessObserver;
    let result = store.reconcile_with_observer(
        input.attempt_id,
        &crate::dispatch_tests::Ready,
        &call,
        &observer,
    )?;
    assert!(
        result
            .iter()
            .any(|(_, result)| matches!(result, crate::Reconciled::TemporaryRetained { .. }))
    );
    assert!(store.open_attempts(100, &call)?.contains(&input.attempt_id));
    // An aged scratch directory remains while its live worktree owns it; the
    // retained pin has its own retry marker and must survive that same pass.
    let scratch_days = 7_u64;
    let AttemptState::Terminal { finished_at, .. } = store.record(input.attempt_id, &call)?.state
    else {
        return Err("fixture attempt is not terminal".into());
    };
    let collection_time = provenant_core::WallTime::from_micros(
        finished_at.as_micros() + i64::try_from(scratch_days)? * 86_400_000_000,
    )?;
    let gc = store.gc_temporary(
        &Directory::open_anchor(execution.state_root.as_path())?,
        &crate::ScratchPolicy::new(scratch_days.saturating_mul(86_400)),
        collection_time,
        false,
        &call,
        &crate::RetentionScan::default(),
    )?;
    assert!(gc.errors.is_empty(), "{:?}", gc.errors);
    assert!(
        temporary.exists(),
        "the live worktree still owns attempt scratch"
    );
    let retained: bool = store.db.query_row(
        "SELECT tmp_retained FROM attempts WHERE id=?1",
        [id.to_string()],
        |row| row.get(0),
    )?;
    assert!(retained);
    let spawned = std::cell::Cell::new(false);
    assert_eq!(
        store.reap_with(&call, |_, _| {
            spawned.set(true);
            Ok(())
        })?,
        1
    );
    assert!(spawned.get());
    std::fs::rename(&unavailable, &common)?;
    let second = store.reconcile_with_observer(
        input.attempt_id,
        &crate::dispatch_tests::Ready,
        &call,
        &observer,
    )?;
    let common = common.to_str().ok_or("non-UTF-8 common Git dir")?;
    let remaining = provenant_os::fixture::run_git(
        &fixture.root,
        &["--git-dir", common, "for-each-ref", &pin],
    )?;
    assert!(
        remaining.is_empty(),
        "{second:?} {:?}",
        store.record(id, &call)?.settlement_receipts
    );
    let retained: bool = store.db.query_row(
        "SELECT tmp_retained FROM attempts WHERE id=?1",
        [id.to_string()],
        |row| row.get(0),
    )?;
    assert!(retained);

    // Exercise the actual launch path too: damage the verified marker after
    // provider preparation and before handoff obtains writer custody.
    struct WriterProvider {
        writer: WriterRequest,
        state: std::path::PathBuf,
        home: std::path::PathBuf,
        project: provenant_core::ProjectId,
    }
    impl crate::Providers for WriterProvider {
        fn prepare(
            &self,
            task: &TaskRequest,
            prompt: &str,
            paths: &LaunchPaths,
            resume: Option<&AttemptRecord>,
        ) -> std::result::Result<PreparedLaunch, Box<crate::PrepareRefusal>> {
            use provenant_confinement::permissions::{
                AccessMode, NetworkAccess, PathGrant, PathScope, PlanPermissions, ProviderProfile,
                ProviderProfileSpec, WorktreeWriteAuthority,
            };
            let writer = crate::prepare_writer(&self.writer, &self.state, self.project)
                .map_err(|error| crate::fixture_refusal(error.to_string()))?;
            let authority = WorktreeWriteAuthority::for_worktree(
                &writer.worktree,
                &writer.branch,
                &self.home,
                &provenant_core::CredentialRoots::for_home(&self.home),
                &provenant_records::LaneAccessReceipt {
                    access: provenant_records::LaneAccess::Isolated,
                    source: provenant_records::Layer::Default,
                    key: "lanes.access".into(),
                    extra: Default::default(),
                },
            )
            .map_err(|error| crate::fixture_refusal(error.to_string()))?;
            let grant = |path: std::path::PathBuf| PathGrant {
                path,
                scope: PathScope::Subtree,
            };
            let plan =
                provenant_confinement::ConfinedPlan::new(provenant_confinement::PlanRequest {
                    policy: provenant_records::policy::Policy::default(),
                    scope: provenant_core::WorkScope::Project(self.project),
                    codex: provenant_confinement::CodexPolicy::Clean,
                    extensions: provenant_confinement::ExtensionPolicy::Deny,
                    agy_state: None,
                    permissions: PlanPermissions {
                        credential_roots: provenant_core::CredentialRoots::for_home(&self.home),
                        policy: None,
                        read_only: None,
                        mode: AccessMode::WorktreeWrite(Box::new(authority)),
                        scratch: grant(paths.scratch.clone()),
                        private_state: Some(grant(paths.provider_state.clone())),
                        read_roots: vec![grant(self.writer.worktree.clone())],
                        protected_roots: vec![],
                        secret_roots: vec![],
                        selected_authentication: None,
                        include_continuation: false,
                        write_roots: vec![],
                        network: NetworkAccess::Provider,
                        nested_confinement: false,
                    },
                })
                .map_err(|error| crate::fixture_refusal(error.to_string()))?;
            let mut prepared = crate::dispatch_tests::Ready.prepare(task, prompt, paths, resume)?;
            prepared.confinement = Some(crate::LaunchConfinement {
                plan,
                profile: ProviderProfile {
                    spec: ProviderProfileSpec::default(),
                    observations: Default::default(),
                },
                writer: Some(writer),
                home: self.home.clone(),
                cargo_home: provenant_confinement::cargo::CargoHome::resolve(&self.home, |_| None)
                    .unwrap(),
                state_root: self.state.clone(),
                // The test's fake handoff never starts a provider. Keep the
                // writer revalidation path independent of native backend
                // availability on hosts without macOS sandbox support.
                sandbox: provenant_confinement::run_config::SandboxMode::required(
                    false,
                    false,
                    provenant_records::Layer::Host,
                    None,
                ),
                backend: None,
            });
            Ok(prepared)
        }
        fn decode(
            &self,
            route: &RouteRecord,
            output: &[u8],
            exit: &provenant_supervisor::custody::ExitObservation,
            path: &Path,
        ) -> std::result::Result<Decoded, String> {
            crate::dispatch_tests::Ready.decode(route, output, exit, path)
        }
    }
    let fixture = PrepareFixture::new()?;
    let execution = registered_landed_writer_fixture(&fixture)?;
    let store = RunStore::open(&execution, &call)?;
    let mut input = tests::input();
    input.request.task.writer = Some(fixture.writer.clone());
    store.create(&input, &call)?;
    let marker = fixture.writer.worktree.join(".git");
    let original = std::fs::read(&marker)?;
    let provider = WriterProvider {
        writer: fixture.writer.clone(),
        state: execution.state_root.as_path().to_owned(),
        home: fixture.root.join("home"),
        project: execution.project_id,
    };
    let result = store.start(
        input.attempt_id,
        &provider,
        &|_, _| {
            std::fs::write(&marker, b"gitdir: /nonexistent\n").map_err(RunError::Io)?;
            Ok(Vec::new())
        },
        &call,
    )?;
    std::fs::write(&marker, original)?;
    assert!(
        matches!(&result[..], [crate::Started::Refused { reason, .. }] if reason.contains("could not be revalidated")),
        "{result:?}"
    );
    Ok(())
}

#[test]
fn terminal_outcomes_remove_the_launch_base_pin_and_interrupted_import_ref()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    for outcome in [Outcome::Succeeded, Outcome::Cancelled, Outcome::Failed] {
        let fixture = PrepareFixture::new()?;
        let execution = registered_landed_writer_fixture(&fixture)?;
        let (clock, cancel) = (tests::clock(), provenant_core::CancelToken::new());
        let call = tests::call(&clock, &cancel);
        let store = RunStore::open(&execution, &call)?;
        let mut input = tests::input();
        input.request.task.writer = Some(fixture.writer.clone());
        store.create(&input, &call)?;
        let id = input.attempt_id;
        let mut exit = tests::exit();
        if outcome == Outcome::Cancelled {
            exit.cancel_delivered_before_exit = Some(true);
        }
        let attempt = store.attempt_dir(id, false)?;
        let launch = crate::prepare_writer(
            &fixture.writer,
            execution.state_root.as_path(),
            execution.project_id,
        )?;
        launch.snapshot(
            execution.state_root.as_path(),
            &attempt,
            exit.scope,
            &provenant_records::policy::Policy::default(),
        )?;
        let pin = format!("refs/provenant/lane-base/{id}");
        let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
        assert_eq!(
            crate::objects::resolve_ref(&git, launch.worktree.repo(), &pin)?,
            launch.base
        );
        // A cancelled import may have pinned its head without publishing the
        // writer-terminal record. Terminal cleanup must consult the journal.
        let mut driver = crate::settlement::Guard::claim(&attempt, exit.scope, &clock)?
            .ok_or("settlement owner")?;
        driver.set_head(launch.base)?;
        drop(driver);
        let stage = crate::objects::import_pin(id, launch.base);
        fixture.git(&["update-ref", &stage, &launch.base.to_string()])?;
        let extra = format!("refs/provenant/import-extra/{id}/object");
        fixture.git(&["update-ref", &extra, &launch.base.to_string()])?;
        tests::seal_observation(&store, &input, &exit)?;
        let mut publication = tests::publication();
        publication.fact.outcome = outcome;
        let terminal = store.publish_terminal(id, 1, &publication, &exit, &call)?;
        assert!(matches!(terminal.state, AttemptState::Terminal { .. }));
        for reference in [&pin, &stage, &extra] {
            assert!(
                crate::objects::resolve_ref(&git, launch.worktree.repo(), reference).is_err(),
                "retained terminal ref {reference} after {outcome:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn terminal_cleanup_removes_only_its_import_pin()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = PrepareFixture::new()?;
    let execution = registered_landed_writer_fixture(&fixture)?;
    let (clock, cancel) = (tests::clock(), provenant_core::CancelToken::new());
    let call = tests::call(&clock, &cancel);
    let store = RunStore::open(&execution, &call)?;
    let mut input = tests::input();
    input.request.task.writer = Some(fixture.writer.clone());
    store.create(&input, &call)?;
    let attempt = store.attempt_dir(input.attempt_id, false)?;
    let scope = RunStore::scope(&store.record(input.attempt_id, &call)?);
    let launch = crate::prepare_writer(
        &fixture.writer,
        execution.state_root.as_path(),
        execution.project_id,
    )?;
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let own = crate::objects::import_pin(input.attempt_id, launch.base);
    let sibling = crate::objects::import_pin(
        provenant_core::AttemptId::from_bytes([0x9a; 16]),
        launch.base,
    );
    let own_extra = format!("refs/provenant/import-extra/{}/object", input.attempt_id);
    let sibling_extra = format!(
        "refs/provenant/import-extra/{}/object",
        provenant_core::AttemptId::from_bytes([0x9a; 16])
    );
    let oid = launch.base.to_string();
    for reference in [&own, &sibling, &own_extra, &sibling_extra] {
        fixture.git(&["update-ref", reference, &oid])?;
    }

    crate::writer::cleanup_git_pins(
        execution.state_root.as_path(),
        &fixture.writer,
        &attempt,
        scope,
        Some(launch.base),
        true,
    )?;

    for reference in [&own, &own_extra] {
        assert!(
            crate::objects::resolve_ref(&git, launch.worktree.repo(), reference).is_err(),
            "retained terminal ref {reference}"
        );
    }
    for reference in [&sibling, &sibling_extra] {
        assert_eq!(
            crate::objects::resolve_ref(&git, launch.worktree.repo(), reference)?,
            launch.base,
            "another attempt's pin was removed"
        );
    }
    Ok(())
}

#[test]
// Spec: docs/specs/run.md#lane-git-and-import
fn terminal_cleanup_without_removal_keeps_import_pins_as_recovery_evidence()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = PrepareFixture::new()?;
    let execution = registered_landed_writer_fixture(&fixture)?;
    let (clock, cancel) = (tests::clock(), provenant_core::CancelToken::new());
    let call = tests::call(&clock, &cancel);
    let store = RunStore::open(&execution, &call)?;
    let mut input = tests::input();
    input.request.task.writer = Some(fixture.writer.clone());
    store.create(&input, &call)?;
    let attempt = store.attempt_dir(input.attempt_id, false)?;
    let scope = RunStore::scope(&store.record(input.attempt_id, &call)?);
    let launch = crate::prepare_writer(
        &fixture.writer,
        execution.state_root.as_path(),
        execution.project_id,
    )?;
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let own = crate::objects::import_pin(input.attempt_id, launch.base);
    let own_extra = format!("refs/provenant/import-extra/{}/object", input.attempt_id);
    let oid = launch.base.to_string();
    for reference in [&own, &own_extra] {
        fixture.git(&["update-ref", reference, &oid])?;
    }

    crate::writer::cleanup_git_pins(
        execution.state_root.as_path(),
        &fixture.writer,
        &attempt,
        scope,
        Some(launch.base),
        false,
    )?;

    for reference in [&own, &own_extra] {
        assert_eq!(
            crate::objects::resolve_ref(&git, launch.worktree.repo(), reference)?,
            launch.base,
            "pins kept as recovery evidence must survive cleanup {reference}"
        );
    }
    Ok(())
}

#[test]
// Spec: docs/specs/run-settlement.md#retention-and-disclosure
fn gc_removes_import_pins_of_missing_attempts_and_keeps_live_ones()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = PrepareFixture::new()?;
    let execution = registered_landed_writer_fixture(&fixture)?;
    let (clock, cancel) = (tests::clock(), provenant_core::CancelToken::new());
    let call = tests::call(&clock, &cancel);
    let store = RunStore::open(&execution, &call)?;
    let mut input = tests::input();
    input.request.task.writer = Some(fixture.writer.clone());
    store.create(&input, &call)?;
    let launch = crate::prepare_writer(
        &fixture.writer,
        execution.state_root.as_path(),
        execution.project_id,
    )?;
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let oid = launch.base.to_string();
    let live = format!("refs/provenant/import-extra/{}/object", input.attempt_id);
    let missing = format!(
        "refs/provenant/import-extra/{}/object",
        provenant_core::AttemptId::from_bytes([0x9a; 16])
    );
    let second = format!(
        "refs/provenant/import-extra/{}/second",
        provenant_core::AttemptId::from_bytes([0x9a; 16])
    );
    fixture.git(&["update-ref", &live, &oid])?;
    fixture.git(&["update-ref", &missing, &oid])?;
    fixture.git(&["update-ref", &second, &oid])?;
    assert_eq!(
        crate::gc_import_pins(&git, launch.worktree.repo(), &store, &call, true)?,
        2
    );
    assert_eq!(
        crate::objects::resolve_ref(&git, launch.worktree.repo(), &missing)?,
        launch.base,
        "a preview must not delete refs"
    );
    assert_eq!(
        crate::gc_import_pins(&git, launch.worktree.repo(), &store, &call, false)?,
        2
    );
    assert!(crate::objects::resolve_ref(&git, launch.worktree.repo(), &missing).is_err());
    assert!(crate::objects::resolve_ref(&git, launch.worktree.repo(), &second).is_err());
    assert_eq!(
        crate::objects::resolve_ref(&git, launch.worktree.repo(), &live)?,
        launch.base
    );
    Ok(())
}

#[test]
fn terminal_verifies_private_objects_before_publication()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    for corrupt in [false, true] {
        let fixture = PrepareFixture::new()?;
        let result = fixture.terminal(|| {
            let (attempt_path, temporary) = fixture.attempt_layout()?;
            let scratch = temporary.join("candidate-0");
            let objects = scratch.join("git-objects");
            std::fs::create_dir_all(objects.join("info"))?;
            let executable = provenant_os::git::git_executable().ok_or("Git unavailable")?;
            let executor = SystemExecutor::new(1)?;
            let runtime = provenant_confinement::UtilityRuntime::new(
                &executable,
                fixture.root.join("home"),
                fixture.root.join("state"),
            )?;
            let repo = runtime.open_repo(
                &executor,
                &fixture.writer.project,
                provenant_confinement::UtilityBudget::bounded(Duration::from_secs(5))?,
                &provenant_core::CancelToken::new(),
            )?;
            let worktree = provenant_confinement::verify_worktree(&repo, &fixture.writer.worktree)?;
            let shared_objects = worktree.repo().common_git_dir().join("objects");
            std::fs::write(
                objects.join("info/alternates"),
                format!("{}\n", crate::objects::quote_alternate(&shared_objects)),
            )?;
            let base =
                crate::objects::resolve_ref(&executable, worktree.repo(), "refs/heads/lane")?;
            crate::objects::prepare_refs(
                &executable,
                worktree.repo(),
                &Directory::open_anchor(&scratch)?,
                "refs/heads/lane",
                base,
            )?;
            crate::objects::bind(&Directory::open_anchor(&attempt_path)?, &scratch)?;
            std::fs::write(
                fixture.writer.worktree.join("private.txt"),
                "private lane content\n",
            )?;
            for args in [
                vec!["add", "private.txt"],
                vec!["commit", "-qm", "private commit"],
            ] {
                let argv: Vec<OsString> = std::iter::once(executable.as_os_str().to_owned())
                    .chain(args.into_iter().map(Into::into))
                    .collect();
                let mut environment = fixture.environment.clone();
                environment.retain(|(key, _)| {
                    !matches!(
                        key.to_str(),
                        Some(
                            "GIT_OBJECT_DIRECTORY"
                                | "GIT_COMMON_DIR"
                                | "GIT_DIR"
                                | "GIT_WORK_TREE"
                                | "GIT_INDEX_FILE"
                        )
                    )
                });
                environment.push((
                    "GIT_OBJECT_DIRECTORY".into(),
                    objects.clone().into_os_string(),
                ));
                environment.push((
                    "GIT_COMMON_DIR".into(),
                    scratch.join("git-common").into_os_string(),
                ));
                environment.push((
                    "GIT_DIR".into(),
                    scratch.join("git-common").into_os_string(),
                ));
                environment.push((
                    "GIT_WORK_TREE".into(),
                    fixture.writer.worktree.clone().into_os_string(),
                ));
                environment.push((
                    "GIT_INDEX_FILE".into(),
                    scratch.join("git-common/index").into_os_string(),
                ));
                let mut options =
                    ExecOptions::new(&argv, &fixture.writer.worktree, Duration::from_secs(5));
                options.env = Some(&environment);
                let output = SystemExecutor::new(1)?.execute(options)?;
                assert_eq!(
                    output.termination,
                    Termination::Exit(0),
                    "{}",
                    String::from_utf8_lossy(&output.stderr.bytes)
                );
            }
            assert_eq!(
                crate::objects::resolve_ref(&executable, worktree.repo(), "refs/heads/lane")?,
                base
            );
            if corrupt {
                let fanout = std::fs::read_dir(&objects)?
                    .filter_map(|entry| entry.ok())
                    .find(|entry| entry.file_name().len() == 2)
                    .ok_or("loose fanout")?
                    .path();
                let object = std::fs::read_dir(fanout)?
                    .next()
                    .ok_or("loose object")??
                    .path();
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o600))?;
                std::fs::write(object, "corrupt")?;
            }
            Ok(())
        });
        if corrupt {
            assert!(result.is_err());
            assert!(
                !fixture
                    .attempt_layout()?
                    .0
                    .join("writer-terminal.json")
                    .exists()
            );
        } else {
            assert!(!result?);
            fixture.lane_git(&["cat-file", "-e", "HEAD:private.txt"])?;
        }
    }
    Ok(())
}
