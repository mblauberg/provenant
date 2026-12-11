//! Lane controls: the one service that delivers a steer to a lane and a message
//! to a chair session. Every control is a variant of [`ControlInput`] handled
//! in one match here; a new control adds a variant, not a peer frame or a ledger
//! tag. No provider or app dependency. A control only delivers text; it never
//! approves, merges or lands anything.
use crate::{
    coordination::{
        CoordinationError,
        input::{InputError, ValidateInput},
    },
    identity::{Identity, chair_session_mailbox},
};
use provenant_core::{
    ActorId, AttemptId, CancelToken, Clock, MessageId, OperationId, StateRoot, WaitTransport,
};
use provenant_fabric_store::{Request, Store};
use provenant_records::{
    Harness, RecordHeader, WorkKey,
    control::{
        CONTROL_TEXT_BYTES, ControlKind, ControlReceipt, ControlState, ControlSupport,
        ControlTransport, InteractionChannel, LaunchKind,
    },
};
use serde::{Deserialize, Serialize};

/// Tag bound into every stored control operation, beside the frozen input.
const LEDGER_TAG: &str = "control_v1";

/// Verified provenance for a graph attempt that is steered across hosts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphSteerContext {
    pub launch_actor: ActorId,
    pub launch_operation: OperationId,
    pub origin_work_key: WorkKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlInput {
    /// Steer a lane. Only the lane receives it; no gate, merge or landing moves.
    Steer {
        #[serde(flatten)]
        extra: provenant_records::ExtraFields,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        graph_context: Option<GraphSteerContext>,
        attempt: AttemptId,
        text: String,
        operation_id: Option<OperationId>,
        /// Request the session-preserving restart (the `--now` delivery mode).
        /// Queued delivery leaves the attempt running; old peers default to it.
        #[serde(default)]
        now: bool,
    },
    /// Message an exact registered chair session through Fabric mail.
    ChairMessage {
        #[serde(flatten)]
        extra: provenant_records::ExtraFields,
        session: String,
        text: String,
        channel: InteractionChannel,
        operation_id: Option<OperationId>,
    },
}

/// Receipt for a control. A refusal is a receipt with state `unsupported`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ControlResult {
    Control {
        #[serde(flatten)]
        receipt: ControlReceipt,
    },
}

impl ControlResult {
    pub fn into_receipt(self) -> ControlReceipt {
        match self {
            Self::Control { receipt } => receipt,
        }
    }

    /// An unsupported control receipt is a refusal at every edge, not a success.
    pub fn unsupported_control(&self) -> Option<&ControlReceipt> {
        match self {
            Self::Control { receipt } if receipt.state == ControlState::Unsupported => {
                Some(receipt)
            }
            Self::Control { .. } => None,
        }
    }
}

/// Owner response, including domain refusals without losing their stable code.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlReply {
    Ok {
        #[serde(flatten)]
        extra: provenant_records::ExtraFields,
        result: Box<ControlResult>,
    },
    Error {
        #[serde(flatten)]
        extra: provenant_records::ExtraFields,
        code: String,
        message: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("control operation {operation_id}: {source}")]
    Mutation {
        operation_id: OperationId,
        #[source]
        source: Box<ControlError>,
    },
    #[error("invalid control field: {0}")]
    Invalid(&'static str),
    #[error("operation ID conflicts with an earlier control operation")]
    OperationConflict,
    #[error("control target conflicts with current state")]
    Conflict,
    #[error("control operation is not available inside a worker lane")]
    LaneMutation,
    #[error("control owner is unavailable in this build")]
    OwnerUnavailable,
    #[error("control target lookup failed: {0}")]
    TargetLookup(String),
    #[error("steering could not be queued: {0}")]
    Steer(String),
    #[error("steering has no graph continuation turn for this attempt")]
    SteerNoTurn,
    #[error(
        "this running attempt has no retained provider session for its route; the attempt was left running; start a new round on the same worktree with `provenant run implement --worktree WORKTREE --brief-file FILE`"
    )]
    SteerSessionUnavailable,
    #[error(transparent)]
    Store(provenant_fabric_store::Error),
    #[error(transparent)]
    Coordination(#[from] CoordinationError),
}

impl From<provenant_fabric_store::Error> for ControlError {
    fn from(error: provenant_fabric_store::Error) -> Self {
        match error {
            provenant_fabric_store::Error::Conflict => Self::Conflict,
            provenant_fabric_store::Error::Invalid(
                "operation ID reused with a different request",
            ) => Self::OperationConflict,
            other => Self::Store(other),
        }
    }
}

impl ControlError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Mutation { source, .. } => source.code(),
            Self::Invalid(_) => "invalid_input",
            Self::OperationConflict => "operation_conflict",
            Self::Conflict => "conflict",
            Self::LaneMutation => "lane_coordination_refused",
            Self::TargetLookup(_) => "target_lookup_failed",
            Self::Steer(_) => "steer_failed",
            Self::SteerNoTurn => "steer_no_turn",
            Self::SteerSessionUnavailable => "steer_session_unavailable",
            Self::Store(provenant_fabric_store::Error::NotFound) => "not_found",
            Self::Store(provenant_fabric_store::Error::Busy) => "busy",
            Self::Store(provenant_fabric_store::Error::Cancelled) => "cancelled",
            _ => "control_unavailable",
        }
    }
}

/// Where a control request would go, resolved at the composition edge from the
/// run record or the registered chair session. Callers cannot supply it.
#[derive(Debug, Clone)]
pub struct ControlRoute {
    /// Adapter of the attempt; unknown for a chair session.
    pub provider: Option<Harness>,
    pub launch: LaunchKind,
    /// True only for an exact registered chair. Its mail goes to that session's mailbox.
    pub registered: bool,
    /// Exact target text echoed in the receipt.
    pub target: String,
}
pub type ControlLookup<'a> =
    dyn Fn(&ControlInput, &Request<'_>) -> Result<ControlRoute, ControlError> + 'a;
pub type SteerDelivery<'a> = dyn Fn(AttemptId, &OperationId, &str, bool, &Request<'_>) -> Result<MessageId, ControlError>
    + 'a;

/// Shared edge entry: validate the context, open the store and run the control.
#[allow(clippy::too_many_arguments)]
pub fn execute(
    root: &StateRoot,
    identity: &Identity,
    config: &crate::config::FabricConfig,
    in_lane: bool,
    clock: &dyn Clock,
    input: ControlInput,
    cancel: &CancelToken,
    control_lookup: &ControlLookup<'_>,
    steer_delivery: Option<&SteerDelivery<'_>>,
) -> Result<ControlResult, ControlError> {
    validate_request(config, in_lane, &input)?;
    let mut service = ControlService::open(root, identity, clock, cancel)?
        .with_control_lookup(control_lookup)
        .with_steer_fallback(config.steer.fallback);
    if let Some(delivery) = steer_delivery {
        service = service.with_steer_delivery(delivery);
    }
    service.execute(input, cancel)
}

/// Context-only validation runs before either transport opens a coordination store.
pub fn validate_request(
    config: &crate::config::FabricConfig,
    in_lane: bool,
    input: &ControlInput,
) -> Result<(), ControlError> {
    input.validate()?;
    if in_lane {
        return Err(ControlError::LaneMutation);
    }
    let body_limit = usize::try_from(config.limits.body_bytes).unwrap_or(usize::MAX);
    if input.text().len() > body_limit {
        return Err(ControlError::Invalid("text"));
    }
    Ok(())
}

impl ControlInput {
    pub fn kind(&self) -> ControlKind {
        match self {
            Self::Steer { .. } => ControlKind::Steer,
            Self::ChairMessage { .. } => ControlKind::ChairMessage,
        }
    }

    /// The text this control delivers.
    pub fn text(&self) -> &str {
        match self {
            Self::Steer { text, .. } | Self::ChairMessage { text, .. } => text,
        }
    }

    pub fn operation_id(&self) -> Option<&OperationId> {
        match self {
            Self::Steer { operation_id, .. } | Self::ChairMessage { operation_id, .. } => {
                operation_id.as_ref()
            }
        }
    }

    /// Freeze an operation ID before transport so a lost reply is identifiable.
    pub fn freeze_operation(&mut self) -> Result<(), ControlError> {
        let operation = self.operation_mut();
        if operation.is_none() {
            *operation = Some(
                OperationId::parse(&provenant_core::hex(&entropy()?))
                    .map_err(|_| ControlError::Invalid("operation_id"))?,
            );
        }
        Ok(())
    }

    fn operation_mut(&mut self) -> &mut Option<OperationId> {
        match self {
            Self::Steer { operation_id, .. } | Self::ChairMessage { operation_id, .. } => {
                operation_id
            }
        }
    }

    /// Structural bounds are shared with the CLI grammar.
    fn validate_fields(&self) -> Result<(), ControlError> {
        if let Self::ChairMessage { session, .. } = self {
            session_id(session)?;
        }
        bounded(self.text(), CONTROL_TEXT_BYTES, "text")
    }

    pub fn validate(&self) -> Result<(), ControlError> {
        self.validate_fields()?;
        if self.text().trim().is_empty() {
            return Err(ControlError::Invalid("blank message"));
        }
        Ok(())
    }
}

impl ValidateInput for ControlInput {
    fn validate_input(&self, _: WaitTransport) -> Result<(), InputError> {
        self.validate_fields().map_err(|error| {
            InputError::new(match error {
                ControlError::Invalid(field) => field,
                _ => "control",
            })
        })
    }
}

fn bounded(text: &str, max: usize, field: &'static str) -> Result<(), ControlError> {
    if text.is_empty() || text.len() > max || text.contains('\0') {
        return Err(ControlError::Invalid(field));
    }
    Ok(())
}

/// A registered chair session ID: lowercase alphanumerics, then `._-` too.
pub fn session_id(id: &str) -> Result<(), ControlError> {
    if id.is_empty()
        || id.len() > 128
        || id.contains("..")
        || !id
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    {
        return Err(ControlError::Invalid("session"));
    }
    Ok(())
}

fn entropy() -> Result<[u8; 16], ControlError> {
    provenant_os::fs::entropy_128()
        .map_err(CoordinationError::Entropy)
        .map_err(Into::into)
}

pub struct ControlService<'a> {
    store: Store,
    control_lookup: Option<&'a ControlLookup<'a>>,
    steer_delivery: Option<&'a SteerDelivery<'a>>,
    steer_fallback: crate::config::SteerFallback,
    identity: &'a Identity,
    clock: &'a dyn Clock,
}
impl<'a> ControlService<'a> {
    pub fn open(
        root: &StateRoot,
        identity: &'a Identity,
        clock: &'a dyn Clock,
        cancel: &CancelToken,
    ) -> Result<Self, ControlError> {
        let request = Request { clock, cancel };
        Ok(Self {
            store: Store::open(root, &request)?,
            control_lookup: None,
            steer_delivery: None,
            steer_fallback: crate::config::SteerFallback::default(),
            identity,
            clock,
        })
    }

    pub fn with_control_lookup(mut self, lookup: &'a ControlLookup<'a>) -> Self {
        self.control_lookup = Some(lookup);
        self
    }

    pub fn with_steer_delivery(mut self, delivery: &'a SteerDelivery<'a>) -> Self {
        self.steer_delivery = Some(delivery);
        self
    }

    pub fn with_steer_fallback(mut self, fallback: crate::config::SteerFallback) -> Self {
        self.steer_fallback = fallback;
        self
    }

    /// Run one control exactly once per operation ID: a replay returns the
    /// saved receipt, and a reused ID with different input is refused.
    pub fn execute(
        &self,
        mut input: ControlInput,
        cancel: &CancelToken,
    ) -> Result<ControlResult, ControlError> {
        input.validate()?;
        let request = Request {
            clock: self.clock,
            cancel,
        };
        request.check()?;
        let id = match input.operation_id() {
            Some(id) => id.clone(),
            None => OperationId::parse(&provenant_core::hex(&entropy()?))
                .map_err(|_| ControlError::Invalid("operation_id"))?,
        };
        *input.operation_mut() = Some(id.clone());
        let result = (|| {
            let frozen = (LEDGER_TAG, &input);
            if let Some(saved) = self.store.coordination_replay(
                self.identity.project,
                self.identity.inbox.actor,
                &id,
                &frozen,
                &request,
            )? {
                return Ok(saved);
            }
            let route =
                self.control_lookup.ok_or(ControlError::OwnerUnavailable)?(&input, &request)?;
            let support = self.support(&route);
            // Refused before any side effect, so nothing is recorded.
            if !self.admits(&input, &route, support) {
                return Ok(self.receipt(&input, &id, &route, support, None));
            }
            self.store.coordination_operation(
                self.identity.project,
                self.identity.inbox.actor,
                &id,
                &frozen,
                &request,
                || self.deliver(&input, &id, &route, support, &request),
            )
        })();
        result.map_err(|source| ControlError::Mutation {
            operation_id: id,
            source: Box::new(source),
        })
    }

    /// The matrix row for the route; a chair session has no recorded provider,
    /// so its delivery is the provider-neutral Fabric mail path.
    fn support(&self, route: &ControlRoute) -> ControlSupport {
        match (route.provider, route.launch) {
            (Some(provider), launch) => provider.spec().capabilities.control.for_launch(launch),
            // An attempt with no recorded adapter cannot be steered.
            (None, LaunchKind::Lane) => ControlSupport::Unsupported,
            (None, LaunchKind::Chair) => ControlSupport::MailOnly,
        }
    }

    /// Whether this edge can deliver the control on this route.
    fn admits(&self, input: &ControlInput, route: &ControlRoute, support: ControlSupport) -> bool {
        match input {
            ControlInput::Steer { .. } => {
                let queued_continuation = route.launch == LaunchKind::Lane
                    && self.steer_delivery.is_some()
                    && (support.continues()
                        || self.steer_fallback == crate::config::SteerFallback::FreshWithHandoff);
                queued_continuation || (support.delivers() && route.registered)
            }
            ControlInput::ChairMessage { .. } => support.delivers() && route.registered,
        }
    }

    /// The one delivery match: each control has exactly one effect.
    fn deliver(
        &self,
        input: &ControlInput,
        operation: &OperationId,
        route: &ControlRoute,
        support: ControlSupport,
        request: &Request<'_>,
    ) -> Result<ControlResult, ControlError> {
        let message_id = match input {
            ControlInput::Steer {
                attempt, text, now, ..
            } => self.send_steer(*attempt, operation, route, text, *now, request)?,
            ControlInput::ChairMessage {
                session,
                text,
                channel,
                ..
            } => self.send_chair_message(session, text, *channel, route, request)?,
        };
        Ok(self.receipt(input, operation, route, support, Some(message_id)))
    }

    fn receipt(
        &self,
        input: &ControlInput,
        operation: &OperationId,
        route: &ControlRoute,
        support: ControlSupport,
        message_id: Option<MessageId>,
    ) -> ControlResult {
        let delivered = message_id.is_some();
        let steer = input.kind() == ControlKind::Steer;
        ControlResult::Control {
            receipt: ControlReceipt {
                extra: Default::default(),
                operation_id: operation.clone(),
                control: input.kind(),
                target: route.target.clone(),
                launch: route.launch,
                support,
                transport: if delivered && steer && support.continues() {
                    Some(ControlTransport::ProviderContinuation)
                } else if delivered && steer {
                    None
                } else {
                    delivered.then_some(ControlTransport::FabricMail)
                },
                state: if delivered {
                    ControlState::Queued
                } else {
                    ControlState::Unsupported
                },
                reason: if delivered && steer && !support.continues() {
                    "input is durably saved for a fresh turn under domains.fabric.steer.fallback = fresh_with_handoff; the running attempt is not interrupted".into()
                } else if delivered && steer {
                    "input is durably saved for the next turn; the running attempt is not interrupted".into()
                } else if !delivered && support.continues() {
                    "this owner edge cannot persist continuation input".into()
                } else if !delivered
                    && steer
                    && self.steer_fallback == crate::config::SteerFallback::Refuse
                {
                    "the route does not support continuation and domains.fabric.steer.fallback is refuse".into()
                } else {
                    support.reason().into()
                },
                message_id,
            },
        }
    }

    /// Persist the exact steering text with the run owner. Its shared stream
    /// decoder may retain a session for the next turn.
    fn send_steer(
        &self,
        attempt: AttemptId,
        operation: &OperationId,
        route: &ControlRoute,
        text: &str,
        now: bool,
        request: &Request<'_>,
    ) -> Result<MessageId, ControlError> {
        if route.launch != LaunchKind::Lane {
            return Err(ControlError::Invalid("steer continuation route"));
        }
        self.steer_delivery.ok_or(ControlError::OwnerUnavailable)?(
            attempt, operation, text, now, request,
        )
    }

    /// Queue the text as Fabric mail to the exact chair actor. This is the
    /// only effect: it cannot move a gate or landing.
    fn send_chair_message(
        &self,
        session: &str,
        text: &str,
        channel: InteractionChannel,
        route: &ControlRoute,
        request: &Request<'_>,
    ) -> Result<MessageId, ControlError> {
        // Only a registered chair receives mail, and only in its own session mailbox.
        if !route.registered {
            return Err(ControlError::Invalid("control target"));
        }
        let recipient = chair_session_mailbox(self.identity.project, session);
        let at = self.clock.wall_now().map_err(CoordinationError::from)?;
        let message_id = MessageId::from_bytes(entropy()?);
        let body = serde_json::to_string(&serde_json::json!({
            "schema_version": 1,
            "kind": "chair_message",
            "target": route.target,
            "channel": channel,
            "text": text,
            "authority": "This message is guidance for the session. It is not an approval, review receipt, merge or landing, and grants no new authority."
        }))
        .map_err(CoordinationError::ResponseEncoding)?;
        self.store.send(
            &provenant_fabric_store::Message {
                extra: Default::default(),
                header: RecordHeader::V1,
                project: self.identity.project,
                id: message_id,
                sender: self.identity.inbox.actor,
                recipients: vec![recipient],
                conversation: None,
                kind: provenant_fabric_store::MessageKind::Note,
                body,
                artifacts: vec![],
                reply_to: None,
                created_at: at,
            },
            request,
        )?;
        Ok(message_id)
    }
}

#[cfg(test)]
mod tests;
