//! Provider control capabilities and the receipt for a queued control message.
//! The matrix is data read from each adapter's declared row; nothing here
//! confers workflow authority.
use crate::Harness;
use provenant_core::{MessageId, OperationId};
use serde::{Deserialize, Serialize};

/// Longest steer or chair message text, in bytes.
pub const CONTROL_TEXT_BYTES: usize = 4096;

/// Where a person's message came from. A control records it; it never widens
/// what the message may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionChannel {
    Chat,
    Console,
    PhoneRemote,
    Cli,
    Unknown,
}

/// How a queued control message reaches its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlTransport {
    /// Left in the exact chair session's Fabric mailbox.
    FabricMail,
    /// Stored steering text supplied as the next turn to the same provider session.
    ProviderContinuation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchKind {
    /// A dispatched worker attempt.
    Lane,
    /// An interactive chair session.
    Chair,
}

/// What a provider can do with a control message, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlSupport {
    /// Injected at a tool boundary of the live session.
    LiveInjection,
    /// Left in Fabric mail for the session to read.
    MailOnly,
    /// Saved for the next provider turn; it cannot inject at a live tool boundary.
    #[serde(rename = "continuation")]
    ContinuationOnly,
    Unsupported,
}
impl ControlSupport {
    /// Whether a control message can reach the work without a new launch.
    pub fn delivers(self) -> bool {
        matches!(self, Self::LiveInjection | Self::MailOnly)
    }
    pub fn continues(self) -> bool {
        self == Self::ContinuationOnly
    }
    pub fn reason(self) -> &'static str {
        match self {
            Self::LiveInjection => "injected at a tool boundary of the live session",
            Self::MailOnly => "delivered as Fabric mail for the session to read",
            Self::ContinuationOnly => {
                "saves input durably for a continuation after settlement without interrupting the running attempt"
            }
            Self::Unsupported => "the adapter offers no control path for this launch",
        }
    }
}

/// Declared control support of one adapter, per launch kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlCapabilities {
    pub lane: ControlSupport,
    pub chair: ControlSupport,
}
impl ControlCapabilities {
    pub fn for_launch(&self, launch: LaunchKind) -> ControlSupport {
        match launch {
            LaunchKind::Lane => self.lane,
            LaunchKind::Chair => self.chair,
        }
    }
}

/// Existing actions listed beside the control path so a console can disable
/// the ones a provider cannot take, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActionSupport {
    pub action: &'static str,
    pub supported: bool,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ControlCapability {
    pub provider: Harness,
    pub launch: LaunchKind,
    pub support: ControlSupport,
    pub transport: Option<ControlTransport>,
    pub reason: &'static str,
    pub actions: Vec<ActionSupport>,
}

fn action(action: &'static str, supported: bool, reason: &'static str) -> ActionSupport {
    ActionSupport {
        action,
        supported,
        reason,
    }
}

/// The published matrix: one row per adapter and launch kind.
pub fn control_capabilities() -> Vec<ControlCapability> {
    let mut rows = Vec::new();
    for spec in crate::ADAPTER_SPECS {
        for launch in [LaunchKind::Lane, LaunchKind::Chair] {
            let support = spec.capabilities.control.for_launch(launch);
            let lane = launch == LaunchKind::Lane;
            let owned = |ok: bool, no: &'static str| if ok { "supported" } else { no };
            rows.push(ControlCapability {
                provider: spec.id,
                launch,
                support,
                transport: if support.continues() {
                    Some(ControlTransport::ProviderContinuation)
                } else {
                    support.delivers().then_some(ControlTransport::FabricMail)
                },
                reason: support.reason(),
                actions: vec![
                    action("cancel", lane, owned(lane, "applies to lanes only")),
                    action(
                        "resume",
                        lane && spec.capabilities.launch.resume.value,
                        owned(
                            lane && spec.capabilities.launch.resume.value,
                            "the adapter has no provider continuation",
                        ),
                    ),
                    action(
                        "land",
                        lane && spec.capabilities.launch.write.value,
                        owned(
                            lane && spec.capabilities.launch.write.value,
                            "only worktree writers land",
                        ),
                    ),
                ],
            });
        }
    }
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlKind {
    Steer,
    ChairMessage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlState {
    Queued,
    Offered,
    Acknowledged,
    Unsupported,
}

/// Receipt for one control request. `unsupported` records no side effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ControlReceipt {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub operation_id: OperationId,
    pub control: ControlKind,
    /// The attempt ID or exact `HOST/PROJECT/SESSION` target.
    pub target: String,
    pub launch: LaunchKind,
    pub support: ControlSupport,
    pub transport: Option<ControlTransport>,
    pub state: ControlState,
    pub reason: String,
    pub message_id: Option<MessageId>,
}

// Flattened into `ControlResult::Control`: a single-pass reader keeps that chain
// at one flatten level while retaining unknown fields for round trips.
crate::deserialize_with_extra!(ControlReceipt {
    extra: extra,
    required {
        operation_id: OperationId,
        control: ControlKind,
        target: String,
        launch: LaunchKind,
        support: ControlSupport,
        state: ControlState,
        reason: String,
    }
    optional {
        transport: Option<ControlTransport>,
        message_id: Option<MessageId>,
    }
});

/// Stable refusal code for an unsupported control receipt. Every edge that
/// reports one, CLI or relay, uses this code and `ControlReceipt::refusal_message`.
pub const CONTROL_UNSUPPORTED: &str = "control_unsupported";
pub const CONTROL_UNSUPPORTED_REPAIR: &str = "Read `provenant help --all --json` provider_controls for what each provider supports; use `provenant retry` to continue a lane.";

impl ControlReceipt {
    pub fn refusal_message(&self) -> String {
        format!(
            "control unsupported: {}; use `provenant retry` to continue the lane",
            self.reason
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_keeps_unknown_fields_without_a_flatten_chain() {
        let wire = serde_json::json!({
            "operation_id": "op-1",
            "control": "steer",
            "target": "HOST/PROJECT/SESSION",
            "launch": "lane",
            "support": "unsupported",
            "state": "unsupported",
            "reason": "no",
            "transport": null,
            "message_id": null,
            "from_a_newer_writer": true,
        });
        let receipt: ControlReceipt = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&receipt).unwrap(), wire);
    }

    #[test]
    fn receipt_rejects_duplicate_required_and_optional_fields() {
        let base = r#""operation_id":"op-1","control":"steer","target":"host","launch":"lane","support":"unsupported","state":"unsupported","reason":"no""#;
        for duplicate in [
            r#""reason":"again""#,
            r#""transport":null,"transport":null""#,
        ] {
            let input = format!("{{{base},{duplicate}}}");
            let error = serde_json::from_str::<ControlReceipt>(&input).unwrap_err();
            assert!(error.to_string().contains("duplicate field"), "{error}");
        }
    }

    #[test]
    fn matrix_has_one_row_per_adapter_and_launch_kind() {
        let rows = control_capabilities();
        assert_eq!(rows.len(), crate::ADAPTER_SPECS.len() * 2);
        for spec in crate::ADAPTER_SPECS {
            for launch in [LaunchKind::Lane, LaunchKind::Chair] {
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.provider == spec.id && row.launch == launch)
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn lanes_publish_the_transport_their_control_support_uses() {
        for row in control_capabilities() {
            assert_eq!(
                row.transport.is_some(),
                row.support.delivers() || row.support.continues()
            );
            if row.launch == LaunchKind::Lane {
                assert!(!row.support.delivers(), "{:?}", row.provider);
                assert_eq!(
                    row.transport,
                    row.support
                        .continues()
                        .then_some(ControlTransport::ProviderContinuation)
                );
            }
        }
    }

    #[test]
    fn resumable_adapters_publish_continuation_and_commands_are_unsupported() {
        for row in control_capabilities()
            .iter()
            .filter(|row| row.launch == LaunchKind::Lane)
        {
            let resumable = row.provider.spec().capabilities.launch.resume.value;
            assert_eq!(
                row.support,
                if resumable {
                    ControlSupport::ContinuationOnly
                } else {
                    ControlSupport::Unsupported
                }
            );
            let resume = row.actions.iter().find(|a| a.action == "resume").unwrap();
            assert_eq!(resume.supported, resumable);
        }
    }

    #[test]
    fn matrix_serialises_stable_names() {
        let row = control_capabilities().remove(0);
        let value = serde_json::to_value(&row).unwrap();
        assert_eq!(value["provider"], "claude");
        assert_eq!(value["launch"], "lane");
        assert_eq!(value["support"], "continuation");
        assert_eq!(value["transport"], "provider_continuation");
        assert_eq!(
            serde_json::from_value::<ControlSupport>(serde_json::json!("continuation")).unwrap(),
            ControlSupport::ContinuationOnly
        );
        assert!(
            serde_json::from_value::<ControlSupport>(serde_json::json!("continuation_only"))
                .is_err()
        );
        let names: Vec<_> = value["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["action"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["cancel", "resume", "land"]);
    }
}
