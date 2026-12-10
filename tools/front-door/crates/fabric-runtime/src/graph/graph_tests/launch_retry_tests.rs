use super::*;

#[test]
fn uncertain_handoff_reobserves_one_guardian_on_the_same_route() {
    use crate::coordination::facade::FacadeError;
    #[derive(Default)]
    struct UncertainOwner {
        calls: Vec<(AttemptKey, GraphRoute)>,
        guardians: usize,
        now: Option<provenant_core::WallTime>,
        warnings: Vec<provenant_records::Warning>,
    }
    impl AttemptOwner for UncertainOwner {
        fn take_launch_warnings(&mut self) -> Vec<provenant_records::Warning> {
            std::mem::take(&mut self.warnings)
        }
        type Error = FacadeError;
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }
        fn actor(&self) -> String {
            "actor".into()
        }
        fn wall_now(&self) -> Option<provenant_core::WallTime> {
            self.now
        }
        fn observe_or_start(
            &mut self,
            key: &AttemptKey,
            _: NodeInput<'_>,
            route: &GraphRoute,
            _: AccessMode,
            _: Option<&str>,
            _: Replay<'_>,
        ) -> Result<AttemptObservation, Self::Error> {
            self.calls.push((key.clone(), route.clone()));
            if self.calls.len() == 1 {
                self.guardians += 1;
                let code = provenant_records::warning::WarningCode("CUSTODY_CHANGED");
                self.warnings.push(provenant_records::Warning::new(
                    code,
                    "fixture custody changed",
                    provenant_records::warning::detected_source(code),
                ));
                Err(FacadeError::LaunchUnknown {
                    detail: Some("fixture handshake timed out".into()),
                    operation_id: provenant_core::OperationId::parse("uncertain-operation")
                        .unwrap(),
                })
            } else {
                assert_eq!(self.calls[0], self.calls[self.calls.len() - 1]);
                Ok(terminal(GraphAttemptOutcome::Succeeded))
            }
        }
    }
    let mut task = node("one", route("first"));
    task.route = None;
    task.routes = Some(vec![route("first"), route("fallback")]);
    let document = graph(vec![task]);
    let mut owner = UncertainOwner {
        now: Some(at(0)),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    let pending = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(pending.checkpoint.nodes[0].state, NodeState::Running);
    assert_eq!(
        pending.checkpoint.nodes[0].advance_owner_code.as_deref(),
        Some("LAUNCH_UNKNOWN")
    );
    // Status names the launcher's cause, not only the code.
    let note = pending.checkpoint.nodes[0]
        .status_note()
        .unwrap_or_default();
    assert!(note.contains("fixture handshake timed out"), "{note}");
    // The failed launch's warnings stay on its node.
    assert!(
        pending.checkpoint.nodes[0]
            .warnings
            .iter()
            .any(|warning| warning.message == "fixture custody changed")
    );
    assert!(owner.warnings.is_empty());
    assert_eq!(pending.checkpoint.nodes[0].attempts.len(), 1);
    owner.now = Some(at(5));
    let done = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(done.checkpoint.nodes[0].state, NodeState::Succeeded);
    assert_eq!(done.checkpoint.nodes[0].attempts.len(), 1);
    assert_eq!(owner.calls.len(), 2);
    assert_eq!(owner.guardians, 1);
}

#[test]
fn launch_retry_save_failure_keeps_the_prior_checkpoint() {
    #[derive(Default)]
    struct FailingJournal {
        checkpoint: Option<GraphCheckpoint>,
        before_failure: Option<Vec<u8>>,
    }
    impl GraphJournal for FailingJournal {
        type Error = std::io::Error;
        fn load(&mut self, _: &str) -> Result<Option<GraphCheckpoint>, Self::Error> {
            Ok(self.checkpoint.clone())
        }
        fn save(&mut self, checkpoint: &GraphCheckpoint) -> Result<(), Self::Error> {
            if checkpoint.nodes.iter().any(|node| {
                node.launch_retry
                    .as_ref()
                    .is_some_and(|retry| retry.failures > 0)
            }) {
                self.before_failure = Some(serde_json::to_vec(&self.checkpoint).unwrap());
                return Err(std::io::Error::other("injected retry save failure"));
            }
            self.checkpoint = Some(checkpoint.clone());
            Ok(())
        }
    }
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: busy_times(1),
        ..Default::default()
    };
    let mut journal = FailingJournal::default();
    let error = advance(&document, &mut owner, &mut journal).unwrap_err();
    assert!(
        matches!(error, GraphError::Journal(ref error) if error.to_string().contains("injected retry save"))
    );
    assert_eq!(
        serde_json::to_vec(&journal.checkpoint).unwrap(),
        journal.before_failure.unwrap()
    );
    let saved = journal.checkpoint.as_ref().unwrap();
    assert_eq!(saved.nodes[0].state, NodeState::Running);
    assert_eq!(retry_of(saved).failures, 0);
    assert!(retry_of(saved).wake_at.is_none());
    assert!(saved.nodes[0].advance_code.is_none());
}

#[test]
fn launch_retry_policy_limits_failures_and_persists_the_source() {
    for limit in [0, 1] {
        let document = graph(vec![node("one", route("first"))]);
        let mut owner = ErrorLauncher {
            now: Some(at(0)),
            errors: [
                (1, crate::coordination::facade::FacadeError::HomeUnavailable),
                (2, crate::coordination::facade::FacadeError::HomeUnavailable),
            ]
            .into(),
            launch_policy: Some(LaunchRetryPolicy {
                limit,
                limit_source: "override".into(),
                first_seconds: 5,
                max_seconds: 2,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut journal = MemoryJournal::default();
        let first = advance(&document, &mut owner, &mut journal).unwrap();
        if limit == 1 {
            let retry = retry_of(&first.checkpoint);
            assert_eq!(retry.policy.limit_source, "override");
            assert_eq!(
                retry.wake_at,
                Some(at(5)),
                "cap cannot undercut first delay"
            );
            // A configuration change cannot widen the in-flight retry budget.
            owner.launch_policy = Some(LaunchRetryPolicy {
                limit: 20,
                ..Default::default()
            });
            owner.now = Some(at(5));
            advance(&document, &mut owner, &mut journal).unwrap();
        }
        let node = &journal.0.as_ref().unwrap().nodes[0];
        assert_eq!(node.state, NodeState::Blocked);
        assert_eq!(node.advance_code.as_deref(), Some("launch_retry_exhausted"));
        let last = node
            .last_launch_retry
            .as_ref()
            .expect("exhausted retry evidence");
        assert_eq!(last.policy.limit, limit);
        assert_eq!(last.policy.limit_source, "override");
        assert_eq!(last.failures, limit + 1);
        assert!(last.wake_at.is_none());
        assert_eq!(owner.calls.len(), usize::from(limit) + 1);
    }
}

#[test]
fn transient_launch_error_waits_and_retries_the_same_attempt_once_due() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: busy_times(1),
        observations: VecDeque::from([terminal(GraphAttemptOutcome::Succeeded)]),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    let first = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(first.status, GraphStatus::Pending);
    let progress = &first.checkpoint.nodes[0];
    assert_eq!(progress.state, NodeState::Running);
    assert_eq!(progress.attempts.len(), 1, "no duplicate attempt row");
    let attempt = &progress.attempts[0];
    assert_eq!(attempt.state, AttemptState::Starting);
    assert!(attempt.attempt_ref.is_none());
    let retry = progress.launch_retry.as_ref().expect("persisted wait");
    assert_eq!(retry.failures, 1);
    assert_eq!(retry.deadline, Some(at(3600)));
    assert_eq!(retry.wake_at, Some(at(5)));
    assert!(
        retry
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("busy"))
    );
    assert_eq!(first.checkpoint.wake_at, Some(at(5)));

    // Before the wake the node is never relaunched, on tick or manually.
    owner.now = Some(at(2));
    let waiting = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(waiting.status, GraphStatus::Pending);
    assert_eq!(owner.calls.len(), 1);

    // After the wake the same attempt key is replayed and settles once.
    owner.now = Some(at(6));
    let done = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(done.status, GraphStatus::Complete);
    assert_eq!(owner.calls.len(), 2);
    assert_eq!(owner.calls[1], owner.calls[0], "one attempt, one key");
    assert_eq!(
        owner.stored_refs,
        vec![None, None],
        "relaunched, not replayed"
    );
    let progress = &done.checkpoint.nodes[0];
    assert_eq!(progress.state, NodeState::Succeeded);
    assert!(progress.launch_retry.is_none());
    assert_eq!(done.checkpoint.wake_at, None);
}

#[test]
fn launch_retry_backoff_starts_after_a_slow_failed_submission() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        now_after_error: Some(at(30)),
        errors: [(1, crate::coordination::facade::FacadeError::Busy)].into(),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(retry_of(journal.0.as_ref().unwrap()).wake_at, Some(at(35)));
}

#[test]
fn node_review_base_is_pinned_before_launch_and_reused_on_replay() {
    let mut reviewer = node("review", route("first"));
    reviewer.review_base = Some("moving-ref".into());
    let mut document = graph(vec![reviewer]);
    document.schema_version = 2;
    let pinned = "1".repeat(40);
    let mut owner = FakeOwner {
        resolved_review_base: Some(pinned.clone()),
        observations: VecDeque::from([
            AttemptObservation::Pending {
                attempt_ref: Some("host/review".into()),
            },
            terminal(GraphAttemptOutcome::Succeeded),
        ]),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    let pending = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(
        pending.checkpoint.nodes[0].review_base.as_deref(),
        Some(pinned.as_str())
    );
    owner.resolved_review_base = Some("2".repeat(40));
    advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(owner.review_base_resolutions, 1);
    assert_eq!(
        owner.observed_review_bases,
        vec![Some(pinned.clone()), Some(pinned)]
    );
    let mut broken = journal.0.clone().unwrap();
    broken.nodes[0].state = NodeState::Running;
    broken.nodes[0].review_base = None;
    journal.0 = Some(broken);
    assert!(matches!(
        advance(&document, &mut owner, &mut journal),
        Err(GraphError::BadCheckpoint { .. })
    ));
    assert_eq!(owner.review_base_resolutions, 1);
}

#[test]
fn review_base_save_failure_prevents_attempt_creation() {
    #[derive(Default)]
    struct FailingJournal(Option<GraphCheckpoint>);
    impl GraphJournal for FailingJournal {
        type Error = std::io::Error;
        fn load(&mut self, _: &str) -> Result<Option<GraphCheckpoint>, Self::Error> {
            Ok(self.0.clone())
        }
        fn save(&mut self, checkpoint: &GraphCheckpoint) -> Result<(), Self::Error> {
            if checkpoint.nodes[0].review_base.is_some() {
                return Err(std::io::Error::other("injected review-base save failure"));
            }
            self.0 = Some(checkpoint.clone());
            Ok(())
        }
    }
    let mut reviewer = node("review", route("first"));
    reviewer.review_base = Some("moving-ref".into());
    let mut document = graph(vec![reviewer]);
    document.schema_version = 2;
    let mut owner = FakeOwner {
        resolved_review_base: Some("1".repeat(40)),
        ..Default::default()
    };
    let mut journal = FailingJournal::default();
    assert!(matches!(
        advance(&document, &mut owner, &mut journal),
        Err(GraphError::Journal(_))
    ));
    assert!(owner.calls.is_empty());
    assert!(
        journal.0.as_ref().is_none_or(|checkpoint| {
            checkpoint.nodes.iter().all(|node| node.attempts.is_empty())
        }),
        "a failed review-base save must not create an attempt"
    );
}

#[test]
fn writer_lock_contention_retries_the_same_attempt_after_release() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: [(
            1,
            crate::coordination::facade::FacadeError::WriterLockBusy { holder: None },
        )]
        .into(),
        observations: VecDeque::from([terminal(GraphAttemptOutcome::Succeeded)]),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    let pending = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(pending.checkpoint.nodes[0].state, NodeState::Running);
    assert_eq!(retry_of(&pending.checkpoint).wake_at, Some(at(5)));
    assert_eq!(
        pending.checkpoint.nodes[0].advance_owner_code.as_deref(),
        Some("writer_lock_busy")
    );
    owner.now = Some(at(5));
    let completed = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(completed.checkpoint.nodes[0].state, NodeState::Succeeded);
    assert_eq!(completed.checkpoint.nodes[0].advance_owner_code, None);
    assert_eq!(completed.checkpoint.nodes[0].attempts.len(), 1);
    assert_eq!(owner.calls.len(), 2);
    assert_eq!(owner.calls[0], owner.calls[1]);
}

// Issue #3991: terminal publication precedes the guardian's release of the
// worktree lease. A settling lease is a release in progress, so the launch
// waits on the provisioning allowance instead of settling `blocked` at once.
// A lease held by a live lane is not that case and still refuses immediately.
#[test]
fn settling_writer_lease_waits_but_a_live_holder_refuses() {
    use crate::coordination::facade::FacadeError;
    let settling = FacadeError::WriterLeaseHeld {
        holder: Some(provenant_core::AttemptId::from_bytes([41; 16])),
        branch: Some("fix/3991".into()),
        worktree: Some("/project/.worktrees/lane".into()),
        age: Some("2s".into()),
        live: Some(false),
    };
    let live = FacadeError::WriterLeaseHeld {
        holder: Some(provenant_core::AttemptId::from_bytes([42; 16])),
        branch: None,
        worktree: None,
        age: None,
        live: Some(true),
    };
    let allowance = crate::config::GraphConfig::default().writer_provision_seconds;
    let policy = LaunchRetryPolicy {
        limit: 0,
        first_seconds: 1,
        max_seconds: 1,
        ..Default::default()
    };
    let new_checkpoint = || {
        serde_json::from_value::<GraphCheckpoint>(serde_json::json!({
            "schema_version":1,"graph_id":"g-test","plan_digest":"digest",
            "nodes":[{"id":"writer","state":"pending","worktree":null,"attempts":[]}]
        }))
        .unwrap()
    };

    let mut waiting = new_checkpoint();
    assert!(
        crate::graph::defer_launch_contention(
            &mut waiting,
            0,
            &settling,
            Some(at(0)),
            allowance,
            policy.clone(),
        )
        .unwrap()
    );
    assert_eq!(waiting.nodes[0].state, NodeState::Running);
    assert_eq!(
        waiting.nodes[0].advance_owner_code.as_deref(),
        Some("writer_lease_held")
    );
    let retry = waiting.nodes[0].launch_retry.as_ref().unwrap();
    assert!(
        retry
            .wake_at
            .is_some_and(|wake| wake <= at(i64::try_from(allowance).unwrap()))
    );

    let mut refused = new_checkpoint();
    assert!(
        !crate::graph::defer_launch_contention(
            &mut refused,
            0,
            &live,
            Some(at(0)),
            allowance,
            policy,
        )
        .unwrap()
    );
    assert_eq!(refused.nodes[0].state, NodeState::Pending);
    assert!(refused.nodes[0].launch_retry.is_none());
}

#[test]
fn an_unobserved_writer_disk_check_is_a_retryable_launch_error() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: [(
            1,
            crate::coordination::facade::FacadeError::DispatchUnobserved {
                reason: "disk observation failed".into(),
            },
        )]
        .into(),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    let retry = retry_of(journal.0.as_ref().unwrap());
    assert_eq!(retry.failures, 1);
    assert!(
        retry
            .reason
            .as_deref()
            .unwrap()
            .contains("disk observation failed")
    );
    assert_eq!(retry.wake_at, Some(at(5)));
}

#[test]
fn host_delivery_limit_reaches_graph_status_without_exposing_io_sources() {
    let fact = provenant_records::diagnostic::DeliveryLimit::new(
        provenant_records::run::WriterDeliveryStage::Prepare,
        "git",
        "worktree list",
        8388608,
    )
    .unwrap();
    let reason = fact.detail();
    let error = || {
        // Exercise the envelope consumed by a peer launch owner, including
        // source text that is not an approved diagnostic fact.
        let mut wire = serde_json::to_value(crate::coordination::facade::FacadeError::Io {
            operation: "host delivery".into(),
            path: None,
            delivery_limit: Some(fact.clone()),
            delivery_stage: None,
            resource: None,
            input_failure: None,
            cause: None,
        })
        .unwrap();
        assert_eq!(wire["code"], "io");
        wire["operation"] = "TOKEN_SENTINEL\u{1b}".into();
        wire["path"] = "/private/host".into();
        serde_json::from_value::<crate::coordination::facade::FacadeError>(wire).unwrap()
    };
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: [(1, error())].into(),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    let retry = retry_of(journal.0.as_ref().unwrap());
    assert_eq!(retry.failures, 1);
    assert!(retry.reason.as_deref().unwrap().contains(&reason));

    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: (1..=4).map(|call| (call, error())).collect(),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    for now in [6, 17, 38] {
        owner.now = Some(at(now));
        advance(&document, &mut owner, &mut journal).unwrap();
    }
    owner.now = Some(at(3600));
    advance(&document, &mut owner, &mut journal).unwrap();
    let progress = &journal.0.as_ref().unwrap().nodes[0];
    assert_eq!(progress.state, NodeState::Blocked);
    let text = progress.advance_note.as_deref().unwrap();
    assert!(text.contains(&reason), "{text}");
    assert!(text.contains("[io]"));
    assert!(text.contains("git worktree list"));
    assert!(text.contains("8388608"));
    assert!(text.contains("inspect host delivery"));
    assert!(!text.contains("host capacity"));
    assert!(!text.contains("TOKEN_SENTINEL"));
    assert!(!text.contains("/private/host"));
    let stored = serde_json::to_string(journal.0.as_ref().unwrap()).unwrap();
    let restored: GraphCheckpoint = serde_json::from_str(&stored).unwrap();
    assert_eq!(restored.nodes[0].advance_note.as_deref(), Some(text));
    assert!(!stored.contains("TOKEN_SENTINEL"));
    assert!(!stored.contains("/private/host"));

    // Generic I/O retains its established code without inheriting the safe
    // command exception merely because its untrusted source mentions a limit.
    let generic = crate::coordination::facade::FacadeError::Io {
        operation: format!("TOKEN_SENTINEL\u{1b} {reason}"),
        path: Some("/private/host".into()),
        delivery_stage: None,
        resource: None,
        input_failure: None,
        cause: None,
        delivery_limit: None,
    };
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: [(1, generic)].into(),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    let reason = retry_of(journal.0.as_ref().unwrap())
        .reason
        .as_deref()
        .unwrap();
    assert!(reason.contains("[io]"));
    for unsafe_detail in [
        "TOKEN_SENTINEL",
        "/private/host",
        "git worktree list",
        "8388608",
    ] {
        assert!(!reason.contains(unsafe_detail), "{reason}");
    }
}

#[test]
fn launch_errors_retry_until_the_persisted_deadline() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: busy_times(4),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    let retry = retry_of(journal.0.as_ref().unwrap());
    assert_eq!(retry.failures, 1);
    assert_eq!(retry.wake_at, Some(at(5)));
    for (now, failures, wake) in [(6, 2, Some(at(16))), (17, 3, Some(at(37)))] {
        owner.now = Some(at(now));
        advance(&document, &mut owner, &mut journal).unwrap();
        let retry = retry_of(journal.0.as_ref().unwrap());
        assert_eq!(retry.failures, failures);
        assert_eq!(retry.wake_at, wake);
    }
    // The fourth failure remains retryable; the persisted window does not
    // reset when the journal is reloaded on the next advance.
    owner.now = Some(at(38));
    advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(
        retry_of(journal.0.as_ref().unwrap()).deadline,
        Some(at(3600))
    );
    assert_eq!(retry_of(journal.0.as_ref().unwrap()).failures, 4);
    owner.now = Some(at(3600));
    advance(&document, &mut owner, &mut journal).unwrap();
    let checkpoint = journal.0.as_ref().unwrap();
    let progress = &checkpoint.nodes[0];
    assert_eq!(progress.state, NodeState::Blocked);
    assert!(progress.launch_retry.is_none());
    assert_eq!(progress.attempts.len(), 1);
    assert_eq!(progress.attempts[0].state, AttemptState::Starting);
    assert_eq!(checkpoint.wake_at, None);
    assert_eq!(
        progress.advance_code.as_deref(),
        Some("launch_retry_exhausted")
    );
    let reason = progress.advance_note.as_deref().expect("blocked reason");
    assert!(reason.contains("service is busy"));
    assert!(!reason.contains("new graph_id"));
    assert_eq!(owner.calls.len(), 4);

    // A blocked node never launches again.
    owner.now = Some(at(3601));
    let stopped = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(stopped.checkpoint.nodes[0].state, NodeState::Blocked);
    assert_eq!(owner.calls.len(), 4);
}

#[test]
fn expired_launch_replays_an_accepted_operation() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: busy_times(1),
        observations: VecDeque::from([terminal(GraphAttemptOutcome::Succeeded)]),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    owner.accepted = true;
    owner.now = Some(at(3600));
    let result = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(result.checkpoint.nodes[0].state, NodeState::Succeeded);
    assert_eq!(owner.calls.len(), 2);
    assert_eq!(owner.calls[0], owner.calls[1]);
}

#[test]
fn launch_succeeds_after_more_than_three_transient_failures() {
    for kind in 0..4 {
        let document = graph(vec![node("one", route("first"))]);
        let mut owner = ErrorLauncher {
            launch_policy: Some(LaunchRetryPolicy {
                limit: 0,
                ..Default::default()
            }),
            now: Some(at(0)),
            errors: (1..=4)
                .map(|index| {
                    (
                        index,
                        match kind {
                            0 => crate::coordination::facade::FacadeError::Busy,
                            1 => crate::coordination::facade::FacadeError::WriterLockBusy {
                                holder: None,
                            },
                            2 => crate::coordination::facade::FacadeError::WriterUnknown,
                            _ => crate::coordination::facade::FacadeError::WriterBusy {
                                holder: None,
                            },
                        },
                    )
                })
                .collect(),
            observations: VecDeque::from([terminal(GraphAttemptOutcome::Succeeded)]),
            ..Default::default()
        };
        let mut journal = MemoryJournal::default();
        for now in [0, 6, 17, 38] {
            owner.now = Some(at(now));
            let waiting = advance(&document, &mut owner, &mut journal).unwrap();
            assert_eq!(waiting.checkpoint.nodes[0].state, NodeState::Running);
            assert_eq!(waiting.checkpoint.nodes[0].attempts.len(), 1);
            assert_eq!(retry_of(&waiting.checkpoint).deadline, Some(at(3600)));
        }
        owner.now = Some(at(79));
        let done = advance(&document, &mut owner, &mut journal).unwrap();
        assert_eq!(done.checkpoint.nodes[0].state, NodeState::Succeeded);
        assert_eq!(done.checkpoint.nodes[0].attempts.len(), 1);
        assert!(owner.calls.iter().all(|key| key == &owner.calls[0]));
        assert_eq!(owner.calls.len(), 5);
    }
}

#[test]
fn launch_wake_is_capped_by_the_original_deadline() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        admission_seconds: Some(3),
        errors: busy_times(1),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    let retry = retry_of(journal.0.as_ref().unwrap());
    assert_eq!(retry.deadline, Some(at(3)));
    assert_eq!(retry.wake_at, Some(at(3)));
    // A new policy on restart cannot extend the saved window.
    owner.admission_seconds = Some(3600);
    owner.now = Some(at(3));
    let ended = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(ended.checkpoint.nodes[0].state, NodeState::Blocked);
    assert_eq!(owner.calls.len(), 1);
}

#[test]
fn nonterminal_observation_transitions_need_no_owner_or_journal() {
    let mut attempt = GraphAttempt {
        placement_host: None,
        placement_host_id: None,
        extra: Default::default(),
        review_substitution: false,
        key: AttemptKey {
            extra: Default::default(),
            retry_generation: None,
            previous_attempt_ref: None,
            graph_id: "g".into(),
            node_id: "n".into(),
            route_index: 0,
            attempt: 1,
        },
        escalation_rung: None,
        route: route("first"),
        state: AttemptState::Starting,
        stop: None,
        attempt_ref: None,
        outcome: None,
        host_refused_before_acceptance: false,
        launched: true,
        launch_actor: "actor".into(),
        settled: 0,
        input_cap: None,
        input_cap_source: None,
        input_manifest: None,
        usage: None,
        cause: None,
    };
    let mut state = NodeState::Pending;
    apply_unknown_observation(&mut attempt, &mut state, None);
    assert_eq!(attempt.state, AttemptState::Unresolved);
    assert_eq!(state, NodeState::Running);
    apply_pending_observation(&mut attempt, &mut state, Some("host/1".into()));
    assert_eq!(attempt.state, AttemptState::Running);
    assert_eq!(attempt.attempt_ref.as_deref(), Some("host/1"));
    assert_eq!(state, NodeState::Running);
    assert_eq!(attempt.key.route_index, 0);
}

#[test]
fn launch_retry_without_a_wall_clock_keeps_the_prior_checkpoint() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        errors: busy_times(1),
        observations: VecDeque::from([terminal(GraphAttemptOutcome::Succeeded)]),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    let error = advance(&document, &mut owner, &mut journal).unwrap_err();
    assert!(matches!(error, GraphError::Refused(ref reason) if reason.contains("wall clock")));
    let prior = journal.0.as_ref().unwrap().clone();
    assert_eq!(prior.nodes[0].state, NodeState::Running);
    assert_eq!(retry_of(&prior).failures, 0);
    assert!(retry_of(&prior).wake_at.is_none());
    owner.now = Some(at(1));
    let result = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(result.checkpoint.nodes[0].state, NodeState::Succeeded);
    assert_eq!(owner.calls.len(), 2);
    assert_eq!(owner.calls[0], owner.calls[1]);
}

#[test]
fn a_permanent_refusal_blocks_the_node_at_once_with_reason_and_remedy() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        errors: [(
            1,
            crate::coordination::facade::FacadeError::InvalidInput { detail: None },
        )]
        .into(),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    let run = advance(&document, &mut owner, &mut journal).unwrap();
    // Like failed nodes, a blocked node settles the graph; the refusal
    // itself stays on the node for status.
    assert_eq!(run.status, GraphStatus::Complete);
    let progress = &run.checkpoint.nodes[0];
    assert_eq!(progress.state, NodeState::Blocked);
    assert!(progress.launch_retry.is_none());
    assert_eq!(progress.attempts.len(), 1);
    assert_eq!(progress.attempts[0].state, AttemptState::Starting);
    assert_eq!(progress.advance_code.as_deref(), Some("launch_refused"));
    let reason = progress.advance_note.as_deref().expect("blocked reason");
    assert!(reason.contains("invalid input"));
    assert!(reason.contains("provenant retry g-test/one"));
    assert_eq!(run.checkpoint.wake_at, None);

    // The refusal is durable: the next advance never relaunches the node.
    let again = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(again.checkpoint.nodes[0].state, NodeState::Blocked);
    assert_eq!(owner.calls.len(), 1);
}

#[test]
fn a_saved_attempt_reference_never_gains_a_launch_retry_or_a_second_row() {
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = ErrorLauncher {
        now: Some(at(0)),
        // A transient read error: a definite refusal blocks the node with
        // observation_refused instead (see the unobservable-attempt tests).
        errors: [(2, crate::coordination::facade::FacadeError::HomeUnavailable)].into(),
        observations: VecDeque::from([
            AttemptObservation::Pending {
                attempt_ref: Some("host/1".into()),
            },
            terminal(GraphAttemptOutcome::Succeeded),
        ]),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    let pending = advance(&document, &mut owner, &mut journal).unwrap();
    let progress = &pending.checkpoint.nodes[0];
    assert_eq!(progress.state, NodeState::Running);
    assert!(progress.launch_retry.is_none());
    assert_eq!(progress.attempts.len(), 1);
    assert_eq!(progress.attempts[0].attempt_ref.as_deref(), Some("host/1"));

    // After the reference was saved a launch error cannot manage the
    // attempt's disposition: the attempt is owned by its reference, so the
    // error propagates and the node is neither retried nor blocked.
    let error = advance(&document, &mut owner, &mut journal)
        .expect_err("error propagates without a disposition");
    assert!(matches!(error, GraphError::Run(_)));
    let progress = &journal.0.as_ref().unwrap().nodes[0];
    assert!(progress.launch_retry.is_none());
    assert_eq!(progress.state, NodeState::Running);
    assert_eq!(progress.attempts[0].attempt_ref.as_deref(), Some("host/1"));

    // The next advance observes the stored reference and never resubmits.
    let done = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(done.status, GraphStatus::Complete);
    for call in &owner.calls {
        assert_eq!(call, &owner.calls[0], "one attempt, one key");
    }
    assert_eq!(
        owner.stored_refs,
        vec![None, Some("host/1".into()), Some("host/1".into())]
    );
}

#[test]
fn launch_retry_kinds_are_decided_from_the_typed_error_only() {
    use crate::coordination::facade::FacadeError;
    let operation = provenant_core::OperationId::parse("op").unwrap();
    for transient in [
        FacadeError::Busy,
        FacadeError::Timeout,
        FacadeError::HomeUnavailable,
        FacadeError::WriterUnknown,
        FacadeError::WriterBusy { holder: None },
        FacadeError::WriterLockBusy { holder: None },
        FacadeError::Io {
            delivery_limit: None,
            delivery_stage: None,
            resource: None,
            input_failure: None,
            cause: None,
            operation: "read file".into(),
            path: None,
        },
        FacadeError::LaunchUnknown {
            detail: None,
            operation_id: operation,
        },
    ] {
        assert!(launch_retry_kind(&transient), "{transient}");
    }
    for permanent in [
        FacadeError::InvalidInput { detail: None },
        FacadeError::ConfinementRefused { resource: None },
        FacadeError::DispatchRefused {
            fact: None,
            disk: None,
            reason: "why".into(),
        },
        FacadeError::NotFound,
        FacadeError::Cancelled,
        FacadeError::OwnerUnavailable,
        FacadeError::StateCorrupt,
    ] {
        assert!(!launch_retry_kind(&permanent), "{permanent}");
    }
    #[derive(Debug)]
    struct Untyped;
    impl std::fmt::Display for Untyped {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("untyped")
        }
    }
    impl Error for Untyped {}
    assert!(!launch_retry_kind(&Untyped));
}

// Issue #3923: a launch contending for a held writer lock must wait for the
// full provisioning allowance. This unit test pins the disposition and the
// default allowance; the launch path against a real held writer guard is
// pinned in `crates/cli/src/fabric/graph_relay_tests.rs`.
#[test]
fn concurrent_launch_waits_the_full_provisioning_allowance_for_a_held_writer_lock() {
    use crate::coordination::facade::FacadeError;
    let allowance = crate::config::GraphConfig::default().writer_provision_seconds;
    assert!(
        allowance > 55,
        "provisioning allowance must outlast the old reader contention bound"
    );
    let deadline_second = i64::try_from(allowance).unwrap();
    let holder = provenant_core::AttemptId::from_bytes([43; 16]);
    let contention = FacadeError::WriterLockBusy {
        holder: Some(holder),
    };
    let policy = LaunchRetryPolicy {
        limit: 0,
        first_seconds: 1,
        max_seconds: 1,
        ..Default::default()
    };
    let mut checkpoint: GraphCheckpoint = serde_json::from_value(serde_json::json!({
        "schema_version":1,"graph_id":"g-test","plan_digest":"digest",
        "nodes":[{"id":"writer","state":"pending","worktree":null,"attempts":[]}]
    }))
    .unwrap();

    // The real contention path: the bounded wait is still running, so the
    // node stays Running with a wake derived from writer_provision_seconds.
    assert!(
        crate::graph::defer_launch_contention(
            &mut checkpoint,
            0,
            &contention,
            Some(at(0)),
            allowance,
            policy.clone(),
        )
        .unwrap()
    );
    assert_eq!(checkpoint.nodes[0].state, NodeState::Running);
    assert_eq!(
        checkpoint.nodes[0].advance_owner_code.as_deref(),
        Some("writer_lock_busy")
    );
    let retry = checkpoint.nodes[0].launch_retry.as_ref().unwrap();
    assert_eq!(retry.deadline, Some(at(deadline_second)));
    assert!(
        retry
            .wake_at
            .is_some_and(|wake| wake <= at(deadline_second))
    );

    // Past the full allowance the wait expires. The blocked row keeps the
    // contention cause, names the holder and offers the retry remedy.
    assert!(
        crate::graph::defer_launch_contention(
            &mut checkpoint,
            0,
            &contention,
            Some(at(deadline_second)),
            allowance,
            policy,
        )
        .unwrap()
    );
    assert_eq!(checkpoint.nodes[0].state, NodeState::Blocked);
    assert_eq!(
        checkpoint.nodes[0].advance_code.as_deref(),
        Some("launch_retry_exhausted")
    );
    let reason = checkpoint.nodes[0].advance_note.as_deref().unwrap();
    assert!(
        reason.contains(&holder.to_string()),
        "blocked contention must name the lock holder: {reason}"
    );
    assert!(
        reason.contains("provenant retry"),
        "settled contention must offer retry: {reason}"
    );
}

// A deferred launch keeps the warnings its own provisioning raised; the next
// node launched in the same advance never inherits them.
#[test]
fn a_contention_deferred_launch_keeps_its_own_warnings() {
    use crate::coordination::facade::FacadeError;
    struct DeferringOwner {
        now: provenant_core::WallTime,
        warnings: Vec<provenant_records::Warning>,
        launched: Vec<String>,
    }
    impl AttemptOwner for DeferringOwner {
        type Error = FacadeError;
        fn take_launch_warnings(&mut self) -> Vec<provenant_records::Warning> {
            std::mem::take(&mut self.warnings)
        }
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }
        fn actor(&self) -> String {
            "fixture".into()
        }
        fn wall_now(&self) -> Option<provenant_core::WallTime> {
            Some(self.now)
        }
        fn provision_child_worktree(
            &mut self,
            _: &str,
            _: &str,
            _owner: Option<provenant_core::Digest>,
            _: Option<&WriterCarryRequest<'_>>,
        ) -> Result<Option<ChildWorktreeProvision>, Self::Error> {
            let code = provenant_records::warning::CARRY_SETTING_UNREADABLE;
            self.warnings.push(provenant_records::Warning::new(
                code,
                "fixture carry setting is unreadable",
                provenant_records::warning::detected_source(code),
            ));
            Err(FacadeError::WriterLockBusy { holder: None })
        }
        fn observe_or_start(
            &mut self,
            key: &AttemptKey,
            _: NodeInput<'_>,
            _: &GraphRoute,
            _: AccessMode,
            _: Option<&str>,
            _: Replay<'_>,
        ) -> Result<AttemptObservation, Self::Error> {
            self.launched.push(key.node_id.clone());
            Ok(terminal(GraphAttemptOutcome::Succeeded))
        }
    }
    let mut writer = node("writer", route("first"));
    writer.access = AccessMode::WorktreeWrite;
    writer.worktree = Some(".worktrees/topic-fix".into());
    writer.provision_worktree = true;
    writer.source = Some(SourceBinding::Commit {
        commit: "a".repeat(40),
    });
    let mut document = graph(vec![writer, node("reader", route("first"))]);
    document.schema_version = 2;
    let (plan, _) = validate_plan(&document).unwrap();
    let digest = plan_digest(&plan).unwrap().to_string();
    let mut checkpoint =
        transitions::initial_checkpoint(&document, &plan, digest, None, None, None);
    transitions::record_provisioning(
        &plan.nodes[0],
        &mut checkpoint,
        0,
        ".worktrees/topic-fix",
        &"a".repeat(40),
    );
    let mut journal = MemoryJournal(Some(checkpoint));
    let mut owner = DeferringOwner {
        now: at(0),
        warnings: Vec::new(),
        launched: Vec::new(),
    };
    let advanced = advance(&document, &mut owner, &mut journal).unwrap();
    let nodes = &advanced.checkpoint.nodes;
    assert_eq!(nodes[0].state, NodeState::Running, "the writer is deferred");
    assert!(nodes[0].attempts.is_empty());
    assert_eq!(owner.launched, ["reader"], "the reader launches meanwhile");
    let codes = |index: usize| -> Vec<String> {
        nodes[index]
            .warnings
            .iter()
            .map(|warning| warning.code.as_ref().to_owned())
            .collect()
    };
    assert_eq!(codes(0), ["CARRY_SETTING_UNREADABLE"]);
    assert!(codes(1).is_empty(), "{:?}", codes(1));
    assert_eq!(
        journal.0.as_ref().unwrap().nodes[0].warnings,
        nodes[0].warnings
    );
}

/// Owner for accepted-attempt observation: a fresh launch is acknowledged as
/// accepted but unobserved, then each later pass answers with `reads`.
#[derive(Default)]
struct AcceptedOwner {
    reads: Vec<Result<AttemptObservation, crate::coordination::facade::FacadeError>>,
    stored: Vec<Option<String>>,
    /// Scripted fresh launches, oldest first; once spent, a launch is accepted.
    launches: Vec<crate::coordination::facade::FacadeError>,
    /// Whether a timed-out or uncertain launch is a peer submission.
    peer: bool,
    now: Option<provenant_core::WallTime>,
    /// The deadline `begin_launch` hands out when none is sealed, as a host owner does.
    window: Option<provenant_core::WallTime>,
}
impl AttemptOwner for AcceptedOwner {
    type Error = crate::coordination::facade::FacadeError;
    fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
        provenant_config::PortTable::builtin().worktree_layout
    }
    fn actor(&self) -> String {
        "actor".into()
    }
    fn wall_now(&self) -> Option<provenant_core::WallTime> {
        self.now
    }
    fn submission_unresolved(&self, _: &GraphAttempt, error: &Self::Error) -> bool {
        use crate::coordination::facade::FacadeError;
        self.peer && matches!(error, FacadeError::Timeout | FacadeError::LaunchUnknown { .. })
    }
    fn begin_launch(
        &mut self,
        _: AccessMode,
        deadline: Option<provenant_core::WallTime>,
    ) -> Result<Option<provenant_core::WallTime>, Self::Error> {
        Ok(deadline.or(self.window))
    }
    fn observe_or_start(
        &mut self,
        _: &AttemptKey,
        _: NodeInput<'_>,
        _: &GraphRoute,
        _: AccessMode,
        _: Option<&str>,
        replay: Replay<'_>,
    ) -> Result<AttemptObservation, Self::Error> {
        self.stored.push(replay.stored_ref.map(str::to_owned));
        if replay.stored_ref.is_none() {
            if !self.launches.is_empty() {
                return Err(self.launches.remove(0));
            }
            return Ok(AttemptObservation::Unknown {
                attempt_ref: Some("peer/accepted".into()),
            });
        }
        self.reads.remove(0)
    }
}

#[test]
fn observing_an_accepted_attempt_opens_no_launch_window_and_saves_nothing_new() {
    #[derive(Default)]
    struct SavedLog {
        latest: Option<GraphCheckpoint>,
        saved: Vec<GraphCheckpoint>,
    }
    impl GraphJournal for SavedLog {
        type Error = Infallible;
        fn load(&mut self, graph_id: &str) -> Result<Option<GraphCheckpoint>, Self::Error> {
            Ok(self
                .latest
                .clone()
                .filter(|checkpoint| checkpoint.graph_id == graph_id))
        }
        fn save(&mut self, checkpoint: &GraphCheckpoint) -> Result<(), Self::Error> {
            self.latest = Some(checkpoint.clone());
            self.saved.push(checkpoint.clone());
            Ok(())
        }
    }
    let pending = || {
        Ok(AttemptObservation::Pending {
            attempt_ref: Some("peer/accepted".into()),
        })
    };
    let document = graph(vec![node("one", route("first"))]);
    // The owner hands out a launch deadline whenever none is sealed, so only
    // the scheduler decides whether a pass opens a launch window.
    let mut owner = AcceptedOwner {
        reads: (0..4).map(|_| pending()).collect(),
        now: Some(at(0)),
        window: Some(at(3600)),
        ..Default::default()
    };
    let mut journal = SavedLog::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    advance(&document, &mut owner, &mut journal).unwrap();
    let settled = journal.latest.clone().unwrap();
    assert!(settled.nodes[0].attempts[0].attempt_ref.is_some());
    assert!(settled.nodes[0].launch_retry.is_none());
    // Further passes only observe the accepted attempt: no save differs from
    // the checkpoint they started with, so a waiter watching it is not woken.
    journal.saved.clear();
    for _ in 0..3 {
        advance(&document, &mut owner, &mut journal).unwrap();
    }
    assert_eq!(owner.stored.len(), 5, "every pass observed once");
    assert!(
        journal.saved.iter().all(|saved| *saved == settled),
        "an observation changed the checkpoint: {:?}",
        journal
            .saved
            .iter()
            .map(|saved| saved.nodes[0].launch_retry.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_rejected_reference_blocks_the_accepted_attempt_without_relaunching_it() {
    use crate::coordination::facade::FacadeError;
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = AcceptedOwner {
        reads: vec![Err(FacadeError::Timeout), Err(FacadeError::NotFound)],
        now: Some(at(0)),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    // The receipt is the acknowledgement: no launch failure is recorded.
    let accepted = advance(&document, &mut owner, &mut journal).unwrap();
    let progress = &accepted.checkpoint.nodes[0];
    assert_eq!(progress.state, NodeState::Running);
    assert_eq!(progress.attempts[0].attempt_ref.as_deref(), Some("peer/accepted"));
    assert!(progress.advance_owner_code.is_none());
    assert!(progress.launch_retry.as_ref().is_none_or(|retry| retry.failures == 0));
    // A transient read is retried by the next pass; it never relaunches.
    assert!(advance(&document, &mut owner, &mut journal).is_err());
    let saved = journal.load("g-test").unwrap().unwrap();
    assert_eq!(saved.nodes[0].state, NodeState::Running);
    // A missing reference blocks visibly, keeping the attempt and its reference.
    let blocked = advance(&document, &mut owner, &mut journal).unwrap();
    let progress = &blocked.checkpoint.nodes[0];
    assert_eq!(progress.state, NodeState::Blocked);
    assert_eq!(progress.advance_code.as_deref(), Some("observation_refused"));
    assert!(
        progress
            .advance_note
            .as_deref()
            .is_some_and(|note| note.contains("peer/accepted"))
    );
    assert_eq!(progress.attempts.len(), 1);
    assert_eq!(progress.attempts[0].attempt_ref.as_deref(), Some("peer/accepted"));
    assert_eq!(
        owner.stored,
        vec![
            None,
            Some("peer/accepted".into()),
            Some("peer/accepted".into())
        ]
    );
    // A blocked node is not observed or launched again.
    advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(owner.stored.len(), 3);
}

#[test]
fn an_unresolved_peer_submit_is_replayed_without_spending_a_launch_retry() {
    use crate::coordination::facade::FacadeError;
    let document = graph(vec![node("one", route("first"))]);
    let unknown = || FacadeError::LaunchUnknown {
        detail: Some("ssh timed out after 10s".into()),
        operation_id: provenant_core::OperationId::parse("peer-submit").unwrap(),
    };
    // More unresolved submits than the launch retry limit (3) allows failures.
    let mut owner = AcceptedOwner {
        launches: vec![unknown(), FacadeError::Timeout, unknown(), unknown(), unknown()],
        reads: vec![Ok(terminal(GraphAttemptOutcome::Succeeded))],
        peer: true,
        now: Some(at(0)),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    for pass in 0..5 {
        owner.now = Some(at(pass * 5));
        let waiting = advance(&document, &mut owner, &mut journal).unwrap();
        let progress = &waiting.checkpoint.nodes[0];
        assert_eq!(progress.state, NodeState::Running, "pass {pass}");
        assert!(progress.advance_code.is_none(), "pass {pass}");
        assert_eq!(progress.attempts.len(), 1, "pass {pass}: one attempt row");
        let retry = progress.launch_retry.as_ref().unwrap();
        assert_eq!(retry.failures, 0, "pass {pass}: no launch failure");
        assert_eq!(usize::from(retry.unresolved), pass as usize + 1);
        // A replay repeats the same submission after the first step.
        assert_eq!(retry.wake_at, Some(at(pass * 5 + 5)));
    }
    // The receipt arrives on a later pass: the peer acknowledges the replay.
    owner.now = Some(at(25));
    let done = advance(&document, &mut owner, &mut journal).unwrap();
    let progress = &done.checkpoint.nodes[0];
    assert_eq!(progress.attempts.len(), 1);
    assert_eq!(progress.attempts[0].attempt_ref.as_deref(), Some("peer/accepted"));
    assert!(progress.launch_retry.as_ref().is_none_or(|retry| retry.failures == 0));
    assert_eq!(owner.stored.iter().filter(|stored| stored.is_none()).count(), 6);
    let settled = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(settled.checkpoint.nodes[0].state, NodeState::Succeeded);
}

#[test]
fn an_unresolved_peer_submit_ends_only_at_its_admission_deadline() {
    use crate::coordination::facade::FacadeError;
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = AcceptedOwner {
        launches: vec![FacadeError::Timeout, FacadeError::Timeout],
        peer: true,
        now: Some(at(0)),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    advance(&document, &mut owner, &mut journal).unwrap();
    // The wall-clock admission deadline (3600 s), not a pass slice, ends it.
    owner.now = Some(at(3600));
    let blocked = advance(&document, &mut owner, &mut journal).unwrap();
    let progress = &blocked.checkpoint.nodes[0];
    assert_eq!(progress.state, NodeState::Blocked);
    assert_eq!(progress.advance_code.as_deref(), Some("launch_retry_exhausted"));
    assert_eq!(progress.last_launch_retry.as_ref().map(|retry| retry.failures), Some(0));
}

#[test]
fn a_contact_failure_after_an_unresolved_submit_keeps_replaying_it() {
    use crate::coordination::facade::FacadeError;
    let document = graph(vec![node("one", route("first"))]);
    let unknown = FacadeError::LaunchUnknown {
        detail: Some("ssh timed out after 10s".into()),
        operation_id: provenant_core::OperationId::parse("peer-submit").unwrap(),
    };
    // The first submit may have been accepted. Later passes cannot reach the
    // peer more often than the launch retry limit (3) allows failures.
    let mut owner = AcceptedOwner {
        launches: vec![
            unknown,
            FacadeError::HomeUnavailable,
            FacadeError::HomeUnavailable,
            FacadeError::HomeUnavailable,
            FacadeError::HomeUnavailable,
        ],
        reads: vec![Ok(terminal(GraphAttemptOutcome::Succeeded))],
        peer: true,
        now: Some(at(0)),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    for pass in 0..5 {
        owner.now = Some(at(pass * 5));
        let waiting = advance(&document, &mut owner, &mut journal).unwrap();
        let progress = &waiting.checkpoint.nodes[0];
        assert_eq!(progress.state, NodeState::Running, "pass {pass}");
        let retry = progress.launch_retry.as_ref().unwrap();
        assert_eq!(retry.failures, 0, "pass {pass}: a failed contact resolves nothing");
        assert_eq!(usize::from(retry.unresolved), pass as usize + 1);
    }
    // The replay that reaches the peer is acknowledged and observed.
    owner.now = Some(at(25));
    advance(&document, &mut owner, &mut journal).unwrap();
    let settled = advance(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(settled.checkpoint.nodes[0].state, NodeState::Succeeded);
}

#[test]
fn a_definite_peer_refusal_still_counts_as_a_failed_launch() {
    use crate::coordination::facade::FacadeError;
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = AcceptedOwner {
        launches: vec![FacadeError::HomeUnavailable],
        peer: true,
        now: Some(at(0)),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    let waiting = advance(&document, &mut owner, &mut journal).unwrap();
    let retry = waiting.checkpoint.nodes[0].launch_retry.as_ref().unwrap();
    assert_eq!((retry.failures, retry.unresolved), (1, 0));
}

#[test]
fn a_peer_pre_acceptance_refusal_fails_the_launch_at_once_with_the_peer_code() {
    use crate::coordination::facade::FacadeError;
    let document = graph(vec![node("one", route("first"))]);
    let mut owner = AcceptedOwner {
        launches: vec![FacadeError::RecordedRefusal {
            refusal_code: "WRITER_SCOPE".into(),
            diagnostic: Box::new(
                provenant_records::diagnostic::Diagnostic::new("WRITER_SCOPE")
                    .category("refused")
                    .detail("the writer base is unresolvable"),
            ),
        }],
        peer: true,
        now: Some(at(0)),
        ..Default::default()
    };
    let mut journal = MemoryJournal::default();
    let settled = advance(&document, &mut owner, &mut journal).unwrap();
    let node = &settled.checkpoint.nodes[0];
    assert!(node.state.settled(), "{:?}", node.state);
    assert!(node.launch_retry.is_none());
    assert_eq!(node.advance_owner_code.as_deref(), Some("WRITER_SCOPE"));
}
