//! Cross-owner fixture for the agent-native slice 0 contracts.
//! Spec: docs/specs/agent-native.md#2-unifying-model-five-primitives

use provenant_cli::{RenderMode, render};
use provenant_core::{AttemptId, WallTime};
use provenant_records::custody::{
    Admit, LeaseObservation, LeaseState, Sharing, Subject, WorktreeLease, admit_writer,
    default_sharing,
};
use provenant_records::{CommandResult, Layer, Outcome, command_result::ErrorClass};

// All exported setting-family precedences remain subsequences of the canonical order.
const _: () = {
    use provenant_records::provenance::assert_canonical_subsequence as check;
    check(provenant_config::ADMISSION_PRECEDENCE.0);
    check(provenant_config::OVERLAY_PRECEDENCE.0);
    check(provenant_config::KNOB_PRECEDENCE.0);
    check(provenant_config::SCHEMA_PRECEDENCE.0);
    check(provenant_fabric_runtime::config::LAND_PRECEDENCE.0);
    check(provenant_fabric_runtime::config::ADMIN_PUBLICATION_PRECEDENCE.0);
    check(provenant_fabric_runtime::graph::template::SEALED_SETTINGS_PRECEDENCE.0);
    check(provenant_fabric_runtime::graph::template::TEMPLATE_PRECEDENCE.0);
};

#[test]
fn custody_refusal_survives_replay_and_rendering() -> Result<(), Box<dyn std::error::Error>> {
    let tree = Subject::worktree("/example", "generation");
    let observation = LeaseObservation {
        lease: WorktreeLease {
            holder: AttemptId::from_bytes([2; 16]),
            since: WallTime::from_micros(1)?,
            sharing: Sharing::Refuse,
        },
        state: LeaseState::Live {
            attempt_state: "running".into(),
        },
    };
    // Reconstruct the observed lease as a restarted reader would.
    let replay = LeaseObservation {
        lease: serde_json::from_slice(&serde_json::to_vec(&observation.lease)?)?,
        state: observation.state.clone(),
    };
    let refusal =
        |lease: &LeaseObservation| match admit_writer(&tree, Some(lease), &default_sharing()) {
            Admit::Refuse { error } => error,
            other => panic!("live owner refusal must be honoured: {other:?}"),
        };
    let original = refusal(&observation);
    assert_eq!(original.class, ErrorClass::Configured);
    let setting = original.setting.as_ref().ok_or("missing custody setting")?;
    assert_eq!(setting.layer, Layer::Parent);
    assert_eq!(setting.value, Sharing::Refuse.as_str());
    let recovered = refusal(&replay);
    assert_eq!(original.code, recovered.code);
    assert_eq!(original.class, recovered.class);
    assert_eq!(original.setting, recovered.setting);
    assert_eq!(original.cause, recovered.cause);
    let mut result = CommandResult::new("run", Outcome::Refused, ());
    result.error = Some(recovered.clone());
    let mut output = Vec::new();
    render(&result, RenderMode::Json, &mut output)?;
    let envelope: serde_json::Value = serde_json::from_slice(&output)?;
    assert_eq!(envelope["error"]["code"], recovered.code);
    assert_eq!(
        envelope["error"]["setting"],
        serde_json::to_value(&recovered.setting)?
    );
    assert_eq!(
        envelope["error"]["class"],
        serde_json::to_value(&recovered.class)?
    );
    assert!(!recovered.next.is_empty());
    Ok(())
}
