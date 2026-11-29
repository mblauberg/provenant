//! How a receiver's graph root settles the origin node that placed it.
//! The receiver owns its root's stop retries and quota redraws, so the
//! origin reads the root's final attempt, never the first receipt alone.

/// How a receiver's root settles the origin node it runs.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PeerRootSettlement {
    /// The receiver graph still runs its root.
    Running,
    /// The root's latest attempt settled under this reference.
    Settled(String),
    /// The root's latest attempt settled without a launch: a redraw the
    /// receiver refused. An earlier stopped attempt never stands for it.
    Refused {
        outcome: Option<provenant_records::graph::GraphAttemptOutcome>,
    },
}

/// The receiver root's settlement, once its drained subtree names it. A graph
/// the receiver paused has no chair there: its root settles the origin node
/// as a drained one does, and the origin's own stop policy takes over. The
/// projection lists each node's latest attempt first.
pub(super) fn peer_root_settlement(
    fields: &provenant_records::run::PeerGraphFields,
    node: &str,
) -> Option<PeerRootSettlement> {
    let subtree = fields.peer_subtree.as_ref()?;
    if subtree.status == provenant_records::graph::GraphStatus::Pending {
        return Some(PeerRootSettlement::Running);
    }
    let latest = subtree
        .checkpoint
        .nodes
        .iter()
        .find(|row| row.id == node)?
        .attempts
        .first()
        .filter(|attempt| attempt.state == provenant_records::graph::AttemptState::Terminal)?;
    Some(match &latest.attempt_ref {
        Some(reference) => PeerRootSettlement::Settled(reference.clone()),
        None => PeerRootSettlement::Refused {
            outcome: latest.outcome,
        },
    })
}

/// The origin's terminal reading of a receiver root whose redraw was refused
/// before launch. The peer launched the work under this node and spent its
/// own retries, so the node fails without a fallback route or a second peer
/// graph; the note names the refusal the earlier stop would have masked.
pub(super) fn refused_peer_root(
    attempt_ref: Option<String>,
    outcome: Option<provenant_records::graph::GraphAttemptOutcome>,
) -> provenant_fabric_runtime::graph::AttemptObservation {
    let cause = outcome.map_or_else(String::new, |outcome| format!(" ({outcome:?})"));
    provenant_fabric_runtime::graph::AttemptObservation::Terminal {
        attempt_ref,
        outcome: provenant_records::graph::GraphAttemptOutcome::OtherFailure,
        launched: true,
        result: None,
        result_warning: Some(format!(
            "peer_root_refused: the peer refused its root's latest attempt before launch{cause}; inspect the peer graph before rerunning"
        )),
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
    use serde_json::json;

    fn row(state: &str, reference: Option<&str>) -> serde_json::Value {
        json!({
            "launched": true,
            "key": {"graph_id": "peer-g", "node_id": "read", "route_index": 0, "attempt": 1},
            "route": {},
            "state": state,
            "attempt_ref": reference,
            "outcome": null,
            "launch_actor": "actor",
        })
    }

    fn fields(nodes: serde_json::Value) -> provenant_records::run::PeerGraphFields {
        serde_json::from_value(json!({
            "peer_subtree": {
                "status": "complete",
                "outcome": null,
                "next_node": null,
                "checkpoint": {
                    "schema_version": 1,
                    "graph_id": "peer-g",
                    "plan_digest": "sha256:0",
                    "cancelled": false,
                    "nodes": nodes,
                },
            },
        }))
        .unwrap()
    }

    fn with_status(
        mut fields: provenant_records::run::PeerGraphFields,
        status: provenant_records::graph::GraphStatus,
    ) -> provenant_records::run::PeerGraphFields {
        fields.peer_subtree.as_mut().unwrap().status = status;
        fields
    }

    #[test]
    fn a_drained_peer_root_settles_on_its_final_attempt_not_the_first_receipt() {
        use provenant_records::graph::{GraphAttemptOutcome, GraphStatus};
        // The receiver redrew its root after a quota stop: the latest settled
        // attempt, listed first, is the one that settles the origin node.
        let redrawn = fields(json!([{
            "id": "read", "state": "succeeded", "worktree": null,
            "attempts": [row("terminal", Some("peer/final"))],
        }]));
        assert_eq!(
            peer_root_settlement(&redrawn, "read"),
            Some(PeerRootSettlement::Settled("peer/final".into()))
        );
        // A redraw refused before launch is the root's outcome; the earlier
        // stopped attempt never stands for it.
        let mut refused_row = row("terminal", None);
        refused_row["launched"] = json!(false);
        refused_row["outcome"] = json!("usage_limited");
        let refused = fields(json!([{
            "id": "read", "state": "blocked", "worktree": null,
            "attempts": [refused_row, row("terminal", Some("peer/stopped"))],
        }]));
        assert_eq!(
            peer_root_settlement(&refused, "read"),
            Some(PeerRootSettlement::Refused {
                outcome: Some(GraphAttemptOutcome::UsageLimited)
            })
        );
        // A graph the receiver paused (its retries or continuations spent)
        // has no chair there, so its root settles the origin node too.
        let paused = with_status(
            fields(json!([{
                "id": "write", "state": "failed", "worktree": null,
                "attempts": [row("terminal", Some("peer/stopped"))],
            }])),
            GraphStatus::Paused,
        );
        assert_eq!(
            peer_root_settlement(&paused, "write"),
            Some(PeerRootSettlement::Settled("peer/stopped".into()))
        );
        // A running receiver graph keeps the origin node pending.
        let running = with_status(redrawn.clone(), GraphStatus::Pending);
        assert_eq!(
            peer_root_settlement(&running, "read"),
            Some(PeerRootSettlement::Running)
        );
        // Another node's rows never stand in for the root.
        assert_eq!(peer_root_settlement(&redrawn, "write"), None);
        assert_eq!(
            peer_root_settlement(&provenant_records::run::PeerGraphFields::default(), "read"),
            None
        );
    }

    #[test]
    fn a_refused_peer_redraw_fails_the_origin_node_without_a_fallback() {
        use provenant_records::graph::GraphAttemptOutcome;
        let observation = refused_peer_root(
            Some("peer/first".into()),
            Some(GraphAttemptOutcome::UsageLimited),
        );
        let provenant_fabric_runtime::graph::AttemptObservation::Terminal {
            attempt_ref,
            outcome,
            launched,
            result_warning,
            ..
        } = observation
        else {
            panic!("a refused redraw settles the origin attempt");
        };
        assert_eq!(attempt_ref.as_deref(), Some("peer/first"));
        // The peer launched and spent its own retries: a launched failure
        // that names no stop takes no route fallback and no quota redraw.
        assert!(launched);
        assert_eq!(outcome, GraphAttemptOutcome::OtherFailure);
        assert!(result_warning.is_some_and(|note| note.contains("UsageLimited")));
    }
}
