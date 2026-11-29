//! How a receiver's graph root settles the origin node that placed it.
//! The receiver owns its root's stop retries and quota redraws, so the
//! origin reads the root's final attempt, never the first receipt alone.

use provenant_records::graph::{AttemptState, GraphAttemptOutcome, GraphStatus, NodeState};
use provenant_records::run::{PeerGraphAttempt, PeerGraphFields};

/// How a receiver's root settles the origin node it runs.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PeerRootSettlement {
    /// The receiver runs the receipt without a graph of its own, so the
    /// receipt is the root.
    Receipt,
    /// The receiver graph still runs its root, or a node it must still settle.
    Running,
    /// The root's latest attempt launched and settled under this reference.
    Settled(String),
    /// The root settled without a launched, readable latest attempt, or its
    /// graph paused with work after a successful root. An earlier attempt
    /// never stands for it.
    Failed {
        reason: PeerRootFailure,
        /// The root's latest attempt, when the receiver named one.
        attempt_ref: Option<String>,
        outcome: Option<GraphAttemptOutcome>,
    },
    /// The receiver graph settled without a row for its own root.
    Corrupt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PeerRootFailure {
    /// The latest attempt is missing, never launched or never resolved.
    Refused,
    /// The root succeeded, but the graph paused on unfinished work (a refused
    /// plan expansion) once every node had settled.
    Paused,
}

/// The receiver root's settlement, as a total function of the subtree status,
/// the root node's state and the root's latest attempt (the projection lists
/// it first). A paused graph has no chair on the receiver: it settles the
/// origin node only when the pause is the root's own (the root settled
/// without success) or every node has settled; a pause on a node still to
/// settle keeps the origin node running.
pub(super) fn peer_root_settlement(fields: &PeerGraphFields, node: &str) -> PeerRootSettlement {
    let Some(subtree) = fields.peer_subtree.as_ref() else {
        return PeerRootSettlement::Receipt;
    };
    let nodes = &subtree.checkpoint.nodes;
    let root = nodes.iter().find(|row| row.id == node);
    let latest = root.and_then(|row| row.attempts.first());
    match (subtree.status, root.map(|row| row.state)) {
        (GraphStatus::Pending, _) => PeerRootSettlement::Running,
        (GraphStatus::Complete | GraphStatus::Cancelled | GraphStatus::Paused, None) => {
            PeerRootSettlement::Corrupt
        }
        (
            GraphStatus::Complete | GraphStatus::Cancelled | GraphStatus::Paused,
            Some(NodeState::Pending | NodeState::Running),
        ) => PeerRootSettlement::Running,
        (
            GraphStatus::Complete | GraphStatus::Cancelled,
            Some(
                NodeState::Succeeded | NodeState::Failed | NodeState::Blocked | NodeState::Skipped,
            ),
        )
        | (
            GraphStatus::Paused,
            Some(NodeState::Failed | NodeState::Blocked | NodeState::Skipped),
        ) => latest_attempt_settlement(latest),
        (GraphStatus::Paused, Some(NodeState::Succeeded)) => {
            if nodes.iter().all(|row| row.state.settled()) {
                PeerRootSettlement::Failed {
                    reason: PeerRootFailure::Paused,
                    attempt_ref: latest.and_then(|attempt| attempt.attempt_ref.clone()),
                    outcome: latest.and_then(|attempt| attempt.outcome),
                }
            } else {
                PeerRootSettlement::Running
            }
        }
    }
}

/// A settled root's latest attempt: only a launched terminal attempt with a
/// reference settles the origin on that attempt's record.
fn latest_attempt_settlement(latest: Option<&PeerGraphAttempt>) -> PeerRootSettlement {
    match latest {
        Some(PeerGraphAttempt {
            state: AttemptState::Terminal,
            launched: true,
            attempt_ref: Some(reference),
            ..
        }) => PeerRootSettlement::Settled(reference.clone()),
        Some(_) | None => PeerRootSettlement::Failed {
            reason: PeerRootFailure::Refused,
            attempt_ref: latest.and_then(|attempt| attempt.attempt_ref.clone()),
            outcome: latest.and_then(|attempt| attempt.outcome),
        },
    }
}

/// The origin's terminal reading of a receiver root that settled without a
/// readable launched attempt, or paused with work after it succeeded. The
/// peer launched the work under this node and spent its own retries, so the
/// node fails without a fallback route or a second peer graph. The attempt
/// reference is the root's latest attempt, never the first receipt, so no
/// continuation of a superseded receipt is adopted.
pub(super) fn failed_peer_root(
    reason: PeerRootFailure,
    attempt_ref: Option<String>,
    outcome: Option<GraphAttemptOutcome>,
) -> provenant_fabric_runtime::graph::AttemptObservation {
    let cause = outcome.map_or_else(String::new, |outcome| format!(" ({outcome:?})"));
    let warning = match reason {
        PeerRootFailure::Refused => format!(
            "peer_root_refused: the peer settled its root without a launched latest attempt{cause}; inspect the peer graph before rerunning"
        ),
        PeerRootFailure::Paused => format!(
            "peer_graph_paused: the peer graph paused with unfinished work after its root succeeded{cause}; resolve the peer graph's pause before rerunning"
        ),
    };
    provenant_fabric_runtime::graph::AttemptObservation::Terminal {
        attempt_ref,
        outcome: GraphAttemptOutcome::OtherFailure,
        launched: true,
        result: None,
        result_warning: Some(warning),
        result_path: None,
        branch: None,
        commit: None,
        stop: None,
        settlement_class: None,
        cause: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn attempt(state: &str, launched: bool, reference: Option<&str>, outcome: Value) -> Value {
        json!({
            "launched": launched,
            "key": {"graph_id": "peer-g", "node_id": "root", "route_index": 0, "attempt": 1},
            "route": {},
            "state": state,
            "attempt_ref": reference,
            "outcome": outcome,
            "launch_actor": "actor",
        })
    }

    fn node(id: &str, state: &str, attempts: Value) -> Value {
        json!({"id": id, "state": state, "worktree": null, "attempts": attempts})
    }

    fn fields(status: &str, nodes: Value) -> PeerGraphFields {
        serde_json::from_value(json!({
            "peer_subtree": {
                "status": status,
                "outcome": null,
                "next_node": null,
                "checkpoint": {
                    "schema_version": 1,
                    "graph_id": "peer-g",
                    "plan_digest": "sha256:0",
                    "cancelled": status == "cancelled",
                    "nodes": nodes,
                },
            },
        }))
        .unwrap()
    }

    fn failed(
        reason: PeerRootFailure,
        reference: Option<&str>,
        outcome: Option<GraphAttemptOutcome>,
    ) -> PeerRootSettlement {
        PeerRootSettlement::Failed {
            reason,
            attempt_ref: reference.map(Into::into),
            outcome,
        }
    }

    #[test]
    fn every_peer_root_shape_settles_the_origin_on_the_root_never_the_first_receipt() {
        use GraphAttemptOutcome::{Succeeded, UsageLimited};
        use PeerRootFailure::{Paused, Refused};
        // The projection lists the latest attempt first, then the latest
        // terminal attempt with a reference: the earlier stop that a redraw
        // replaced must never stand for the root.
        let stopped = attempt("terminal", true, Some("peer/first"), json!("declared_stop"));
        let done = attempt("terminal", true, Some("peer/final"), json!("succeeded"));
        let starting = attempt("starting", false, None, Value::Null);
        let unresolved = attempt("unresolved", true, Some("peer/lost"), Value::Null);
        let unlaunched_ref = attempt(
            "terminal",
            false,
            Some("peer/refused"),
            json!("usage_limited"),
        );
        let unlaunched = attempt("terminal", false, None, json!("usage_limited"));
        let no_ref = attempt("terminal", true, None, json!("succeeded"));
        let rows: Vec<(&str, PeerGraphFields, PeerRootSettlement)> = vec![
            (
                "no projection: the receipt is the root",
                PeerGraphFields::default(),
                PeerRootSettlement::Receipt,
            ),
            (
                "pending graph",
                fields("pending", json!([node("root", "succeeded", json!([done]))])),
                PeerRootSettlement::Running,
            ),
            (
                "pending graph without the root row",
                fields("pending", json!([])),
                PeerRootSettlement::Running,
            ),
            (
                "settled graph without the root row",
                fields(
                    "complete",
                    json!([node("other", "succeeded", json!([done]))]),
                ),
                PeerRootSettlement::Corrupt,
            ),
            (
                "paused graph without the root row",
                fields("paused", json!([])),
                PeerRootSettlement::Corrupt,
            ),
            (
                "redrawn root succeeded",
                fields(
                    "complete",
                    json!([node("root", "succeeded", json!([done, stopped]))]),
                ),
                PeerRootSettlement::Settled("peer/final".into()),
            ),
            (
                "root failed on its launched latest attempt",
                fields(
                    "complete",
                    json!([node("root", "failed", json!([stopped]))]),
                ),
                PeerRootSettlement::Settled("peer/first".into()),
            ),
            (
                "F2-1: redraw blocked while starting",
                fields(
                    "complete",
                    json!([node("root", "blocked", json!([starting, stopped]))]),
                ),
                failed(Refused, None, None),
            ),
            (
                "F2-1: blocked after a reset with no attempts",
                fields("complete", json!([node("root", "blocked", json!([]))])),
                failed(Refused, None, None),
            ),
            (
                "blocked with an unresolved latest attempt",
                fields(
                    "complete",
                    json!([node("root", "blocked", json!([unresolved, stopped]))]),
                ),
                failed(Refused, Some("peer/lost"), None),
            ),
            (
                "F2-2: redraw refused before launch with a reference",
                fields(
                    "complete",
                    json!([node("root", "blocked", json!([unlaunched_ref, stopped]))]),
                ),
                failed(Refused, Some("peer/refused"), Some(UsageLimited)),
            ),
            (
                "redraw refused before launch without a reference",
                fields(
                    "complete",
                    json!([node("root", "blocked", json!([unlaunched, stopped]))]),
                ),
                failed(Refused, None, Some(UsageLimited)),
            ),
            (
                "succeeded root without a reference",
                fields(
                    "complete",
                    json!([node("root", "succeeded", json!([no_ref]))]),
                ),
                failed(Refused, None, Some(Succeeded)),
            ),
            (
                "cancelled graph still draining its root",
                fields(
                    "cancelled",
                    json!([node("root", "running", json!([unresolved]))]),
                ),
                PeerRootSettlement::Running,
            ),
            (
                "cancelled before the root launched",
                fields("cancelled", json!([node("root", "skipped", json!([]))])),
                failed(Refused, None, None),
            ),
            (
                "paused on the root's own stop",
                fields("paused", json!([node("root", "blocked", json!([stopped]))])),
                PeerRootSettlement::Settled("peer/first".into()),
            ),
            (
                "paused on the root's own refused redraw",
                fields(
                    "paused",
                    json!([node("root", "blocked", json!([starting, stopped]))]),
                ),
                failed(Refused, None, None),
            ),
            (
                "paused while the root still runs",
                fields(
                    "paused",
                    json!([node("root", "running", json!([unresolved]))]),
                ),
                PeerRootSettlement::Running,
            ),
            (
                "F3-1: paused on a child after the root succeeded",
                fields(
                    "paused",
                    json!([
                        node("root", "succeeded", json!([done])),
                        node("root--child", "blocked", json!([stopped])),
                        node("root--next", "pending", json!([]))
                    ]),
                ),
                PeerRootSettlement::Running,
            ),
            (
                "F3-1: paused on an expansion once every node settled",
                fields(
                    "paused",
                    json!([
                        node("root", "succeeded", json!([done])),
                        node("root--child", "succeeded", json!([done]))
                    ]),
                ),
                failed(Paused, Some("peer/final"), Some(Succeeded)),
            ),
        ];
        for (row, fields, expected) in rows {
            let settlement = peer_root_settlement(&fields, "root");
            assert_eq!(settlement, expected, "{row}");
            // A failed root fails the origin node as a launched failure that
            // names no stop, so it takes no route fallback or quota redraw, and
            // it carries the root's latest reference, never the first receipt.
            if let PeerRootSettlement::Failed {
                reason,
                attempt_ref,
                outcome,
            } = settlement
            {
                let provenant_fabric_runtime::graph::AttemptObservation::Terminal {
                    attempt_ref: observed,
                    outcome: observed_outcome,
                    launched,
                    stop,
                    result_warning,
                    ..
                } = failed_peer_root(reason, attempt_ref.clone(), outcome)
                else {
                    panic!("{row}: a failed peer root settles the origin attempt");
                };
                assert_eq!(observed, attempt_ref, "{row}");
                assert_ne!(observed.as_deref(), Some("peer/first"), "{row}");
                assert!(launched && stop.is_none(), "{row}");
                assert_eq!(observed_outcome, GraphAttemptOutcome::OtherFailure, "{row}");
                let code = match reason {
                    Refused => "peer_root_refused",
                    Paused => "peer_graph_paused",
                };
                assert!(
                    result_warning.is_some_and(|note| note.starts_with(code)),
                    "{row}"
                );
            }
        }
    }
}
