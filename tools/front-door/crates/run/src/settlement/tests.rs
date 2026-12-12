use super::*;
use provenant_core::AttemptId;
use provenant_core::{DurationMicros, MonoTime, TestClock, WallTime};

fn clock() -> TestClock {
    TestClock::new(WallTime::from_micros(0).unwrap(), MonoTime::from_micros(0))
}

fn advance_to(clock: &mut TestClock, millis: u64) -> TestResult {
    let current = now_ms(clock)?;
    clock.advance(DurationMicros::from_micros(
        millis.saturating_sub(current) * 1000,
    ))?;
    Ok(())
}

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

// Spec: docs/specs/run.md#stop-intent
#[test]
fn preservation_is_bound_to_the_exact_current_owner_intent() -> TestResult {
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let scope = crate::tests::exit().scope;
    let requester = ActorId::from_bytes([7; 16]);
    provenant_supervisor::custody::request_stop(
        attempt.try_clone()?,
        scope,
        requester,
        provenant_supervisor::machine::StopReason::ExplicitCancellation,
    )?;
    let token = PreservationStop::from_marker(&attempt, scope, requester, None)?.ok_or("stop")?;
    assert!(!token.marker_vetoes(&attempt)?);
    let raw = crate::artifacts::read_sealed(&attempt, "stop-intent.json", RECORD_LIMIT)?
        .ok_or("intent")?;
    for foreign_actor in [false, true] {
        let mut replacement: provenant_supervisor::custody::StopIntent = crate::db::decode(&raw)?;
        if foreign_actor {
            replacement.requester = ActorId::from_bytes([9; 16]);
        } else {
            replacement.request_id = provenant_core::OperationId::parse("different-operation")?;
        }
        attempt
            .atomic_write(
                OsStr::new("stop-intent.json"),
                ".test-",
                &crate::db::bytes(&replacement)?,
                PublishMode::Replace,
            )?
            .require_durable()?;
        assert!(
            token.marker_vetoes(&attempt)?,
            "replaced intent cannot reuse preservation authority"
        );
    }
    Ok(())
}

// Spec: docs/specs/fabric.md#session-ready-steering
#[test]
fn running_git_continues_only_under_its_own_steer_marker() -> TestResult {
    use provenant_supervisor::machine::StopReason;
    let scope = crate::tests::exit().scope;
    let marker = |reason: StopReason| {
        crate::db::bytes(&serde_json::json!({
            "schema_version": 1,
            "scope": scope,
            "requester": ActorId::from_bytes([7; 16]),
            "request_id": format!("{}.{}.stop", scope.attempt, scope.generation),
            "reason": reason,
        }))
    };
    let steered = marker(StopReason::Steered)?;
    for (name, replacement) in [
        ("undecodable", b"{not json".to_vec()),
        ("explicit stop", marker(StopReason::ExplicitCancellation)?),
    ] {
        let temp = tempfile::tempdir()?;
        let attempt = Directory::open_anchor(temp.path())?;
        crate::artifacts::seal(&attempt, "stop-intent.json", &steered, RECORD_LIMIT)?;
        let cancel = CancelToken::new();
        let (continued, cancelled) = with_cancellation(&attempt, scope, &cancel, || {
            // Several watcher polls read this scope's own Steered marker
            // and none of them cancels.
            let continued = provenant_test_support::wait_for(
                "the steer marker to cancel the operation",
                Duration::from_millis(250),
                || cancel.is_cancelled(),
                |cancelled| *cancelled,
            )
            .is_err();
            attempt
                .atomic_write(
                    OsStr::new("stop-intent.json"),
                    ".run-",
                    &replacement,
                    PublishMode::Replace,
                )?
                .require_durable()
                .map_err(RunError::Publication)?;
            let cancelled = provenant_test_support::wait_for(
                "the replaced marker to cancel the operation",
                Duration::from_secs(5),
                || cancel.is_cancelled(),
                |cancelled| *cancelled,
            )
            .is_ok();
            Ok((continued, cancelled))
        })?;
        assert!(
            continued,
            "{name}: the steer marker cancelled the operation"
        );
        assert!(
            cancelled,
            "{name}: the replacement did not cancel the operation"
        );
    }
    Ok(())
}

#[test]
fn stalled_probe_requires_matching_identity_before_and_after() {
    use provenant_supervisor::census::ProcessFact;
    let identity = ProcessIdentity {
        boot: "fixture".into(),
        pid: 42,
        native_start: 1,
        group_id: 42,
        session_id: 42,
    };
    let fact = ProcessFact {
        identity: identity.clone(),
        parent_pid: 1,
        zombie: false,
        cpu_micros: None,
        command: None,
    };
    #[derive(Clone, Copy)]
    enum ProbeCase {
        Persistent,
        Transient,
        Running,
    }
    #[derive(Clone, Copy)]
    enum IdentityCase {
        Stable,
        LostAfterProbe,
    }
    for (probe_case, identity_case, expected) in [
        (ProbeCase::Persistent, IdentityCase::Stable, true),
        (ProbeCase::Transient, IdentityCase::Stable, false),
        (ProbeCase::Running, IdentityCase::Stable, false),
        (ProbeCase::Persistent, IdentityCase::LostAfterProbe, false),
    ] {
        let probe_calls = std::cell::Cell::new(0);
        let probe = |_| {
            let call = probe_calls.get();
            probe_calls.set(call + 1);
            Ok(match probe_case {
                ProbeCase::Persistent => provenant_os::pid::ProcessState::Uninterruptible,
                ProbeCase::Transient if call == 0 => {
                    provenant_os::pid::ProcessState::Uninterruptible
                }
                ProbeCase::Transient | ProbeCase::Running => {
                    provenant_os::pid::ProcessState::Running
                }
            })
        };
        let observation_calls = std::cell::Cell::new(0);
        let observe = |_| {
            let call = observation_calls.get();
            observation_calls.set(call + 1);
            if matches!(identity_case, IdentityCase::Stable) || call == 0 {
                ProcessObservation::Present(fact.clone())
            } else {
                ProcessObservation::Absent
            }
        };
        assert_eq!(
            identity_stalled_with(&clock(), &identity, &observe, &probe),
            expected
        );
    }
}

#[test]
fn abandon_requires_non_live_presence_free_lease_and_free_worktree() -> TestResult {
    // Spec: docs/specs/supervisor.md#explicit-abandonment
    use provenant_confinement::worktrees::{Occupancy, WorkerObserver};
    use provenant_supervisor::census::{
        Census, CensusError, ProcessFact, ProcessIdentity, ProcessObserver,
    };
    struct Observer(ProcessFact);
    impl ProcessObserver for Observer {
        fn boot_identity(&self) -> std::result::Result<String, CensusError> {
            Ok(self.0.identity.boot.clone())
        }
        fn observe(&self, _: i64) -> ProcessObservation {
            ProcessObservation::Present(self.0.clone())
        }
        fn census(&self, _: usize) -> std::result::Result<Census, CensusError> {
            Census::from_observations([self.0.clone()], [], [], true, false, 64)
        }
    }
    struct Workers(Occupancy);
    impl WorkerObserver for Workers {
        fn observe_roots(
            &self,
            roots: &[std::path::PathBuf],
        ) -> std::collections::BTreeMap<std::path::PathBuf, Occupancy> {
            roots
                .iter()
                .cloned()
                .map(|root| (root, self.0.clone()))
                .collect()
        }
    }
    for (live, occupancy, held, allowed) in [
        (true, Occupancy::Available, false, false),
        (false, Occupancy::Available, false, true),
        (false, Occupancy::Observed { process: None }, false, false),
        (
            false,
            Occupancy::census_unknown("/fixture".into(), "incomplete census"),
            false,
            false,
        ),
        (false, Occupancy::Available, true, false),
    ] {
        let temp = tempfile::tempdir()?;
        let clock = clock();
        let cancel = CancelToken::new();
        let call = crate::tests::call(&clock, &cancel);
        let context = crate::tests::context(temp.path())?;
        let store = crate::RunStore::open(&context, &call)?;
        let mut run = crate::tests::input();
        run.created_at = clock.wall_now()?;
        run.request.task.writer = Some(crate::WriterRequest {
            extra: Default::default(),
            custody_project: Some(context.project_id),
            project: temp.path().join("checkout"),
            worktree: temp.path().join("checkout/.worktrees/abandon"),
        });
        store.create(&run, &call)?;
        let id = run.attempt_id;
        store.mark_starting(
            &store.record(id, &call)?,
            &crate::tests::route(),
            &[],
            &Default::default(),
            None,
            &call,
        )?;
        store.claim(id, &clock, &call)?.ok_or("not admitted")?;
        let record = store.record(id, &call)?;
        let scope = crate::RunStore::scope(&record);
        let attempt = store.attempt_dir(id, false)?;
        let slot = store
            .attempt_writer_slot(id, &call)?
            .ok_or("missing writer slot")?;
        std::fs::create_dir_all(&slot)?;
        let slot = Directory::open_anchor(&slot)?;
        drop(provenant_supervisor::custody::acquire_reader(
            slot.try_clone()?,
            scope,
            call.lock_budget(),
            &cancel,
            &clock,
        )?);
        let lease = held
            .then(|| slot.try_lock(OsStr::new("writer.lock"), LockMode::Exclusive))
            .transpose()?;
        let observer = Observer(ProcessFact {
            identity: ProcessIdentity {
                boot: "fixture-current-boot".into(),
                pid: 123,
                native_start: 1,
                group_id: 123,
                session_id: 123,
            },
            parent_pid: 1,
            zombie: false,
            cpu_micros: None,
            command: None,
        });
        if live {
            crate::artifacts::seal(
                &attempt,
                "process.json",
                &serde_json::to_vec(&serde_json::json!({
                    "schema_version": 1, "scope": scope, "guardian": observer.0.identity,
                    "publication_pending": false, "census_complete": true,
                }))?,
                RECORD_LIMIT,
            )?;
        }
        crate::artifacts::seal(&attempt, "retained-evidence", b"keep", RECORD_LIMIT)?;
        let workers = Workers(occupancy.clone());
        let result = store.abandon_settlement_with_observer(
            id,
            "guardian lost",
            &workers,
            &call,
            &observer,
            None,
        );
        if allowed {
            assert!(matches!(result?, crate::Reconciled::Abandoned { .. }));
            assert!(matches!(
                store.record(id, &call)?.state,
                crate::AttemptState::Terminal {
                    outcome: crate::Outcome::Lost,
                    ..
                }
            ));
            assert!(!provenant_supervisor::custody::reservation_present(
                &slot, scope
            )?);
            // Same-boot repetition and a crash after Lost but before completion
            // both reuse the durable explicit intent.
            {
                let _lock = journal_lock(&attempt)?;
                let mut journal = read(&attempt, scope)?;
                journal.phase = Phase::Record;
                write(&attempt, &journal)?;
            }
            assert!(matches!(
                store.abandon_settlement_with_observer(
                    id,
                    "guardian lost",
                    &workers,
                    &call,
                    &observer,
                    None
                )?,
                crate::Reconciled::Abandoned { .. }
            ));
            assert!(
                store
                    .abandon_settlement_with_observer(
                        id,
                        "different",
                        &workers,
                        &call,
                        &observer,
                        None
                    )
                    .is_err()
            );
        } else {
            let Err(RunError::AbandonBlocked(evidence)) = result else {
                panic!("expected typed abandon refusal");
            };
            match (&*evidence, live, held) {
                (AbandonmentRefusal::Live { .. }, true, _)
                | (AbandonmentRefusal::WriterLease { .. }, _, true) => {}
                (AbandonmentRefusal::Occupancy { state, .. }, false, false) => {
                    assert_eq!(state, &occupancy)
                }
                _ => panic!("wrong refusal evidence: {evidence:?}"),
            }
            assert_eq!(store.record(id, &call)?, record);
            assert!(provenant_supervisor::custody::reservation_present(
                &slot, scope
            )?);
        }
        assert_eq!(
            read_sealed(&attempt, "retained-evidence", RECORD_LIMIT)?.as_deref(),
            Some(b"keep".as_slice())
        );
        drop(lease);
    }
    Ok(())
}

/// A checkout already removed from disk loses nothing uncommitted, but
/// abandonment releases it only once its recorded head is on a remote.
#[test]
#[allow(clippy::disallowed_methods)] // The test builds its Git fixture directly.
fn a_removed_worktree_releases_only_a_recorded_head_on_a_remote() -> TestResult {
    // Spec: docs/specs/supervisor.md#explicit-abandonment
    use provenant_confinement::worktrees::Occupancy;
    let temp = tempfile::tempdir()?;
    let checkout = temp.path().join("checkout");
    std::fs::create_dir_all(&checkout)?;
    let git = provenant_os::git::git_executable().ok_or("git executable")?;
    let run_git = |args: &[&str]| -> TestResult {
        let output = std::process::Command::new(&git)
            .args(args)
            .current_dir(&checkout)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()?;
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    run_git(&["init", "-q"])?;
    run_git(&["config", "user.email", "lane@example.invalid"])?;
    run_git(&["config", "user.name", "lane"])?;
    std::fs::write(checkout.join("work.txt"), "work")?;
    run_git(&["add", "work.txt"])?;
    run_git(&["commit", "-q", "-m", "work"])?;
    let output = std::process::Command::new(&git)
        .args(["rev-parse", "HEAD"])
        .current_dir(&checkout)
        .output()?;
    assert!(output.status.success());
    let head = GitOid::parse(String::from_utf8(output.stdout)?.trim()).map_err(|_| "head oid")?;
    let head_text = head.to_string();
    let attempt = Directory::open_anchor(temp.path())?;
    crate::artifacts::seal(
        &attempt,
        "writer-terminal.json",
        &crate::db::bytes(&crate::writer::WriterTerminal {
            schema_version: 1,
            head,
            pushed_head: None,
            stop_work: None,
            warnings: Vec::new(),
        })?,
        RECORD_LIMIT,
    )?;
    let worktree = checkout.join(".worktrees/abandon");
    let writer = crate::WriterRequest {
        extra: Default::default(),
        custody_project: None,
        project: checkout.clone(),
        worktree: worktree.clone(),
    };
    let clock = clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let common = checkout.join(".git");
    let state =
        Occupancy::census_unknown(worktree.clone(), "worker census did not return the tree");
    let release = |attempt: &Directory| {
        removed_worktree_release(
            attempt,
            scope(),
            &worktree,
            &state,
            &writer,
            Some(&common),
            &call,
        )
    };
    // No remote carries the recorded head: refuse, naming the head.
    let evidence = match release(&attempt).unwrap_err() {
        RunError::AbandonBlocked(evidence) => evidence,
        other => panic!("expected a typed abandon refusal, got {other:?}"),
    };
    assert!(evidence.to_string().contains(&head.to_string()));
    // A remote-tracking ref that contains it makes the removal free.
    run_git(&["update-ref", "refs/remotes/origin/main", head_text.as_str()])?;
    assert_eq!(
        release(&attempt)?,
        Some((head, "refs/remotes/origin/main".to_owned()))
    );
    // An existing checkout is not a removal: the census still decides.
    std::fs::create_dir_all(&worktree)?;
    assert_eq!(release(&attempt)?, None);
    Ok(())
}

#[test]
fn abandon_with_missing_retained_fence_settles_and_keeps_worktree() -> TestResult {
    // Spec: docs/specs/supervisor.md#explicit-abandonment
    use std::os::unix::fs::DirBuilderExt;
    let temp = tempfile::tempdir()?;
    let clock = crate::tests::clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let context = crate::tests::context(temp.path())?;
    let store = crate::RunStore::open(&context, &call)?;
    let mut run = crate::tests::input();
    run.created_at = clock.wall_now()?;
    let worktree = temp.path().join("checkout/.worktrees/held");
    run.request.task.writer = Some(crate::WriterRequest {
        extra: Default::default(),
        custody_project: Some(context.project_id),
        project: temp.path().join("checkout"),
        worktree: worktree.clone(),
    });
    store.create(&run, &call)?;
    let id = run.attempt_id;
    let record = store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    store.commit_lost(crate::RunStore::scope(&record), "fixture lost", &call)?;
    store.set_temporary_retained(id, true, &call)?;
    // The fixture record names a held writer but its retained fence is gone.
    assert!(store.writer_fences()?.is_empty());
    // A private worktree with uncommitted work must survive abandon.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&worktree)?;
    std::fs::write(worktree.join("uncommitted.txt"), b"keep me")?;
    let attempt = store.attempt_dir(id, false)?;
    crate::artifacts::seal(&attempt, "retained-evidence", b"keep", RECORD_LIMIT)?;
    let reason = "release stuck writer";
    let (result, warnings) = provenant_records::warning::capture(|| {
        store.abandon_settlement(
            id,
            reason,
            &provenant_confinement::worktrees::SystemWorkerObserver,
            &call,
            None,
        )
    });
    assert!(matches!(
        result?,
        crate::Reconciled::Abandoned { reason: saved } if saved == reason
    ));
    let missing: Vec<_> = warnings
        .iter()
        .filter(|warning| {
            warning.code.as_ref()
                == provenant_records::warning::ABANDON_RETAINED_FENCE_MISSING.as_str()
        })
        .collect();
    assert_eq!(missing.len(), 1, "{warnings:?}");
    assert!(missing[0].message.contains(&id.to_string()));
    let source = &missing[0].source;
    assert_eq!(source.layer, provenant_records::Layer::Detected);
    assert!(
        source
            .origin
            .as_deref()
            .is_some_and(|origin| origin.contains("worktrees")),
        "{source:?}"
    );
    // Abandon never removes the worktree or its uncommitted files.
    assert_eq!(std::fs::read(worktree.join("uncommitted.txt"))?, b"keep me");
    assert_eq!(
        read_sealed(&attempt, "retained-evidence", RECORD_LIMIT)?.as_deref(),
        Some(b"keep".as_slice())
    );
    Ok(())
}

#[test]
fn abandon_clears_only_its_own_removed_worktree_registration() -> TestResult {
    // Spec: docs/specs/supervisor.md#explicit-abandonment
    use provenant_confinement::worktrees::{
        Occupancy, WorkerObserver, WorktreeOrigin, WorktreeOwner,
    };
    use provenant_supervisor::census::{
        Census, CensusError, ProcessFact, ProcessIdentity, ProcessObservation, ProcessObserver,
    };

    // A removed checkout is still censused like any other root: it is free
    // only when no process path lies under it, so report it available.
    struct AbsentWorkers;
    impl WorkerObserver for AbsentWorkers {
        fn observe_roots(
            &self,
            roots: &[std::path::PathBuf],
        ) -> std::collections::BTreeMap<std::path::PathBuf, Occupancy> {
            roots
                .iter()
                .cloned()
                .map(|root| (root, Occupancy::Available))
                .collect()
        }
    }
    struct Quiet(ProcessFact);
    impl ProcessObserver for Quiet {
        fn boot_identity(&self) -> std::result::Result<String, CensusError> {
            Ok(self.0.identity.boot.clone())
        }
        fn observe(&self, _: i64) -> ProcessObservation {
            ProcessObservation::Present(self.0.clone())
        }
        fn census(&self, _: usize) -> std::result::Result<Census, CensusError> {
            Census::from_observations([self.0.clone()], [], [], true, false, 64)
        }
    }
    let quiet = Quiet(ProcessFact {
        identity: ProcessIdentity {
            boot: "fixture-current-boot".into(),
            pid: 123,
            native_start: 1,
            group_id: 123,
            session_id: 123,
        },
        parent_pid: 1,
        zombie: false,
        cpu_micros: None,
        command: None,
    });

    fn register(
        common: &std::path::Path,
        name: &str,
        worktree: &std::path::Path,
        owner_id: provenant_core::AttemptId,
    ) -> TestResult {
        let admin = common.join("worktrees").join(name);
        std::fs::create_dir_all(&admin)?;
        std::fs::write(
            admin.join("gitdir"),
            format!("{}/.git\n", worktree.display()),
        )?;
        let owner = WorktreeOwner {
            attempt_id: Some(owner_id),
            operation_id: Some("op-3906".parse()?),
            branch: format!("lane-{name}"),
            base: "1".repeat(40),
            host: provenant_core::HostId::from_bytes([3; 16]),
            created_at: WallTime::from_micros(1_780_000_010_000_000)?,
            origin: WorktreeOrigin::Lane,
            label: None,
            reference: None,
        };
        std::fs::write(
            admin.join("provenant-owner.json"),
            serde_json::to_vec(&owner)?,
        )?;
        Ok(())
    }

    fn launched(
        store: &crate::RunStore,
        clock: &TestClock,
        call: &crate::Request<'_>,
        project: &std::path::Path,
        worktree: &std::path::Path,
        seed: u8,
    ) -> std::result::Result<provenant_core::AttemptId, Box<dyn std::error::Error>> {
        let mut run = crate::tests::input();
        // The shared fixture has one attempt identity and replay key; two
        // distinct lanes need their own, including their own work key.
        run.attempt_id = provenant_core::AttemptId::from_bytes([seed; 16]);
        run.operation_id = format!("op-3906-{seed}").parse()?;
        crate::tests::rekey(&mut run);
        run.created_at = clock.wall_now()?;
        run.request.task.writer = Some(crate::WriterRequest {
            extra: Default::default(),
            custody_project: Some(crate::tests::writer_project()),
            project: project.to_path_buf(),
            worktree: worktree.to_path_buf(),
        });
        store.create(&run, call)?;
        let id = run.attempt_id;
        store.mark_starting(
            &store.record(id, call)?,
            &crate::tests::route(),
            &[],
            &Default::default(),
            None,
            call,
        )?;
        store.claim(id, clock, call)?.ok_or("not admitted")?;
        let attempt = store.attempt_dir(id, false)?;
        let scope = crate::RunStore::scope(&store.record(id, call)?);
        let slot = store
            .attempt_writer_slot(id, call)?
            .ok_or("missing writer slot")?;
        std::fs::create_dir_all(&slot)?;
        let slot = provenant_os::fs::Directory::open_anchor(&slot)?;
        drop(provenant_supervisor::custody::acquire_reader(
            slot.try_clone()?,
            scope,
            call.lock_budget(),
            call.cancel,
            clock,
        )?);
        crate::artifacts::seal(&attempt, "retained-evidence", b"keep", RECORD_LIMIT)?;
        Ok(id)
    }

    let temp = tempfile::tempdir()?;
    let clock = TestClock::new(
        WallTime::from_micros(1_780_000_020_000_000)?,
        MonoTime::from_micros(0),
    );
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let context = crate::tests::context(temp.path())?;
    let store = crate::RunStore::open(&context, &call)?;
    let project = temp.path().join("checkout");
    let common = project.join(".git");
    std::fs::create_dir_all(common.join("worktrees"))?;
    let own_tree = project.join(".worktrees/lane");
    let foreign_tree = project.join(".worktrees/other");
    let own = launched(&store, &clock, &call, &project, &own_tree, 7)?;
    let foreign = launched(&store, &clock, &call, &project, &foreign_tree, 8)?;
    register(&common, "lane", &own_tree, own)?;
    register(&common, "other", &foreign_tree, own)?;
    // Only this attempt's registration points at its recorded checkout;
    // the second names the other lane's path but is owned by this attempt,
    // so it is never ours to prune while abandoning that lane.
    let (result, warnings) = provenant_records::warning::capture(|| {
        store.abandon_settlement_with_observer(
            own,
            "guardian lost",
            &AbsentWorkers,
            &call,
            &quiet,
            Some(&common),
        )
    });
    assert!(matches!(result?, crate::Reconciled::Abandoned { .. }));
    assert!(
        !warnings.iter().any(|warning| {
            warning.code.as_ref()
                == provenant_records::warning::ABANDON_STALE_WORKTREE_REGISTRATION.as_str()
        }),
        "{warnings:?}"
    );
    assert!(!common.join("worktrees/lane").exists());
    assert!(common.join("worktrees/other").exists());

    // A registration at this checkout owned by another attempt is not ours
    // to prune: warn with the one command that clears it and leave it.
    let (result, warnings) = provenant_records::warning::capture(|| {
        store.abandon_settlement_with_observer(
            foreign,
            "guardian lost",
            &AbsentWorkers,
            &call,
            &quiet,
            Some(&common),
        )
    });
    assert!(matches!(result?, crate::Reconciled::Abandoned { .. }));
    let stale: Vec<_> = warnings
        .iter()
        .filter(|warning| {
            warning.code.as_ref()
                == provenant_records::warning::ABANDON_STALE_WORKTREE_REGISTRATION.as_str()
        })
        .collect();
    assert_eq!(stale.len(), 1, "{warnings:?}");
    let next = stale[0]
        .next
        .first()
        .ok_or("missing next step")?
        .display_text();
    assert!(next.ends_with("worktree prune"), "exact remedy: {next}");
    assert!(common.join("worktrees/other").exists());
    Ok(())
}

#[test]
fn stalled_supervisor_is_not_retried_and_is_rechecked() -> TestResult {
    let temp = tempfile::tempdir()?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let store = crate::RunStore::open(&crate::tests::context(temp.path())?, &call)?;
    let run = crate::tests::input();
    store.create(&run, &call)?;
    let id = run.attempt_id;
    store.queue_reconcile_mode_with_probe(
        run.attempt_id,
        &call,
        |_, _| panic!("queued lane does not need a worker"),
        false,
        &|_, _| panic!("queued lane has no supervisor"),
    )?;
    store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let attempt = store.attempt_dir(id, false)?;
    let scope = crate::RunStore::scope(&store.record(id, &call)?);
    for explicit in [false, true] {
        let found = store.queue_reconcile_mode_with_probe(
            run.attempt_id,
            &call,
            |_, _| panic!("stalled worker must not spawn"),
            explicit,
            &|_, _| true,
        )?;
        assert!(matches!(
            found.as_slice(),
            [(
                _,
                crate::Reconciled::Uncertain {
                    reason: crate::UncertainReason::HostStalled
                }
            )]
        ));
        assert_eq!(read(&attempt, scope)?.recovery_failures, 0);
    }
    store.queue_reconcile_mode_with_probe(
        run.attempt_id,
        &call,
        |_, _| Ok(()),
        false,
        &|_, _| false,
    )?;
    assert!(
        read_sealed(&attempt, "settlement-queued.json", RECORD_LIMIT)?.is_some(),
        "recovery publishes a worker request after the stalled probe clears"
    );
    Ok(())
}

#[test]
fn stalled_checkpoint_reports_lane_and_retains_custody() -> TestResult {
    let temp = tempfile::tempdir()?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let store = crate::RunStore::open(&crate::tests::context(temp.path())?, &call)?;
    let run = crate::tests::input();
    store.create(&run, &call)?;
    let id = run.attempt_id;
    store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let lane = store.claim(id, &clock, &call)?.ok_or("not admitted")?;
    let attempt = store.attempt_dir(id, false)?;
    let scope = crate::RunStore::scope(&lane);
    let lease = provenant_supervisor::custody::acquire_reader(
        attempt.try_clone()?,
        scope,
        provenant_core::WaitBudget::nonblocking(clock.mono_now()),
        &cancel,
        &clock,
    )?;
    let identity = match SystemProcessObserver.observe(i64::from(std::process::id())) {
        ProcessObservation::Present(fact) => fact.identity,
        _ => return Err("missing fixture identity".into()),
    };
    crate::artifacts::seal(
        &attempt,
        "process.json",
        &serde_json::to_vec(
            &serde_json::json!({"schema_version":1, "scope":scope, "publication_pending":false, "guardian":identity}),
        )?,
        RECORD_LIMIT,
    )?;
    TEST_PROCESS_STATE
        .with(|state| state.set(Some(Ok(provenant_os::pid::ProcessState::Uninterruptible))));
    assert!(
        host_stalled(&attempt, scope),
        "checkpoint identifies stalled guardian"
    );
    assert!(matches!(
        lane.state,
        crate::AttemptState::Running { .. } | crate::AttemptState::Starting { .. }
    ));
    let waits = store.lane_waits(std::slice::from_ref(&lane), &call);
    assert_eq!(waits[0].waiting_for, crate::LaneWaitReason::HostStalled);
    let queued = store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
        panic!("stalled worker must not spawn")
    })?;
    assert!(matches!(
        queued.as_slice(),
        [(
            _,
            crate::Reconciled::Uncertain {
                reason: crate::UncertainReason::HostStalled
            }
        )]
    ));
    let reconciled = store.reconcile_with_observer(
        run.attempt_id,
        &crate::dispatch_tests::Fake::default(),
        &call,
        &SystemProcessObserver,
    )?;
    assert!(matches!(
        reconciled.as_slice(),
        [(
            _,
            crate::Reconciled::Uncertain {
                reason: crate::UncertainReason::HostStalled
            }
        )]
    ));
    assert!(provenant_supervisor::custody::reservation_present(
        &attempt, scope
    )?);
    assert!(
        attempt
            .try_lock(OsStr::new("writer.lock"), LockMode::Exclusive)
            .is_err()
    );
    assert_eq!(read(&attempt, scope)?.recovery_failures, 0);
    // The guardian can be recorded in custody before its first checkpoint.
    let evidence = provenant_supervisor::custody::attempt_evidence(&attempt, scope)?;
    let mut reservation: serde_json::Value = serde_json::from_slice(
        &read_sealed(&evidence, "reservation.json", RECORD_LIMIT)?.ok_or("missing reservation")?,
    )?;
    let mut guardian = identity.clone();
    guardian.group_id = guardian.pid;
    guardian.session_id = guardian.pid;
    let metadata = attempt.metadata()?;
    reservation["guardian"] = serde_json::to_value(&guardian)?;
    reservation["launch_state"] = serde_json::json!("handing_off");
    reservation["attempt_device"] = serde_json::json!(metadata.device);
    reservation["attempt_inode"] = serde_json::json!(metadata.inode);
    evidence
        .atomic_write(
            OsStr::new("reservation.json"),
            ".fixture-",
            &serde_json::to_vec(&reservation)?,
            PublishMode::Replace,
        )?
        .require_durable()?;
    attempt.unlink(OsStr::new("process.json"))?;
    assert_eq!(
        provenant_supervisor::custody::reservation_guardian(&attempt, scope)?,
        Some(guardian)
    );
    assert!(store.supervisor_stalled(&attempt, scope, &call));
    assert!(matches!(
        store
            .reconcile_with_observer(
                run.attempt_id,
                &crate::dispatch_tests::Fake::default(),
                &call,
                &SystemProcessObserver
            )?
            .as_slice(),
        [(
            _,
            crate::Reconciled::Uncertain {
                reason: crate::UncertainReason::HostStalled
            }
        )]
    ));
    assert!(provenant_supervisor::custody::reservation_present(
        &attempt, scope
    )?);
    TEST_PROCESS_STATE.with(|state| state.set(Some(Err(std::io::ErrorKind::PermissionDenied))));
    assert!(
        !store.supervisor_stalled(&attempt, scope, &call),
        "an unreadable probe is unknown"
    );
    let mut spawned = false;
    store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
        spawned = true;
        Ok(())
    })?;
    assert!(spawned, "unknown state follows ordinary recovery");
    TEST_PROCESS_STATE.with(|state| state.set(None));
    drop(lease);
    Ok(())
}

#[test]
fn reaction_only_workers_do_not_report_custody_recovery() -> TestResult {
    let temp = tempfile::tempdir()?;
    let clock = crate::tests::clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let store = crate::RunStore::open(&crate::tests::context(temp.path())?, &call)?;
    let run = crate::tests::input();
    store.create(&run, &call)?;
    let id = run.attempt_id;
    let record = store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    store.commit_lost(crate::RunStore::scope(&record), "fixture", &call)?;
    store.set_temporary_retained(id, false, &call)?;
    assert!(store.reaction_pending(run.attempt_id, &call)?);
    assert!(store.writer_fences()?.is_empty());
    let mut spawned = false;
    let found = store.queue_reconcile_mode(
        run.attempt_id,
        &call,
        |argv, _| {
            assert_eq!(argv[1..3], ["internal", "settle"]);
            spawned = true;
            Ok(())
        },
        true,
    )?;
    assert!(spawned);
    assert!(found.is_empty());
    assert!(
        read_sealed(
            &store.attempt_dir(run.attempt_id, false)?,
            "settlement-queued.json",
            RECORD_LIMIT
        )?
        .is_some()
    );
    store.drain_reactions(run.attempt_id, &clock, &cancel, &mut |reaction, _| {
        reaction.graph_done = true;
        reaction.notice_done = true;
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        Ok(())
    })?;
    let registry = temp.path().join("broken-registry");
    std::fs::create_dir(&registry)?;
    std::fs::write(registry.join("worktrees"), b"not a directory")?;
    let store = store.with_writer_registry(&registry);
    assert!(
        store
            .queue_reconcile_with(run.attempt_id, &call, |_, _| {
                panic!("an unlistable registry with no candidates must return its error")
            })
            .is_err()
    );
    Ok(())
}

#[test]
fn queued_abandonment_ignores_another_attempts_legacy_custody() -> TestResult {
    // Spec: docs/specs/supervisor.md#explicit-abandonment
    let temp = tempfile::tempdir()?;
    let clock = crate::tests::clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let context = crate::tests::context(temp.path())?;
    let store = crate::RunStore::open(&context, &call)?;

    let mut queued = crate::tests::input();
    queued.request.task.writer = Some(crate::WriterRequest {
        extra: Default::default(),
        custody_project: Some(context.project_id),
        project: temp.path().join("checkout"),
        worktree: temp.path().join("checkout/.worktrees/queued"),
    });
    store.create(&queued, &call)?;

    let mut legacy = crate::tests::input();
    legacy.attempt_id = AttemptId::from_bytes([7; 16]);
    legacy.operation_id = "run-legacy-sibling".parse()?;
    crate::tests::rekey(&mut legacy);
    legacy.request.task.writer = Some(crate::WriterRequest {
        extra: Default::default(),
        custody_project: Some(context.project_id),
        project: temp.path().join("checkout"),
        worktree: temp.path().join("checkout/.worktrees/legacy"),
    });
    store.create(&legacy, &call)?;

    let legacy_record = store.mark_starting(
        &store.record(legacy.attempt_id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let legacy_scope = crate::RunStore::scope(&legacy_record);
    let slot = store
        .attempt_writer_slot(legacy.attempt_id, &call)?
        .ok_or("missing legacy writer slot")?;
    std::fs::create_dir_all(&slot)?;
    let lease = provenant_supervisor::fixture::acquire_writer(
        Directory::open_anchor(&slot)?,
        legacy_scope,
        call.lock_budget(),
        &cancel,
        &clock,
    )?;
    drop(lease);
    // Match the schema-1 record written before per-attempt holder locks.
    use std::os::unix::fs::MetadataExt;
    let evidence = slot.join(legacy.attempt_id.to_string());
    let attempt = store
        .attempt_dir(legacy.attempt_id, false)?
        .current_path()?;
    std::fs::write(evidence.join("guardian.lock"), [])?;
    std::fs::write(attempt.join("custody.lock"), [])?;
    let identity = |path: &std::path::Path| -> std::io::Result<serde_json::Value> {
        let metadata = std::fs::metadata(path)?;
        Ok(serde_json::json!({"device": metadata.dev(), "inode": metadata.ino()}))
    };
    let guardian = serde_json::json!({
        "schema_version": 1,
        "scope": legacy_scope,
        "guardian_process": null,
        "attempt": identity(&attempt)?,
        "guardian": identity(&evidence.join("guardian.lock"))?,
        "writer": identity(&slot.join("writer.lock"))?,
        "custody": identity(&attempt.join("custody.lock"))?,
    });
    std::fs::write(
        evidence.join("guardian-lock.json"),
        serde_json::to_vec(&guardian)?,
    )?;

    let listing = store.writer_fence_listing()?;
    // A schema-1 reservation with no live holder is listed for this
    // version to reconcile, not reported as a previous-version task.
    assert!(listing.issues.is_empty(), "{listing:?}");
    assert_eq!(listing.reservations.len(), 1);
    assert_eq!(listing.reservations[0].scope.attempt, legacy.attempt_id);
    assert_eq!(listing.reservations[0].live, Some(false));
    let reason = "unresolvable queued route";
    assert!(matches!(
        store.abandon_settlement(
            queued.attempt_id,
            reason,
            &provenant_confinement::worktrees::SystemWorkerObserver,
            &call,
            None,
        )?,
        crate::Reconciled::Abandoned { reason: saved } if saved == reason
    ));
    assert!(matches!(
        store.record(queued.attempt_id, &call)?.state,
        crate::AttemptState::Terminal {
            outcome: crate::Outcome::Cancelled,
            ..
        }
    ));
    let listing = store.writer_fence_listing()?;
    assert!(listing.issues.is_empty(), "{listing:?}");
    assert_eq!(listing.reservations.len(), 1);
    assert_eq!(listing.reservations[0].scope.attempt, legacy.attempt_id);
    Ok(())
}

#[test]
fn queued_abandonment_preserves_evidence_and_refuses_custody() -> TestResult {
    for fenced in [false, true] {
        let temp = tempfile::tempdir()?;
        let clock = crate::tests::clock();
        let cancel = CancelToken::new();
        let call = crate::tests::call(&clock, &cancel);
        let context = crate::tests::context(temp.path())?;
        let store = crate::RunStore::open(&context, &call)?;
        let run = crate::tests::input();
        store.create(&run, &call)?;
        let id = run.attempt_id;
        let attempt = store.attempt_dir(id, false)?;
        let scope = crate::RunStore::scope(&store.record(id, &call)?);
        crate::artifacts::seal(&attempt, "retained-evidence", b"keep", RECORD_LIMIT)?;
        if fenced {
            let slot = context
                .state_root
                .as_path()
                .join("worktrees")
                .join(context.project_id.to_string())
                .join("fixture-slot");
            std::fs::create_dir_all(&slot)?;
            drop(provenant_supervisor::custody::acquire_reader(
                Directory::open_anchor(&slot)?,
                Scope {
                    generation: 1,
                    ..scope
                },
                call.lock_budget(),
                &cancel,
                &clock,
            )?);
        }
        let reason = "unresolvable retained route";
        let result = store.abandon_settlement(
            id,
            reason,
            &provenant_confinement::worktrees::SystemWorkerObserver,
            &call,
            None,
        );
        if fenced {
            assert!(result.is_err());
            assert!(matches!(
                store.record(id, &call)?.state,
                crate::AttemptState::Queued { .. }
            ));
            assert!(abandoned(&attempt, scope)?.is_none());
        } else {
            assert!(
                matches!(result?, crate::Reconciled::Abandoned { reason: saved } if saved == reason)
            );
            assert!(matches!(store.record(id, &call)?.state,
                    crate::AttemptState::Terminal { outcome: crate::Outcome::Cancelled, reason: Some(saved), .. } if saved == reason));
            assert!(matches!(
                store.abandon_settlement(
                    id,
                    reason,
                    &provenant_confinement::worktrees::SystemWorkerObserver,
                    &call,
                    None
                )?,
                crate::Reconciled::Abandoned { .. }
            ));
            assert!(
                store
                    .abandon_settlement(
                        id,
                        "different reason",
                        &provenant_confinement::worktrees::SystemWorkerObserver,
                        &call,
                        None
                    )
                    .is_err()
            );
        }
        assert_eq!(
            read_sealed(&attempt, "retained-evidence", RECORD_LIMIT)?.as_deref(),
            Some(b"keep".as_slice())
        );
    }
    Ok(())
}

#[test]
fn terminal_fence_without_retained_data_or_reactions_is_queued() -> TestResult {
    let temp = tempfile::tempdir()?;
    let clock = crate::tests::clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let context = crate::tests::context(temp.path())?;
    let store = crate::RunStore::open(&context, &call)?;
    let run = crate::tests::input();
    store.create(&run, &call)?;
    let id = run.attempt_id;
    let record = store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let scope = crate::RunStore::scope(&record);
    store.commit_lost(scope, "fixture", &call)?;
    store.set_temporary_retained(id, false, &call)?;
    store.drain_reactions(run.attempt_id, &clock, &cancel, &mut |reaction, _| {
        reaction.graph_done = true;
        reaction.notice_done = true;
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        Ok(())
    })?;
    assert!(!store.reaction_pending(run.attempt_id, &call)?);
    let slot = context
        .state_root
        .as_path()
        .join("worktrees")
        .join(context.project_id.to_string())
        .join("fixture-slot");
    std::fs::create_dir_all(&slot)?;
    drop(provenant_supervisor::custody::acquire_reader(
        Directory::open_anchor(&slot)?,
        scope,
        call.lock_budget(),
        &cancel,
        &clock,
    )?);
    assert_eq!(store.writer_fences()?.len(), 1);
    let orphan = provenant_core::AttemptId::from_bytes([9; 16]);
    let orphan_slot = slot.with_file_name("orphan-slot");
    std::fs::create_dir(&orphan_slot)?;
    drop(provenant_supervisor::custody::acquire_reader(
        Directory::open_anchor(&orphan_slot)?,
        Scope {
            attempt: orphan,
            ..scope
        },
        call.lock_budget(),
        &cancel,
        &clock,
    )?);
    let mut spawned = false;
    let found = store.queue_reconcile_mode(
        run.attempt_id,
        &call,
        |_, _| {
            spawned = true;
            Ok(())
        },
        true,
    )?;
    assert!(spawned);
    assert_eq!(found.len(), 1);
    assert!(
        found
            .iter()
            .any(|(found, state)| *found == id
                && matches!(state, crate::Reconciled::Settling { .. }))
    );
    assert!(found.iter().all(|(found, _)| *found != orphan));
    assert!(
        store
            .writer_fences()?
            .iter()
            .any(|fence| fence.scope.attempt == orphan)
    );
    assert!(
        read_sealed(
            &store.attempt_dir(run.attempt_id, false)?,
            "settlement-queued.json",
            RECORD_LIMIT
        )?
        .is_some()
    );
    Ok(())
}

#[test]
fn retained_terminal_without_fence_is_queued() -> TestResult {
    let temp = tempfile::tempdir()?;
    let clock = crate::tests::clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let store = crate::RunStore::open(&crate::tests::context(temp.path())?, &call)?;
    let run = crate::tests::input();
    store.create(&run, &call)?;
    let id = run.attempt_id;
    let record = store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    store.commit_lost(crate::RunStore::scope(&record), "fixture", &call)?;
    store.drain_reactions(run.attempt_id, &clock, &cancel, &mut |reaction, _| {
        reaction.graph_done = true;
        reaction.notice_done = true;
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        Ok(())
    })?;
    store.set_temporary_retained(id, true, &call)?;
    assert!(run.request.task.writer.is_none());
    assert!(!store.reaction_pending(run.attempt_id, &call)?);
    assert!(store.writer_fences()?.is_empty());
    let mut spawned = false;
    store.queue_reconcile_mode(
        run.attempt_id,
        &call,
        |argv, _| {
            assert_eq!(argv[1..3], ["internal", "settle"]);
            spawned = true;
            Ok(())
        },
        true,
    )?;
    assert!(spawned);
    let queued = store.attempt_dir(run.attempt_id, false)?;
    assert!(read_sealed(&queued, "settlement-queued.json", RECORD_LIMIT)?.is_some());
    Ok(())
}

#[test]
fn pending_terminal_reaction_obeys_registry_failure_limit() -> TestResult {
    for retained in [false, true] {
        let temp = tempfile::tempdir()?;
        let mut clock = crate::tests::clock();
        let cancel = CancelToken::new();
        let registry = temp.path().join("registry");
        std::fs::create_dir(&registry)?;
        std::fs::write(registry.join("worktrees"), b"not a directory")?;
        let store = crate::RunStore::open(
            &crate::tests::context(temp.path())?,
            &crate::tests::call(&clock, &cancel),
        )?
        .with_writer_registry(&registry);
        let run = crate::tests::input();
        let call = crate::tests::call(&clock, &cancel);
        store.create(&run, &call)?;
        let id = run.attempt_id;
        let record = store.mark_starting(
            &store.record(id, &call)?,
            &crate::tests::route(),
            &[],
            &Default::default(),
            None,
            &call,
        )?;
        let scope = crate::RunStore::scope(&record);
        store.commit_lost(scope, "fixture", &call)?;
        store.set_temporary_retained(id, retained, &call)?;
        assert!(store.reaction_pending(run.attempt_id, &call)?);
        let attempt = store.attempt_dir(id, false)?;
        let mut spawned = false;
        store.queue_reconcile_mode(
            run.attempt_id,
            &call,
            |argv, _| {
                assert_eq!(argv[1..3], ["internal", "settle"]);
                spawned = true;
                Ok(())
            },
            true,
        )?;
        assert!(spawned);
        let queued = store.attempt_dir(run.attempt_id, false)?;
        assert!(read_sealed(&queued, "settlement-queued.json", RECORD_LIMIT)?.is_some());
        queued.unlink(OsStr::new("settlement-queued.json"))?;
        for n in 1..=LIMIT {
            let call = crate::tests::call(&clock, &cancel);
            let found = store.reconcile_with_observer(
                run.attempt_id,
                &crate::dispatch_tests::Fake::default(),
                &call,
                &SystemProcessObserver,
            )?;
            assert!(matches!(
                found.as_slice(),
                [(_, crate::Reconciled::Uncertain { .. })]
            ));
            let journal = read(&attempt, scope)?;
            assert_eq!(journal.recovery_failures, n);
            let listed = store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
                panic!("cooldown must prevent spawn")
            })?;
            assert!(
                matches!(listed.as_slice(), [(found, crate::Reconciled::Uncertain { .. })] if *found == id)
            );
            advance_to(&mut clock, journal.retry_after_ms)?;
            if n < LIMIT {
                let call = crate::tests::call(&clock, &cancel);
                let mut spawned = false;
                store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
                    spawned = true;
                    Ok(())
                })?;
                assert!(spawned);
                assert!(read_sealed(&queued, "settlement-queued.json", RECORD_LIMIT)?.is_some());
                queued.unlink(OsStr::new("settlement-queued.json"))?;
            }
        }
        let call = crate::tests::call(&clock, &cancel);
        let listed = store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
            panic!("failure limit must prevent spawn")
        })?;
        assert!(
            matches!(listed.as_slice(), [(found, crate::Reconciled::Uncertain { .. })] if *found == id)
        );
        assert!(read_sealed(&queued, "settlement-queued.json", RECORD_LIMIT)?.is_none());
        let mut spawned = false;
        store.queue_reconcile_mode(
            run.attempt_id,
            &call,
            |_, _| {
                spawned = true;
                Ok(())
            },
            true,
        )?;
        assert!(spawned);
        assert!(read_sealed(&queued, "settlement-queued.json", RECORD_LIMIT)?.is_some());
        assert_eq!(read(&attempt, scope)?.recovery_failures, 0);
        let retried = store.reconcile_with_observer(
            run.attempt_id,
            &crate::dispatch_tests::Fake::default(),
            &call,
            &SystemProcessObserver,
        )?;
        assert!(matches!(
            retried.as_slice(),
            [(_, crate::Reconciled::Uncertain { .. })]
        ));
        assert_eq!(read(&attempt, scope)?.recovery_failures, 1);
    }
    Ok(())
}

#[test]
fn fence_listing_failure_queues_retained_terminal_attempt() -> TestResult {
    let temp = tempfile::tempdir()?;
    let clock = crate::tests::clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let registry = temp.path().join("registry");
    std::fs::create_dir(&registry)?;
    std::fs::write(registry.join("worktrees"), b"not a directory")?;
    let store = crate::RunStore::open(&crate::tests::context(temp.path())?, &call)?
        .with_writer_registry(&registry);
    let run = crate::tests::input();
    store.create(&run, &call)?;
    let id = run.attempt_id;
    let record = store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let scope = crate::RunStore::scope(&record);
    store.commit_lost(scope, "fixture", &call)?;
    store.set_temporary_retained(id, true, &call)?;
    let mut spawned = false;
    store.queue_reconcile_mode(
        run.attempt_id,
        &call,
        |_, _| {
            spawned = true;
            Ok(())
        },
        true,
    )?;
    assert!(spawned);
    let found = store.reconcile_with_observer(
        run.attempt_id,
        &crate::dispatch_tests::Fake::default(),
        &call,
        &SystemProcessObserver,
    )?;
    assert!(matches!(
        found.as_slice(),
        [(_, crate::Reconciled::Uncertain { .. })]
    ));
    let journal = read(&store.attempt_dir(id, false)?, scope)?;
    assert_eq!(journal.recovery_failures, 1);
    assert!(journal.held_reason.is_some());
    Ok(())
}

#[test]
fn fence_listing_failure_is_reported_and_bounded() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut clock = clock();
    // Wall time 0 means a reason was never stamped.
    advance_to(&mut clock, 1000)?;
    let cancel = CancelToken::new();
    let registry = temp.path().join("registry");
    std::fs::create_dir(&registry)?;
    std::fs::write(registry.join("worktrees"), b"not a directory")?;
    let store = crate::RunStore::open(
        &crate::tests::context(temp.path())?,
        &crate::tests::call(&clock, &cancel),
    )?
    .with_writer_registry(&registry);
    let run = crate::tests::input();
    let call = crate::tests::call(&clock, &cancel);
    store.create(&run, &call)?;
    let id = run.attempt_id;
    store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let attempt = store.attempt_dir(id, false)?;
    let scope = crate::RunStore::scope(&store.record(id, &call)?);
    for n in 1..=LIMIT {
        let call = crate::tests::call(&clock, &cancel);
        let found = store.reconcile_with_observer(
            run.attempt_id,
            &crate::dispatch_tests::Fake::default(),
            &call,
            &SystemProcessObserver,
        )?;
        assert!(matches!(
            found.as_slice(),
            [(_, crate::Reconciled::Uncertain { .. })]
        ));
        let journal = read(&attempt, scope)?;
        assert_eq!(journal.recovery_failures, n);
        assert!(journal.held_reason.is_some());
        let queued = store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
            panic!("retry must be delayed")
        })?;
        // A recorded reason is reported as past evidence with its age
        // and recorder, never as what this reconcile observed.
        let evidence = format!(
            "recorded 0s ago by process {}: {}",
            std::process::id(),
            journal.held_reason.clone().unwrap()
        );
        assert!(
            matches!(queued.as_slice(), [(_, crate::Reconciled::Uncertain { reason })] if reason.to_string() == evidence),
            "{queued:?}"
        );
        advance_to(&mut clock, journal.retry_after_ms)?;
    }
    let call = crate::tests::call(&clock, &cancel);
    store.queue_reconcile_with(run.attempt_id, &call, |_, _| panic!("retry limit"))?;
    let mut spawned = false;
    store.queue_reconcile_mode(
        run.attempt_id,
        &call,
        |_, _| {
            spawned = true;
            Ok(())
        },
        true,
    )?;
    assert!(spawned);
    assert_eq!(read(&attempt, scope)?.recovery_failures, 0);
    Ok(())
}

#[test]
fn a_reason_recorded_before_the_reconcile_is_never_reported_as_current() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut clock = clock();
    let cancel = CancelToken::new();
    let store = crate::RunStore::open(
        &crate::tests::context(temp.path())?,
        &crate::tests::call(&clock, &cancel),
    )?;
    let run = crate::tests::input();
    let call = crate::tests::call(&clock, &cancel);
    store.create(&run, &call)?;
    let id = run.attempt_id;
    store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let attempt = store.attempt_dir(id, false)?;
    let scope = crate::RunStore::scope(&store.record(id, &call)?);
    advance_to(&mut clock, 1000)?;
    record_recovery_failure(&attempt, scope, "failed after 0 ns", &clock)?;
    let journal = read(&attempt, scope)?;
    assert_eq!(journal.held_recorded_ms, 1000);
    assert_eq!(journal.held_by, std::process::id());
    // The reconcile request comes later; the old reason is evidence.
    advance_to(&mut clock, 46_000)?;
    let call = crate::tests::call(&clock, &cancel);
    for explicit in [false, true] {
        let found = store.queue_reconcile_mode(id, &call, |_, _| Ok(()), explicit)?;
        let [(_, crate::Reconciled::Uncertain { reason })] = found.as_slice() else {
            panic!("{found:?}");
        };
        assert_eq!(
            reason.to_string(),
            format!(
                "recorded 45s ago by process {}: failed after 0 ns",
                std::process::id()
            )
        );
    }
    let settling = settling(&attempt, scope, &clock)?;
    assert!(
        matches!(&settling, crate::Reconciled::Settling { held_reason: Some(reason), .. } if reason.starts_with("recorded 45s ago by process ")),
        "{settling:?}"
    );
    Ok(())
}

#[test]
fn detached_process_budget_refusal_is_typed_and_clears_marker() -> TestResult {
    let temp = tempfile::tempdir()?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let store = crate::RunStore::open(&crate::tests::context(temp.path())?, &call)?;
    let run = crate::tests::input();
    store.create(&run, &call)?;
    let id = run.attempt_id;
    let queued_lane = store.record(id, &call)?;
    store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let result = store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
        Err(provenant_os::exec::ExecError::ProcessBudget {
            used: 950,
            limit: 1000,
        })
    });
    let error = result.unwrap_err();
    assert!(matches!(
        error,
        RunError::Admission(AdmissionError::Processes {
            used: 950,
            limit: 1000
        })
    ));
    assert_eq!(crate::ErrorKind::from(&error), crate::ErrorKind::Processes);
    let waits = store.lane_waits_with_resources(&[queued_lane], &call, &crate::SystemResources);
    assert_eq!(
        waits[0].waiting_for,
        crate::LaneWaitReason::RecoveryWorkerRefused {
            used: 950,
            limit: 1000
        }
    );
    let mut retried = false;
    store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
        retried = true;
        Ok(())
    })?;
    assert!(retried, "failed spawn must remove its queued marker");
    assert!(store.recovery_process_wait(run.attempt_id, &call).is_none());
    Ok(())
}

#[test]
fn preclaim_failures_report_the_cause_bound_background_spawns_and_allow_explicit_retry()
-> TestResult {
    use crate::{AttemptState, Reconciled, RunStore};
    let temp = tempfile::tempdir()?;
    let mut clock = clock();
    let cancel = CancelToken::new();
    let store = RunStore::open(
        &crate::tests::context(temp.path())?,
        &crate::tests::call(&clock, &cancel),
    )?;
    let run = crate::tests::input();
    let call = crate::tests::call(&clock, &cancel);
    store.create(&run, &call)?;
    let id = run.attempt_id;
    store.mark_starting(
        &store.record(id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let attempt = store.attempt_dir(id, false)?;
    crate::artifacts::seal(&attempt, "launch.json", b"{}", RECORD_LIMIT)?;
    let scope = RunStore::scope(&store.record(id, &call)?);
    for index in 1..=LIMIT {
        let call = crate::tests::call(&clock, &cancel);
        let found = store.reconcile_with_observer(
            run.attempt_id,
            &crate::dispatch_tests::Fake::default(),
            &call,
            &SystemProcessObserver,
        )?;
        assert!(matches!(
            found.as_slice(),
            [(_, Reconciled::Uncertain { .. })]
        ));
        let journal = read(&attempt, scope)?;
        assert_eq!(journal.attempts, 0, "failure precedes import claim");
        assert_eq!(journal.recovery_failures, index);
        assert!(journal.owner.is_none());
        let queued = store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
            panic!("cooldown must prevent another worker");
        })?;
        assert!(matches!(
            queued.as_slice(),
            [(
                _,
                Reconciled::Uncertain {
                    reason: crate::UncertainReason::ReconcileFailed { .. }
                }
            )]
        ));
        advance_to(&mut clock, journal.retry_after_ms)?;
    }
    let call = crate::tests::call(&clock, &cancel);
    for _ in 0..4 {
        store.queue_reconcile_with(run.attempt_id, &call, |_, _| {
            panic!("exhausted recovery must stay bounded after cooldown");
        })?;
    }
    store.queue_reconcile_mode(run.attempt_id, &call, |_, _| Ok(()), true)?;
    assert!(
        read_sealed(&attempt, "settlement-queued.json", RECORD_LIMIT)?.is_some(),
        "an explicit reconcile publishes another bounded recovery request"
    );
    assert_eq!(read(&attempt, scope)?.recovery_failures, 0);
    attempt.unlink(OsStr::new("launch.json"))?;
    crate::artifacts::seal(
        &attempt,
        "launch.json",
        &serde_json::to_vec(&serde_json::json!({
            "schema_version":1, "scope":scope, "requester": store.context.actor_id
        }))?,
        RECORD_LIMIT,
    )?;
    let ProcessObservation::Present(current) = provenant_supervisor::census::current_process()
    else {
        return Err("current process identity unavailable".into());
    };
    crate::artifacts::seal(
        &attempt,
        "process.json",
        &serde_json::to_vec(&serde_json::json!({
            "schema_version":1, "scope":scope, "publication_pending":false, "guardian":current.identity
        }))?,
        RECORD_LIMIT,
    )?;
    let found = store.reconcile_with_observer(
        run.attempt_id,
        &crate::dispatch_tests::Fake::default(),
        &call,
        &SystemProcessObserver,
    )?;
    assert!(matches!(found.as_slice(), [(_, Reconciled::Held)]));
    assert!(
        read(&attempt, scope)?.held_reason.is_none(),
        "a live holder clears an obsolete failure"
    );
    attempt.unlink(OsStr::new("launch.json"))?;
    attempt.unlink(OsStr::new("process.json"))?;
    store.reconcile_with_observer(
        run.attempt_id,
        &crate::dispatch_tests::Fake::default(),
        &call,
        &SystemProcessObserver,
    )?;
    assert!(matches!(
        store.record(id, &call)?.state,
        AttemptState::Terminal { .. }
    ));
    Ok(())
}

fn scope() -> Scope {
    Scope {
        attempt: AttemptId::from_bytes([2; 16]),
        generation: 1,
    }
}

#[test]
fn malformed_settlement_journal_names_its_record() -> TestResult {
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    crate::artifacts::seal(&attempt, FILE, br#"{"schema_version":1}"#, RECORD_LIMIT)?;
    let error = read(&attempt, scope())
        .expect_err("missing journal fields")
        .to_string();
    for fact in [FILE, "Journal", "schema version 1"] {
        assert!(error.contains(fact), "missing {fact}: {error}");
    }
    Ok(())
}

#[test]
fn persisted_settlement_accepts_future_fields_and_still_checks_scope_and_version() -> TestResult {
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let mut record = serde_json::json!({
        "schema_version": 1,
        "scope": scope(),
        "phase": "import",
        "attempts": 0,
        "head": null,
        "base": null,
        "owner": null,
        "future_progress": {"value": true}
    });
    let persist = |value: &serde_json::Value| -> TestResult {
        attempt
            .atomic_write(
                OsStr::new(FILE),
                ".settlement-test-",
                &serde_json::to_vec(value)?,
                PublishMode::Replace,
            )?
            .require_durable()?;
        Ok(())
    };
    persist(&record)?;
    assert_eq!(read(&attempt, scope())?.phase, Phase::Import);
    let mut other = scope();
    other.generation += 1;
    assert!(read(&attempt, other).is_err());
    record["schema_version"] = serde_json::json!(2);
    persist(&record)?;
    assert!(read(&attempt, scope()).is_err());
    Ok(())
}

#[test]
fn progress_and_pinned_commit_survive_a_new_driver() -> TestResult {
    let mut clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let head = GitOid::parse(&"a".repeat(40))?;
    let base = GitOid::parse(&"b".repeat(40))?;
    let mut first = Guard::claim(&attempt, scope(), &clock)?.expect("initial claim");
    first.set_head(head)?;
    first.set_base(base)?;
    first.advance(Phase::Record)?;
    drop(first);
    advance_to(&mut clock, read(&attempt, scope())?.retry_after_ms)?;
    let mut resumed = Guard::claim(&attempt, scope(), &clock)?.expect("resumed claim");
    assert_eq!(resumed.phase(), Phase::Record);
    assert_eq!(resumed.head(), Some(head));
    assert_eq!(resumed.base(), Some(base));
    assert_eq!(resumed.attempts(), 0);
    assert!(matches!(
        resumed.set_head(base),
        Err(RunError::Validation(
            "settlement head changed after pinning"
        ))
    ));
    resumed.advance(Phase::Publish)?;
    assert_eq!(resumed.phase(), Phase::Record);
    Ok(())
}

#[test]
fn native_live_owner_excludes_another_driver_and_pid_reuse_resumes() -> TestResult {
    let mut clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let first = Guard::claim(&attempt, scope(), &clock)?.expect("initial claim");
    assert!(Guard::claim(&attempt, scope(), &clock)?.is_none());
    let mut crashed = read(&attempt, scope())?;
    let owner = crashed.owner.as_mut().expect("owner");
    owner.native_start = owner.native_start.wrapping_add(1);
    write(&attempt, &crashed)?;
    drop(first);
    advance_to(&mut clock, crashed.retry_after_ms)?;
    let resumed = Guard::claim(&attempt, scope(), &clock)?.unwrap_or_else(|| {
        panic!(
            "stale native identity not recovered: {:?}; journal={:?}",
            refusal(&attempt, scope(), &clock),
            read(&attempt, scope())
        )
    });
    assert_eq!(resumed.attempts(), 0);
    Ok(())
}

#[test]
fn claims_before_import_do_not_consume_the_import_retry_budget() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let driver = Guard::claim(&attempt, scope(), &clock)?.expect("initial claim");
    assert_eq!(driver.attempts(), 0, "claiming has not reached import");
    Ok(())
}

#[test]
fn interrupted_settlement_has_one_durable_retry_cap() -> TestResult {
    let mut clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    for expected in 1..=LIMIT {
        let now = read(&attempt, scope())?.retry_after_ms.max(now_ms(&clock)?);
        advance_to(&mut clock, now)?;
        let mut driver = Guard::claim(&attempt, scope(), &clock)?.expect("claim within cap");
        driver.begin_import()?;
        driver.begin_import()?;
        assert_eq!(driver.attempts(), expected);
        drop(driver);
    }
    assert!(matches!(
        Guard::claim(&attempt, scope(), &clock),
        Err(RunError::ObjectImportLimit(
            "settlement exhausted three attempts; private Git retained for host recovery"
        ))
    ));
    Ok(())
}

// Spec: docs/specs/run-settlement.md#settlement
#[test]
fn preimport_failures_wait_for_the_deadline_then_settle_blocked() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let mut journal = Journal::new(scope());
    // A worker can start while a previous owner's cooldown is still active.
    journal.retry_after_ms = 30_000;
    write(&attempt, &journal)?;
    let mut times = Vec::new();
    resume_reconcile(&attempt, scope(), &clock, || {
        times.push(now_ms(&clock)?);
        let mut driver = Guard::claim(&attempt, scope(), &clock)?
            .ok_or(RunError::Validation("deadline not honoured"))?;
        driver.record_failure(&RunError::Validation("preimport step failed"))?;
        assert_eq!(driver.attempts(), 0);
        drop(driver);
        Ok(Pass::Pending)
    })?;
    assert_eq!(times.len(), LIMIT as usize);
    assert!(times[0] >= 30_000);
    for (index, pair) in times.windows(2).enumerate() {
        assert!(pair[1] - pair[0] >= backoff_ms(index as u32 + 1));
    }
    let journal = read(&attempt, scope())?;
    assert_eq!(journal.recovery_failures, LIMIT);
    assert_eq!(
        journal.attempts, 0,
        "preimport errors must have their own cap"
    );
    assert!(journal.owner.is_none());
    let status = diagnostic(&journal, Some(now_ms(&clock)?)).ok_or("status reason")?;
    assert!(status.contains("settlement held"));
    assert!(status.contains("preimport step failed"));
    // An exhausted recovery never resumes on its own, so the status must
    // name both commands an owner can use to clear the block.
    assert!(status.contains("provenant reconcile <lane>"), "{status}");
    assert!(
        status.contains("provenant reconcile --abandon <lane> --reason <text>"),
        "{status}"
    );
    resume_reconcile(&attempt, scope(), &clock, || {
        panic!("exhausted worker retried")
    })?;
    assert!(matches!(
        Guard::claim(&attempt, scope(), &clock),
        Err(RunError::ObjectImportLimit(_))
    ));
    Ok(())
}

// Spec: docs/specs/run-settlement.md#settlement
#[test]
fn expired_retry_deadline_cannot_make_a_pending_step_busy() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let mut times = Vec::new();
    resume_reconcile(&attempt, scope(), &clock, || {
        times.push(now_ms(&clock)?);
        // Model a step that leaves the same already-expired deadline.
        Ok(Pass::Pending)
    })?;
    assert_eq!(times.len(), LIMIT as usize);
    assert!(
        times
            .windows(2)
            .all(|pair| pair[1] - pair[0] >= backoff_ms(1))
    );
    assert_eq!(read(&attempt, scope())?.recovery_failures, LIMIT);
    Ok(())
}

// Spec: docs/specs/run-settlement.md#settlement
#[test]
fn status_flags_overdue_recovery_before_a_driver_is_claimed() -> TestResult {
    let mut clock = clock();
    let temp = tempfile::tempdir()?;
    let cancel = CancelToken::new();
    let context = crate::tests::context(temp.path())?;
    let call = crate::tests::call(&clock, &cancel);
    let store = crate::RunStore::open(&context, &call)?;
    let run = crate::tests::input();
    store.create(&run, &call)?;
    let record = store.mark_starting(
        &store.record(run.attempt_id, &call)?,
        &crate::tests::route(),
        &[],
        &Default::default(),
        None,
        &call,
    )?;
    let scope = crate::RunStore::scope(&record);
    let attempt = store.attempt_dir(record.attempt_id, false)?;
    record_recovery_failure(&attempt, scope, "custody reattach failed", &clock)?;
    let journal = read(&attempt, scope)?;
    assert!(journal.owner.is_none());
    assert_eq!(journal.owner_since_ms, 0);
    let reason = diagnostic_for(
        context.state_root.as_path(),
        &record,
        Some(clock.wall_now()?),
    )
    .ok_or("pending diagnostic")?;
    assert!(reason.contains("retry pending"));
    advance_to(&mut clock, journal.retry_after_ms + STALLED_RETRY_MS - 1)?;
    assert!(
        diagnostic_for(
            context.state_root.as_path(),
            &record,
            Some(clock.wall_now()?)
        )
        .ok_or("pending diagnostic before threshold")?
        .contains("retry pending")
    );
    advance_to(&mut clock, journal.retry_after_ms + STALLED_RETRY_MS)?;
    let reason = diagnostic_for(
        context.state_root.as_path(),
        &record,
        Some(clock.wall_now()?),
    )
    .ok_or("stalled diagnostic")?;
    assert!(reason.contains("retry stalled"));
    assert!(reason.contains("custody reattach failed"));
    for _ in 1..LIMIT {
        record_recovery_failure(&attempt, scope, "custody reattach failed", &clock)?;
    }
    assert!(
        diagnostic_for(context.state_root.as_path(), &record, None)
            .ok_or("blocked diagnostic without clock")?
            .contains("settlement held")
    );
    clear_held(&attempt, scope)?;
    assert!(
        diagnostic_for(
            context.state_root.as_path(),
            &record,
            Some(clock.wall_now()?)
        )
        .is_none()
    );
    Ok(())
}

// Spec: docs/specs/run-settlement.md#settlement
#[test]
fn stalled_custody_path_reasons_name_the_remedy() {
    let mut journal = Journal::new(scope());
    journal.retry_after_ms = 1;
    for (cause, remedy) in [
        (
            "custody I/O failed: run-store path attempts/one/result.md is not private or contained: symlink",
            "replace the symlink at the named path",
        ),
        (
            "custody I/O failed: run-store path attempts/one/result.md is not private or contained: outside the root",
            "move the named file back inside its attempt directory",
        ),
        (
            "custody I/O failed: symlink or link loop refused for \"attempts/one/result.md\"",
            "replace the symlink at the named path",
        ),
    ] {
        journal.record_held(cause.to_owned(), 0);
        let status = diagnostic(&journal, Some(1 + STALLED_RETRY_MS)).expect("stalled reason");
        assert!(status.contains("retry stalled"), "{status}");
        assert!(status.contains(cause), "{status}");
        assert!(status.contains(remedy), "{status}");
        assert!(status.contains("provenant reconcile <lane>"), "{status}");
        assert!(
            status.contains("provenant reconcile --abandon <lane> --reason <text>"),
            "{status}"
        );
    }
    journal.record_held("custody reattach failed".to_owned(), 0);
    let status = diagnostic(&journal, Some(1 + STALLED_RETRY_MS)).expect("stalled reason");
    assert!(!status.contains("replace the symlink"), "{status}");
}

// Spec: docs/specs/run-settlement.md#settlement
#[test]
fn writer_lock_contention_never_counts_as_a_recovery_failure() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let reason = "waiting for writer lock /slot/writer.lock, held by attempt X (guardian live, reserved 2s ago)";
    for _ in 0..=LIMIT {
        waiting(&attempt, scope(), reason, true, &clock)?;
    }
    let journal = read(&attempt, scope())?;
    assert_eq!(journal.recovery_failures, 0);
    let status = diagnostic(&journal, Some(now_ms(&clock)?)).ok_or("status reason")?;
    assert!(status.contains("retry pending"), "{status}");
    assert!(status.contains("held by attempt X"), "{status}");

    let mut passes = 0;
    resume_reconcile(&attempt, scope(), &clock, || {
        passes += 1;
        Ok(Pass::Contended)
    })?;
    assert_eq!(passes, LIMIT);
    assert_eq!(read(&attempt, scope())?.recovery_failures, 0);

    let mut driver = Guard::claim(&attempt, scope(), &clock)?.ok_or("driver")?;
    for _ in 0..=LIMIT {
        driver.record_failure(&RunError::WriterExclusionBusy {
            lock: "/slot/writer.lock".into(),
            holder: "attempt Y (guardian live, reserved 1s ago)".into(),
            holder_live: true,
        })?;
    }
    drop(driver);
    let journal = read(&attempt, scope())?;
    assert_eq!(journal.recovery_failures, 0);
    let status = diagnostic(&journal, Some(now_ms(&clock)?)).ok_or("status reason")?;
    assert!(!status.contains("settlement held"), "{status}");
    assert!(status.contains("held by attempt Y"), "{status}");
    assert!(!matches!(
        Guard::claim(&attempt, scope(), &clock),
        Err(RunError::ObjectImportLimit(_))
    ));
    Ok(())
}

// Spec: docs/specs/run-settlement.md#settlement
#[test]
fn a_held_writer_lock_blocks_only_when_no_holder_can_release_it_after_the_stall() -> TestResult {
    let mut clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let reason = "waiting for writer lock /slot/writer.lock, held by attempt X";
    // Zero means "not waiting", so start the wait after the epoch.
    advance_to(&mut clock, 1_000)?;
    // A holder that may release it keeps the wait visible, never blocked.
    waiting(&attempt, scope(), reason, true, &clock)?;
    let since = read(&attempt, scope())?.lock_wait_since_ms;
    advance_to(&mut clock, since + STALLED_RETRY_MS)?;
    waiting(&attempt, scope(), reason, true, &clock)?;
    let journal = read(&attempt, scope())?;
    assert_eq!(journal.recovery_failures, 0);
    let status = diagnostic(&journal, Some(now_ms(&clock)?)).ok_or("status")?;
    assert!(status.contains("retry stalled"), "{status}");
    assert!(status.contains("held by attempt X"), "{status}");
    // The same wait with no holder that can release it is blocked, naming
    // the explicit recovery paths.
    waiting(&attempt, scope(), reason, false, &clock)?;
    let journal = read(&attempt, scope())?;
    assert_eq!(journal.recovery_failures, LIMIT);
    let status = diagnostic(&journal, Some(now_ms(&clock)?)).ok_or("status")?;
    assert!(status.contains("settlement held"), "{status}");
    assert!(status.contains("provenant reconcile <lane>"), "{status}");
    assert!(status.contains("provenant reconcile --abandon"), "{status}");
    // Escalation never seals the import as refused.
    let mut journal = read(&attempt, scope())?;
    journal.phase = Phase::Import;
    write(&attempt, &journal)?;
    assert!(!matches!(
        Guard::claim(&attempt, scope(), &clock),
        Err(RunError::ObjectImportLimit(_))
    ));
    // An explicit reconcile clears the block and restarts the wait clock.
    clear_held(&attempt, scope())?;
    let journal = read(&attempt, scope())?;
    assert_eq!(journal.recovery_failures, 0);
    assert_eq!(journal.lock_wait_since_ms, 0);
    // Before the stall threshold, even such a holder is waited on.
    waiting(&attempt, scope(), reason, false, &clock)?;
    assert_eq!(read(&attempt, scope())?.recovery_failures, 0);
    Ok(())
}

#[test]
fn settlement_owner_probe_reports_live_free_and_unknown() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    assert_eq!(
        settlement_owner_live(&attempt, scope(), &clock),
        Some(false)
    );
    let driver = Guard::claim(&attempt, scope(), &clock)?.ok_or("driver")?;
    assert_eq!(settlement_owner_live(&attempt, scope(), &clock), Some(true));
    drop(driver);
    std::fs::write(temp.path().join(FILE), b"not a journal")?;
    assert_eq!(settlement_owner_live(&attempt, scope(), &clock), None);
    Ok(())
}

#[test]
fn collection_lease_requires_free_known_ownership() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    assert!(collection_lease(&attempt, scope(), &clock, true).is_none());
    let lease = collection_lease(&attempt, scope(), &clock, false).ok_or("free lease")?;
    assert!(Guard::claim(&attempt, scope(), &clock)?.is_none());
    drop(lease);
    let driver = Guard::claim(&attempt, scope(), &clock)?.ok_or("driver")?;
    assert!(collection_lease(&attempt, scope(), &clock, false).is_none());
    drop(driver);
    complete(&attempt, scope())?;
    assert!(collection_lease(&attempt, scope(), &clock, true).is_some());
    std::fs::write(temp.path().join(FILE), b"not a journal")?;
    assert!(collection_lease(&attempt, scope(), &clock, false).is_none());
    Ok(())
}

#[test]
fn a_pass_is_contended_only_when_every_pending_step_waits_on_a_writer_lock() {
    use crate::{Reconciled, UncertainReason};
    let id = provenant_core::AttemptId::from_bytes([7; 16]);
    let busy = Reconciled::Uncertain {
        reason: UncertainReason::WriterLockBusy {
            lock: "writer.lock".into(),
            holder: "attempt X".into(),
            holder_live: true,
        },
    };
    let failed = Reconciled::Uncertain {
        reason: UncertainReason::ReconcileFailed {
            error: "custody reattach failed".into(),
        },
    };
    assert_eq!(Pass::of(&[]), Pass::Settled);
    assert_eq!(Pass::of(&[(id, Reconciled::Finished)]), Pass::Settled);
    assert_eq!(Pass::of(&[(id, busy.clone())]), Pass::Contended);
    assert_eq!(
        Pass::of(&[(id, busy.clone()), (id, failed.clone())]),
        Pass::Pending
    );
    assert_eq!(Pass::of(&[(id, failed), (id, busy)]), Pass::Pending);
}

#[test]
fn retry_claims_wait_without_spending_import_attempts() -> TestResult {
    let mut clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    for expected in 1..=LIMIT {
        let now = read(&attempt, scope())?.retry_after_ms.max(now_ms(&clock)?);
        advance_to(&mut clock, now)?;
        let mut driver = Guard::claim(&attempt, scope(), &clock)?.expect("eligible claim");
        driver.begin_import()?;
        let dropped_at = now_ms(&clock)?;
        drop(driver);
        let journal = read(&attempt, scope())?;
        if expected < LIMIT {
            advance_to(&mut clock, journal.retry_after_ms - 1)?;
            assert!(Guard::claim(&attempt, scope(), &clock)?.is_none());
            assert_eq!(read(&attempt, scope())?.attempts, expected);
        }
        assert_eq!(journal.retry_after_ms, dropped_at + backoff_ms(expected));
    }
    Ok(())
}

#[test]
fn settlement_phase_write_failure_preserves_checkpoint_and_lease() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let mut driver = Guard::claim(&attempt, scope(), &clock)?.ok_or("initial claim")?;
    let before = std::fs::read(temp.path().join(FILE))?;
    TEST_FAIL_WRITE.with(|fail| fail.set(true));
    assert!(matches!(
        driver.advance(Phase::Publish),
        Err(RunError::Io(_))
    ));
    assert_eq!(driver.phase(), Phase::Import);
    assert_eq!(std::fs::read(temp.path().join(FILE))?, before);
    assert_eq!(read(&attempt, scope())?.phase, Phase::Import);
    assert!(Guard::claim(&attempt, scope(), &clock)?.is_none());
    Ok(())
}

#[test]
fn settlement_reclaims_dropped_owner_after_failed_journal_clear() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let driver = Guard::claim(&attempt, scope(), &clock)?.ok_or("initial claim")?;
    assert_eq!(
        refusal(&attempt, scope(), &clock)?,
        Some(Refusal::LiveOwner)
    );
    clock.wait_until(MonoTime::from_micros(5_000_000))?;
    assert!(
        Guard::claim(&attempt, scope(), &clock)?.is_none(),
        "live lease excludes after deadline"
    );
    let lock = try_progress_lock(&attempt, "settlement.lock")?;
    assert_eq!(
        refusal(&attempt, scope(), &clock)?,
        Some(Refusal::JournalLock)
    );
    drop(driver);
    drop(lock);
    assert!(
        read(&attempt, scope())?.owner.is_some(),
        "failed Drop preserved journal owner"
    );
    let reclaimed =
        Guard::claim(&attempt, scope(), &clock)?.ok_or("abandoned same-process owner")?;
    drop(reclaimed);
    assert!(matches!(
        refusal(&attempt, scope(), &clock)?,
        Some(Refusal::RetryDeadline(_))
    ));
    clock.wait_until(MonoTime::from_micros(10_000_000))?;
    assert!(Guard::claim(&attempt, scope(), &clock)?.is_some());
    Ok(())
}

#[test]
fn claim_reports_the_lock_that_refused_reclaim() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let driver = Guard::claim(&attempt, scope(), &clock)?.ok_or("initial claim")?;
    drop(driver);
    clock.wait_until(MonoTime::from_micros(120_000_000))?;
    let lock = try_progress_lock(&attempt, "settlement.lock")?;
    let (claim, reason) = Guard::claim_observed(&attempt, scope(), &clock)?;
    assert!(claim.is_none());
    assert_eq!(reason, Some(ClaimRefusal::JournalLock));
    drop(lock);
    assert!(Guard::claim(&attempt, scope(), &clock)?.is_some());
    Ok(())
}

#[test]
fn dropped_driver_uses_injected_clock_for_retry() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let driver = Guard::claim(&attempt, scope(), &clock)?.expect("claim");
    clock.wait_until(MonoTime::from_micros(2_000_000))?;
    drop(driver);
    assert_eq!(read(&attempt, scope())?.retry_after_ms, 7_000);
    assert!(Guard::claim(&attempt, scope(), &clock)?.is_none());
    clock.wait_until(MonoTime::from_micros(7_000_000))?;
    assert!(Guard::claim(&attempt, scope(), &clock)?.is_some());
    Ok(())
}

#[test]
fn unknown_owner_expires_after_ten_minutes() -> TestResult {
    use provenant_supervisor::census::ObservationIssue;
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let driver = Guard::claim(&attempt, scope(), &clock)?.expect("claim");
    let unknown = || ProcessObservation::Unknown(ObservationIssue::Malformed);
    assert!(observed_alive(
        &driver.owner,
        unknown(),
        100,
        100 + UNKNOWN_OWNER_LIMIT_MS - 1
    ));
    assert!(!observed_alive(
        &driver.owner,
        unknown(),
        100,
        100 + UNKNOWN_OWNER_LIMIT_MS
    ));
    Ok(())
}

#[test]
fn import_is_accounted_once_and_driver_drop_releases_owner() -> TestResult {
    let clock = clock();
    let temp = tempfile::tempdir()?;
    let attempt = Directory::open_anchor(temp.path())?;
    let mut driver = Guard::claim(&attempt, scope(), &clock)?.expect("claim");
    driver.begin_import()?;
    driver.begin_import()?;
    assert_eq!(driver.attempts(), 1);
    drop(driver);
    assert!(
        read(&attempt, scope())?.owner.is_none(),
        "drop releases durable ownership"
    );
    Ok(())
}

#[test]
fn settlement_records_preserve_unknown_fields_through_bounded_decoding() -> TestResult {
    let attempt = AttemptId::from_bytes([3; 16]);
    let expiry = WallTime::from_micros(100).unwrap();
    let mut journal = serde_json::to_value(Journal {
        schema_version: 1,
        scope: scope(),
        phase: Phase::Import,
        attempts: 0,
        head: None,
        base: None,
        publication_tip: None,
        owner: None,
        owner_since_ms: 0,
        retry_after_ms: 0,
        recovery_failures: 0,
        held_reason: None,
        held_recorded_ms: 0,
        held_by: 0,
        lock_wait_since_ms: 0,
        abandonment: Some(Abandonment {
            reason: "fixture".into(),
            actor: provenant_core::ActorId::from_bytes([4; 16]),
            at: expiry,
            phase: Phase::Import,
            declare_lost: false,
            extra: Default::default(),
        }),
        extra: Default::default(),
    })?;
    journal["future_journal"] = serde_json::json!({"preserved": true});
    journal["abandonment"]["future_abandonment"] = serde_json::json!([1, 2, 3]);
    let decoded = crate::db::decode::<Journal>(&serde_json::to_vec(&journal)?)?;
    let encoded: serde_json::Value = serde_json::from_slice(&crate::db::bytes(&decoded)?)?;
    assert_eq!(encoded["future_journal"], journal["future_journal"]);
    assert_eq!(
        encoded["abandonment"]["future_abandonment"],
        journal["abandonment"]["future_abandonment"]
    );

    let mut abandonment = serde_json::to_value(QueuedAbandonment {
        scope: scope(),
        reason: "fixture".into(),
        extra: Default::default(),
    })?;
    abandonment["future"] = serde_json::json!("retained");
    let encoded: serde_json::Value =
        serde_json::from_slice(&crate::db::bytes(&crate::db::decode_column::<
            QueuedAbandonment,
        >(&serde_json::to_vec(
            &abandonment,
        )?)?)?)?;
    assert_eq!(encoded["future"], abandonment["future"]);

    let mut queued = serde_json::to_value(QueuedWorker {
        schema_version: 2,
        attempt,
        expires: expiry,
        extra: Default::default(),
    })?;
    queued["future"] = serde_json::json!("retained");
    let queued_bytes = serde_json::to_vec(&queued)?;
    let decoded = QueuedWorker::decode(&queued_bytes, attempt)?;
    let encoded: serde_json::Value = serde_json::from_slice(&crate::db::bytes(&decoded)?)?;
    assert_eq!(encoded["future"], queued["future"]);

    let mut refusal = serde_json::to_value(WorkerProcessRefusal {
        schema_version: 1,
        attempt,
        expires: expiry,
        used: 1,
        limit: 2,
        extra: Default::default(),
    })?;
    refusal["future"] = serde_json::json!("retained");
    let decoded = crate::db::decode::<WorkerProcessRefusal>(&serde_json::to_vec(&refusal)?)?;
    let encoded: serde_json::Value = serde_json::from_slice(&crate::db::bytes(&decoded)?)?;
    assert_eq!(encoded["future"], refusal["future"]);

    let temp = tempfile::tempdir()?;
    let clock = crate::tests::clock();
    let cancel = CancelToken::new();
    let call = crate::tests::call(&clock, &cancel);
    let store = crate::RunStore::open(&crate::tests::context(temp.path())?, &call)?;
    let run = crate::tests::input();
    store.create(&run, &call)?;
    let directory = store.attempt_dir(run.attempt_id, false)?;
    let scope = crate::RunStore::scope(&store.record(run.attempt_id, &call)?);
    let reason = "fixture abandonment";
    let extra = std::collections::BTreeMap::from([(
        "future_abandonment".to_owned(),
        serde_json::json!("retained"),
    )]);
    crate::artifacts::seal(
        &directory,
        "queued-abandonment.json",
        &crate::db::bytes(&QueuedAbandonment {
            scope,
            reason: reason.into(),
            extra,
        })?,
        RECORD_LIMIT,
    )?;
    store.abandon_settlement(
        run.attempt_id,
        reason,
        &provenant_confinement::worktrees::SystemWorkerObserver,
        &call,
        None,
    )?;
    let stored: serde_json::Value = serde_json::from_slice(
        &read_sealed(&directory, "queued-abandonment.json", RECORD_LIMIT)?
            .ok_or("queued abandonment marker missing")?,
    )?;
    assert_eq!(stored["future_abandonment"], "retained");
    Ok(())
}
