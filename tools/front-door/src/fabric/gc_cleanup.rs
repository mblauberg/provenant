//! Completion-triggered GC. Settlement makes one detached attempt to collect the
//! settled lane's worktree. Nothing beyond its settlement receipt is recorded
//! when that attempt misses: the `provenant gc` sweep runs the same owner-bound
//! collection for every settled lane whose receipt is not final.
use super::*;

/// The payload `provenant internal lane-cleanup` accepts.
fn request(
    settled: &provenant_run::HolderContext,
    delivery: Option<&provenant_run::WriterDeliveryReceipt>,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut request = settled.clone();
    request.launch = None;
    request.sealed = None;
    request.host_delivery = None;
    Ok(serde_json::to_string(&(request, delivery))?)
}

// The worktree harness takes the request instead of starting a detached
// process, both as libtest and when linked from the fixture-gated library.
#[cfg(any(test, feature = "fixture"))]
thread_local! {
    pub(crate) static SPAWNED: std::cell::RefCell<Result<Vec<String>, String>> =
        const { std::cell::RefCell::new(Ok(Vec::new())) };
}

/// Start one detached collection of the settled lane's worktree.
pub(crate) fn spawn(
    settled: &provenant_run::HolderContext,
    delivery: Option<&provenant_run::WriterDeliveryReceipt>,
) -> Result<(), Box<dyn std::error::Error>> {
    let request = request(settled, delivery)?;
    #[cfg(any(test, feature = "fixture"))]
    return SPAWNED.with_borrow_mut(|spawned| match spawned {
        Ok(spawned) => {
            spawned.push(request);
            Ok(())
        }
        Err(error) => Err(error.clone().into()),
    });
    #[cfg(not(any(test, feature = "fixture")))]
    {
        let argv = [
            std::env::current_exe()?.into_os_string(),
            "internal".into(),
            "lane-cleanup".into(),
            request.into(),
        ];
        provenant_os::exec::spawn_detached(&argv, &settled.roots.home)?;
        Ok(())
    }
}

pub(crate) fn run(
    request: &str,
    workers: &dyn WorkerObserver,
    measure_free_bytes: impl FnOnce(&Path) -> Result<u64, String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if provenant_cli::fabric::in_lane() {
        return Err("lane cleanup requires host custody".into());
    }
    let (settled, delivery): (
        provenant_run::HolderContext,
        Option<provenant_run::WriterDeliveryReceipt>,
    ) = serde_json::from_str(request)?;
    let mut inputs =
        provenant_core::RootInputs::new(settled.roots.home.clone(), settled.roots.checkout.clone());
    inputs.state_dir = Some(settled.roots.state_root.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    // The settled lane's own space returns before a host-wide sweep starts.
    // The checkpoint then censuses a worktree that is already gone, not one
    // about to disappear.
    let cancel = CancelToken::new();
    let collected = collect_owned_worktree(&settled, &roots, workers, delivery.as_ref(), &cancel);
    // Settlement is a natural checkpoint. Below gc.free_floor, start one
    // bounded sweep from the state root; no daemon or extra schedule needed.
    if let Err(error) = crate::gc_support::collect_below_floor(
        &settled.roots.state_root,
        &settled.roots.home,
        workers,
        measure_free_bytes,
    ) {
        provenant_records::warning::warn(
            provenant_records::warning::Warning::new(
                provenant_records::warning::GC_SCHEDULE_FAILED,
                format!("settlement free-floor sweep failed: {error}"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::GC_SCHEDULE_FAILED,
                ),
            )
            .once_per_change(),
        );
    }
    collected
}

/// Exact integration ref and pinned tip supplied by an applied GC sweep.
pub(crate) enum Collection {
    Settlement,
    Sweep {
        upstream: Option<(String, provenant_core::GitOid)>,
    },
}

#[derive(Default)]
pub(crate) struct UnsettledCollection {
    pub(crate) removed: Vec<PathBuf>,
    pub(crate) removals: Vec<provenant_records::custody::RemovalRecord>,
    pub(crate) interrupted_at: Option<PathBuf>,
    pub(crate) continuation: Option<String>,
}

fn landed_evidence(
    reference: String,
    commit: provenant_core::GitOid,
) -> provenant_records::custody::LandedEvidence {
    provenant_records::custody::LandedEvidence {
        predicate: provenant_records::custody::LandingPredicate::Landed,
        source: provenant_records::custody::LandingSource::IntegrationTarget { reference, commit },
    }
}

fn retained_ref_evidence(
    reference: String,
    commit: provenant_core::GitOid,
) -> provenant_records::custody::LandedEvidence {
    provenant_records::custody::LandedEvidence {
        predicate: provenant_records::custody::LandingPredicate::Subsumed,
        source: provenant_records::custody::LandingSource::RetainedRef { reference, commit },
    }
}

/// The typed name of a proof reference: a local branch or a remote-tracking ref.
fn proof_ref_name(reference: &str) -> Option<provenant_confinement::repo::GitRefName> {
    use provenant_confinement::repo::GitRefName;
    if let Some(branch) = reference.strip_prefix("refs/heads/") {
        return GitRefName::branch(branch).ok();
    }
    reference
        .strip_prefix("refs/remotes/")
        .and_then(|tracking| GitRefName::remote_tracking(tracking).ok())
}

fn is_integration_evidence(evidence: &provenant_records::custody::LandedEvidence) -> bool {
    matches!(
        (&evidence.predicate, &evidence.source),
        (
            provenant_records::custody::LandingPredicate::Landed,
            provenant_records::custody::LandingSource::IntegrationTarget { .. }
        )
    )
}

/// Subsumption retires the checkout, while integration evidence also permits
/// deleting its local branch. A retained delivery ref is not integration proof.
fn cleanup_decision(
    authority: provenant_core::ActorId,
    evidence: provenant_records::custody::LandedEvidence,
) -> provenant_records::custody::RetirementDecision {
    use provenant_records::custody::{RemovalEvidence, RetirementDecision};
    let remove_reference = is_integration_evidence(&evidence);
    let evidence = RemovalEvidence::Landing { evidence };
    if remove_reference {
        RetirementDecision::Discard {
            authority,
            evidence,
        }
    } else {
        RetirementDecision::RetireWorktree {
            authority,
            evidence,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "pruning receipt {retirement_id} has no custody retirement owner; run `provenant gc --apply` to retire the orphaned receipt without certifying removal"
)]
struct MissingRetirementOwner {
    retirement_id: String,
}

/// An absent checkout is not removal evidence. Retire only the orphaned
/// operation receipt, leaving its branch to the normal evidence-based sweep.
fn retire_orphaned_receipt(
    receipt: &mut serde_json::Value,
    error: &MissingRetirementOwner,
    project: provenant_core::ProjectId,
    path: &Path,
) -> Result<Vec<provenant_records::custody::RemovalRecord>, Box<dyn std::error::Error>> {
    let tip = serde_json::from_value(receipt["retirement_tip"].clone())?;
    let mut removal = kept_unproven_worktree(project, path, tip);
    removal.outcome = provenant_records::custody::RemovalOutcome::Kept {
        cause: provenant_records::custody::RemovalUncertainty::CustodyUnknown,
    };
    receipt["state"] = serde_json::json!("retained");
    receipt["cause"] = serde_json::json!("missing_retirement_owner");
    receipt["recovery"] = serde_json::json!("orphaned_receipt_retired");
    receipt["cleanup_complete"] = serde_json::json!(true);
    receipt["cleanup_warning"] = serde_json::json!(error.to_string());
    receipt["removal_records"] = serde_json::to_value([&removal])?;
    if let Some(object) = receipt.as_object_mut() {
        object.remove("retryable");
        object.remove("recovered_from_intent");
    }
    Ok(vec![removal])
}

fn delivered_removal_evidence(
    request: Option<&provenant_records::run::WriterDeliveryRequest>,
    receipt: Option<&provenant_run::WriterDeliveryReceipt>,
    reference: &str,
    head: provenant_core::GitOid,
    pinned: provenant_core::GitOid,
) -> provenant_records::custody::LandedEvidence {
    let integration_matches = request.zip(receipt).is_some_and(|(request, receipt)| {
        use provenant_records::run::{DeliveryMode, WriterDeliveryState};
        if !matches!(request.mode, DeliveryMode::Integrate(_)) {
            return false;
        }
        if !matches!(receipt.state, WriterDeliveryState::Delivered { .. })
            || receipt.head != Some(head)
            || receipt.remote != request.remote
            || receipt.branch != request.branch
        {
            return false;
        }
        let Ok(Some(destination)) = provenant_run::HostDeliveryContext::destination_for_remote(
            request.mode.clone(),
            &request.branch,
            request.remote.remote_name().cloned(),
        ) else {
            return false;
        };
        let branch = destination.branch;
        let target_ref = format!("refs/heads/{branch}");
        let expected_reference = match destination.remote.as_str() {
            None => target_ref.clone(),
            Some(remote) => format!("refs/remotes/{remote}/{branch}"),
        };
        request.remote == destination.remote
            && request.branch == branch
            && reference == expected_reference
            && receipt.integration.as_ref().is_some_and(|integration| {
                integration.remote == destination.remote && integration.target == target_ref
            })
    });
    if integration_matches {
        landed_evidence(reference.to_owned(), pinned)
    } else {
        retained_ref_evidence(reference.to_owned(), pinned)
    }
}

fn kept_unproven_worktree(
    project: provenant_core::ProjectId,
    path: &Path,
    tip: provenant_core::GitOid,
) -> provenant_records::custody::RemovalRecord {
    provenant_records::custody::RemovalRecord {
        project,
        subject: provenant_records::custody::Subject::new(
            provenant_records::custody::SubjectKind::Path,
            path.to_string_lossy(),
        ),
        tip,
        outcome: provenant_records::custody::RemovalOutcome::Kept {
            cause: provenant_records::custody::RemovalUncertainty::UnprovenLanding,
        },
    }
}

/// Settlement steps mix custody, Git and receipt errors. Keep the worktree
/// classification the receipt reads; carry anything else as its message.
fn settlement_error(error: Box<dyn std::error::Error>) -> crate::worktrees::Error {
    match error.downcast::<crate::worktrees::Error>() {
        Ok(error) => *error,
        Err(error) => match error.downcast::<provenant_confinement::worktrees::WorktreeError>() {
            Ok(error) => crate::worktrees::Error::Worktree(*error),
            Err(error) => crate::worktrees::Error::Settlement(error.to_string()),
        },
    }
}

/// Resume from the existing operation receipt by following its durable owner.
/// The receipt only locates the retirement; only that record projects removals.
fn retirement_records_for_receipt(
    context: &provenant_confinement::worktrees::WorktreeContext<'_>,
    port: &dyn provenant_confinement::worktrees::RetirementPort,
    feeds: &dyn provenant_confinement::worktrees::RetirementFeeds,
    project: provenant_core::ProjectId,
    path: &Path,
    receipt: &serde_json::Value,
    cancel: &provenant_core::CancelToken,
) -> Result<Vec<provenant_records::custody::RemovalRecord>, Box<dyn std::error::Error>> {
    use provenant_records::custody::{Subject, SubjectKind};
    let id = receipt["retirement_id"]
        .as_str()
        .ok_or("pruning receipt has no retirement id")?;
    let subject: Subject = serde_json::from_value(
        receipt
            .get("retirement_subject")
            .cloned()
            .ok_or("pruning receipt has no retirement subject")?,
    )?;
    let expected_tip: provenant_core::GitOid = serde_json::from_value(
        receipt
            .get("retirement_tip")
            .cloned()
            .ok_or("pruning receipt has no expected tip")?,
    )?;
    if context.binding.project_id() != project || subject.kind != SubjectKind::Ref {
        return Err("pruning receipt has an invalid reference anchor".into());
    }
    let Some(mut retirement) = port.retirement_for_subject(project, &subject)? else {
        return Err(MissingRetirementOwner {
            retirement_id: id.to_owned(),
        }
        .into());
    };
    let worktree = retirement
        .related_subjects
        .iter()
        .find(|related| {
            related.kind == SubjectKind::Worktree
                && related.worktree_path().as_deref() == Some(path)
        })
        .cloned()
        .ok_or("durable retirement has no matching worktree incarnation")?;
    if retirement.id != id
        || retirement.project != project
        || retirement.subject != subject
        || retirement.reference.custody_subject()? != subject
        || retirement.expected_tip != expected_tip
        || !retirement.related_subjects.contains(&worktree)
        || !retirement.owns_subject(&worktree)
        || !retirement.valid_evidence()
    {
        return Err("pruning receipt does not match its durable retirement".into());
    }
    let _ =
        provenant_confinement::worktrees::resume_pending_retirements(context, port, feeds, cancel)?;
    retirement = port
        .retirement_for_subject(project, &subject)?
        .ok_or_else(|| MissingRetirementOwner {
            retirement_id: id.to_owned(),
        })?;
    if retirement.id != id
        || !retirement.related_subjects.contains(&worktree)
        || retirement.outcomes.iter().any(|outcome| {
            !matches!(
                &outcome.state,
                provenant_records::custody::RetirementStepState::Completed { .. }
            )
        })
    {
        return Err("durable retirement still has an unfinished linked step".into());
    }
    Ok(retirement.removals())
}

// This targeted post-settlement operation owns its real-time ceiling.
#[allow(clippy::disallowed_methods)]
fn release_settled_cache(
    settled: &provenant_run::HolderContext,
    roots: &provenant_core::Roots,
    workers: &dyn WorkerObserver,
    cancel: &CancelToken,
) -> Result<(), Box<dyn std::error::Error>> {
    use provenant_confinement::worktrees;
    let clock = SystemClock;
    let call = provenant_run::Request {
        clock: &clock,
        cancel,
    };
    let execution = provenant_run::ExecutionContext {
        state_root: roots.state.clone(),
        project_id: settled.project_id,
        actor_id: settled.actor_id,
        read_prompts: false,
    };
    let store = provenant_run::RunStore::open(&execution, &call)?
        .with_writer_registry(roots.state.as_path());
    let record = store.record(settled.attempt_id, &call)?;
    if !matches!(record.state, provenant_run::AttemptState::Terminal { .. }) {
        return Ok(());
    }
    let Some(writer) = store.request(record.attempt_id, &call)?.task.writer else {
        return Ok(());
    };
    // Private output belongs to a settled lane, not to the lifetime of its
    // worktree. A continuation can recreate it; shared download links are
    // unlinked without traversing their targets. Busy/unknown is retried by GC.
    let cache_started = std::time::Instant::now();
    let keep_cache_going =
        || !cancel.is_cancelled() && cache_started.elapsed() < std::time::Duration::from_secs(5);
    if let Err(error) = crate::worktrees::with_context_mode_cancel(
        roots,
        &settled.roots.home,
        &writer.project,
        std::time::Duration::from_secs(5),
        workers,
        store.repo_facts(),
        false,
        cancel,
        |context, _| {
            provenant_confinement::cache::gc_worktree_cargo_caches_with_writer_guard(
                &settled.roots.home,
                &provenant_confinement::cache::CacheGcPolicy {
                    idle_before_ns: Some(i128::MAX),
                    project_owners: [writer.worktree.clone()].into(),
                    selected_only: true,
                    ..Default::default()
                },
                |path| {
                    let guard = worktrees::cache_writer_guard(context.project_state, path)?;
                    let state = crate::gc_support::lane_states(roots, settled.project_id, cancel)
                        .map_err(|error| {
                        worktrees::Occupancy::custody_unknown(path.to_owned(), error.to_string())
                    })?;
                    if state.get(path) != Some(&true) || !state.no_live_lanes(path) {
                        return Err(worktrees::Occupancy::custody_unknown(
                            path.to_owned(),
                            "settlement custody is not free",
                        ));
                    }
                    Ok(Some(guard))
                },
                &provenant_confinement::cache::CacheGcScan {
                    keep_going: Some(&keep_cache_going),
                    ..Default::default()
                },
            )
            .map_err(|error| crate::worktrees::Error::Permissions(*error.source))
        },
    ) {
        provenant_records::warning::warn(
            provenant_records::warning::Warning::new(
                provenant_records::warning::PRIVATE_CACHE_RELEASE_FAILED,
                format!(
                    "private cache release for {}: {error}",
                    writer.worktree.display()
                ),
                provenant_records::warning::detected_source(
                    provenant_records::warning::PRIVATE_CACHE_RELEASE_FAILED,
                ),
            )
            .subject(writer.worktree.display().to_string()),
        );
    }
    Ok(())
}

pub(crate) fn collect_owned_worktree(
    settled: &provenant_run::HolderContext,
    roots: &provenant_core::Roots,
    workers: &dyn WorkerObserver,
    delivery_override: Option<&provenant_run::WriterDeliveryReceipt>,
    cancel: &CancelToken,
) -> Result<(), Box<dyn std::error::Error>> {
    for class in
        provenant_config::retention_schedule(provenant_config::RetentionTrigger::Settlement)
    {
        match class.class {
            provenant_config::RetentionKind::LaneCargoCaches => {
                release_settled_cache(settled, roots, workers, cancel)?
            }
            provenant_config::RetentionKind::GitWorktrees => collect_owned_worktree_with(
                settled,
                roots,
                workers,
                delivery_override,
                Collection::Settlement,
                None,
                cancel,
            )?,
            _ => {} // Other classes are owned by RunStore's terminal transaction.
        }
    }
    Ok(())
}

/// The sweep's half of completion cleanup. Settlement makes one detached
/// attempt and leaves a receipt that is not final until it succeeds. The
/// applied sweep records exact removal evidence in the same receipt before
/// mutation, then lifts confirmed removals into its report.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_unsettled(
    roots: &provenant_core::Roots,
    home: &Path,
    checkout: &Path,
    project_id: provenant_core::ProjectId,
    upstream: Option<(String, provenant_core::GitOid)>,
    workers: &dyn WorkerObserver,
    cancel: &CancelToken,
    resume: Option<&str>,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<UnsettledCollection, Box<dyn std::error::Error>> {
    let clock = SystemClock;
    let call = provenant_run::Request {
        clock: &clock,
        cancel,
    };
    let context = provenant_run::ExecutionContext {
        state_root: roots.state.clone(),
        project_id,
        actor_id: provenant_core::ActorId::from_bytes([0; 16]),
        read_prompts: false,
    };
    let mut collection = UnsettledCollection::default();
    let mut query = provenant_run::LaneQuery {
        targets: Vec::new(),
        all: true,
        limit: 100,
        after: resume
            .and_then(|value| value.strip_prefix("settled-run-after:"))
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        newest_first: false,
        owner: None,
        unseen_after: None,
    };
    loop {
        if cancel.is_cancelled() || should_stop() {
            return Ok(UnsettledCollection {
                continuation: Some(format!("settled-run-after:{}", query.after)),
                ..collection
            });
        }
        let Some(store) = provenant_run::RunStore::open_disk_read_only(&context, &call)? else {
            return Ok(collection);
        };
        let page = store.lanes(&query, &call)?;
        let next = page.next;
        let mut pending = Vec::new();
        for attempt in page.lanes {
            if cancel.is_cancelled() || should_stop() {
                return Ok(UnsettledCollection {
                    continuation: Some(format!("settled-run-after:{}", query.after)),
                    ..collection
                });
            }
            if attempt.superseded_by.is_some()
                || !matches!(attempt.state, provenant_run::AttemptState::Terminal { .. })
            {
                continue;
            }
            let Some(writer) = store.request(attempt.attempt_id, &call)?.task.writer else {
                continue;
            };
            let receipt = store.worktree_settlement(attempt.attempt_id, &call)?;
            let exists = std::fs::symlink_metadata(&writer.worktree).is_ok();
            let recovering_prune = receipt
                .as_ref()
                .is_some_and(|receipt| receipt["state"] == "pruning");
            if !exists && !recovering_prune {
                continue;
            }
            let unsettled = receipt.is_some_and(|receipt| {
                receipt["cleanup_deferred"] == true
                    || receipt["retryable"] == true
                    || receipt["state"] == "pruning"
            });
            if unsettled {
                let actor_id = store.attempt_operation(attempt.attempt_id, &call)?.actor_id;
                pending.push((attempt.attempt_id, actor_id, writer.worktree));
            }
        }
        drop(store);
        for (attempt_id, actor_id, worktree) in pending {
            if cancel.is_cancelled() || should_stop() {
                return Ok(UnsettledCollection {
                    continuation: Some(format!("settled-run-after:{}", query.after)),
                    ..collection
                });
            }
            let settled = provenant_run::HolderContext {
                schema_version: 1,
                roots: provenant_run::RootSeed {
                    home: home.to_path_buf(),
                    checkout: checkout.to_path_buf(),
                    state_root: roots.state.as_path().to_path_buf(),
                },
                project_id,
                actor_id,
                attempt_id,
                host_delivery: None,
                launch: None,
                sealed: None,
            };
            // A miss keeps its receipt for the next sweep; carry on with the rest.
            let collected = collect_owned_worktree_with(
                &settled,
                roots,
                workers,
                None,
                Collection::Sweep {
                    upstream: upstream.clone(),
                },
                Some(&mut collection.removals),
                cancel,
            );
            if let Err(error) = collected {
                provenant_records::warning::warn(
                    provenant_records::warning::Warning::new(
                        provenant_records::warning::SETTLED_LANE_COLLECTION_FAILED,
                        format!(
                            "settled lane collection failed for {}: {error}",
                            worktree.display()
                        ),
                        provenant_records::warning::detected_source(
                            provenant_records::warning::SETTLED_LANE_COLLECTION_FAILED,
                        ),
                    )
                    .subject(worktree.display().to_string()),
                );
            }
            if cancel.is_cancelled() || should_stop() {
                collection.interrupted_at = Some(worktree.clone());
                collection.continuation = Some(format!("settled-run-after:{}", query.after));
                return Ok(collection);
            }
            if std::fs::symlink_metadata(&worktree).is_err() {
                collection.removed.push(worktree);
            }
        }
        match next {
            Some(next) => query.after = next,
            None => break,
        }
    }
    Ok(collection)
}

fn collect_owned_worktree_with(
    settled: &provenant_run::HolderContext,
    roots: &provenant_core::Roots,
    workers: &dyn WorkerObserver,
    delivery_override: Option<&provenant_run::WriterDeliveryReceipt>,
    collection: Collection,
    mut removal_records: Option<&mut Vec<provenant_records::custody::RemovalRecord>>,
    cancel: &CancelToken,
) -> Result<(), Box<dyn std::error::Error>> {
    use provenant_confinement::worktrees::{self, WorktreeGcPolicy, WorktreeOrigin};
    let clock = SystemClock;
    let call = provenant_run::Request {
        clock: &clock,
        cancel,
    };
    let context = provenant_run::ExecutionContext {
        state_root: roots.state.clone(),
        project_id: settled.project_id,
        actor_id: settled.actor_id,
        read_prompts: true,
    };
    let store =
        provenant_run::RunStore::open(&context, &call)?.with_writer_registry(roots.state.as_path());
    let record = store.record(settled.attempt_id, &call)?;
    if !matches!(record.state, provenant_run::AttemptState::Terminal { .. }) {
        record_worktree_settlement(
            &store,
            record.attempt_id,
            &serde_json::json!({
                "schema_version":1, "state":"retained", "reason":"attempt is not terminal", "retryable":true
            }),
        )?;
        return Ok(());
    }
    let task = store.request(record.attempt_id, &call)?.task;
    let Some(writer) = task.writer else {
        record_worktree_settlement(
            &store,
            record.attempt_id,
            &serde_json::json!({
                "schema_version":1, "state":"retained", "reason":"task has no writer"
            }),
        )?;
        return Ok(());
    };
    let authority =
        provenant_cli::fabric::Context::open(roots.clone(), &settled.roots.home, &writer.project)?;
    if authority.identity.project != settled.project_id {
        return Err("worktree retirement project identity changed".into());
    }
    let chair = provenant_cli::fabric::current_chair(&authority)?;
    let retirement = crate::custody::RetirementWriter::open(
        roots,
        settled.project_id,
        chair.clone(),
        &clock,
        cancel,
    )?;
    // Recover an interrupted prune before classifying an absent worktree.
    let prior = store.worktree_settlement(record.attempt_id, &call)?;
    if replay_worktree_settlement(prior.as_ref(), &writer.worktree)?.is_none() {
        match std::fs::symlink_metadata(&writer.worktree) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                record_worktree_settlement(
                    &store,
                    record.attempt_id,
                    &serde_json::json!({
                        "schema_version":1, "state":"retained", "worktree":writer.worktree,
                        "reason":"worktree already removed"
                    }),
                )?;
                return Ok(());
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    if task.deliver.is_none()
        && delivery_override.is_none()
        && record.delivery.is_none()
        && store.delivered(record.attempt_id, &call)?.is_none()
    {
        let operation = store
            .attempt_operation(record.attempt_id, &call)?
            .operation_id;
        let graph_member =
            matching_graph_hint(&roots.state, settled.project_id, &record, &operation).is_some();
        // An unmatched graph operation retains custody without scanning other graphs.
        if graph_member || operation.as_str().starts_with("graph-") {
            let reason = if graph_member {
                "graph writer worktree retained for continuation, later rounds and explicit delivery"
            } else {
                "graph custody could not be read; worktree retained for explicit delivery"
            };
            record_worktree_settlement(
                &store,
                record.attempt_id,
                &serde_json::json!({"schema_version":1,"state":"retained","worktree":writer.worktree,"reason":reason}),
            )?;
            return Ok(());
        }
    }
    let facts = store.repo_facts();
    // Refresh before item custody and before the prune budget starts.
    // Explicit worktrees have no owner record, so use their verified HEAD.
    let mut tracking_ref_warning = None;
    let mut lane_owned = false;
    let _ = crate::worktrees::with_context_mode_cancel(
        roots,
        &settled.roots.home,
        &writer.project,
        std::time::Duration::from_secs(15),
        workers,
        facts,
        false,
        cancel,
        |context, _| {
            use std::io::Read;
            let tree = provenant_confinement::verify_worktree(context.repo, &writer.worktree)
                .map_err(worktrees::WorktreeError::from)?;
            let owner = worktrees::load_owner(&tree)?;
            lane_owned = owner
                .as_ref()
                .is_some_and(|owner| owner.origin == WorktreeOrigin::Lane);
            let branch = if let Some(owner) = owner {
                Some(owner.branch)
            } else {
                let mut head = Vec::new();
                tree.repo()
                    .private_dir()
                    .open_read(std::ffi::OsStr::new("HEAD"))?
                    .take(4097)
                    .read_to_end(&mut head)
                    .map_err(|_| worktrees::WorktreeError::InvalidOutput)?;
                if head.len() > 4096 {
                    None
                } else {
                    std::str::from_utf8(&head)
                        .ok()
                        .and_then(|head| head.trim().strip_prefix("ref: refs/heads/"))
                        .map(str::to_owned)
                }
            };
            if let Some(branch) = branch
                && let Err(error) = crate::gc_support::refresh_writer_tracking_ref(context, &branch)
            {
                tracking_ref_warning = Some(error.to_string());
            }
            Ok(())
        },
    );
    if !lane_owned {
        tracking_ref_warning = None;
    }
    let sweep_upstream = match &collection {
        Collection::Sweep { upstream } => upstream.as_ref(),
        Collection::Settlement => None,
    };
    let mut replayed = replay_worktree_settlement(
        store
            .worktree_settlement(record.attempt_id, &call)?
            .as_ref(),
        &writer.worktree,
    )?;
    let pickup = store.delivered(record.attempt_id, &call)?;
    let delivery_request = pickup
        .as_ref()
        .map(|(request, _)| request)
        .or(task.deliver.as_ref());
    let delivery = delivery_override
        .or(pickup.as_ref().map(|(_, receipt)| receipt))
        .or(record.delivery.as_ref());
    let retention_reason =
        settlement_retention_reason(&record.state, task.deliver.is_some(), delivery);
    let mut pruning_intent = replayed.clone();
    let collection_error = std::cell::RefCell::new(None::<String>);
    let final_reason = std::cell::Cell::new(retention_reason);
    let retention_owner =
        crate::retention_owner::Owner::new(roots, &settled.roots.home, &writer.project);
    let result = (|| -> Result<_, Box<dyn std::error::Error>> {
        let config = provenant_cli::config_reads::read_for(roots, "gc")?;
        let settings = config
            .gc
            .projects
            .get(&settled.project_id.to_string())
            .cloned()
            .unwrap_or_default();
        Ok(crate::worktrees::with_context_mode_cancel(
            roots,
            &settled.roots.home,
            &writer.project,
            std::time::Duration::from_secs(120),
            workers,
            facts,
            false,
            cancel,
            |context, cancel| {
                (|| -> Result<_, Box<dyn std::error::Error>> {
                if let Some(replayed_receipt) = replayed.as_mut() {
                    if replayed_receipt["state"] == "pruned"
                        || (replayed_receipt["state"] == "pruning"
                            && replayed_receipt["recovered_from_intent"] == true)
                    {
                        if replayed_receipt["schema_version"] != 2 {
                            return Err(
                                "pruning receipt has an unsupported retirement schema".into()
                            );
                        }
                        let confirmed = retirement_records_for_receipt(
                            context,
                            &retirement,
                            &retention_owner,
                            settled.project_id,
                            &writer.worktree,
                            replayed_receipt,
                            cancel,
                        );
                        let confirmed = match confirmed {
                            Ok(confirmed) => confirmed,
                            Err(error) => {
                                if let Some(missing) = error.downcast_ref::<MissingRetirementOwner>() {
                                    let kept = retire_orphaned_receipt(
                                        replayed_receipt, missing, settled.project_id, &writer.worktree,
                                    )?;
                                    if let Some(records) = removal_records.as_deref_mut() {
                                        records.extend(kept);
                                    }
                                    return Ok(None);
                                }
                                return Err(error);
                            }
                        };
                        if let Some(records) = removal_records.as_deref_mut() {
                            records.extend(confirmed.iter().cloned());
                        }
                        replayed_receipt["removal_records"] = serde_json::to_value(&confirmed)?;
                        replayed_receipt["state"] = serde_json::json!("pruned");
                        if let Some(object) = replayed_receipt.as_object_mut() {
                            object.remove("retryable");
                        }
                        if let Some(object) = replayed_receipt.as_object_mut() {
                            object.remove("recovered_from_intent");
                        }
                    }
                    return Ok(None);
                }
                let tree = provenant_confinement::verify_worktree(context.repo, &writer.worktree)
                    .map_err(worktrees::WorktreeError::from)?;
                let Some(owner) = worktrees::load_owner(&tree)? else {
                    return Ok(None);
                };
                // Resumed attempts share the original owner's lane. Apply the
                // continuation proof before pruning against that owner's ID.
                if owner.origin == WorktreeOrigin::Lane
                    && store
                        .check_continuation_writer(record.attempt_id, &call)
                        .map_err(|_| worktrees::WorktreeError::UnknownWriter)?
                        != Some(owner.clone())
                {
                    return Err(worktrees::WorktreeError::UnknownWriter.into());
                }
                if owner.origin != WorktreeOrigin::Lane {
                    return Ok(None);
                }
                let owner_attempt = owner
                    .attempt_id
                    .ok_or(worktrees::WorktreeError::UnknownWriter)?;
                let states = || {
                    crate::gc_support::lane_states(
                        roots,
                        settled.project_id,
                        cancel,
                    )
                    .ok()
                };
                let terminal = |path: &Path| {
                    states().as_ref().and_then(|snapshot| snapshot.get(path)) == Some(&true)
                };
                let no_live =
                    |path: &Path| states().is_some_and(|snapshot| snapshot.no_live_lanes(path));
                let output_policy = WorktreeGcPolicy {
                    upstream: None,
                    mode: worktrees::CollectionMode::Outputs,
                    proof: None,
                    upstream_reference: None,
                    terminal: &terminal,
                    no_live_lanes: &no_live,
                    regenerable: &settings.regenerable,
                    keep: &settings.keep,
                    written_before_ns: i128::MAX,
                    include_foreign: false,
                    retirement_port: None,
                    retirement_feeds: None,
                    integration_patterns: &[],
                    excluded_paths: &settings.keep_paths,
                    dry_run: false,
                };
                // A failed pre-prune step must not replace a retained lane's
                // real reason, so record it and carry on.
                let pre_prune = |_evidence: &provenant_records::custody::LandedEvidence| -> Result<(), Box<dyn std::error::Error>> {
                    let lane = worktrees::list_for_gc_matching(context, cancel, |path, _| {
                        path == writer.worktree
                    })?
                    .into_iter()
                    .find(|lane| lane.path == writer.worktree)
                    .ok_or(worktrees::WorktreeError::NotFound)?;
                    if !lane.occupancy.is_available()
                        || !terminal(&writer.worktree)
                        || !no_live(&writer.worktree)
                    {
                        return Err("completion cleanup awaits free terminal writer custody".into());
                    }
                    let output = worktrees::collect(
                        context,
                        std::slice::from_ref(&lane),
                        &output_policy,
                        cancel,
                    )?;
                    if output
                        .output
                        .iter()
                        .chain(&output.idle_output)
                        .any(|entry| !entry.removed)
                    {
                        return Err(
                            "completion output cleanup failed; the next gc sweep retries it".into(),
                        );
                    }
                    Ok(())
                };
                let delivered_ref = delivery
                    .filter(|receipt| {
                        matches!(
                            receipt.state,
                            provenant_run::WriterDeliveryState::Delivered { .. }
                        )
                    })
                    .map(|receipt| match receipt.remote.as_str() {
                        None => format!("refs/heads/{}", receipt.branch),
                        Some(remote) => format!("refs/remotes/{remote}/{}", receipt.branch),
                    });
                let Some(head) = record.head.or_else(|| {
                    (record.provider_launched == Some(false))
                        .then(|| owner.base.parse().ok())
                        .flatten()
                }) else {
                    return Err(worktrees::WorktreeError::InvalidOutput.into());
                };
                let has_delivered_ref = delivered_ref.is_some();
                let (proof_reference, pinned) = match (delivered_ref, sweep_upstream) {
                    (Some(reference), _) => {
                        let pinned = worktrees::resolve_base(context, &reference, cancel)?;
                        (reference, pinned)
                    }
                    (None, Some((reference, fetched))) => (reference.clone(), *fetched),
                    (None, None) => {
                        if let Some(records) = removal_records.as_deref_mut() {
                            records.push(kept_unproven_worktree(
                                settled.project_id,
                                &writer.worktree,
                                head,
                            ));
                        }
                        return Err("no exact ref is available for removal evidence".into());
                    }
                };
                let evidence = if has_delivered_ref {
                    delivered_removal_evidence(
                        delivery_request,
                        delivery,
                        &proof_reference,
                        head,
                        pinned,
                    )
                } else {
                    landed_evidence(proof_reference.clone(), pinned)
                };
                if let Err(error) = pre_prune(&evidence) {
                    *collection_error.borrow_mut() = Some(error.to_string());
                }
                if retention_reason.is_some() {
                    return Ok(None);
                }
                let target = worktrees::LandingTarget {
                    reference: Some(
                        proof_ref_name(&proof_reference)
                            .ok_or(worktrees::WorktreeError::InvalidRequest)?,
                    ),
                    tip: pinned,
                };
                if delivery.is_none()
                    && delivery_request.is_none()
                    && !worktrees::landing_in_repo(context, head, &target, &[], cancel)?.is_landed()
                {
                    final_reason.set(Some("not landed on base and no delivery requested"));
                    return Ok(None);
                }
                let policy = WorktreeGcPolicy {
                    proof: Some(&evidence),
                    // Retained lane refs prove subsumption, but only an exact
                    // integration target permits deleting the local branch.
                    upstream: delivery_request
                        .filter(|request| {
                            matches!(
                                request.mode,
                                provenant_records::run::DeliveryMode::Integrate(_)
                            )
                        })
                        .filter(|_| is_integration_evidence(&evidence))
                        .map(|_| pinned),
                    ..output_policy
                };
                let branch = provenant_confinement::repo::GitRefName::branch(&owner.branch)
                    .map_err(|_| worktrees::WorktreeError::InvalidRequest)?;
                let decision = cleanup_decision(chair.actor, evidence.clone());
                let (outcome, updated_retirement) = worktrees::prune_owned(
                    context,
                    &writer.worktree,
                    owner_attempt,
                    head,
                    pinned,
                    &policy,
                    &retirement,
                    decision,
                    |retirement_record| {
                        let mut intent = serde_json::json!({
                            "schema_version":2,
                            "state":"pruning",
                            "worktree":writer.worktree,
                            "branch":branch.as_str(),
                            "retirement_id":retirement_record.id,
                            "retirement_subject":retirement_record.subject,
                            "retirement_tip":retirement_record.expected_tip
                        });
                        if let Some(warning) = tracking_ref_warning.as_ref() {
                            intent["tracking_ref_warning"] = serde_json::json!(warning);
                        }
                        record_worktree_settlement(&store, record.attempt_id, &intent)
                            .map_err(|_| worktrees::WorktreeError::RegistrationUnconfirmed)?;
                        pruning_intent = Some(intent);
                        Ok(())
                    },
                    cancel,
                )?;
                let receipt_id = pruning_intent
                    .as_ref()
                    .and_then(|intent| intent["retirement_id"].as_str())
                    .ok_or(worktrees::WorktreeError::RegistrationUnconfirmed)?;
                if updated_retirement.id != receipt_id {
                    return Err(worktrees::WorktreeError::IdentityChanged.into());
                }
                let intent = pruning_intent
                    .as_ref()
                    .ok_or("pruned worktree is missing its retirement receipt")?;
                let records = retirement_records_for_receipt(
                    context,
                    &retirement,
                    &retention_owner,
                    settled.project_id,
                    &writer.worktree,
                    intent,
                    cancel,
                )?;
                Ok(Some((outcome, records)))
                })()
                .map_err(settlement_error)
            },
        )?)
    })();
    let mut receipt = if let Some(mut receipt) = replayed {
        if receipt["state"] == "pruning" {
            receipt["retryable"] = serde_json::json!(true);
            if let Err(error) = &result {
                receipt["cleanup_warning"] = serde_json::json!(error.to_string());
            }
        }
        receipt
    } else {
        match result {
            Ok(None) => {
                let reason = match final_reason.get() {
                    Some(reason) => reason,
                    None => {
                        record_worktree_settlement(
                            &store,
                            record.attempt_id,
                            &serde_json::json!({
                                "schema_version":1, "state":"retained", "worktree":writer.worktree,
                                "reason":"worktree is not a Provenant-created lane", "cleanup_complete":true
                            }),
                        )?;
                        return Ok(());
                    }
                };
                let warning = collection_error.take();
                serde_json::json!({"schema_version":1, "state":"retained", "worktree":writer.worktree, "reason":reason, "cleanup_complete":true, "cleanup_warning":warning})
            }
            Ok(Some((result, records))) => {
                let artefacts = worktrees::ArtefactOutcome::from_remove(&result);
                let intent = pruning_intent
                    .as_ref()
                    .ok_or("pruned worktree is missing its retirement receipt")?;
                let retirement_id = intent["retirement_id"]
                    .as_str()
                    .ok_or("pruned worktree has no canonical retirement id")?;
                if let Some(sink) = removal_records.as_deref_mut() {
                    sink.extend(records.iter().cloned());
                }
                let receipt = serde_json::json!({"schema_version":2, "state":"pruned", "worktree": writer.worktree, "result":result, "artefacts":artefacts, "removal_records":records, "retirement_id":retirement_id});
                receipt
            }
            Err(error) => {
                if let Some(mut pruned) =
                    replay_worktree_settlement(pruning_intent.as_ref(), &writer.worktree)?
                {
                    pruned["state"] = serde_json::json!("pruning");
                    pruned["retryable"] = serde_json::json!(true);
                    pruned["cleanup_warning"] = serde_json::json!(error.to_string());
                    pruned
                } else {
                    let final_error = error.downcast_ref::<crate::worktrees::Error>().and_then(
                        |error| match error {
                            crate::worktrees::Error::Worktree(
                                worktrees::WorktreeError::Dirty(_)
                                | worktrees::WorktreeError::IgnoredPaths(_),
                            ) => Some("dirty worktree retained"),
                            crate::worktrees::Error::Worktree(
                                worktrees::WorktreeError::NotFound,
                            ) => Some("worktree already removed"),
                            _ => None,
                        },
                    );
                    let reason = final_reason.get().or(final_error);
                    serde_json::json!({"schema_version":1, "state":"retained", "worktree": writer.worktree, "reason":reason.map(str::to_owned).unwrap_or_else(|| error.to_string()), "retryable":reason.is_none(), "cleanup_warning":error.to_string()})
                }
            }
        }
    };
    if let Some(intent) = pruning_intent.as_ref() {
        for field in [
            "branch",
            "retirement_id",
            "retirement_subject",
            "retirement_tip",
        ] {
            if let Some(value) = intent.get(field) {
                receipt[field] = value.clone();
            }
        }
    }
    if receipt["state"] == "pruned" && !receipt["removal_records"].is_array() {
        return Err("pruned GC receipt is missing required removal evidence".into());
    }
    // Retry remote removal even when an earlier worker already pruned the tree.
    if receipt["state"] == "pruned" {
        if let Some(object) = receipt.as_object_mut() {
            let _ = object.remove("cleanup_warning");
        }
        if !receipt["artefacts"].is_array() {
            receipt["artefacts"] = serde_json::json!([]);
        }
    }
    if let Some(warning) = tracking_ref_warning {
        receipt["tracking_ref_warning"] = serde_json::json!(warning);
    }
    // An integrated lane's own remote branch, when a delivery created one,
    // goes once the integration receipt proves it landed. Failure is a
    // warning in the receipt, never a settlement failure.
    if receipt["state"] == "pruned"
        && delivery_request.is_some_and(|request| {
            matches!(
                request.mode,
                provenant_records::run::DeliveryMode::Integrate(_)
            )
        })
        && let Some(delivered) = delivery.filter(|receipt| {
            matches!(
                receipt.state,
                provenant_run::WriterDeliveryState::Delivered { .. }
            )
        })
        && let Some(branch) = pruning_intent
            .as_ref()
            .and_then(|intent| intent["branch"].as_str())
            .and_then(|branch| provenant_confinement::repo::GitRefName::new(branch).ok())
    {
        {
            let retention_config = provenant_cli::config_reads::read_for(roots, "gc")?;
            let settings = retention_config
                .gc
                .project_settings(&settled.project_id.to_string(), &writer.project);
            let sweep =
                crate::lane_cleanup::Sweep::new(false).with_retention(&retention_owner, &settings);
            let outcomes = crate::worktrees::with_context_mode_cancel(
                roots,
                &settled.roots.home,
                &writer.project,
                std::time::Duration::from_secs(60),
                workers,
                facts,
                false,
                cancel,
                |context, cancel| {
                    Ok(crate::lane_cleanup::settle_integrated(
                        context,
                        &branch,
                        delivered,
                        &sweep,
                        &retirement,
                        cancel,
                    ))
                },
            );
            match (outcomes, receipt["artefacts"].is_array()) {
                (Ok(outcomes), true) => {
                    if outcomes.iter().any(|outcome| {
                        serde_json::to_value(outcome)
                            .ok()
                            .is_some_and(|value| value["outcome"] == "failed")
                    }) {
                        // The next full gc sweep retries landed created refs.
                        receipt["cleanup_warning"] = serde_json::json!(
                            "remote cleanup failed; the next gc sweep retries it"
                        );
                    }
                    receipt["artefacts"]
                        .as_array_mut()
                        .ok_or("missing artefacts")?
                        .extend(
                            outcomes
                                .iter()
                                .filter_map(|outcome| serde_json::to_value(outcome).ok()),
                        );
                    let removals: Vec<_> = outcomes
                        .iter()
                        .filter_map(|outcome| outcome.removal.clone())
                        .collect();
                    if let Some(sink) = removal_records {
                        sink.extend(removals.iter().cloned());
                    }
                    let encoded = removals
                        .iter()
                        .map(serde_json::to_value)
                        .collect::<Result<Vec<_>, _>>()?;
                    receipt["removal_records"]
                        .as_array_mut()
                        .ok_or("missing removal_records")?
                        .extend(encoded);
                }
                (Ok(_), false) => {}
                (Err(error), _) => {
                    receipt["cleanup_warning"] =
                        serde_json::json!(format!("remote branch cleanup did not run: {error}"));
                }
            }
        }
    }
    // The Git mutation has its own 120-second bound. Start a fresh storage
    // budget after it so a completed prune can always publish its receipt.
    record_worktree_settlement(&store, record.attempt_id, &receipt)?;
    Ok(())
}

#[cfg(test)]
mod removal_tests {
    #[allow(unused_imports)] // Also compiled by the harness=false worktree driver.
    use super::*;

    #[test]
    fn orphaned_pruning_receipt_retires_without_certifying_deletion()
    -> Result<(), Box<dyn std::error::Error>> {
        // Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
        use provenant_records::custody::{RemovalOutcome, RemovalUncertainty};
        let tip = provenant_core::GitOid::parse(&"a1".repeat(20))?;
        let project = provenant_core::ProjectId::from_bytes([1; 16]);
        let mut receipt = serde_json::json!({
            "state": "pruning", "retirement_tip": tip,
            "retryable": true, "recovered_from_intent": true,
        });
        let error = MissingRetirementOwner {
            retirement_id: "orphan".into(),
        };
        let removals =
            retire_orphaned_receipt(&mut receipt, &error, project, Path::new("/missing"))?;
        assert_eq!(receipt["state"], "retained");
        assert_eq!(receipt["cause"], "missing_retirement_owner");
        assert_eq!(receipt["cleanup_complete"], true);
        assert!(receipt.get("retryable").is_none());
        assert!(
            receipt["cleanup_warning"]
                .as_str()
                .unwrap()
                .contains("provenant gc --apply")
        );
        assert!(matches!(
            removals[0].outcome,
            RemovalOutcome::Kept {
                cause: RemovalUncertainty::CustodyUnknown
            }
        ));
        assert_eq!(
            serde_json::from_value::<Vec<provenant_records::custody::RemovalRecord>>(
                receipt["removal_records"].clone()
            )?,
            removals
        );
        Ok(())
    }

    #[test]
    fn delivery_removal_evidence_distinguishes_retained_refs_from_integration_targets() {
        // Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
        use provenant_records::run::{
            DeliveryMode, WriterDeliveryRequest, WriterDeliveryState, WriterIntegration,
        };
        let head = provenant_core::GitOid::parse(&"a1".repeat(20)).unwrap();
        let target = provenant_core::GitOid::parse(&"b2".repeat(20)).unwrap();
        let make_request = |mode, remote: &str, branch: &str, open_pr| WriterDeliveryRequest {
            extra: Default::default(),
            mode,
            remote: provenant_records::run::Destination::from_name(remote).expect("fixture remote"),
            branch: branch.into(),
            open_pr,
            fast_forward_only: false,
        };
        let make_receipt =
            |remote: &str, branch: &str, integration| provenant_run::WriterDeliveryReceipt {
                extra: Default::default(),
                schema_version: 1,
                remote: provenant_records::run::Destination::from_name(remote)
                    .expect("fixture remote"),
                branch: branch.into(),
                head: Some(head),
                review_acceptance: None,
                state: WriterDeliveryState::Delivered {
                    extra: Default::default(),
                    pull_request: None,
                },
                integration,
            };
        let lane_integration = Some(WriterIntegration {
            extra: Default::default(),
            remote: provenant_records::run::Destination::from_name("origin")
                .expect("fixture remote"),
            push_url: Some("https://example.invalid/repo".into()),
            target: "refs/heads/topic".into(),
            previous: None,
            integrated: head,
        });
        for (mode, open_pr) in [(DeliveryMode::Push, false), (DeliveryMode::Pr, true)] {
            let request = make_request(mode, "origin", "topic", open_pr);
            let receipt = make_receipt("origin", "topic", lane_integration.clone());
            let evidence = delivered_removal_evidence(
                Some(&request),
                Some(&receipt),
                "refs/remotes/origin/topic",
                head,
                head,
            );
            assert_eq!(
                evidence,
                retained_ref_evidence("refs/remotes/origin/topic".into(), head)
            );
            assert!(!is_integration_evidence(&evidence));
            let decision = cleanup_decision(provenant_core::ActorId::from_bytes([1; 16]), evidence);
            let subject = provenant_records::custody::Subject::worktree("/writer", "generation");
            assert!(decision.valid_for(&[subject], head));
            assert!(!decision.removes_reference());
        }

        let request = make_request(
            DeliveryMode::Integrate("origin/main".into()),
            "origin",
            "main",
            false,
        );
        let receipt = make_receipt(
            "origin",
            "main",
            Some(WriterIntegration {
                extra: Default::default(),
                remote: provenant_records::run::Destination::from_name("origin")
                    .expect("fixture remote"),
                push_url: Some("https://example.invalid/repo".into()),
                target: "refs/heads/main".into(),
                previous: Some(target),
                integrated: target,
            }),
        );
        let evidence = delivered_removal_evidence(
            Some(&request),
            Some(&receipt),
            "refs/remotes/origin/main",
            head,
            target,
        );
        assert_eq!(
            evidence,
            landed_evidence("refs/remotes/origin/main".into(), target)
        );
        assert!(is_integration_evidence(&evidence));
        let decision = cleanup_decision(provenant_core::ActorId::from_bytes([1; 16]), evidence);
        assert!(decision.valid_for(&[], head));
        assert!(decision.removes_reference());

        let mismatched = make_request(
            DeliveryMode::Integrate("origin/other".into()),
            "origin",
            "main",
            false,
        );
        let evidence = delivered_removal_evidence(
            Some(&mismatched),
            Some(&receipt),
            "refs/remotes/origin/main",
            head,
            target,
        );
        assert_eq!(
            evidence,
            retained_ref_evidence("refs/remotes/origin/main".into(), target)
        );
        assert!(!is_integration_evidence(&evidence));
    }
}
