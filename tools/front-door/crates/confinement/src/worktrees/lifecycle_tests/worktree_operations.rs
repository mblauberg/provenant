use super::*;

#[test]
fn new_worktree_creation_does_not_census_host_processes() -> Result<(), Box<dyn Error>> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingWorkers {
        host_processes: usize,
        inspected: AtomicUsize,
    }
    impl WorkerObserver for CountingWorkers {
        fn observe_roots(&self, roots: &[PathBuf]) -> BTreeMap<PathBuf, Occupancy> {
            self.inspected
                .fetch_add(self.host_processes, Ordering::SeqCst);
            roots
                .iter()
                .cloned()
                .map(|root| (root, Occupancy::Available))
                .collect()
        }
    }

    for host_processes in [20, 200] {
        let fixture = Fixture::new()?;
        let test_context = TestContext::new(&fixture)?;
        let workers = CountingWorkers {
            host_processes,
            inspected: AtomicUsize::new(0),
        };
        let context = WorktreeContext {
            workers: &workers,
            ..test_context.context()
        };
        let created = create(
            &context,
            WorktreeCreate {
                branch: format!("uncensused-{host_processes}"),
                base: None,
            },
            &cancel(),
        )?;

        assert!(created.occupancy.is_unknown(), "{host_processes}");
        assert_eq!(workers.inspected.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

struct CollectorRetirementFixture {
    custody_clear: bool,
    forge: ForgeObservation,
    records: std::cell::RefCell<Vec<provenant_records::custody::RetirementRecord>>,
}

impl CollectorRetirementFixture {
    fn new(custody_clear: bool, forge: ForgeObservation) -> Self {
        Self {
            custody_clear,
            forge,
            records: std::cell::RefCell::new(Vec::new()),
        }
    }
}

impl RetirementFeeds for CollectorRetirementFixture {
    fn authority(&self) -> Result<provenant_core::ActorId, String> {
        Ok(provenant_core::ActorId::from_bytes([19; 16]))
    }

    fn custody(&self, _: &WorktreeInfo) -> Result<(), String> {
        if self.custody_clear {
            Ok(())
        } else {
            Err("custody feed unreadable".into())
        }
    }

    fn forge(&self, _: &GitRefName) -> ForgeObservation {
        self.forge.clone()
    }

    fn fresh_forge(&self, branch: &GitRefName) -> ForgeObservation {
        self.forge(branch)
    }

    fn integration_bases(&self) -> Vec<(String, GitOid)> {
        Vec::new()
    }

    fn remote_guard(
        &self,
        _: &WorktreeContext<'_>,
        _: &str,
        _: GitOid,
        _: u64,
    ) -> Result<(), String> {
        Ok(())
    }
}

impl RetirementPort for CollectorRetirementFixture {
    fn begin_retirement(
        &self,
        intent: RetirementIntent,
    ) -> Result<Option<provenant_records::custody::RetirementRecord>, WorktreeError> {
        use provenant_records::custody::RetirementRecord;

        let record = RetirementRecord::plan(
            intent.project,
            intent.related_subjects,
            intent.reference,
            intent.expected_tip,
            intent.decision,
        )
        .map_err(|_| WorktreeError::InvalidOutput)?;
        self.records.borrow_mut().push(record.clone());
        Ok(Some(record))
    }

    fn retirement_for_subject(
        &self,
        project: provenant_core::ProjectId,
        subject: &provenant_records::custody::Subject,
    ) -> Result<Option<provenant_records::custody::RetirementRecord>, WorktreeError> {
        Ok(self
            .records
            .borrow()
            .iter()
            .find(|record| record.project == project && record.owns_subject(subject))
            .cloned())
    }

    fn pending_retirements(
        &self,
        project: provenant_core::ProjectId,
    ) -> Result<Vec<provenant_records::custody::RetirementRecord>, WorktreeError> {
        Ok(self
            .records
            .borrow()
            .iter()
            .filter(|record| {
                record.project == project
                    && record.outcomes.iter().any(|outcome| {
                        !matches!(
                            &outcome.state,
                            provenant_records::custody::RetirementStepState::Completed { .. }
                        )
                    })
            })
            .cloned()
            .collect())
    }

    fn advance_retirement(
        &self,
        record: &provenant_records::custody::RetirementRecord,
        step: provenant_records::custody::RetirementStep,
        state: provenant_records::custody::RetirementStepState,
    ) -> Result<provenant_records::custody::RetirementRecord, WorktreeError> {
        let mut updated = record.clone();
        updated.revision = updated.revision.saturating_add(1);
        let outcome = updated
            .outcomes
            .iter_mut()
            .find(|outcome| outcome.step == step)
            .ok_or(WorktreeError::RegistrationUnconfirmed)?;
        outcome.state = state;
        let mut records = self.records.borrow_mut();
        if let Some(index) = records.iter().position(|current| current.id == updated.id) {
            records[index] = updated.clone();
        }
        Ok(updated)
    }
}

#[test]
fn remove_reports_stale_registration_by_branch_and_directory() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let stale = create(
        &context,
        WorktreeCreate {
            branch: "scratch/stale".to_owned(),
            base: None,
        },
        &cancel(),
    )?;
    fs::remove_dir_all(&stale.path)?;
    for name in ["scratch/stale", "scratch-stale"] {
        let error = remove_with_port(
            &test_context,
            &context,
            WorktreeRemove::Name {
                name: name.to_owned(),
                discard: false,
                integration: None,
                expected_head: None,
            },
            &cancel(),
        )
        .expect_err("stale registration must be reported");
        assert!(matches!(error, WorktreeError::StaleRegistration));
    }
    assert!(branch_exists(&fixture, "scratch/stale"));
    assert!(
        context
            .facts
            .read_inventory(&context, &cancel())?
            .iter()
            .any(|entry| entry.path == stale.path && entry.prunable)
    );
    Ok(())
}

#[test]
fn prune_treats_a_prunable_branch_as_not_checked_out() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let stale = create(
        &context,
        WorktreeCreate {
            branch: "scratch/stale".to_owned(),
            base: None,
        },
        &cancel(),
    )?;
    run_in_worktree(
        &fixture,
        &stale.path,
        &["commit", "--allow-empty", "-m", "stale work"],
    )?;
    fixture.run(&[
        "merge",
        "--no-ff",
        "scratch/stale",
        "-m",
        "merge stale work",
    ])?;
    fs::remove_dir_all(&stale.path)?;
    let entries = context.facts.read_inventory(&context, &cancel())?;
    let branch = GitRefName::branch("scratch/stale")?;
    assert!(matching_worktree(&entries, &branch, Some(&fixture.root))?.is_none());
    assert!(!checked_out_elsewhere(&entries, &branch, None)?);
    assert!(!checked_out_elsewhere(
        &entries,
        &branch,
        Some(&fixture.root)
    )?);
    // Even an absent checkout cannot justify deleting its branch while an
    // occupant still holds its worktree slot.
    let tip = ref_tip(&context, &branch, &cancel())?.ok_or("stale branch tip")?;
    let held = cache_writer_guard(context.project_state, &stale.path)
        .map_err(|occupancy| format!("writer slot unavailable: {occupancy:?}"))?;
    assert_eq!(
        delete_ref_leased(&context, &branch, tip, &cancel())?,
        RefDeletion::CheckedOut
    );
    drop(held);
    let integration = common_integration(&context, &cancel())?.0;
    let result = remove_with_port(
        &test_context,
        &context,
        WorktreeRemove::Merged {
            integration: integration.as_str().to_owned(),
            scope: PruneScope::Branches(vec!["scratch/stale".to_owned()]),
        },
        &cancel(),
    )?;
    assert_eq!(result.pruned_refs, vec!["scratch/stale"]);
    assert!(result.retained.is_empty());
    assert!(!branch_exists(&fixture, "scratch/stale"));
    Ok(())
}

#[test]
fn creation_refuses_a_shared_writable_worktree_parent() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fs::create_dir(fixture.root.join(".worktrees"))?;
    fs::set_permissions(
        fixture.root.join(".worktrees"),
        fs::Permissions::from_mode(0o777),
    )?;
    let test_context = TestContext::new(&fixture)?;
    assert!(matches!(
        create(
            &test_context.context(),
            WorktreeCreate {
                branch: "feature/refused".to_owned(),
                base: None
            },
            &cancel()
        ),
        Err(WorktreeError::UnknownWriter)
    ));
    assert!(
        !fixture
            .root
            .join(".worktrees")
            .join("feature-refused")
            .exists()
    );
    Ok(())
}

#[test]
fn worktree_operations_require_the_repo_project_binding() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let mut test_context = TestContext::new(&fixture)?;
    let other_fixture = Fixture::new()?;
    test_context.binding = TestContext::new(&other_fixture)?.binding;
    assert!(matches!(
        list(&test_context.context(), &cancel()),
        Err(WorktreeError::Repository(RepoError::InvalidRegistration))
    ));
    Ok(())
}

#[test]
fn clean_linked_worktree_reports_and_retains_in_progress_git_operations()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let cancellation = cancel();
    let created = create(
        &context,
        WorktreeCreate {
            branch: "feature/sequencer".into(),
            base: None,
        },
        &cancellation,
    )?;
    let verified = verify_worktree(&fixture.repo, &created.path)?;
    check_writer_terminal(verified.repo())?;
    let stale_rebase = verified.repo().private_git_dir().join("REBASE_HEAD");
    fs::write(&stale_rebase, format!("{}\n", created.head))?;
    check_writer_terminal(verified.repo())?;
    fs::remove_file(stale_rebase)?;
    for (marker, directory) in [
        ("CHERRY_PICK_HEAD", false),
        ("REVERT_HEAD", false),
        ("rebase-merge", true),
        ("rebase-apply", true),
        ("MERGE_HEAD", false),
        ("BISECT_START", false),
        ("sequencer", true),
    ] {
        let marker_path = verified.repo().private_git_dir().join(marker);
        if directory {
            fs::create_dir(&marker_path)?;
        } else {
            fs::write(&marker_path, format!("{}\n", created.head))?;
        }
        assert!(
            matches!(
                check_writer_terminal(verified.repo()),
                Err(WorktreeError::GitOperationInProgress)
            ),
            "{marker}"
        );
        if marker == "MERGE_HEAD" {
            let expected = fs::read(&marker_path)?;
            check_writer_terminal_with_merge(verified.repo(), &expected)?;
            assert!(matches!(
                check_writer_terminal_with_merge(verified.repo(), b"different"),
                Err(WorktreeError::GitOperationInProgress)
            ));
            let other = verified.repo().private_git_dir().join("CHERRY_PICK_HEAD");
            fs::write(&other, &expected)?;
            assert!(matches!(
                check_writer_terminal_with_merge(verified.repo(), &expected),
                Err(WorktreeError::GitOperationInProgress)
            ));
            fs::remove_file(other)?;
        }
        check_writer_terminal(&fixture.repo)?;
        let listed = list(&context, &cancellation)?;
        let entry = listed
            .iter()
            .find(|entry| entry.path == created.path)
            .ok_or("worktree missing")?;
        assert_eq!(
            entry.dirty,
            WorktreeCondition::GitOperationInProgress,
            "{marker}"
        );
        assert!(
            matches!(
                remove_with_port(
                    &test_context,
                    &context,
                    WorktreeRemove::Name {
                        name: "feature/sequencer".into(),
                        discard: false,
                        integration: None,
                        expected_head: None,
                    },
                    &cancellation,
                ),
                Err(WorktreeError::GitOperationInProgress)
            ),
            "{marker}"
        );
        assert!(created.path.is_dir());
        if directory {
            fs::remove_dir(&marker_path)?;
        } else {
            fs::remove_file(&marker_path)?;
        }
    }
    check_writer_terminal(verified.repo())?;
    let listed = list(&context, &cancellation)?;
    assert!(
        listed
            .iter()
            .any(|entry| entry.path == created.path && entry.dirty == WorktreeCondition::Clean)
    );
    remove_with_port(
        &test_context,
        &context,
        WorktreeRemove::Name {
            name: "feature/sequencer".into(),
            discard: false,
            integration: None,
            expected_head: None,
        },
        &cancellation,
    )?;
    Ok(())
}

#[test]
fn create_refuses_aliases_of_local_and_remote_branches() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "Feature/Topic"])?;
    fixture.run(&["update-ref", "refs/remotes/origin/Remote/Topic", "HEAD"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    for (branch, existing) in [
        ("feature/topic", "refs/heads/Feature/Topic"),
        ("remote/topic", "refs/remotes/origin/Remote/Topic"),
    ] {
        let error = create(
            &context,
            WorktreeCreate {
                branch: branch.into(),
                base: None,
            },
            &cancel(),
        );
        assert!(
            matches!(error, Err(WorktreeError::BranchCollision { existing: ref found }) if found == existing),
            "unexpected result for {branch}: {error:?}"
        );
        assert!(
            !fixture
                .root
                .join(".worktrees")
                .join(branch.replace('/', "-"))
                .exists()
        );
    }
    Ok(())
}

/// Only a configured remote defines a `refs/remotes/` boundary. `origin` has a
/// branch `team/smoke`, but no remote `origin/team`, so `smoke/x` is free.
#[test]
fn create_allows_branch_below_an_invented_remote_alias() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let url = fixture.root.to_str().ok_or("non-UTF8 fixture root")?;
    fixture.run(&["remote", "add", "origin", url])?;
    fixture.run(&["update-ref", "refs/remotes/origin/team/smoke", "HEAD"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let created = create(
        &context,
        WorktreeCreate {
            branch: "smoke/x".into(),
            base: None,
        },
        &cancel(),
    )?;
    assert_eq!(created.branch.as_deref(), Some("refs/heads/smoke/x"));
    Ok(())
}

/// A configured remote may itself contain `/`; its branch still collides.
#[test]
fn create_refuses_branch_colliding_with_slashed_remote() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let url = fixture.root.to_str().ok_or("non-UTF8 fixture root")?;
    fixture.run(&["remote", "add", "a/b", url])?;
    fixture.run(&["update-ref", "refs/remotes/a/b/smoke", "HEAD"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let error = create(
        &context,
        WorktreeCreate {
            branch: "smoke/x".into(),
            base: None,
        },
        &cancel(),
    );
    assert!(
        matches!(
            error,
            Err(WorktreeError::BranchCollision { ref existing })
                if existing.as_str() == "refs/remotes/a/b/smoke"
        ),
        "unexpected result: {error:?}"
    );
    Ok(())
}

/// Overlapping names are not accepted by `git remote add`, so configure them
/// directly. The longest name owns the ref: `a/b` splits `a/b/smoke` into branch
/// `smoke`, so `b/smoke/x` is free while `smoke/x` collides.
#[test]
fn create_splits_at_the_longest_matching_remote() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    let url = fixture
        .root
        .to_str()
        .ok_or("non-UTF8 fixture root")?
        .to_owned();
    fixture.run(&["config", "remote.a.url", &url])?;
    fixture.run(&["config", "remote.a/b.url", &url])?;
    fixture.run(&["update-ref", "refs/remotes/a/b/smoke", "HEAD"])?;
    // Config edits change the digested repository view; re-anchor the handle.
    fixture.repo = fixture.runtime.open_repo(
        &fixture.executor,
        &fixture.root,
        fixture.budget()?,
        &cancel(),
    )?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let base = Some(fixture.head()?.to_string());

    let created = create(
        &context,
        WorktreeCreate {
            branch: "b/smoke/x".into(),
            base: base.clone(),
        },
        &cancel(),
    )?;
    assert_eq!(created.branch.as_deref(), Some("refs/heads/b/smoke/x"));

    let error = create(
        &context,
        WorktreeCreate {
            branch: "smoke/x".into(),
            base,
        },
        &cancel(),
    );
    assert!(
        matches!(
            error,
            Err(WorktreeError::BranchCollision { ref existing })
                if existing == "refs/remotes/a/b/smoke"
        ),
        "unexpected result: {error:?}"
    );
    Ok(())
}

/// Issue #3848: `origin/batch/next` is `origin`'s branch `batch/next`; the
/// intermediate `origin/batch` is not a remote, so `next/x` is free. Real
/// collisions at the branch and below it still refuse.
#[test]
fn create_splits_batch_next_only_at_configured_origin() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    let url = fixture.root.to_str().ok_or("non-UTF8 fixture root")?;
    fixture.run(&["remote", "add", "origin", url])?;
    fixture.run(&["update-ref", "refs/remotes/origin/batch/next", "HEAD"])?;
    // Config edits change the digested repository view; re-anchor the handle.
    fixture.repo = fixture.runtime.open_repo(
        &fixture.executor,
        &fixture.root,
        fixture.budget()?,
        &cancel(),
    )?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let base = fixture.head()?.to_string();

    let created = create(
        &context,
        WorktreeCreate {
            branch: "next/x".into(),
            base: Some(base.clone()),
        },
        &cancel(),
    )?;
    assert_eq!(created.branch.as_deref(), Some("refs/heads/next/x"));

    for branch in ["batch/next/x", "batch"] {
        let error = create(
            &context,
            WorktreeCreate {
                branch: branch.into(),
                base: Some(base.clone()),
            },
            &cancel(),
        );
        assert!(
            matches!(error, Err(WorktreeError::BranchCollision { ref existing }) if existing == "refs/remotes/origin/batch/next"),
            "unexpected result for {branch}: {error:?}"
        );
    }
    Ok(())
}

/// Git sees remotes from included config. A directly configured remote keeps the
/// tracking-directory fallback off, so an included `origin` must still define a
/// boundary for `refs/remotes/origin/smoke`.
#[test]
fn create_refuses_collision_with_an_included_remote() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    let url = fixture
        .root
        .to_str()
        .ok_or("non-UTF8 fixture root")?
        .to_owned();
    fixture.run(&["config", "remote.backup.url", &url])?;
    std::fs::write(
        fixture.root.join(".git/remotes.inc"),
        "[remote \"origin\"]\n\turl = /origin.invalid\n",
    )?;
    fixture.run(&["config", "include.path", "remotes.inc"])?;
    fixture.run(&["update-ref", "refs/remotes/origin/smoke", "HEAD"])?;
    // Config edits change the digested repository view; re-anchor the handle.
    fixture.repo = fixture.runtime.open_repo(
        &fixture.executor,
        &fixture.root,
        fixture.budget()?,
        &cancel(),
    )?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();

    let error = create(
        &context,
        WorktreeCreate {
            branch: "smoke/v2".into(),
            base: Some(fixture.head()?.to_string()),
        },
        &cancel(),
    );
    assert!(
        matches!(
            error,
            Err(WorktreeError::BranchCollision { ref existing })
                if existing == "refs/remotes/origin/smoke"
        ),
        "unexpected result: {error:?}"
    );
    Ok(())
}

#[test]
fn create_list_remove_deletes_landed_branch_and_refuses_primary() -> Result<(), Box<dyn Error>> {
    // Spec: docs/specs/supervisor.md#shared-occupancy-removal-never-forces
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let cancellation = cancel();

    let created = create(
        &context,
        WorktreeCreate {
            branch: "feature/lifecycle".to_owned(),
            base: None,
        },
        &cancellation,
    )?;
    assert!(
        created
            .path
            .starts_with(canonicalize(&fixture.root)?.join(".worktrees"))
    );
    assert_eq!(created.head, fixture.head()?);
    assert_eq!(created.dirty, WorktreeCondition::Clean);
    assert!(created.occupancy.is_unknown());

    let listed = list(&context, &cancellation)?;
    assert!(listed.iter().any(|entry| {
        entry.path == created.path
            && entry.branch.as_deref() == Some("refs/heads/feature/lifecycle")
            && entry.dirty == WorktreeCondition::Clean
            && entry.occupancy.is_available()
    }));
    assert!(matches!(
        remove_with_port(
            &test_context,
            &context,
            WorktreeRemove::Name {
                name: "main".to_owned(),
                discard: false,
                integration: None,
                expected_head: None,
            },
            &cancellation
        ),
        Err(WorktreeError::Primary)
    ));

    let unknown_context = WorktreeContext {
        workers: &UnknownWorkers,
        ..test_context.context()
    };
    // An unobservable process with a free lease and a clean tree is removed.
    remove_with_port(
        &test_context,
        &unknown_context,
        WorktreeRemove::Name {
            name: "feature/lifecycle".to_owned(),
            discard: false,
            integration: None,
            expected_head: None,
        },
        &cancellation,
    )?;
    assert!(!created.path.exists());
    assert!(!branch_exists(&fixture, "feature/lifecycle"));
    Ok(())
}

#[test]
fn named_removal_reports_unproven_landing_without_claiming_identity_changed()
-> Result<(), Box<dyn Error>> {
    // Spec: docs/specs/supervisor.md#shared-occupancy-removal-never-forces
    let fixture = Fixture::new()?;
    let test = TestContext::new(&fixture)?;
    let context = test.context();
    let info = create(
        &context,
        WorktreeCreate {
            branch: "unlanded".into(),
            base: None,
        },
        &cancel(),
    )?;
    fs::write(info.path.join("work"), "unlanded change")?;
    run_in_worktree(&fixture, &info.path, &["add", "work"])?;
    run_in_worktree(&fixture, &info.path, &["commit", "-m", "unlanded change"])?;
    let error = remove_with_port(
        &test,
        &context,
        WorktreeRemove::Name {
            name: "unlanded".into(),
            discard: false,
            integration: None,
            expected_head: None,
        },
        &cancel(),
    )
    .err()
    .ok_or("unlanded worktree removed")?;
    assert!(
        matches!(&error, WorktreeError::UnprovenLanding { branch } if branch == "refs/heads/unlanded")
    );
    let message = error.with_repair();
    assert!(message.contains("unlanded") && message.contains("proof"));
    assert!(message.contains("provenant worktree remove NAME --discard"));
    assert!(info.path.exists());
    let branch = GitRefName::branch("unlanded")?;
    let tip = *read_branch_tips(&context, &cancel())?
        .get(&branch)
        .ok_or("missing branch")?;
    fixture.run(&["branch", "proof", &tip.to_string()])?;
    let evidence = provenant_records::custody::LandedEvidence {
        predicate: provenant_records::custody::LandingPredicate::Landed,
        source: provenant_records::custody::LandingSource::IntegrationTarget {
            reference: "refs/heads/proof".into(),
            commit: tip,
        },
    };
    super::super::lifecycle::revalidate_named_landing_evidence(
        &context,
        Some(&branch),
        tip,
        &evidence,
        &cancel(),
    )?;
    // Keep the checkout and its tip fixed while invalidating the selected proof.
    fixture.run(&["update-ref", "refs/heads/proof", &info.head.to_string()])?;
    assert!(matches!(
        super::super::lifecycle::revalidate_named_landing_evidence(
            &context,
            Some(&branch),
            tip,
            &evidence,
            &cancel(),
        ),
        Err(WorktreeError::UnprovenLanding { .. })
    ));
    assert!(info.path.exists());
    assert_eq!(
        read_branch_tips(&context, &cancel())?.get(&branch),
        Some(&tip)
    );
    Ok(())
}

#[test]
fn ignored_files_prevent_worktree_removal() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    fs::write(fixture.root.join(".gitignore"), "ignored.txt\n")?;
    fixture.run(&["add", ".gitignore"])?;
    fixture.run(&["commit", "-m", "ignore fixture file"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let cancellation = cancel();
    let created = create(
        &context,
        WorktreeCreate {
            branch: "feature/ignored".to_owned(),
            base: None,
        },
        &cancellation,
    )?;
    fs::write(created.path.join("ignored.txt"), "keep me\n")?;
    let condition = |cancellation: &CancelToken| -> Result<_, Box<dyn Error>> {
        Ok(list(&context, cancellation)?
            .into_iter()
            .find(|entry| entry.path == created.path)
            .map(|entry| entry.dirty))
    };
    assert_eq!(condition(&cancellation)?, Some(WorktreeCondition::Ignored));

    assert!(matches!(
        remove_with_port(&test_context,
            &context,
            WorktreeRemove::Name {
                name: "feature/ignored".to_owned(),
                discard: false,
                integration: None,
                expected_head: None,
            },
            &cancellation,
        ),
        Err(WorktreeError::IgnoredPaths(ref paths)) if paths.contains("ignored.txt")
    ));
    assert_eq!(
        fs::read_to_string(created.path.join("ignored.txt"))?,
        "keep me\n"
    );
    fs::write(created.path.join("notes.txt"), "draft\n")?;
    assert_eq!(condition(&cancellation)?, Some(WorktreeCondition::Dirty));
    Ok(())
}

#[test]
fn named_removal_refuses_a_head_that_moved_after_the_callers_check() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let cancellation = cancel();
    let created = create(
        &context,
        WorktreeCreate {
            branch: "feature/raced".to_owned(),
            base: None,
        },
        &cancellation,
    )?;
    // The caller verified the worktree at its creation head, then a clean
    // commit landed before removal started.
    let verified = created.head;
    run_in_worktree(
        &fixture,
        &created.path,
        &["commit", "--allow-empty", "-m", "after the check"],
    )?;
    let branch = GitRefName::branch("feature/raced")?;
    let moved = read_branch_tips(&context, &cancellation)?
        .get(&branch)
        .copied()
        .ok_or("branch tip")?;
    assert_ne!(moved, verified);
    let request = |expected_head| WorktreeRemove::Name {
        name: "feature/raced".to_owned(),
        discard: false,
        integration: None,
        expected_head,
    };
    assert!(matches!(
        remove_with_port(
            &test_context,
            &context,
            request(Some(verified)),
            &cancellation
        ),
        Err(WorktreeError::IdentityChanged)
    ));
    assert!(created.path.exists(), "the checkout must survive");
    assert_eq!(
        read_branch_tips(&context, &cancellation)?.get(&branch),
        Some(&moved)
    );
    // Verifying the head it is really at lets the removal proceed.
    let outcome = remove_with_port(&test_context, &context, request(Some(moved)), &cancellation)?;
    assert_eq!(outcome.removed.len(), 1);
    assert!(!created.path.exists());
    Ok(())
}

#[test]
fn merged_pruning_is_branch_scoped_and_keeps_unselected_refs() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let cancellation = cancel();
    let merged = create(
        &context,
        WorktreeCreate {
            branch: "feature/merged".to_owned(),
            base: None,
        },
        &cancellation,
    )?;
    fs::write(merged.path.join("proof.txt"), "merged fixture\n")?;
    run_in_worktree(&fixture, &merged.path, &["add", "proof.txt"])?;
    run_in_worktree(&fixture, &merged.path, &["commit", "-m", "feature commit"])?;
    fixture.run(&["merge", "--no-ff", "feature/merged", "-m", "merge feature"])?;

    let unselected = create(
        &context,
        WorktreeCreate {
            branch: "feature/unselected".to_owned(),
            base: None,
        },
        &cancellation,
    )?;
    let removed = remove_with_port(
        &test_context,
        &context,
        WorktreeRemove::Merged {
            integration: "main".to_owned(),
            scope: PruneScope::Branches(vec!["feature/merged".to_owned()]),
        },
        &cancellation,
    )?;
    assert_eq!(removed.pruned_refs, vec!["feature/merged"]);
    assert_eq!(removed.removed.len(), 1);
    assert!(!merged.path.exists());
    assert!(unselected.path.exists());
    let tips = read_branch_tips(&context, &cancellation)?;
    assert!(!tips.contains_key(&GitRefName::branch("feature/merged")?));
    assert!(tips.contains_key(&GitRefName::branch("feature/unselected")?));
    Ok(())
}

#[test]
fn merged_pruning_keeps_old_ancestor_and_unmerged_ignored_files() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    fs::write(fixture.root.join(".gitignore"), "ignored.txt\n")?;
    fixture.run(&["add", ".gitignore"])?;
    fixture.run(&["commit", "-m", "ignore fixture file"])?;
    let old_base = fixture.head()?;
    fixture.run(&[
        "commit",
        "--allow-empty",
        "-m",
        "advance before branch creation",
    ])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let cancellation = cancel();
    let old = create(
        &context,
        WorktreeCreate {
            branch: "feature/old-ancestor".to_owned(),
            base: Some(old_base.to_string()),
        },
        &cancellation,
    )?;
    let unmerged = create(
        &context,
        WorktreeCreate {
            branch: "feature/unmerged".to_owned(),
            base: None,
        },
        &cancellation,
    )?;
    fs::write(unmerged.path.join("unique.txt"), "branch-only commit\n")?;
    run_in_worktree(&fixture, &unmerged.path, &["add", "unique.txt"])?;
    run_in_worktree(
        &fixture,
        &unmerged.path,
        &["commit", "-m", "unique branch commit"],
    )?;
    fs::write(old.path.join("ignored.txt"), "old branch data\n")?;
    fs::write(unmerged.path.join("ignored.txt"), "unmerged branch data\n")?;
    fixture.run(&["commit", "--allow-empty", "-m", "advance integration"])?;

    let outcome = remove_with_port(
        &test_context,
        &context,
        WorktreeRemove::Merged {
            integration: "main".to_owned(),
            scope: PruneScope::Branches(vec![
                "feature/old-ancestor".to_owned(),
                "feature/unmerged".to_owned(),
            ]),
        },
        &cancellation,
    )?;
    assert!(outcome.removed.is_empty());
    assert!(outcome.pruned_refs.is_empty());
    assert_eq!(outcome.retained.len(), 2);
    assert!(outcome.retained.iter().any(|retained| {
        retained.branch == "feature/old-ancestor" && retained.reason == RetainReason::NoUniqueCommit
    }));
    assert!(old.path.exists());
    assert!(unmerged.path.exists());
    assert_eq!(
        fs::read_to_string(old.path.join("ignored.txt"))?,
        "old branch data\n"
    );
    assert_eq!(
        fs::read_to_string(unmerged.path.join("ignored.txt"))?,
        "unmerged branch data\n"
    );
    Ok(())
}

#[test]
fn create_accepts_uninitialised_gitlinks_and_still_rejects_initialised_ones()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    let head = fixture.head()?;
    fixture.run(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{head},sub"),
    ])?;
    fixture.run(&["commit", "-m", "tracked but uninitialised gitlink"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let created = create(
        &context,
        WorktreeCreate {
            branch: "feature/uninitialised-gitlink".to_owned(),
            base: None,
        },
        &cancel(),
    )?;
    assert_eq!(created.dirty, WorktreeCondition::Clean);
    assert!(list(&context, &cancel())?.iter().any(|entry| {
        entry.branch.as_deref() == Some("refs/heads/feature/uninitialised-gitlink")
            && entry.dirty == WorktreeCondition::Clean
    }));

    let marker = fixture._temp.path().join("initialised-filter-ran");
    add_poisoned_gitlink(&fixture, &created.path, "sub", &marker)?;
    assert!(list(&context, &cancel())?.iter().any(|entry| {
        entry.branch.as_deref() == Some("refs/heads/feature/uninitialised-gitlink")
            && entry.dirty == WorktreeCondition::Unknown
    }));
    Ok(())
}

#[test]
fn gitlinks_make_remove_and_prune_require_review() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let cancellation = cancel();
    let direct = create(
        &context,
        WorktreeCreate {
            branch: "feature/direct-gitlink".to_owned(),
            base: None,
        },
        &cancellation,
    )?;
    let direct_marker = fixture._temp.path().join("direct-filter-ran");
    let direct_poison = add_poisoned_gitlink(&fixture, &direct.path, "sub", &direct_marker)?;
    assert_raw_git_runs_poison_filter(&fixture, &direct_poison)?;

    let merged = create(
        &context,
        WorktreeCreate {
            branch: "feature/merged-gitlink".to_owned(),
            base: None,
        },
        &cancellation,
    )?;
    fs::write(merged.path.join("merged.txt"), "merged feature\n")?;
    run_in_worktree(&fixture, &merged.path, &["add", "merged.txt"])?;
    run_in_worktree(&fixture, &merged.path, &["commit", "-m", "feature commit"])?;
    fixture.run(&[
        "merge",
        "--no-ff",
        "feature/merged-gitlink",
        "-m",
        "merge feature",
    ])?;
    let merged_marker = fixture._temp.path().join("merged-filter-ran");
    let merged_poison = add_poisoned_gitlink(&fixture, &merged.path, "sub", &merged_marker)?;
    assert_raw_git_runs_poison_filter(&fixture, &merged_poison)?;

    direct_poison.arm()?;
    merged_poison.arm()?;
    let listed = list(&context, &cancellation)?;
    assert!(
        !direct_marker.exists(),
        "worktree listing ran a nested clean filter"
    );
    assert!(
        !merged_marker.exists(),
        "worktree listing ran a nested clean filter"
    );
    for branch in ["feature/direct-gitlink", "feature/merged-gitlink"] {
        assert!(listed.iter().any(|entry| {
            entry.branch.as_deref() == Some(format!("refs/heads/{branch}").as_str())
                && entry.dirty == WorktreeCondition::Unknown
        }));
    }
    direct_poison.arm()?;
    merged_poison.arm()?;
    let refused = remove_with_port(
        &test_context,
        &context,
        WorktreeRemove::Name {
            name: "feature/direct-gitlink".to_owned(),
            discard: false,
            integration: None,
            expected_head: None,
        },
        &cancellation,
    );
    // Any custody-unknown refusal is correct: the nested Git store cannot be
    // proven, so removal must stop without running its filters.
    assert!(
        refused
            .as_ref()
            .is_err_and(WorktreeError::is_custody_unknown),
        "{refused:?}"
    );
    assert!(
        !direct_marker.exists(),
        "worktree removal ran a nested clean filter"
    );
    direct_poison.arm()?;
    merged_poison.arm()?;
    let pruned = remove_with_port(
        &test_context,
        &context,
        WorktreeRemove::Merged {
            integration: "main".to_owned(),
            scope: PruneScope::Branches(vec!["feature/merged-gitlink".to_owned()]),
        },
        &cancellation,
    )?;
    assert!(pruned.removed.is_empty());
    assert!(pruned.pruned_refs.is_empty());
    assert_eq!(pruned.retained.len(), 1);
    assert_eq!(pruned.retained[0].reason, RetainReason::UnknownWriter);
    assert!(
        !merged_marker.exists(),
        "worktree pruning ran a nested clean filter"
    );
    assert!(direct.path.join("sub/.git").exists());
    assert!(merged.path.join("sub/.git").exists());
    assert!(!direct_marker.exists());
    assert!(!merged_marker.exists());
    Ok(())
}

#[test]
fn delete_ref_compare_and_swap_preserves_a_moved_ref() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    let test_context = TestContext::new(&fixture)?;
    let context = test_context.context();
    let cancellation = cancel();
    let stale_oid = fixture.head()?;
    fixture.run(&["branch", "feature/race"])?;
    fixture.run(&["commit", "--allow-empty", "-m", "advance integration"])?;
    let moved_oid = fixture.head()?;
    fixture.run(&["branch", "-f", "feature/race", &moved_oid.to_string()])?;

    let outcome = execute_git_mutation(
        &fixture.executor,
        &fixture.repo,
        &fixture.runtime,
        GitMutation::DeleteRef {
            name: GitRefName::branch("feature/race")?,
            expected_old_oid: stale_oid,
        },
        fixture.budget()?,
        &cancellation,
    )?;
    assert!(matches!(outcome.termination, Termination::Exit(code) if code != 0));
    let tips = read_branch_tips(&context, &cancellation)?;
    assert_eq!(
        tips.get(&GitRefName::branch("feature/race")?),
        Some(&moved_oid)
    );
    Ok(())
}

#[test]
fn explicit_discard_publishes_recoverable_data_before_removing_work() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new()?;
    let owner = TestContext::new(&fixture)?;
    let context = owner.context();
    let created = gc_owned_lane(&owner, &context, "scratch/archive")?;
    let retirement = HostRetirementFixture::new(&owner)?;
    retirement.seed_lane(&context, &created)?;
    let worktree_subject = acquire_worktree_subject_at(&context, &created.path)?;
    run_in_worktree(
        &fixture,
        &created.path,
        &["commit", "--allow-empty", "-m", "unique work"],
    )?;
    fs::write(created.path.join("private-note"), b"untracked evidence")?;
    fs::write(
        created.path.join(".gitignore"),
        b"target/\nignored-parent/\n",
    )?;
    fs::create_dir_all(created.path.join("ignored-parent/target"))?;
    fs::write(
        created.path.join("ignored-parent/target/hidden"),
        b"nested build artifact",
    )?;
    fs::create_dir_all(created.path.join("link-cache"))?;
    std::os::unix::fs::symlink("missing", created.path.join("link-cache/CACHEDIR.TAG"))?;
    fs::write(
        created.path.join("link-cache/hidden"),
        b"linked tag artifact",
    )?;
    fs::create_dir_all(created.path.join("target"))?;
    fs::write(
        created.path.join("target/build.bin"),
        b"build artifact to exclude",
    )?;
    fs::create_dir_all(created.path.join("cachedir"))?;
    fs::write(
        created.path.join("cachedir/CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55\n",
    )?;
    fs::write(
        created.path.join("cachedir/cached.bin"),
        b"cached artifact to exclude",
    )?;
    let result = remove_with_retirement(
        &context,
        WorktreeRemove::Name {
            name: "scratch/archive".into(),
            discard: true,
            integration: None,
            expected_head: None,
        },
        &cancel(),
        &provenant_config::ProjectGcSettings::default(),
        &retirement,
        retirement.actor,
    )?;
    let archive = result.archives.first().ok_or("discard had no archive")?;
    assert!(archive.path.join("tip.bundle").is_file());
    assert!(archive.path.join("worktree.patch").is_file());
    assert!(archive.path.join("index.patch").is_file());
    assert!(archive.path.join("status.porcelain-v2.z").is_file());
    assert!(archive.path.join("manifest.json").is_file());
    let tar = fs::read(archive.path.join("untracked.tar"))?;
    assert!(
        tar.windows(b"untracked evidence".len())
            .any(|bytes| bytes == b"untracked evidence")
    );
    assert!(
        !tar.windows(b"build artifact to exclude".len())
            .any(|bytes| bytes == b"build artifact to exclude")
    );
    assert!(
        !tar.windows(b"cached artifact to exclude".len())
            .any(|bytes| bytes == b"cached artifact to exclude")
    );
    assert!(
        !tar.windows(b"nested build artifact".len())
            .any(|bytes| bytes == b"nested build artifact")
    );
    assert!(
        !tar.windows(b"linked tag artifact".len())
            .any(|bytes| bytes == b"linked tag artifact")
    );
    let record = retirement
        .retirement_for_subject(owner.binding.project_id(), &worktree_subject)?
        .ok_or("explicit discard had no custody lifecycle record")?;
    let proof = match record.decision.evidence() {
        provenant_records::custody::RemovalEvidence::ExplicitDiscard {
            archive: Some(proof),
        } => proof,
        _ => return Err("explicit discard intent did not retain its archive proof".into()),
    };
    assert_eq!(proof.id, archive.id);
    assert_eq!(proof.tip, archive.tip);
    assert!(record.outcomes.iter().any(|outcome| {
        matches!(
            (&outcome.step, &outcome.state),
            (
                provenant_records::custody::RetirementStep::Worktree { subject },
                provenant_records::custody::RetirementStepState::Completed {
                    evidence: provenant_records::custody::RemovalEvidence::ExplicitDiscard {
                        archive: Some(completion),
                    },
                }
            ) if subject == &worktree_subject && completion == proof
        )
    }));
    assert!(record.outcomes.iter().any(|outcome| {
        matches!(
            (&outcome.step, &outcome.state),
            (
                provenant_records::custody::RetirementStep::Reference,
                provenant_records::custody::RetirementStepState::Completed {
                    evidence: provenant_records::custody::RemovalEvidence::ExplicitDiscard {
                        archive: Some(completion),
                    },
                }
            ) if completion == proof
        )
    }));
    assert!(!created.path.exists());
    assert!(!branch_exists(&fixture, "scratch/archive"));
    Ok(())
}

#[test]
fn retention_proofs_distinguish_preservation_completion_and_new_work() -> Result<(), Box<dyn Error>>
{
    for mode in ["ancestry", "squash", "new_work", "reverted"] {
        let fixture = Fixture::new()?;
        let owner = TestContext::new(&fixture)?;
        let context = owner.context();
        let lane = create(
            &context,
            WorktreeCreate {
                branch: "proof-lane".into(),
                base: None,
            },
            &cancel(),
        )?;
        fs::write(lane.path.join("feature"), b"feature")?;
        run_in_worktree(&fixture, &lane.path, &["add", "feature"])?;
        run_in_worktree(&fixture, &lane.path, &["commit", "-m", "feature"])?;
        let head =
            context
                .facts
                .resolve_commit(&context, GitRefName::branch("proof-lane")?, &cancel())?;
        if mode == "squash" {
            fixture.run(&["merge", "--squash", "proof-lane"])?;
            fixture.run(&["commit", "-m", "squashed feature"])?;
        } else {
            fixture.run(&["merge", "--no-ff", "-m", "integrated", "proof-lane"])?;
        }
        if mode == "reverted" {
            fixture.run(&["revert", "--no-edit", "-m", "1", "HEAD"])?;
        }
        let target = fixture.head()?;
        let head = if mode == "new_work" {
            fs::write(lane.path.join("later"), b"later")?;
            run_in_worktree(&fixture, &lane.path, &["add", "later"])?;
            run_in_worktree(&fixture, &lane.path, &["commit", "-m", "new work"])?;
            context
                .facts
                .resolve_commit(&context, GitRefName::branch("proof-lane")?, &cancel())?
        } else {
            head
        };
        for integration in [false, true] {
            let references = [EvidenceRef {
                reference: GitRefName::branch("main")?,
                commit: target,
                integration,
            }];
            let proof = removal_evidence(&context, head, &references, &cancel())?;
            if mode == "new_work" {
                assert!(matches!(proof, LandingAssessment::NotSubsumed));
            } else {
                let LandingAssessment::Proven(evidence) = proof else {
                    return Err("retained work was not proved".into());
                };
                assert_eq!(
                    evidence.predicate,
                    if integration {
                        provenant_records::custody::LandingPredicate::Landed
                    } else {
                        provenant_records::custody::LandingPredicate::Subsumed
                    }
                );
            }
        }
    }
    Ok(())
}

#[test]
fn first_foreign_pass_previews_then_subsumed_detached_tree_can_go() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    declare_forge_default(&fixture)?;
    fs::create_dir_all(fixture.root.join("nested/deeper"))?;
    fs::write(
        fixture.root.join("nested/deeper/payload"),
        vec![42_u8; 32768],
    )?;
    fixture.run(&["add", "nested"])?;
    fixture.run(&["commit", "-m", "nested allocation fixture"])?;
    let owner = TestContext::new(&fixture)?;
    let context = owner.context();
    let id = context.repo.common_identity();
    context.project_state.unlink(OsStr::new(&format!(
        "foreign-preview-{}-{}",
        id.device, id.inode
    )))?;
    let path = fixture._temp.path().join("foreign-review");
    fixture.run(&[
        "worktree",
        "add",
        "--detach",
        path.to_str().ok_or("path")?,
        "HEAD",
    ])?;
    let policy = WorktreeGcPolicy {
        upstream: None,
        upstream_reference: None,
        terminal: &|_| true,
        no_live_lanes: &|_| true,
        regenerable: &[],
        keep: &[],
        written_before_ns: i128::MAX,
        dry_run: false,
        include_foreign: true,
        retirement_port: None,
        retirement_feeds: None,
        mode: CollectionMode::Worktrees,
        proof: None,
        integration_patterns: &[],
        excluded_paths: &[],
    };
    let first = collect(&context, &list(&context, &cancel())?, &policy, &cancel())?;
    assert!(first.first_foreign_preview && first.dry_run && path.exists());
    let retirement = CollectorRetirementFixture::new(true, ForgeObservation::Absent);
    let apply_policy = WorktreeGcPolicy {
        retirement_port: Some(&retirement),
        retirement_feeds: Some(&retirement),
        ..policy
    };
    let second = collect(
        &context,
        &list(&context, &cancel())?,
        &apply_policy,
        &cancel(),
    )?;
    assert!(!second.first_foreign_preview && !second.dry_run && !path.exists());
    assert!(first.byte_errors.is_empty() && second.byte_errors.is_empty());
    assert!(first.bytes > 0);
    assert_eq!(first.bytes, second.bytes);
    Ok(())
}

/// A detached checkout that Provenant did not create, one commit past main.
fn foreign_detached(
    fixture: &Fixture,
    context: &WorktreeContext<'_>,
    name: &str,
) -> Result<(PathBuf, GitOid), Box<dyn Error>> {
    let path = fixture._temp.path().join(name);
    let text = path.to_str().ok_or("path")?;
    fixture.run(&["worktree", "add", "--detach", text, "HEAD"])?;
    fs::write(path.join("foreign.txt"), name)?;
    fixture.run(&["-C", text, "add", "foreign.txt"])?;
    fixture.run(&["-C", text, "commit", "-m", "foreign work"])?;
    let path = canonicalize(&path)?;
    let lane = list(context, &cancel())?
        .into_iter()
        .find(|lane| lane.path == path)
        .ok_or("foreign checkout is not registered")?;
    Ok((path, lane.head))
}

fn foreign_policy(retirement: &CollectorRetirementFixture) -> WorktreeGcPolicy<'_> {
    WorktreeGcPolicy {
        upstream: None,
        upstream_reference: None,
        terminal: &|_| true,
        no_live_lanes: &|_| true,
        regenerable: &[],
        keep: &[],
        written_before_ns: i128::MAX,
        dry_run: false,
        include_foreign: true,
        retirement_port: Some(retirement),
        retirement_feeds: Some(retirement),
        mode: CollectionMode::Worktrees,
        proof: None,
        integration_patterns: &[],
        excluded_paths: &[],
    }
}

// Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
#[test]
fn a_git_lock_nobody_holds_is_reported_and_never_removed() -> Result<(), Box<dyn Error>> {
    let live = format!("agent pid {}", std::process::id());
    for (reason, lane_lives, stale) in [
        ("finished agent", false, true),
        ("finished agent", true, false),
        (live.as_str(), false, false),
    ] {
        let fixture = Fixture::new()?;
        let test = TestContext::new(&fixture)?;
        let context = test.context();
        let (path, head) = foreign_detached(&fixture, &context, "it's locked")?;
        fixture.run(&["update-ref", "refs/remotes/origin/topic", &head.to_string()])?;
        let text = path.to_str().ok_or("path")?;
        fixture.run(&["worktree", "lock", "--reason", reason, text])?;
        let retirement = CollectorRetirementFixture::new(true, ForgeObservation::Absent);
        let no_live_lanes = |_: &Path| !lane_lives;
        let policy = WorktreeGcPolicy {
            no_live_lanes: &no_live_lanes,
            ..foreign_policy(&retirement)
        };
        let lanes = list_for_gc(&context, &cancel())?;
        let report = collect(&context, &lanes, &policy, &cancel())?;
        let row = report
            .candidates
            .iter()
            .find(|row| row.path == path)
            .ok_or("locked checkout is not reported")?;
        let detail = row.detail.as_deref().unwrap_or_default();
        assert!(path.exists() && row.action == "kept", "{reason}: {row:?}");
        assert_eq!(
            detail.contains(&format!(
                "git worktree unlock {}",
                provenant_os::shell::quote(text)
            )) && detail.contains(reason),
            stale,
            "{reason}: {detail}"
        );
    }
    Ok(())
}

// Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
#[test]
fn containment_names_the_one_ref_that_holds_a_commit() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let test = TestContext::new(&fixture)?;
    let context = test.context();
    let base = fixture.head()?;
    let (path, pushed) = foreign_detached(&fixture, &context, "pushed")?;
    let text = path.to_str().ok_or("path")?;
    fixture.run(&["-C", text, "commit", "--allow-empty", "-m", "later"])?;
    for index in 0..9 {
        let name = format!("refs/remotes/origin/other-{index}");
        fixture.run(&["update-ref", &name, &base.to_string()])?;
    }
    let refs = || retained_refs(&context, None, None, &[], &cancel());
    assert_eq!(
        removal_evidence(&context, pushed, &refs()?, &cancel())?,
        LandingAssessment::NotSubsumed
    );
    // A search cut short has proved nothing either way.
    assert_eq!(
        super::super::evidence::removal_evidence_within(
            &context,
            context.repo,
            pushed,
            &refs()?,
            std::time::Duration::ZERO,
            &cancel(),
        )?,
        LandingAssessment::Unknown(
            provenant_records::custody::RemovalUncertainty::ObservationFailed
        )
    );
    let later = list(&context, &cancel())?
        .into_iter()
        .find(|lane| lane.path == path)
        .ok_or("checkout")?
        .head;
    let holder = "refs/remotes/origin/other-5";
    fixture.run(&["update-ref", holder, &later.to_string()])?;
    let LandingAssessment::Proven(evidence) =
        removal_evidence(&context, pushed, &refs()?, &cancel())?
    else {
        return Err("a contained commit was not proven".into());
    };
    assert_eq!(
        evidence.source,
        provenant_records::custody::LandingSource::RetainedRef {
            reference: holder.into(),
            commit: later,
        }
    );
    Ok(())
}

#[test]
fn retirement_preserves_work_and_unknown_feeds_keep_the_candidate() -> Result<(), Box<dyn Error>> {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Class {
        Managed,
        Foreign,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Feed {
        Clear,
        CustodyUnknown,
        ForgeUnknown,
        ForgeOpen,
        RunUnknown,
        CensusUnknown,
        MovedAfterClose,
    }
    for class in [Class::Managed, Class::Foreign] {
        for feed in [
            Feed::Clear,
            Feed::CustodyUnknown,
            Feed::ForgeUnknown,
            Feed::ForgeOpen,
            Feed::RunUnknown,
            Feed::CensusUnknown,
            Feed::MovedAfterClose,
        ] {
            let fixture = Fixture::new()?;
            declare_forge_default(&fixture)?;
            let host = TestContext::new(&fixture)?;
            let mut context = host.context();
            let created = if class == Class::Managed {
                create(
                    &context,
                    WorktreeCreate {
                        branch: "idle-work".into(),
                        base: None,
                    },
                    &cancel(),
                )?
                .path
            } else {
                let path = fixture._temp.path().join("foreign-idle");
                fixture.run(&[
                    "worktree",
                    "add",
                    "-b",
                    "idle-work",
                    path.to_str().ok_or("path")?,
                ])?;
                path
            };
            fs::write(created.join("unique"), b"unsubsumed work")?;
            run_in_worktree(&fixture, &created, &["add", "unique"])?;
            run_in_worktree(&fixture, &created, &["commit", "-m", "unsubsumed work"])?;
            let owner = CollectorRetirementFixture::new(
                feed != Feed::CustodyUnknown,
                if feed == Feed::ForgeUnknown {
                    ForgeObservation::Unknown("offline fixture".into())
                } else if feed == Feed::ForgeOpen {
                    ForgeObservation::Open {
                        base: "main".into(),
                    }
                } else if feed == Feed::MovedAfterClose {
                    ForgeObservation::Closed {
                        head: fixture.head()?,
                    }
                } else {
                    ForgeObservation::Absent
                },
            );
            let unknown = UnknownWorkers;
            if feed == Feed::CensusUnknown {
                context.workers = &unknown;
            }
            let policy = WorktreeGcPolicy {
                upstream: None,
                upstream_reference: None,
                terminal: &|_| true,
                no_live_lanes: &|_| feed != Feed::RunUnknown,
                regenerable: &[],
                keep: &[],
                written_before_ns: i128::MAX,
                dry_run: false,
                include_foreign: true,
                retirement_port: Some(&owner),
                retirement_feeds: Some(&owner),
                mode: CollectionMode::Worktrees,
                proof: None,
                integration_patterns: &[],
                excluded_paths: &[],
            };
            let _ = collect(&context, &list(&context, &cancel())?, &policy, &cancel())?;
            assert!(branch_exists(&fixture, "idle-work"));
            assert_eq!(created.exists(), feed != Feed::Clear);
            let records = owner.records.borrow();
            if feed == Feed::Clear {
                assert_eq!(records.len(), 1);
                assert!(records[0].outcomes.iter().all(|outcome| matches!(
                    &outcome.state,
                    provenant_records::custody::RetirementStepState::Completed { .. }
                )));
                assert!(matches!(
                    &records[0].decision,
                    provenant_records::custody::RetirementDecision::RetireWorktree {
                        evidence: provenant_records::custody::RemovalEvidence::IdleRetirement { tip },
                        ..
                    } if *tip == records[0].expected_tip
                ));
            } else {
                assert!(records.is_empty());
            }
        }
    }
    Ok(())
}

/// A checkout that Provenant made for nobody in particular, such as a person's
/// own, goes only once nothing suggests that it is still in use.
#[test]
fn a_checkout_provenant_made_waits_for_quiet_and_for_its_pull_request() -> Result<(), Box<dyn Error>>
{
    // It has no commit of its own, so the default branch holds its head.
    made_checkout_goes_when(false, ForgeObservation::Absent, false, true)?;
    made_checkout_goes_when(false, ForgeObservation::Absent, true, false)?;
    made_checkout_goes_when(false, open_pull_request(), false, false)
}

#[test]
fn a_checkout_provenant_made_keeps_its_branch_when_only_the_remote_holds_its_work()
-> Result<(), Box<dyn Error>> {
    made_checkout_goes_when(true, ForgeObservation::Absent, false, true)?;
    made_checkout_goes_when(true, ForgeObservation::Absent, true, false)?;
    made_checkout_goes_when(true, open_pull_request(), false, false)?;
    let offline = ForgeObservation::Unknown("offline fixture".into());
    made_checkout_goes_when(true, offline, false, false)
}

/// Landing is what lets a branch go. The fetched default branch is a
/// remote-tracking ref, and proves it even when the forge does not answer.
#[test]
fn work_in_the_fetched_default_branch_has_landed_without_the_forge() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    declare_forge_default(&fixture)?;
    let host = TestContext::new(&fixture)?;
    let context = host.context();
    let made = create(
        &context,
        WorktreeCreate {
            branch: "merged".into(),
            base: None,
        },
        &cancel(),
    )?
    .path;
    fs::write(made.join("work"), "merged work")?;
    run_in_worktree(&fixture, &made, &["add", "work"])?;
    run_in_worktree(&fixture, &made, &["commit", "-m", "merged work"])?;
    fixture.run(&["update-ref", "refs/remotes/origin/main", "merged"])?;
    let lanes = list(&context, &cancel())?;
    let lane = lanes.iter().find(|lane| lane.path == made);
    let owner =
        CollectorRetirementFixture::new(true, ForgeObservation::Unknown("offline fixture".into()));
    let mut policy = foreign_policy(&owner);
    policy.include_foreign = false;
    policy.upstream = lane.map(|lane| lane.head);
    policy.upstream_reference = Some("refs/remotes/origin/main");
    let report = collect(&context, &lanes, &policy, &cancel())?;
    assert!(!made.exists(), "{:?}", report.candidates);
    Ok(())
}

fn open_pull_request() -> ForgeObservation {
    ForgeObservation::Open {
        base: "main".into(),
    }
}

/// `pushed` gives it a commit that only its branch and the remote copy hold.
/// `touched` gives it one recent file, deep in the tree.
fn made_checkout_goes_when(
    pushed: bool,
    forge: ForgeObservation,
    touched: bool,
    goes: bool,
) -> Result<(), Box<dyn Error>> {
    let case = format!("pushed: {pushed}, {forge:?}, touched: {touched}");
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    declare_forge_default(&fixture)?;
    fs::create_dir(fixture.root.join("nested"))?;
    fs::write(fixture.root.join("nested/tracked"), "committed")?;
    fixture.run(&["add", "nested"])?;
    fixture.run(&["commit", "-m", "track a file"])?;
    let host = TestContext::new(&fixture)?;
    let context = host.context();
    let made = create(
        &context,
        WorktreeCreate {
            branch: "mine".into(),
            base: None,
        },
        &cancel(),
    )?
    .path;
    if pushed {
        fs::write(made.join("nested/tracked"), "pushed work")?;
        run_in_worktree(&fixture, &made, &["commit", "-am", "pushed work"])?;
        fixture.run(&["update-ref", "refs/remotes/origin/mine", "mine"])?;
    }
    // Only a file deep in the tree is newer than the cutoff, so the branch,
    // HEAD and the index all look quiet.
    let now = std::time::SystemTime::now();
    let cutoff = now + std::time::Duration::from_secs(60);
    if touched {
        fs::File::open(made.join("nested/tracked"))?
            .set_modified(now + std::time::Duration::from_secs(120))?;
    }
    let owner = CollectorRetirementFixture::new(true, forge);
    let mut policy = foreign_policy(&owner);
    policy.include_foreign = false;
    policy.written_before_ns =
        i128::try_from(cutoff.duration_since(std::time::UNIX_EPOCH)?.as_nanos())?;
    let report = collect(&context, &list(&context, &cancel())?, &policy, &cancel())?;
    assert_eq!(!made.exists(), goes, "{case}: {:?}", report.candidates);
    if pushed {
        assert!(branch_exists(&fixture, "mine"), "{case}");
    }
    Ok(())
}

/// Where a checkout sits and what it is called say nothing about who made it.
#[test]
fn a_checkout_among_provenants_own_but_without_its_record_is_only_listed()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.run(&["branch", "-M", "main"])?;
    declare_forge_default(&fixture)?;
    let host = TestContext::new(&fixture)?;
    let context = host.context();
    let made = create(
        &context,
        WorktreeCreate {
            branch: "made".into(),
            base: None,
        },
        &cancel(),
    )?
    .path;
    let beside = made.with_file_name("beside");
    let path = beside.to_str().ok_or("path")?;
    fixture.run(&["worktree", "add", "-b", "beside", path])?;
    let owner = CollectorRetirementFixture::new(true, ForgeObservation::Absent);
    let mut policy = foreign_policy(&owner);
    policy.include_foreign = false;
    let report = collect(&context, &list(&context, &cancel())?, &policy, &cancel())?;
    assert!(!made.exists(), "{:?}", report.candidates);
    assert!(beside.exists(), "{:?}", report.candidates);
    Ok(())
}

#[test]
fn cleanup_respects_nested_roots_aliases_and_harness_locks() -> Result<(), Box<dyn Error>> {
    for shape in ["nested", "alias", "locked"] {
        let fixture = Fixture::new()?;
        let owner = TestContext::new(&fixture)?;
        let context = owner.context();
        let path = fixture._temp.path().join("outer");
        fixture.run(&[
            "worktree",
            "add",
            "-b",
            "outer",
            path.to_str().ok_or("path")?,
        ])?;
        if shape == "nested" {
            fixture.run(&[
                "worktree",
                "add",
                "--detach",
                path.join("inner").to_str().ok_or("path")?,
                "HEAD",
            ])?;
        }
        if shape == "locked" {
            fixture.run(&[
                "worktree",
                "lock",
                "--reason",
                "harness pid:12345",
                path.to_str().ok_or("path")?,
            ])?;
        }
        let mut lanes = list(&context, &cancel())?;
        if shape == "alias" {
            let alias = fixture._temp.path().join("alias");
            std::os::unix::fs::symlink(&path, &alias)?;
            for lane in lanes.iter_mut().filter(|lane| lane.path == path) {
                lane.path = alias.clone();
            }
        }
        let policy = WorktreeGcPolicy {
            upstream: None,
            upstream_reference: None,
            terminal: &|_| true,
            no_live_lanes: &|_| true,
            regenerable: &[],
            keep: &[],
            written_before_ns: i128::MAX,
            dry_run: false,
            include_foreign: true,
            retirement_port: None,
            retirement_feeds: None,
            mode: CollectionMode::Worktrees,
            proof: None,
            integration_patterns: &[],
            excluded_paths: &[],
        };
        let _ = collect(&context, &lanes, &policy, &cancel())?;
        assert!(path.is_dir());
        assert!(branch_exists(&fixture, "outer"));
    }
    Ok(())
}

#[test]
fn gc_keeps_submodules_and_removal_requires_clean_retained_heads_and_stores()
-> Result<(), Box<dyn Error>> {
    for case in [
        "retained",
        "detached_unpushed",
        "dirty",
        "store_inside_tree",
    ] {
        let fixture = Fixture::new()?;
        declare_forge_default(&fixture)?;
        let owner = TestContext::new(&fixture)?;
        let context = owner.context();
        // An owned lane, so only the submodule proof decides the outcome.
        let lane = gc_owned_lane(&owner, &context, "submodule-proof")?;
        let child = lane.path.join("sub");
        fs::create_dir(&child)?;
        let store = if case == "store_inside_tree" {
            child.join(".git")
        } else {
            context
                .repo
                .common_git_dir()
                .join("retained-submodule-fixture")
        };
        if case == "store_inside_tree" {
            fixture.run(&["-C", child.to_str().ok_or("path")?, "init", "-b", "main"])?;
        } else {
            fixture.run(&[
                "-C",
                child.to_str().ok_or("path")?,
                "init",
                "-b",
                "main",
                "--separate-git-dir",
                store.to_str().ok_or("path")?,
            ])?;
        }
        fs::write(child.join("file"), b"retained submodule")?;
        fixture.run(&["-C", child.to_str().ok_or("path")?, "add", "file"])?;
        fixture.run(&[
            "-C",
            child.to_str().ok_or("path")?,
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "user.name=fixture",
            "commit",
            "-m",
            "submodule",
        ])?;
        let head = fixture.run(&["-C", child.to_str().ok_or("path")?, "rev-parse", "HEAD"])?;
        let head = std::str::from_utf8(&head.stdout.bytes)?.trim();
        run_in_worktree(
            &fixture,
            &lane.path,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},sub"),
            ],
        )?;
        run_in_worktree(&fixture, &lane.path, &["commit", "-m", "gitlink"])?;
        fixture.run(&["merge", "--no-ff", "-m", "integrated", "submodule-proof"])?;
        if case == "detached_unpushed" {
            fixture.run(&["-C", child.to_str().ok_or("path")?, "checkout", "--detach"])?;
            fs::write(child.join("file"), b"unreferenced new work")?;
            fixture.run(&["-C", child.to_str().ok_or("path")?, "add", "file"])?;
            fixture.run(&[
                "-C",
                child.to_str().ok_or("path")?,
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "user.name=fixture",
                "commit",
                "-m",
                "unpushed detached work",
            ])?;
        }
        if case == "dirty" {
            fs::write(child.join("note"), b"untracked data")?;
        }
        let retirement = HostRetirementFixture::new(&owner)?;
        retirement.seed_lane(&context, &lane)?;
        let policy = WorktreeGcPolicy {
            mode: CollectionMode::Worktrees,
            proof: None,
            upstream: None,
            upstream_reference: None,
            terminal: &|_| true,
            no_live_lanes: &|_| true,
            regenerable: &[],
            keep: &[],
            written_before_ns: i128::MAX,
            dry_run: false,
            include_foreign: true,
            retirement_port: Some(&retirement),
            retirement_feeds: Some(&retirement),
            integration_patterns: &[],
            excluded_paths: &[],
        };
        let outcome = collect(
            &context,
            &list_for_gc(&context, &cancel())?,
            &policy,
            &cancel(),
        )?;
        assert!(lane.path.exists(), "{case}: {outcome:#?}");
        let entries = context.facts.fresh_inventory(&context, &cancel())?;
        let entry = entries
            .iter()
            .find(|entry| canonicalize(&entry.path).ok().as_ref() == Some(&lane.path))
            .ok_or("worktree vanished before removal")?;
        let removed = super::super::lifecycle::remove_tree_when_before_delete(
            &context,
            entry,
            entry.head.ok_or("head")?,
            &cancel(),
            &|_| Ok(()),
            Some(&Default::default()),
            false,
            |_, _, _| Ok(()),
        );
        assert_eq!(
            (removed.is_ok(), lane.path.exists()),
            (case == "retained", case != "retained"),
            "{case}: {:?}",
            removed.err()
        );
        assert!(store.is_dir());
    }
    Ok(())
}
