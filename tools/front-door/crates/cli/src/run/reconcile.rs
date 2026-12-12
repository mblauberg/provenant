use super::*;

pub(super) fn state_tag(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.get("state").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

pub(super) fn reconcile_summary(state: &run::Reconciled) -> String {
    match state {
        run::Reconciled::TemporaryRetained { path, reason } => format!(
            "temporary_retained {}: {}",
            plain_text(&path.to_string_lossy(), usize::MAX),
            plain_text(reason, usize::MAX)
        ),
        run::Reconciled::Settling { .. } | run::Reconciled::Abandoned { .. } => {
            plain_text(&state.to_string(), usize::MAX)
        }
        run::Reconciled::WriterLeaseReleased { locks } => format!(
            "warning: writer leases released: {}",
            locks
                .iter()
                .map(|lock| plain_text(&lock.to_string_lossy(), usize::MAX))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        run::Reconciled::Uncertain { reason } => {
            format!(
                "warning: uncertain custody retained: {}",
                plain_text(&reason.to_string(), usize::MAX)
            )
        }
        run::Reconciled::UnreadableReleased { locks, .. } => format!(
            "warning: undecodable attempt record preserved; writer leases released: {}",
            locks
                .iter()
                .map(|lock| plain_text(&lock.to_string_lossy(), usize::MAX))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => state_tag(state),
    }
}

pub(super) fn reconcile_blocks(state: &run::Reconciled) -> bool {
    matches!(
        state,
        run::Reconciled::Escaped { .. }
            | run::Reconciled::Settling {
                held_reason: Some(_),
                ..
            }
    )
}

/// Recover runs whose guardian or submitter died: commit durable exits,
/// withdraw launches that never reached a guardian, and start queued work.
/// An undecodable record is preserved and its lease reclaimed once liveness is
/// disproved; uncertain custody stays fenced without hiding other results.
pub fn reconcile(command: Reconcile, edge: &Edge<'_>) -> Reply {
    let mut fenced = false;
    let outcome = reconcile_inner(command, edge, &mut fenced);
    reconcile_reply(outcome, fenced)
}

pub(super) fn reconcile_reply(outcome: Result<(Value, String), Fail>, fenced: bool) -> Reply {
    let mut out = reply("reconcile", outcome);
    if fenced && out.result.status == Status::Ok {
        out.result.status = Status::Failed;
        out.result.error = Some(CommandError::new(
            "RECONCILE_INCOMPLETE",
            out.human.trim().to_owned(),
            None,
            vec![provenant_records::command_result::NextStep::condition(
                "Inspect the reported custody or settlement reason, then rerun `provenant reconcile NAME`.",
            )],
        ));
    }
    out
}

pub(super) const SCAN: u64 = 320;

fn reservation_root(context: &run::ExecutionContext) -> PathBuf {
    context
        .state_root
        .as_path()
        .join("worktrees")
        .join(context.project_id.to_string())
}

pub(super) fn reconcile_inner(
    command: Reconcile,
    edge: &Edge<'_>,
    fenced: &mut bool,
) -> Result<(Value, String), Fail> {
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    if let Some(target) = command.abandon {
        let call = request(&clock, &cancel)?;
        let (session, id) = key::open_attempt(
            edge,
            &target,
            crate::Want::Attempt { settled: false },
            &call,
        )?;
        let reason = command
            .reason
            .ok_or(run::RunError::Validation("abandonment requires a reason"))?;
        let record = session.store.record(id, &call)?;
        let nonterminal = !matches!(
            record.state,
            run::AttemptState::Terminal { .. } | run::AttemptState::Queued { .. }
        );
        let common = session
            .store
            .request(id, &call)
            .ok()
            .and_then(|req| req.task.writer)
            .and_then(|writer| {
                let project = writer.custody_project.unwrap_or(record.project_id);
                match provenant_config::lookup_gc_project(edge.roots, project).ok()? {
                    provenant_config::GcProjectStatus::Git(binding) => {
                        Some(binding.common_dir().to_owned())
                    }
                    provenant_config::GcProjectStatus::Transient(path) => Some(path),
                    _ => None,
                }
            });
        let creation_floor =
            session
                .service()
                .abandon_writer_creation_floor(id, common.as_deref(), &call)?;
        let mut policy_workers = provenant_confinement::worktrees::CensusPolicyWorkers::from_roots(
            &provenant_confinement::worktrees::SystemWorkerObserver,
            edge.roots,
        )
        .map_err(run::RunError::from)?;
        if let Some(floor) = creation_floor {
            policy_workers = policy_workers.with_creation_floor(floor);
        }
        let workers = provenant_confinement::worktrees::CensusSession::new(&policy_workers, &clock);
        let state = session.service().abandon_settlement(
            id,
            &reason,
            &workers,
            &request(&clock, &cancel)?,
            common.as_deref(),
        )?;
        return Ok((
            json!({"target": target.to_string(), "attempt_id": id, "found": state,
                "warning": nonterminal.then_some("attempt declared lost by the chair; all evidence retained")}),
            format!(
                "{target} {}\n{}",
                reconcile_summary(&state),
                if nonterminal {
                    "warning: attempt declared lost by the chair; all evidence retained\n"
                } else {
                    ""
                }
            ),
        ));
    }
    let session = open(edge, &request(&clock, &cancel)?)?;
    let mut human = String::new();
    if command.targets.is_empty() {
        for path in session
            .store
            .recover_orphan_reservations(false, &request(&clock, &cancel)?)?
        {
            human.push_str(&format!(
                "recovered orphan writer reservation: {}\n",
                path.display()
            ));
        }
    }
    let (attempts, truncated) = if command.targets.is_empty() {
        let call = request(&clock, &cancel)?;
        let mut attempts = session.store.open_attempts_readonly(SCAN + 1, &call)?;
        let truncated = attempts.len() as u64 > SCAN;
        attempts.truncate(SCAN as usize);
        (attempts, truncated)
    } else {
        let mut attempts = Vec::new();
        for target in &command.targets {
            let resolved = key::resolve_target(edge, target, crate::Want::Work)?;
            attempts.extend(key::local_attempts(
                &session,
                &resolved,
                &request(&clock, &cancel)?,
            )?);
        }
        attempts.sort();
        attempts.dedup();
        (attempts, false)
    };
    let mut rows = Vec::new();
    for run in attempts {
        let registry = Registry {
            roots: Some(edge.roots),
            home: Some(edge.home),
            assets: Some(edge.assets),
            cwd: Some(edge.cwd),
            state_root: Some(session.context.state_root.as_path()),
            project_id: Some(session.context.project_id),
            host: None,
            cancel: Some(&cancel),
            repo_facts: session.store.repo_facts().clone(),
        };
        // Each step gets a fresh budget; recovery waits on custody locks.
        let found = match request(&clock, &cancel)
            .and_then(|call| Ok(session.service().reconcile(run, &registry, &call)?))
        {
            Ok(found) => found,
            Err(fail) => {
                if fail.kind != run::ErrorKind::StateCorrupt {
                    *fenced = true;
                }
                human.push_str(&format!(
                    "{run} {}: {}\n",
                    if fail.kind == run::ErrorKind::StateCorrupt {
                        "warning"
                    } else {
                        "error"
                    },
                    fail.message
                ));
                rows.push(json!({ "attempt_id": run, "error": { "code": fail.kind.code(), "message": fail.message } }));
                continue;
            }
        };
        let started = if found.iter().any(|(_, r)| *r == run::Reconciled::Queued) {
            request(&clock, &cancel).and_then(|call| launch(&session, run, edge, &call))
        } else {
            Ok(Vec::new())
        };
        let (launched, unknown, launch_error) = match &started {
            Ok(started) => (
                started
                    .iter()
                    .filter(|s| matches!(s, run::Started::Launched(_)))
                    .count(),
                launch_unknown(started),
                check_launch_policy(started)
                    .err()
                    .map(|failure| failure.message),
            ),
            Err(fail) => (0, Vec::new(), Some(fail.message.clone())),
        };
        let attempts: Vec<Value> = found
            .iter()
            .map(|(id, state)| {
                *fenced |= reconcile_blocks(state);
                match state {
                    run::Reconciled::UnreadableReleased { source, .. } => {
                        warn(run::unreadable_record_warning(source, true));
                    }
                    run::Reconciled::Uncertain {
                        reason: run::UncertainReason::UnreadableLivenessUnknown { source },
                    } => warn(run::unreadable_record_warning(source, false)),
                    _ => {}
                }
                human.push_str(&format!("{id} {}\n", reconcile_summary(state)));
                json!({ "attempt_id": id, "found": state })
            })
            .collect();
        *fenced |= !unknown.is_empty() || launch_error.is_some();
        rows.push(json!({
            "attempt_id": run,
            "attempts": attempts,
            "launched": launched,
            "launch_unknown": unknown,
            "launch_error": launch_error,
            "started": started.as_ref().ok(),
        }));
    }
    if rows.is_empty() {
        human.push_str("no open attempts\n");
    }
    if truncated {
        human.push_str(&format!(
            "more than {SCAN} open attempts; name the rest as targets\n"
        ));
    }
    let listing = session.store.writer_fence_listing();
    let mut reservations = match listing {
        Ok(listing) => listing,
        Err(error) => {
            let mut listing = provenant_supervisor::custody::ReservationListing::default();
            listing
                .issues
                .push(provenant_supervisor::custody::ReservationIssue {
                    reservation: reservation_root(&session.context),
                    reason: error.to_string(),
                    kind: provenant_supervisor::custody::ReservationIssueKind::Other,
                });
            listing
        }
    };
    reservations
        .reservations
        .sort_by(|left, right| left.reservation.cmp(&right.reservation));
    reservations
        .reservations
        .dedup_by(|left, right| left.scope == right.scope && left.reservation == right.reservation);
    reservations.issues.sort_by(|left, right| {
        (&left.reservation, &left.reason).cmp(&(&right.reservation, &right.reason))
    });
    reservations.issues.dedup_by(|left, right| {
        left.reservation == right.reservation && left.reason == right.reason
    });
    for reservation in &reservations.reservations {
        if reservation.legacy_fence {
            human.push_str(&format!(
                "warning: writer reservation remains fenced: {}\n",
                reservation.reservation.display()
            ));
        }
    }
    for issue in &reservations.issues {
        human.push_str(&format!(
            "warning: writer reservation requires recovery: {}: {}\n",
            issue.reservation.display(),
            issue.reason
        ));
    }
    Ok((
        json!({ "runs": rows, "truncated": truncated, "writer_reservations": reservations.reservations, "writer_reservation_errors": reservations.issues }),
        human,
    ))
}
