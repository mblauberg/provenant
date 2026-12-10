#[allow(
    unused_imports,
    reason = "the custom worktree driver includes this module without libtest"
)]
use super::*;

/// A node deadline names only the deadline's own timeout. A budget or context
/// stop that ended the provider by signal settles as timed out too, and must
/// reach the graph as that stop rather than as an exceeded deadline.
#[test]
fn a_node_deadline_never_renames_a_budget_or_context_stop() -> Result<(), Box<dyn std::error::Error>>
{
    use provenant_core::{AttemptId, Digest, ProjectId, WallTime};
    use provenant_fabric_runtime::graph::GraphAttemptOutcome;
    use provenant_records::run::{AttemptRecord, AttemptState, CauseKind, Outcome};
    use provenant_records::settlement::{
        LaneRole, SealedExit, SettlementEvidence, classify::settle_exited,
    };

    for (cause, status, expected) in [
        (None, None, GraphAttemptOutcome::DeadlineExceeded),
        (
            Some(CauseKind::TokenBudget),
            Some("stopped_early"),
            GraphAttemptOutcome::OtherFailure,
        ),
        (
            Some(CauseKind::ContextHandoff),
            Some("stopped_early"),
            GraphAttemptOutcome::OtherFailure,
        ),
        (
            Some(CauseKind::Blocked),
            Some("blocked"),
            GraphAttemptOutcome::OtherFailure,
        ),
        // A route mismatch replaces the cause of the stop it was found on.
        (
            Some(CauseKind::IdentityMismatch),
            Some("stopped_early"),
            GraphAttemptOutcome::OtherFailure,
        ),
    ] {
        // The host reviews a stop it kept a handoff for; the exit lowers it.
        let host = if status.is_some() {
            Outcome::ReviewRequired
        } else {
            Outcome::TimedOut
        };
        let mut evidence = SettlementEvidence::fixture(LaneRole::ModelWriter, host, cause);
        if let Some(status) = status {
            let handoff = serde_json::to_vec(&serde_json::json!({
                "schema_version": 2, "status": status, "note": "Renderer next",
                "remaining": ["Finish renderer"], "decisions": [], "verify": []
            }))?;
            evidence.host.host_handoff =
                Some(provenant_records::handoff::Handoff::from_json(&handoff)?);
        }
        let fact = settle_exited(&evidence, SealedExit::HostLimit);
        assert_eq!(fact.outcome, Outcome::TimedOut, "{cause:?}");

        let project = ProjectId::from_bytes([3; 16]);
        let mut record: AttemptRecord = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "attempt_id": AttemptId::from_bytes([1; 16]),
            "project_id": project,
            "key": provenant_records::WorkKey::new(project, "graph", "node", 1)?,
            "attempt_number": 1,
            "revision": 1,
            "generation": 0,
            "requested_route": {"kind":"model","provider":"fixture","model":"fixture/model"},
            "authority_digest": Digest::from_bytes([5; 32]),
            "queued_at": WallTime::from_micros(1)?,
            "state": {"state":"running"},
            "usage": {},
            "read_only_writable": [],
            "protected_paths": [],
            "trace": {},
            "prompt": {
                "path": {"encoding":"utf8","path":"prompt.txt"},
                "digest": provenant_records::CanonicalV1::file_digest(b""),
                "bytes": 0, "complete": true, "redacted": false
            }
        }))?;
        record.provider_launched = Some(true);
        record.settlement_class = Some(fact.settlement_class);
        record.signals = fact.signals;
        record.declaration_source = fact.declaration_source;
        record.state = AttemptState::Terminal {
            extra: Default::default(),
            cause: fact.cause,
            terminal_note: fact.terminal_note,
            stop: fact.stop,
            outcome: fact.outcome,
            exit_code: None,
            finished_at: WallTime::from_micros(2)?,
            reason: fact.reason,
        };
        // The sealed stop reason decides; the record only where it is unreadable.
        for (sealed, expected) in [
            (None, expected),
            (Some(true), GraphAttemptOutcome::DeadlineExceeded),
            (Some(false), GraphAttemptOutcome::OtherFailure),
        ] {
            assert_eq!(
                settled_graph_outcome(&record, Some(60), || sealed),
                expected,
                "{cause:?}, sealed deadline stop {sealed:?}"
            );
        }
        assert_eq!(
            settled_graph_outcome(&record, None, || Some(true)),
            GraphAttemptOutcome::OtherFailure,
            "{cause:?}: no node deadline to exceed"
        );
    }
    Ok(())
}
