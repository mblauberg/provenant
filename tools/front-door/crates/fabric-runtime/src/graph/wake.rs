//! The checkpoint's next wake time.
//!
//! `wake_at` is the earliest deadline a host tick owes: a running CI gate, a
//! node waiting on its own bounded launch retry, a custody re-observation or a
//! delivery publication/adoption admission wait. A graph with no deadline has
//! none, and every advance also checks the deadlines it reads.

use super::*;
use provenant_core::WallTime;

pub(super) fn refresh_wake(checkpoint: &mut GraphCheckpoint) {
    checkpoint.wake_at = next_wake(checkpoint);
}

fn next_wake(checkpoint: &GraphCheckpoint) -> Option<WallTime> {
    checkpoint
        .nodes
        .iter()
        .filter(|node| node.state == NodeState::Running)
        .filter_map(|node| {
            let ci = node.ci.as_ref().and_then(|ci| ci.wake_at);
            ci.or_else(|| node.conflict.as_ref().and_then(|conflict| conflict.wake_at))
                .or_else(|| node.land.as_ref().and_then(|land| land.wake_at))
        })
        // A node waiting on its own bounded launch retry also owes the tick a
        // wake.
        .chain(
            checkpoint
                .nodes
                .iter()
                .filter(|node| node.state == NodeState::Running)
                .filter_map(|node| node.launch_retry.as_ref().and_then(|retry| retry.wake_at)),
        )
        .chain(
            checkpoint
                .nodes
                .iter()
                .filter(|node| node.state == NodeState::Running)
                .filter_map(|node| {
                    node.fallback_evidence_retry
                        .as_ref()
                        .map(|retry| retry.wake_at)
                }),
        )
        .chain(
            checkpoint
                .nodes
                .iter()
                .filter(|node| node.state == NodeState::Running)
                .filter_map(|node| {
                    node.delivery_publication
                        .as_ref()
                        .filter(|progress| progress.ci_admission.is_none())
                        .and_then(|progress| progress.ci_admission_wait.as_ref())
                        .map(|wait| wait.wake_at)
                }),
        )
        .chain(
            checkpoint
                .nodes
                .iter()
                .filter(|node| node.state == NodeState::Running)
                .filter_map(|node| {
                    node.delivery_adoption()
                        .filter(|progress| progress.ci_admission.is_none())
                        .and_then(|progress| progress.ci_admission_wait)
                        .map(|wait| wait.wake_at)
                }),
        )
        .min()
}

/// The saved wake time must be exactly the earliest deadline the checkpoint
/// owes, so a host tick can trust it.
pub(super) fn validate(checkpoint: &GraphCheckpoint) -> Result<(), ()> {
    (checkpoint.wake_at == next_wake(checkpoint))
        .then_some(())
        .ok_or(())
}
