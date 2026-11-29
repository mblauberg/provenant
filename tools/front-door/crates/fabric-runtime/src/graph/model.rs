use super::*;

mod finding;
pub use finding::*;
mod pending_steer;
pub use pending_steer::*;

/// The checkpoint wire spelling of a template layer. This field is covered by
/// the checkpoint digest, so its bytes stay as deployed while the in-memory
/// type is the shared `Layer`. The adapter is private: a value that is not one
/// of the four declared spellings is a decode error, never a fallback.
/// Spec: docs/specs/state.md#every-setting-reports-its-layer
mod template_layer_wire {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Wire {
        Bundled,
        User,
        Repository,
        Inline,
    }

    impl Wire {
        fn layer(self) -> Layer {
            match self {
                Self::Bundled => Layer::Default,
                Self::User => Layer::Host,
                Self::Repository => Layer::Project,
                Self::Inline => Layer::Launch,
            }
        }

        fn from_layer(layer: Layer) -> Option<Self> {
            match layer {
                Layer::Default => Some(Self::Bundled),
                Layer::Host => Some(Self::User),
                Layer::Project => Some(Self::Repository),
                Layer::Launch => Some(Self::Inline),
                _ => None,
            }
        }
    }

    pub(super) fn serialize<S>(
        layers: &std::collections::BTreeMap<String, Layer>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        use serde::{Serialize, ser::Error};
        layers
            .iter()
            .map(|(name, layer)| {
                Wire::from_layer(*layer)
                    .map(|wire| (name, wire))
                    .ok_or_else(|| S::Error::custom("undeclared template layer"))
            })
            .collect::<Result<std::collections::BTreeMap<_, _>, _>>()?
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<std::collections::BTreeMap<String, Layer>, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::Deserialize;
        Ok(
            std::collections::BTreeMap::<String, Wire>::deserialize(deserializer)?
                .into_iter()
                .map(|(name, wire)| (name, wire.layer()))
                .collect(),
        )
    }
}

pub(super) fn is_false(value: &bool) -> bool {
    !value
}

/// Config keys for the sealed delivery queue settings.
pub const QUEUE_MAX_PARALLEL_KEY: &str = "domains.fabric.queue.max_parallel";
pub const QUEUE_CI_SLOTS_KEY: &str = "domains.fabric.queue.ci_slots";
pub const QUEUE_PREP_RETRIES_KEY: &str = "domains.fabric.queue.prep_retries";
pub const REVIEW_LATER_ROUNDS_KEY: &str = "domains.review.later_rounds";
pub const REVIEW_ADJUDICATOR_ROUTE_KEY: &str = "domains.review.adjudicator_route";
pub const REVIEW_ACCEPT_BELOW_KEY: &str = "domains.review.accept_below";
pub const REVIEW_EVIDENCE_RETRIES_KEY: &str = "domains.review.evidence_retries";
pub const REVIEW_LENS_RETRY_KEY: &str = "domains.review.lens_retry";

/// Whether review after round one covers only the attributable delta or the
/// full head. This value is sealed with the graph checkpoint at admission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRounds {
    #[default]
    Delta,
    Full,
}

/// Review convergence settings resolved once when a graph is first admitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewPolicy {
    pub later_rounds: provenant_records::Sourced<ReviewRounds>,
    pub adjudicator_route: provenant_records::Sourced<String>,
    pub accept_below: provenant_records::Sourced<AcceptBelow>,
    pub evidence_retries: provenant_records::Sourced<usize>,
    pub lens_retry: provenant_records::Sourced<usize>,
}

/// Optional review settings supplied at graph, node, or route scope before
/// admission resolves and seals the effective policy.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewPolicyOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub later_rounds: Option<ReviewRounds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjudicator_route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_below: Option<AcceptBelow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_retries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens_retry: Option<usize>,
}

impl Default for ReviewPolicy {
    fn default() -> Self {
        fn sourced<T>(value: T) -> provenant_records::Sourced<T> {
            provenant_records::Sourced {
                value,
                source: provenant_records::Source {
                    layer: provenant_records::Layer::Default,
                    origin: None,
                },
            }
        }
        Self {
            later_rounds: sourced(ReviewRounds::Delta),
            adjudicator_route: sourced("principal".into()),
            accept_below: sourced(AcceptBelow::High),
            evidence_retries: sourced(2),
            lens_retry: sourced(1),
        }
    }
}

impl ReviewPolicy {
    /// A pre-policy checkpoint used `blocking` for the delivery gate. Keep that
    /// behavior deterministic when replaying one of those checkpoints.
    pub fn legacy() -> Self {
        let mut policy = Self::default();
        policy.accept_below.value = AcceptBelow::Blocking;
        policy
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.adjudicator_route.value.trim().is_empty()
            || self.adjudicator_route.value.len() > 128
            || provenant_core::valid_name(&self.adjudicator_route.value).is_none()
        {
            return Err("review.adjudicator_route must be a non-empty route alias");
        }
        Ok(())
    }
}

/// Effective values and their sources, sealed before queue admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueKnobs {
    pub max_parallel: provenant_records::Sourced<usize>,
    pub ci_slots: provenant_records::Sourced<usize>,
    pub prep_retries: provenant_records::Sourced<usize>,
}

impl Default for QueueKnobs {
    fn default() -> Self {
        fn shipped(value: usize) -> provenant_records::Sourced<usize> {
            provenant_records::Sourced {
                value,
                source: provenant_records::Source {
                    layer: provenant_records::Layer::Default,
                    origin: None,
                },
            }
        }
        Self {
            max_parallel: shipped(4),
            ci_slots: shipped(1),
            prep_retries: shipped(2),
        }
    }
}

impl QueueKnobs {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_parallel.value == 0 {
            return Err("queue.max_parallel must be positive");
        }
        Ok(())
    }
}

/// Ordered route-tier aliases. Rung zero is the first attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EscalateSpec {
    pub ladder: Vec<String>,
    pub max_ci_rounds: usize,
}

impl Default for EscalateSpec {
    fn default() -> Self {
        Self {
            ladder: ["junior", "senior", "principal"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            max_ci_rounds: 3,
        }
    }
}

impl EscalateSpec {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.ladder.is_empty()
            || self
                .ladder
                .iter()
                .any(|alias| provenant_core::valid_name(alias).is_none())
        {
            return Err("escalate.ladder must contain route-tier aliases");
        }
        if self.max_ci_rounds == 0 {
            return Err("escalate.max_ci_rounds must be positive");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeliveryReviewSpec {
    pub shape: provenant_records::graph::ReviewShape,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_below: Option<AcceptBelow>,
}

/// Host retry policy sealed with the attempt before a launch can fail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRetryPolicy {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub limit: u8,
    pub limit_source: String,
    pub first_seconds: u64,
    pub max_seconds: u64,
}

impl Default for LaunchRetryPolicy {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            limit: 3,
            limit_source: "default".into(),
            first_seconds: 5,
            max_seconds: 600,
        }
    }
}

/// Persisted launch allowance, sealed before writer binding, with an optional
/// retry wake after a transient failure. The allowance is retained for the
/// node's current attempt, so a retry observes or relaunches that attempt
/// without renewing its deadline or launching a duplicate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRetry {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    /// Retry limit and timing fixed for this attempt.
    pub policy: LaunchRetryPolicy,
    /// Failed launches so far, counting the initial launch.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub failures: u8,
    /// Replays of a submission whose outcome the peer has not yet answered.
    /// They spend no launch retry; only the admission deadline bounds them.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub unresolved: u8,
    /// Absolute end of this attempt's launch admission window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<provenant_core::WallTime>,
    /// Earliest next launch, for the host tick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_at: Option<provenant_core::WallTime>,
    /// Why the last launch failed, bounded, kept for status while waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Persisted, bounded re-observation of custody after a pre-launch refusal.
/// The attempt identity prevents a replay from renewing the evidence window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackEvidenceRetry {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub key: AttemptKey,
    pub attempt_ref: String,
    pub deadline: provenant_core::WallTime,
    pub wake_at: provenant_core::WallTime,
}

/// Canonical encoding length, or `usize::MAX` when the value cannot be encoded.
pub(super) fn canonical_len<T: Serialize>(value: &T) -> usize {
    CanonicalV1::bytes(value).map_or(usize::MAX, |bytes| bytes.as_bytes().len())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphDocument {
    /// Queue CI lease wait resolved from the authenticated item configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_ci_wait: Option<provenant_records::Sourced<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueKnobs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_base: Option<String>,
    /// Review resolution inputs retained with the submitted graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<provenant_routing::ReviewRequest>,
    /// Review convergence overrides applied to this graph before admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_policy: Option<ReviewPolicyOverride>,
    /// Written by the host at admission; a caller-supplied value is overwritten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<provenant_records::subject::PinnedSubject>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<provenant_records::run::WorkContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_patch: Option<super::patch::Patch>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub template_library: std::collections::BTreeMap<String, super::template::Template>,
    #[serde(
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty",
        with = "template_layer_wire"
    )]
    pub template_layers: std::collections::BTreeMap<String, super::template::Layer>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub template_resolvers: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_origin_work_key: Option<provenant_records::WorkKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_tier_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<GraphProvenance>,
    /// Route exclusions inherited by every node launched from this graph.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Network policy inherited by every node launched from this graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<GraphNetwork>,
    /// Capabilities added to each launched node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capability: Vec<String>,
    /// Capabilities removed from each launched node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_capability: Vec<String>,
    /// Digest of the normalized user submission used to name/replay this graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_digest: Option<String>,
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration_branch: Option<String>,
    /// A graph may open one PR after all its nodes succeed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<provenant_records::run::DeliveryMode>,
    /// Inbox session for pause asks and decide nodes without their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_session: Option<String>,
    pub schema_version: u64,
    pub graph_id: String,
    pub nodes: Vec<GraphNode>,
}

/// Selects `model`, then `name`, then `alias`. A named model-less entry
/// requires `adapter`, as does a model route.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphRoute {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// A trusted configuration entry for a model-less adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_selection: Option<provenant_records::RouteSelectionReceipt>,
    /// Tier retained across a concrete ladder handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Required provider family selected by a review panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_family: Option<String>,
    /// Peer submission provenance, retained on its route until launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_source_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_requested_route: Option<provenant_records::run::RequestedRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_network: Option<provenant_records::run::NetworkAccess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_retry_limit: Option<u8>,
    /// Partial review settings authored for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_policy: Option<ReviewPolicyOverride>,
    /// Effective review settings sealed for this route at admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_review_policy: Option<ReviewPolicy>,
}

/// The selector used when launching a graph route.
pub enum GraphRouteSelector<'a> {
    Model(&'a str),
    Adapter(&'a str),
    Alias(Option<&'a str>),
}

impl GraphRoute {
    /// Whether an attempt launched on `self`, as the plan now expands it, may carry
    /// `launched`. The sealed effective review policy is a host annotation added
    /// when a replanned preview is resolved; a plan route that does not carry one
    /// matches the launched route without it.
    #[must_use]
    pub fn launched_as(&self, launched: &Self) -> bool {
        self == launched
            || (self.effective_review_policy.is_none()
                && Self {
                    effective_review_policy: None,
                    ..launched.clone()
                } == *self)
    }

    pub fn selector(&self) -> GraphRouteSelector<'_> {
        match (self.model.as_deref(), self.name.as_deref()) {
            (Some(model), _) => GraphRouteSelector::Model(model),
            (None, Some(name)) => GraphRouteSelector::Adapter(name),
            (None, None) => GraphRouteSelector::Alias(self.alias.as_deref()),
        }
    }
}

/// Submission metadata that remains attached to its graph document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<provenant_core::OperationId>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub parameters: serde_json::Map<String, serde_json::Value>,
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
}

/// Network policy accepted on a graph document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphNetwork {
    On,
    Off,
}

/// Host-only inputs retained for advancement after the submitting process exits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphExecution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_origin_context: Option<provenant_records::run::WorkContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_submission_digest: Option<provenant_core::Digest>,
    /// Requester PATH retained for native lane launches after handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester_path: Option<Vec<u8>>,
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    /// One stored authority for graph-wide bases; checkpoint and output
    /// fields are projections derived from this binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bases: Option<GraphBaseBinding>,
    pub directory: std::path::PathBuf,
    pub document: GraphDocument,
}

/// Typed graph-wide bases pinned at admission. Checkpoint and its consumers
/// share this one durable binding; strings in manifests and land records are
/// projections of these object IDs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphBaseBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<provenant_core::GitOid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<provenant_core::GitOid>,
}

impl GraphBaseBinding {
    /// The sole representation of an execution without configured bases is `None`.
    pub fn new(
        review: Option<provenant_core::GitOid>,
        integration: Option<provenant_core::GitOid>,
    ) -> Option<Self> {
        (review.is_some() || integration.is_some()).then_some(Self {
            review,
            integration,
        })
    }
}

impl GraphExecution {
    /// Keeps the host-bound bases self-consistent and consistent with the
    /// admitted subject: when both carry a review base they must name the same
    /// commit. Absence on either side is allowed, so graphs admitted before
    /// this field existed (subject `None`) still validate.
    pub(super) fn valid_bases(&self) -> bool {
        let (review, integration) = self
            .bases
            .map_or((None, None), |bases| (bases.review, bases.integration));
        self.bases == GraphBaseBinding::new(review, integration)
            && self
                .document
                .review_base
                .as_deref()
                .is_none_or(|reference| reference.is_empty() || review.is_some())
            && self
                .document
                .integration_branch
                .as_deref()
                .is_none_or(|reference| reference.is_empty() || integration.is_some())
            && self
                .document
                .subject
                .as_ref()
                .and_then(|subject| subject.base)
                .is_none_or(|base| review.is_none_or(|review| review == base))
    }
}

/// `route` remains the one-route form. A node may instead provide ordered
/// `routes`; supplying both is invalid.
/// A family constraint resolved at launch from the node's source writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistinctFrom {
    /// The nearest writing node along the source chain.
    Writer,
    /// Every upstream node this one depends on, transitively.
    Dependencies,
}

/// How firmly a node's family separation binds the router.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FamilyStrength {
    /// Substitute a route in an excluded family when none outside them is ready.
    #[default]
    Prefer,
    /// Fail the attempt rather than route inside an excluded family.
    Require,
}

/// How the router honoured a node's family separation, recorded at settlement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilySeparation {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub strength: FamilyStrength,
    /// Families that served the upstream attempts.
    pub excluded: Vec<String>,
    /// Sibling families avoided when possible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preferred: Vec<String>,
    /// Family of the attempt that settled, when it launched.
    pub applied: Option<String>,
    pub outcome: SeparationOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeparationOutcome {
    /// The attempt ran outside every excluded family.
    Separated,
    /// No route outside the excluded families was available.
    Unavailable,
    /// No upstream family was known, so nothing was excluded.
    Unconstrained,
}

// Wire presence is transient decoding metadata, not part of node identity.
#[derive(Clone, Debug, Default)]
pub(super) struct TopologyPresence(pub [bool; 2]);

impl PartialEq for TopologyPresence {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for TopologyPresence {}

/// The refusal for a graph, node or `--set` value that names cloud placement.
pub const CLOUD_PLACEMENT_REMOVED: &str = "invalid input field `attempt.cloud`: cloud placement was removed. Launch a cloud session with `provenant cloud launch --file BRIEF`";

/// Execution specification for an attempt, carrying what a plain lane expresses.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptSpec {
    /// Selected checkout for a live read-only child; omitted uses the graph directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// Peer name or host ID; omitted means local execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Require a confidential-safe route.
    #[serde(default, skip_serializing_if = "is_false")]
    pub confidential: bool,
    /// Sources retained when run controls are merged onto template defaults.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub budget_sources: std::collections::BTreeMap<String, provenant_records::Layer>,
    /// Fresh-token target; zero disables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    /// Action at the target: wrap_up (default), warn or stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_budget: Option<provenant_records::BudgetAction>,
    /// Fractional allowance above the target for one wrap-up continuation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_grace: Option<provenant_records::BudgetGrace>,
    /// Provider execution timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_timeout: Option<u64>,
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    /// Declared project-relative write scope for writer lanes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_scope: Vec<String>,
    /// Typed policy overrides requested by the graph author.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub policy_overrides: std::collections::BTreeMap<String, provenant_records::policy::Strength>,
    /// A writer worktree branch created from base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_worktree: Option<crate::coordination::facade::NewWorktree>,
    /// Account label for routing and quota accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Explicit capabilities granted to this attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Use build-heavy scheduling priority.
    #[serde(default, skip_serializing_if = "is_false")]
    pub build_heavy: bool,
    /// Explicit write roots outside the worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_roots: Vec<String>,
    /// What CI this node's writer runs or waits for: `none`, `targeted` or
    /// `full`. Sets the `lanes.ci_scope` knob for this node alone; omitted
    /// inherits the run's and the host's setting. Advisory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_scope: Option<String>,
    /// Pull-request policy for this node: `never`, `draft` or `allowed`.
    /// Omitted inherits the run's and the host's `lanes.pr` setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    /// Read source pinned by `--isolated`, carried as `lanes.read_source` so
    /// the sealed profile records it at the launch layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_source: Option<String>,
    /// Writer destination from `--destination`, carried as
    /// `lanes.destination.write` at the launch layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    /// Worktree sharing from `--worktree-sharing`, carried as
    /// `lanes.worktree.sharing` at the launch layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_sharing: Option<String>,
    /// Commit only the declared paths when a shared child finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<provenant_records::lane_contract::CommitChoice>,
    /// Carry setting selected for a newly provisioned local writer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry_uncommitted: Option<provenant_records::lane_contract::CarryMode>,
    /// Check mode from `--checks`/`--strict`, carried as `policy.default` at
    /// the launch layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_mode: Option<String>,
    /// The launch layer of the layered brief preamble: a file path carried as
    /// the `lanes.brief_preamble` knob for this node, recorded with its source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preamble_file: Option<String>,
    /// Bundled lane preset applied to this node: `light`. Fills the settings
    /// below that the node leaves unset; an explicit setting always wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// `delivery` (default) keeps the delivery receipt; `none` withholds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipts: Option<String>,
    /// `on` sandboxes this node's lane, `off` runs unsandboxed unless the user
    /// selected a strict parent admission floor, and `auto` (default) runs unsandboxed for every
    /// lane kind. Sets the `lanes.sandbox` knob for this node alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// Same-host access model for this node, passed as `lanes.access`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_access: Option<String>,
    /// The node whose lane or plan admitted this launch. The host reads its
    /// sealed sandbox evidence; authors cannot replace the admission identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_by: Option<String>,
    /// Host-sealed evidence carried to peers and recovery. The shared floor
    /// policy warns by default; strict retains a user-enabled parent sandbox.
    #[serde(default, skip_serializing_if = "is_false")]
    pub parent_sandboxed: bool,
    /// Effective host classification, retained across peer launch and replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_policy: Option<provenant_records::run::LaunchPolicy>,
    /// Declared file inputs, including the original brief file, for host
    /// confidentiality classification before any provider is selected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy_inputs: Vec<std::path::PathBuf>,
    /// Host-only seal marker; graph authors and peer payloads cannot set it.
    #[serde(skip)]
    pub policy_sealed: bool,
    /// Accepted profile restored by the host, including effective knobs and
    /// their sources. Replays must not rebuild it from current host defaults.
    #[serde(skip)]
    pub sealed_profile: Option<provenant_records::run::HarnessProfile>,
}

/// The `light` preset: no private source view and no delivery receipt.
pub const LIGHT_PRESET: &str = "light";

/// The policy.default strength a launch check mode selects. `on` leaves the
/// layered configuration alone, so it produces no override.
fn checks_default(mode: &str) -> Option<&'static str> {
    match provenant_records::policy::ChecksMode::from_checks(mode) {
        Some(provenant_records::policy::ChecksMode::Warn) => Some("warn"),
        Some(provenant_records::policy::ChecksMode::Strict) => Some("refuse"),
        Some(provenant_records::policy::ChecksMode::Off) => Some("off"),
        Some(provenant_records::policy::ChecksMode::On) | None => None,
    }
}

impl AttemptSpec {
    /// The attempt as it may cross a host boundary.
    ///
    /// This is an allowlist, not a list of fields to scrub: a new
    /// [`AttemptSpec`] field stays host-local until it is named here. Fields
    /// that name a sender-local filesystem path (`directory`, `policy_inputs`,
    /// `write_scope`, `write_roots`), sender placement (`host`), arbitrary
    /// extension state (`extra`) and host-only replay state (`policy_sealed`,
    /// `sealed_profile`) are deliberately absent, so they cannot reach a peer
    /// document. A `new_worktree` names only a branch and a base ref, never a
    /// path, so it is retained: the receiver provisions the writer in its own
    /// clone instead of inheriting a caller path. The sealed classification
    /// (`confidential`, `launch_policy`, `parent_sandboxed`) and the remaining
    /// launch controls are carried, so the receiver does not downgrade or lose
    /// them.
    pub fn peer_bound(&self) -> Self {
        Self {
            new_worktree: self.new_worktree.clone(),
            confidential: self.confidential,
            budget_sources: self.budget_sources.clone(),
            token_budget: self.token_budget,
            on_budget: self.on_budget,
            budget_grace: self.budget_grace,
            provider_timeout: self.provider_timeout,
            policy_overrides: self.policy_overrides.clone(),
            account: self.account.clone(),
            capabilities: self.capabilities.clone(),
            build_heavy: self.build_heavy,
            ci_scope: self.ci_scope.clone(),
            pr: self.pr.clone(),
            read_source: self.read_source.clone(),
            destination: self.destination.clone(),
            worktree_sharing: self.worktree_sharing.clone(),
            carry_uncommitted: self.carry_uncommitted,
            checks_mode: self.checks_mode.clone(),
            preamble_file: self.preamble_file.clone(),
            preset: self.preset.clone(),
            receipts: self.receipts.clone(),
            sandbox: self.sandbox.clone(),
            lane_access: self.lane_access.clone(),
            admitted_by: self.admitted_by.clone(),
            parent_sandboxed: self.parent_sandboxed,
            launch_policy: self.launch_policy.clone(),
            ..Self::default()
        }
    }

    /// Whether the preset name is one this build bundles.
    pub fn preset_known(&self) -> bool {
        self.preset
            .as_deref()
            .is_none_or(|name| name == LIGHT_PRESET)
    }

    fn preset_default(&self, light: &'static str) -> Option<&str> {
        (self.preset.as_deref() == Some(LIGHT_PRESET)).then_some(light)
    }

    /// Effective receipts after the preset: `delivery` or `none`.
    pub fn effective_receipts(&self) -> &str {
        self.receipts
            .as_deref()
            .or(self.preset_default("none"))
            .unwrap_or("delivery")
    }

    /// `name=value` knob overrides for the settings this node sets or inherits
    /// from its preset.
    pub fn lane_knobs(&self) -> Vec<String> {
        let mut knobs = Vec::new();
        if let Some(budget) = self.token_budget {
            knobs.push(format!("lanes.token_budget={budget}"));
        }
        if let Some(action) = self.on_budget {
            let name = match action {
                provenant_records::BudgetAction::WrapUp => "wrap_up",
                provenant_records::BudgetAction::Warn => "warn",
                provenant_records::BudgetAction::Stop => "stop",
            };
            knobs.push(format!("lanes.budget_action={name}"));
        }
        if let Some(grace) = self.budget_grace {
            knobs.push(format!("lanes.budget_grace={}", grace.as_fraction()));
        }
        if self.effective_receipts() != "delivery" {
            knobs.push(format!("lanes.receipts={}", self.effective_receipts()));
        }
        if let Some(access) = &self.lane_access {
            knobs.push(format!("lanes.access={access}"));
        }
        if let Some(sandbox) = &self.sandbox {
            knobs.push(format!("lanes.sandbox={sandbox}"));
        }
        if let Some(scope) = &self.ci_scope {
            knobs.push(format!("lanes.ci_scope={scope}"));
        }
        if let Some(policy) = &self.pr {
            knobs.push(format!("lanes.pr={policy}"));
        }
        if let Some(source) = &self.read_source {
            knobs.push(format!("lanes.read_source={source}"));
        }
        if let Some(destination) = &self.destination {
            knobs.push(format!("lanes.destination.write={destination}"));
        }
        if let Some(sharing) = &self.worktree_sharing {
            knobs.push(format!("lanes.worktree.sharing={sharing}"));
        }
        if let Some(mode) = self.carry_uncommitted {
            let mode = match mode {
                provenant_records::lane_contract::CarryMode::Off => "off",
                provenant_records::lane_contract::CarryMode::Tracked => "tracked",
                provenant_records::lane_contract::CarryMode::All => "all",
            };
            knobs.push(format!("lanes.carry_uncommitted={mode}"));
        }
        if let Some(strength) = self.checks_mode.as_deref().and_then(checks_default) {
            knobs.push(format!("policy.default={strength}"));
        }
        // The launch layer of the layered brief preamble. Carried as an
        // attempt input so it travels with the sealed graph and is recorded
        // with its source like any other launch knob.
        if let Some(path) = &self.preamble_file {
            knobs.push(format!("lanes.brief_preamble={path}"));
        }
        knobs
    }

    /// Whether the spec still names the removed cloud placement. Such a node
    /// is refused rather than run locally.
    pub fn names_cloud_placement(&self) -> bool {
        ["cloud", "placement"]
            .iter()
            .any(|field| self.extra.contains_key(*field))
    }

    pub fn is_empty(&self) -> bool {
        self.host.is_none()
            && self.directory.is_none()
            && !self.confidential
            && self.provider_timeout.is_none()
            && self.budget_sources.is_empty()
            && self.token_budget.is_none()
            && self.on_budget.is_none()
            && self.budget_grace.is_none()
            && self.new_worktree.is_none()
            && self.account.is_none()
            && self.capabilities.is_empty()
            && !self.build_heavy
            && self.write_roots.is_empty()
            && self.write_scope.is_empty()
            && self.policy_overrides.is_empty()
            && self.ci_scope.is_none()
            && self.pr.is_none()
            && self.read_source.is_none()
            && self.destination.is_none()
            && self.worktree_sharing.is_none()
            && self.commit.is_none()
            && self.carry_uncommitted.is_none()
            && self.checks_mode.is_none()
            && self.preamble_file.is_none()
            && self.preset.is_none()
            && self.receipts.is_none()
            && self.sandbox.is_none()
            && self.lane_access.is_none()
            && self.admitted_by.is_none()
            && !self.parent_sandboxed
            && self.launch_policy.is_none()
            && self.policy_inputs.is_empty()
    }
}

/// Node spellings that no longer exist, with their replacement. Extra fields are
/// kept for newer writers, so a removed key is refused here rather than ignored.
const REMOVED_NODE_KEYS: &[(&str, &str)] =
    &[("auto_continue_no_work", "on_stop"), ("brief", "prompt")];

fn graph_node_extra<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<provenant_records::ExtraFields, D::Error> {
    let extra = provenant_records::ExtraFields::deserialize(deserializer)?;
    if let Some((removed, replacement)) = REMOVED_NODE_KEYS
        .iter()
        .find(|(removed, _)| extra.contains_key(*removed))
    {
        return Err(serde::de::Error::custom(format!(
            "{removed} was removed; use {replacement}"
        )));
    }
    Ok(extra)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalate: Option<EscalateSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_review: Option<DeliveryReviewSpec>,
    /// Partial review settings authored for this node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_policy: Option<ReviewPolicyOverride>,
    /// Effective review settings sealed for this node at admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_review_policy: Option<ReviewPolicy>,
    /// Untrusted facts for a host-verified queue PR adoption seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_adoption: Option<DeliveryAdoptionIntent>,
    /// The step to take after a stop with a given cause instead of the stop
    /// table's default (`docs/specs/run.md#what-follows-a-stop`).
    #[serde(default, skip_serializing_if = "provenant_records::OnStop::is_empty")]
    pub on_stop: provenant_records::OnStop,
    /// Attempt specification carrying placement, new worktree, account, capability, build weight and write roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// The commit or ref a writer node starts from. On a node that reuses a
    /// worktree this is the merge target for its review range, distinct from
    /// the writer's own head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_base: Option<String>,
    /// Launch conditions resolved at submission; the node is skipped unless every term holds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub when: Vec<WhenTerm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<provenant_records::run::WorkContext>,
    #[serde(flatten, deserialize_with = "graph_node_extra")]
    pub extra: provenant_records::ExtraFields,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub capability_sources: provenant_records::run::CapabilitySources,
    #[serde(skip)]
    pub(super) composite_members: Vec<String>,
    // Expansion journal presence, in composite_members / after_expansion order.
    #[serde(skip)]
    pub(super) topology_present: TopologyPresence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composite: Option<CompositeSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Route this node away from the model families that served its source node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct_from: Option<DistinctFrom>,
    /// `prefer` (the default) or `require`; applies when `distinct_from` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct_strength: Option<FamilyStrength>,
    /// Dispositions each finding must carry at settlement, with a reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispositions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_roots: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// A project-relative file the host stages into the lane for the provider.
    /// The bytes, not the path, cross a peer boundary, so every host places
    /// the same fixture in its own candidate scratch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixture: Option<String>,
    /// Fixture bytes carried across a host boundary, already staged by the
    /// sender; the receiver places them in its own scratch without a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixture_bytes: Option<provenant_records::run::StagedFixture>,
    /// Explicit node capability set; absent inherits the writer project default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceBinding>,
    /// Internal completion edges accept handled gates and inactive paths.
    #[serde(skip)]
    pub(super) after_expansion: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance_checks: Vec<String>,
    #[serde(default, rename = "loop", skip_serializing_if = "Option::is_none")]
    pub loop_body: Option<LoopSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decide: Option<DecideSpec>,
    /// Continue this upstream writer's delivery branch in its worktree. The
    /// host fast-forward pushes the node's commits to that branch only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<LandSpec>,
    #[serde(skip)]
    pub(super) round: Option<LoopRound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<NodeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<GateCondition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<provenant_records::run::DeliveryMode>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_skill_location: bool,
    pub access: AccessMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Head of the local WIP commit made at graph submission, when the dirty
    /// worktree setting chose `wip_commit`. Recorded as a graph event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wip_commit: Option<String>,
    /// A retained-edit warning from the token-free dirty-worktree preflight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_dirty_warning: Option<String>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Wall-clock limit for this node's lane, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_seconds: Option<u64>,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Wait for these nodes to settle without propagating their outcome.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after_settled: Vec<String>,
    /// Allow dependants to proceed after this node fails or is blocked.
    #[serde(default, skip_serializing_if = "is_false")]
    pub advisory: bool,
    /// This decide node is the host-owned repair-scope approval barrier.
    #[serde(default, skip_serializing_if = "is_false")]
    pub repair_scope_gate: bool,
    /// An explicitly detached child may outlive parent cancellation.
    #[serde(default, skip_serializing_if = "is_false")]
    pub detached: bool,
    /// The host must create the declared worktree before launching this writer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub provision_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_behaviour: Option<super::template::ReviewBehaviour>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_requirements: Vec<RemovedRequirement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_lens: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_lens: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub repair_writer: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub repair_triage: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub repair_risk_assessment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub container_retry: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<GraphInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<GraphRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routes: Option<Vec<GraphRoute>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Require this exact, case-sensitive line (ignoring surrounding whitespace)
    /// in a successful result. A missing line fails the node without fallback.
    pub required_verdict: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_findings: bool,
    /// On a CI gate's recovery node: skip when the gate failed with no
    /// findings. Unset, a node skips only if it takes the gate's findings as
    /// an input; `false` always runs it, `true` always skips it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_without_findings: Option<bool>,
}

impl GraphNode {
    /// Host admission outcomes cannot be supplied by a graph or planner.
    pub fn has_host_writer_preflight(&self) -> bool {
        fn raw_has_host_preflight(value: &serde_json::Value) -> bool {
            match value {
                serde_json::Value::Object(fields) => fields.iter().any(|(key, value)| {
                    (matches!(key.as_str(), "wip_commit" | "writer_dirty_warning")
                        && !value.is_null())
                        || raw_has_host_preflight(value)
                }),
                serde_json::Value::Array(values) => values.iter().any(raw_has_host_preflight),
                _ => false,
            }
        }
        self.wip_commit.is_some()
            || self.writer_dirty_warning.is_some()
            || self
                .composite
                .as_ref()
                .is_some_and(|value| value.nodes.iter().any(Self::has_host_writer_preflight))
            || self
                .loop_body
                .as_ref()
                .is_some_and(|value| value.body.iter().any(Self::has_host_writer_preflight))
            || self.plan.as_ref().is_some_and(|plan| {
                plan.fallback.as_ref().is_some_and(|fallback| {
                    fallback.nodes.iter().any(Self::has_host_writer_preflight)
                }) || plan.templates.iter().any(|template| {
                    template.node.iter().any(|(key, value)| {
                        (matches!(key.as_str(), "wip_commit" | "writer_dirty_warning")
                            && !value.is_null())
                            || raw_has_host_preflight(value)
                    }) || template.nodes.iter().any(raw_has_host_preflight)
                })
            })
    }

    /// Construct a composite boundary with the same defaults as a decoded node.
    pub fn composite(id: String, depends_on: Vec<String>, spec: CompositeSpec) -> Self {
        Self {
            id,
            kind: Some(NodeKind::Composite),
            access: AccessMode::ReadOnly,
            depends_on,
            composite: Some(spec),
            ..Self::default()
        }
    }

    pub(super) fn dependencies(&self) -> impl Iterator<Item = &String> {
        self.depends_on
            .iter()
            .chain(self.after_settled.iter())
            .chain(self.after_expansion.iter().filter(|name| {
                !self.depends_on.contains(name) && !self.after_settled.contains(name)
            }))
    }
    pub(super) fn content_bytes(&self) -> usize {
        plans::prompt(self)
            .len()
            .saturating_add(match &self.condition {
                Some(GateCondition::Verdict { expected, .. }) => expected.len(),
                _ => 0,
            })
            .saturating_add(self.decide.as_ref().map_or(0, |spec| spec.question.len()))
    }
}

pub(super) fn expansion_safety_limits(
    limits: &crate::config::GraphLimits,
) -> crate::config::GraphLimits {
    crate::config::GraphLimits {
        nodes: limits.composite_expansion_safety_nodes(),
        // Composite nesting is itself governed by the host's configured
        // expansion depth. Only the construction guard uses a safety floor.
        expansion_depth: limits.expansion_depth,
        edges: usize::MAX,
        routes_per_node: u16::MAX as usize,
        node_prompt_bytes: usize::MAX,
        graph_prompt_bytes: usize::MAX,
        ..limits.clone()
    }
}

/// A host graph limit whose value can be safely reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphLimitKey {
    Nodes,
    Edges,
    RoutesPerNode,
    NodePromptBytes,
    GraphPromptBytes,
    FanOutWidth,
    ExpansionDepth,
}
impl GraphLimitKey {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Edges => "edges",
            Self::RoutesPerNode => "routes_per_node",
            Self::NodePromptBytes => "node_prompt_bytes",
            Self::GraphPromptBytes => "graph_prompt_bytes",
            Self::FanOutWidth => "fan_out_width",
            Self::ExpansionDepth => "expansion_depth",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphStructuralLimit {
    pub key: GraphLimitKey,
    pub actual: usize,
    pub max: usize,
}
impl std::fmt::Display for GraphStructuralLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "limits.{}={} reached ({}); set by domains.fabric.graph.limits",
            self.key.name(),
            self.max,
            self.actual
        )
    }
}

/// Worst-case checkpoint size that exceeded the fixed graph envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEnvelopeLimit {
    pub bound: usize,
}

impl std::fmt::Display for GraphEnvelopeLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "graph checkpoint could reach {} bytes, over its {}-byte limit; split the graph into smaller batches, or use fewer nodes, routes, loop rounds or extensions, or smaller prompts",
            self.bound, MAX_CHECKPOINT_BYTES
        )
    }
}

/// The static admission check that refused a graph. The contained text is the
/// existing operator-facing reason; callers branch on the variant, not text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphOutputField {
    Input,
    CompositeExport,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AdmissionError {
    #[error("{0}")]
    Schema(String),
    #[error("{0}")]
    Composite(String),
    #[error("{0}")]
    Plan(String),
    #[error("{CLOUD_PLACEMENT_REMOVED}")]
    CloudPlacementRemoved,
    #[error("node {node}: dependency cycle")]
    Cycle { node: refusal::GraphIdentifier },
    #[error("node {node}: writer worktree")]
    WriterWorktree { node: refusal::GraphIdentifier },
    #[error("{0}")]
    StructuralLimit(GraphStructuralLimit),
    #[error("{0}")]
    Envelope(GraphEnvelopeLimit),
    #[error("{reason}")]
    OutputKind {
        field: GraphOutputField,
        reason: String,
    },
}

pub(super) fn validate_delivery_contracts(document: &GraphDocument) -> Result<(), AdmissionError> {
    if let Some(queue) = &document.queue {
        queue
            .validate()
            .map_err(|reason| AdmissionError::Plan(reason.into()))?;
    }
    fn check_nodes(nodes: &[GraphNode]) -> Result<(), AdmissionError> {
        for node in nodes {
            if let Some(escalate) = &node.escalate {
                escalate
                    .validate()
                    .map_err(|reason| AdmissionError::Plan(reason.into()))?;
                let has_writer = node.access == AccessMode::WorktreeWrite
                    || node.loop_body.as_ref().is_some_and(|spec| {
                        spec.body
                            .iter()
                            .any(|member| member.access == AccessMode::WorktreeWrite)
                    });
                if !has_writer {
                    return Err(AdmissionError::Plan(
                        "escalate requires a writer node or loop body".into(),
                    ));
                }
            }
            if let Some(spec) = &node.loop_body {
                if spec.max_rounds == 0 {
                    return Err(AdmissionError::Plan(format!(
                        "node {}: loop.max_rounds must be positive",
                        node.id
                    )));
                }
                if let Some(edge) = &spec.outcome_edge
                    && edge.node.trim().is_empty()
                {
                    return Err(AdmissionError::Plan(
                        "loop outcome edge requires a node".into(),
                    ));
                }
                check_nodes(&spec.body)?;
            }
            if let Some(spec) = &node.composite {
                check_nodes(&spec.nodes)?;
            }
            if let Some(fallback) = node.plan.as_ref().and_then(|plan| plan.fallback.as_ref()) {
                check_nodes(&fallback.nodes)?;
            }
        }
        Ok(())
    }
    check_nodes(&document.nodes)
}

impl GraphDocument {
    /// The authenticated queue item's sourced CI lease wait, when present.
    /// Stored as a typed field so queue admission data has a declared owner.
    pub fn queue_ci_wait(&self) -> Option<provenant_records::Sourced<u64>> {
        self.queue_ci_wait.clone()
    }

    /// Seal the queue registry's sourced CI wait into the persisted document.
    pub fn set_queue_ci_wait(&mut self, wait: &provenant_records::Sourced<u64>) {
        self.queue_ci_wait = Some(wait.clone());
    }

    /// The host digest of the input that created this graph. A named `run` whose
    /// input has the same digest finds this graph instead of starting another.
    pub fn replay_digest(&self) -> Option<&str> {
        self.replay_digest.as_deref()
    }

    pub fn set_replay_digest(&mut self, digest: &str) {
        self.replay_digest = Some(digest.to_owned());
    }

    /// Check nested composite structure with the same expansion safety bounds
    /// used by graph admission, without starting a graph.
    pub fn check_composites(&self, limits: &crate::config::GraphLimits) -> Result<(), String> {
        let expansion_limits = expansion_safety_limits(limits);
        let expanded =
            composites::expand(self, &expansion_limits).map_err(|error| error.to_string())?;
        loops::check_expanded_ids(&expanded, &[])?;
        let count = loops::expanded_node_count(&expanded, &[])?;
        if let Some(reason) = limits.nodes_bound().refusal(count) {
            return Err(reason);
        }
        Ok(())
    }

    /// Host preflight sees the same bounded static composite/loop expansion as
    /// the scheduler. Planner additions are checked separately before admission.
    /// A plan whose worst-case checkpoint would not fit is refused here, naming
    /// the size, rather than stopping mid-run on an oversized checkpoint.
    pub fn expanded(&self, limits: &crate::config::GraphLimits) -> Result<Self, String> {
        self.admit(limits).map_err(|error| error.to_string())?;
        loops::expand(self, &[], limits).map_err(|error| error.to_string())
    }

    /// The checks admission applies to a submitted document, without running
    /// it: the schema version against the fields it carries, then the
    /// expanded plan against `limits`. A document that passes here is not
    /// refused as invalid when it is submitted.
    pub fn validate(&self, limits: &crate::config::GraphLimits) -> Result<(), String> {
        self.admit(limits).map_err(|error| error.to_string())
    }

    /// The single static admission decision for a submitted graph. The reason
    /// is suitable for bounded display and typed projection by the front door.
    pub fn admit(&self, limits: &crate::config::GraphLimits) -> Result<(), AdmissionError> {
        self.admit_expanded(limits).map(|_| ())
    }

    /// Validate and return the same canonical topology used for host preflight.
    pub fn admit_expanded(
        &self,
        limits: &crate::config::GraphLimits,
    ) -> Result<Self, AdmissionError> {
        validate_schema(self)?;
        validate_delivery_contracts(self)?;
        let expansion_limits = expansion_safety_limits(limits);
        let expanded = loops::expand(self, &[], &expansion_limits)?;
        // Refused at admission only. A graph persisted before the removal
        // still replays, and its node launch blocks with the same refusal.
        if expanded.nodes.iter().any(|node| {
            node.attempt
                .as_ref()
                .is_some_and(AttemptSpec::names_cloud_placement)
        }) {
            return Err(AdmissionError::CloudPlacementRemoved);
        }
        let (plan, _) = validate_flat_plan(&expanded, &expansion_limits)?;
        if let Some(reason) = structural_limit(&expanded, &plan, limits) {
            return Err(AdmissionError::StructuralLimit(reason));
        }
        envelope::admit(self, &[], &[], &plan)?;
        validate_output_kinds(&expanded)?;
        Ok(expanded)
    }

    pub fn inspect(&self, limits: &crate::config::GraphLimits) -> Result<GraphInspection, String> {
        validate_schema(self).map_err(|error| error.to_string())?;
        let inspect_limits = expansion_safety_limits(limits);
        let expanded =
            loops::expand(self, &[], &inspect_limits).map_err(|error| error.to_string())?;
        let generous = crate::config::GraphLimits {
            nodes: usize::MAX,
            edges: usize::MAX,
            routes_per_node: u16::MAX as usize,
            node_prompt_bytes: usize::MAX,
            graph_prompt_bytes: usize::MAX,
            ..limits.clone()
        };
        let (plan, _) =
            validate_flat_plan(&expanded, &generous).map_err(|error| error.to_string())?;
        let mut depths = std::collections::BTreeMap::<&str, usize>::new();
        let mut dependency_depth = 0;
        for node in &plan.nodes {
            let depth = node
                .dependencies()
                .map(|parent| depths[parent.as_str()] + 1)
                .max()
                .unwrap_or(0);
            dependency_depth = dependency_depth.max(depth);
            depths.insert(&node.id, depth);
        }
        Ok(GraphInspection {
            nodes: plan.nodes.len(),
            edges: plan
                .nodes
                .iter()
                .map(|node| node.dependencies().count())
                .sum(),
            dependency_depth,
            max_attempts: plan.nodes.iter().map(|node| node.routes.len()).sum(),
            prompt_bytes: plan.nodes.iter().map(|node| node.prompt.len()).sum(),
            limit_reason: structural_limit_reason(&expanded, &plan, limits),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GraphInspection {
    pub nodes: usize,
    pub edges: usize,
    pub dependency_depth: usize,
    /// Static route attempts, including all declared loop rounds. Planner
    /// fragments and honest-stop continuations consume separate host budgets.
    pub max_attempts: usize,
    pub prompt_bytes: usize,
    pub limit_reason: Option<String>,
}

/// Node purpose. Omitted kinds retain the original task wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Composite,
    Task,
    Synthesise,
    /// Resolves conflicting per-head review verdicts into one verdict without
    /// starting another review round.
    Adjudicate,
    Gate,
    Loop,
    Decide,
    Land,
    Hygiene,
    Publish,
}

/// Immutable review subject or the commit a later writer must start from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceBinding {
    Commit {
        commit: String,
    },
    Node {
        node: String,
    },
    /// The newest head delivered by an upstream writer and the writers that
    /// continue it, among this node's own upstream nodes.
    Head {
        node: String,
    },
    Integration,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GateCondition {
    Verdict {
        #[serde(flatten)]
        extra: provenant_records::ExtraFields,
        expected: String,
        threshold: VerdictThreshold,
    },
    /// Check the effective host graph budget, including saved extensions.
    Budget {
        #[serde(flatten)]
        extra: provenant_records::ExtraFields,
    },
    Ci {
        #[serde(flatten)]
        extra: provenant_records::ExtraFields,
        target: CiTarget,
        #[serde(default)]
        checks: Vec<String>,
        #[serde(default = "default_ci_timeout")]
        timeout_seconds: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed_checks_max_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_failed_checks: Option<usize>,
    },
    Conflict {
        #[serde(flatten)]
        extra: provenant_records::ExtraFields,
        target: CiTarget,
    },
}

pub(super) fn default_ci_timeout() -> u64 {
    7200
}

pub(super) fn is_zero_u8(value: &u8) -> bool {
    *value == 0
}

pub(super) fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

pub(super) fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    Passed,
    Failed,
    Pending,
    Unavailable,
    /// The pull request conflicts with its base, so CI never starts.
    Conflict,
    /// No check has registered for the head, so CI was never scheduled.
    NotScheduled,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiFailedChecksPolicy {
    pub max_bytes: usize,
    pub max_bytes_source: provenant_records::Layer,
    pub max_checks: usize,
    pub max_checks_source: provenant_records::Layer,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiObservation {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_reset_at: Option<provenant_core::WallTime>,
    pub state: CiState,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_checks: Vec<CiFailedCheck>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_names: Vec<String>,
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiHostStamp {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub boot_identity: String,
    pub host_monotonic_micros: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiEvidence {
    /// Next host poll, persisted independently for every running CI gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_at: Option<provenant_core::WallTime>,
    /// Pending observations already made, which selects the next backoff.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub pending_observations: u64,
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_reset_at: Option<provenant_core::WallTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_checks_policy: Option<CiFailedChecksPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_observed_stamp: Option<CiHostStamp>,
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub clock_reanchors: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_reanchor_reason: Option<String>,
    pub state: CiState,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_checks: Vec<CiFailedCheck>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_names: Vec<String>,
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub elapsed_seconds: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictThreshold {
    All,
    Any,
    Majority,
    Count(usize),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateResult {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub passed: bool,
    pub reason: Option<String>,
    pub on_fail: Option<String>,
}

/// A required edge removed because its producer is skipped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedRequirement {
    pub consumer: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_outputs: Vec<OutputKind>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub verdict_input: bool,
}

/// Select outputs from a direct dependency for inclusion in this node's brief.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphInput {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub node: String,
    pub outputs: Vec<OutputKind>,
    /// Selected machine-readable outputs that must be available before launch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_outputs: Vec<OutputKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    Result,
    Verdict,
    Findings,
    Branch,
    Commit,
    /// The `remaining[]` items of the node's handoff block.
    Remaining,
}

/// The structured repair-scope claim produced by a principal report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairDesign {
    pub within_scope: bool,
    pub one_way_door: bool,
}

/// One grouped item a repair writer must resolve.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairItem {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub id: String,
    pub status: RepairItemStatus,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternative: Option<String>,
    /// The sweep query the writer ran to find every site of this invariant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep: Option<String>,
    /// Every site the writer changed while pinning this invariant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sites: Option<Vec<String>>,
    /// The test that pins this invariant so a recurrence is caught.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepairItemStatus {
    Fixed,
    RemovedTheCase,
    Disputed,
    DesignCannotHold,
}

/// A retry allowance retained with the node's history across automatic resets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryAllowance {
    pub retries: u8,
    pub origin: String,
}

/// Content growth evidence retained only for the exact measured commits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairGrowth {
    pub before: String,
    pub after: String,
    pub grew: bool,
}

mod typed_findings_blob {
    use super::Finding;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<Vec<Finding>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        match value {
            Some(findings) => serializer
                .serialize_str(&serde_json::to_string(findings).map_err(S::Error::custom)?),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<Finding>>, D::Error> {
        use serde::de::Error;
        Option::<String>::deserialize(deserializer)?
            .map(|text| serde_json::from_str(&text).map_err(D::Error::custom))
            .transpose()
    }
}

mod typed_finding_ledger_blob {
    use super::FindingLedger;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<FindingLedger>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        match value {
            Some(ledger) => {
                serializer.serialize_str(&serde_json::to_string(ledger).map_err(S::Error::custom)?)
            }
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<FindingLedger>, D::Error> {
        use serde::de::Error;
        Option::<String>::deserialize(deserializer)?
            .map(|text| serde_json::from_str(&text).map_err(D::Error::custom))
            .transpose()
    }
}

/// Compact, versioned settlement record. No provider transcript is retained.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeOutputs {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hygiene: Option<provenant_records::graph::HygieneOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<DeliveryPublication>,
    /// Bounded full report handoff; continuation still uses `NodeProgress.handoff`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<provenant_records::handoff::Handoff>,
    pub schema_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decide_outcome: Option<DecideOutcome>,
    pub result: Option<ResultOutput>,
    pub verdict: Option<String>,
    pub findings: Vec<Finding>,
    /// Whether the full findings selection was observed and parsed; absent
    /// when no findings selection applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_available: Option<bool>,
    /// Parsed host-owned scope claim used by a downstream repair gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_design: Option<RepairDesign>,
    #[serde(default, rename = "review_partial", skip_serializing_if = "is_false")]
    pub partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_tier: Option<provenant_records::workflow::RiskTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_items: Option<Vec<RepairItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_concerns: Option<Vec<provenant_records::handoff::SpecConcern>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_concern_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_defect_count: Option<usize>,
    #[serde(
        default,
        rename = "_artifact_findings",
        skip_serializing_if = "Option::is_none"
    )]
    pub artifact_findings: Option<String>,
    /// Already-normalised findings, stored as a content-addressed JSON blob.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "typed_findings_blob"
    )]
    pub full_artifact_findings: Option<Vec<Finding>>,
    #[serde(
        default,
        rename = "_compact_disposition_findings",
        skip_serializing_if = "Option::is_none"
    )]
    pub compact_disposition_findings: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "typed_findings_blob"
    )]
    pub full_disposition_findings: Option<Vec<Finding>>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub warnings: Vec<String>,
    /// Why a planner used its static fallback stage, when one was configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanOutput>,
    /// The `remaining[]` items of the handoff block the report declared, in
    /// any status, so unfinished work survives a clipped result excerpt; none
    /// when no handoff was declared or it lists no items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<Vec<String>>,
}

/// Durable result of a decide request. `Unanswered` structurally carries no option.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecideOutcome {
    Answered { option: String, actor: String },
    AnsweredByDefault { option: String },
    AnsweredByPolicy { option: String, rule: String },
    Unanswered,
}

impl DecideOutcome {
    pub fn option(&self) -> Option<&str> {
        match self {
            Self::Answered { option, .. }
            | Self::AnsweredByDefault { option }
            | Self::AnsweredByPolicy { option, .. } => Some(option),
            Self::Unanswered => None,
        }
    }
}

/// A durable hygiene intent and its bounded result for one graph node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryHygieneProgress {
    pub operation_id: String,
    pub input_head: String,
    pub handoff: Option<String>,
    pub outcome: Option<provenant_records::graph::HygieneOutcome>,
}

/// Exact branch, commit and PR returned by the queue publication owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPublication {
    pub branch: String,
    pub head: String,
    pub pull_request: String,
}

/// A durable publication intent and its reconciled receipt for one graph node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPublicationProgress {
    pub operation_id: String,
    pub source_node: String,
    pub source_key: provenant_records::graph::AttemptKey,
    pub source_attempt: String,
    /// The worktree branch verified under writer custody after hygiene.
    pub writer_branch: String,
    /// `integration_branch`, the branch whose source head is published.
    pub input_head: String,
    pub source_branch: String,
    /// The integration base pinned at graph admission, used for PR contents.
    pub integration_base: String,
    /// Expected old graph-owned remote head; `None` means it must not exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_remote_head: Option<String>,
    /// Durable host-class reservation written before the external publication
    /// effect; a missing field in an older checkpoint remains absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_admission: Option<DeliveryCiAdmission>,
    /// Durable retry state for bounded, nonblocking host CI admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_admission_wait: Option<DeliveryCiAdmissionWait>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<DeliveryPublication>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Host admission token retained with publication intent for replay and cleanup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryCiLease {
    pub id: String,
    pub slot: u64,
    pub project: String,
    pub graph_id: String,
    pub node_id: String,
    pub head_sha: String,
    /// The effective shared CI class cap and its sealed source.
    pub ci_slots: provenant_records::Sourced<usize>,
}

/// Exact published head made obsolete by a durable queue conflict recovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryCiSupersession {
    pub node_id: String,
    pub head_sha: String,
}

/// Sourced wait window retained while a queue publication waits for CI capacity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryCiAdmissionWait {
    pub started_at: provenant_core::WallTime,
    pub deadline: provenant_core::WallTime,
    pub wake_at: provenant_core::WallTime,
    pub policy: provenant_records::Sourced<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub clock_missing: bool,
}

fn default_delivery_ci_slots() -> provenant_records::Sourced<usize> {
    QueueKnobs::default().ci_slots
}

/// Queue CI admission outcome, sealed before publication. Overflow remains
/// advisory and is retained so status can explain why the cap was exceeded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeliveryCiAdmission {
    Held {
        lease: DeliveryCiLease,
    },
    Overflow {
        waited_millis: u64,
        #[serde(default = "default_delivery_ci_slots")]
        ci_slots: provenant_records::Sourced<usize>,
    },
    Unavailable {
        reason: String,
    },
}

impl DeliveryCiAdmission {
    pub fn lease(&self) -> Option<&DeliveryCiLease> {
        match self {
            Self::Held { lease } => Some(lease),
            Self::Overflow { .. } | Self::Unavailable { .. } => None,
        }
    }
}

/// A durable park intent, completed when the inbox returns its request ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryParkProgress {
    pub transition_id: String,
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_key: Option<provenant_records::graph::AttemptKey>,
    pub attempt_ref: Option<String>,
    pub reason: provenant_records::graph::ParkReason,
    pub handoff: String,
    pub head: Option<String>,
    pub evidence: Vec<String>,
    pub request_id: Option<provenant_core::HumanRequestId>,
}

/// Typed review evidence retained when a read-only review lane settles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSettlement {
    pub attempt_id: provenant_core::AttemptId,
    pub head: provenant_core::GitOid,
    pub base: Option<provenant_core::GitOid>,
    pub verdict: provenant_records::workflow::ReviewVerdict,
    /// The reviewer is a separate read-only lane, not a writer continuation.
    pub independent: bool,
}

/// Durable retry history for one review leaf and one pinned head. The original
/// route list is retained because a retry replaces the node's route list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRetryState {
    pub review_chain: String,
    pub head: String,
    pub eligible_routes: Vec<GraphRoute>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_retries: Vec<ReviewEvidenceRetryCount>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub lens_retries: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_retry: Option<Box<ReviewRetryIntent>>,
}

/// Host-verified later-review range pinned before input staging and launch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewRoundScope {
    Delta {
        #[serde(deserialize_with = "git_oid_text")]
        base: String,
        #[serde(deserialize_with = "git_oid_text")]
        head: String,
    },
    Full {
        #[serde(deserialize_with = "git_oid_text")]
        head: String,
    },
}

/// A stored range endpoint must be a real Git object id, never free text.
fn git_oid_text<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let text = String::deserialize(deserializer)?;
    provenant_core::GitOid::parse(&text)
        .map(|_| text)
        .map_err(serde::de::Error::custom)
}

/// Number of malformed-evidence retries already used on one exact route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewEvidenceRetryCount {
    pub route: GraphRoute,
    pub retries: usize,
}

/// Crash-safe intent to retry one review attempt on a pinned route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRetryIntent {
    pub route: GraphRoute,
    pub cause: ReviewRetryCause,
    pub attempt: AttemptKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRetryCause {
    Evidence,
    LensUnavailable,
}

impl ReviewRetryState {
    pub fn new(review_chain: &str, head: &str, eligible_routes: &[GraphRoute]) -> Self {
        Self {
            review_chain: review_chain.to_owned(),
            head: head.to_owned(),
            eligible_routes: eligible_routes.to_vec(),
            evidence_retries: Vec::new(),
            lens_retries: 0,
            pending_retry: None,
        }
    }

    pub fn evidence_retries_for(&self, route: &GraphRoute) -> usize {
        self.evidence_retries
            .iter()
            .find(|entry| &entry.route == route)
            .map_or(0, |entry| entry.retries)
    }

    pub fn record_evidence_retry(&mut self, route: &GraphRoute) -> Option<usize> {
        if let Some(entry) = self
            .evidence_retries
            .iter_mut()
            .find(|entry| &entry.route == route)
        {
            entry.retries = entry.retries.checked_add(1)?;
            Some(entry.retries)
        } else {
            self.evidence_retries.push(ReviewEvidenceRetryCount {
                route: route.clone(),
                retries: 1,
            });
            Some(1)
        }
    }

    pub fn record_lens_retry(&mut self) -> Option<usize> {
        self.lens_retries = self.lens_retries.checked_add(1)?;
        Some(self.lens_retries)
    }

    pub fn next_route(&self, current: &GraphRoute) -> Option<&GraphRoute> {
        let index = self
            .eligible_routes
            .iter()
            .position(|route| route == current)?;
        self.eligible_routes.get(index + 1)
    }

    pub fn matches(&self, chain: &str, head: &str) -> bool {
        self.review_chain == chain && self.head == head
    }

    pub fn valid_for(&self, chain: &str, head: &str, max_evidence: usize, max_lens: usize) -> bool {
        self.matches(chain, head)
            && !self.eligible_routes.is_empty()
            && self.evidence_retries.len() <= self.eligible_routes.len()
            && self.lens_retries <= max_lens
            && self.evidence_retries.iter().all(|entry| {
                self.eligible_routes.contains(&entry.route) && entry.retries <= max_evidence
            })
    }
}

/// A chair's reasoned disposition of valid review evidence for one exact head.
/// It is stored on the reviewed node and never replaces the reviewer output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryReviewDisposition {
    pub operation_id: provenant_core::OperationId,
    pub request_id: provenant_core::HumanRequestId,
    pub answer_id: provenant_core::HumanAnswerId,
    pub head: provenant_core::GitOid,
    pub reason: String,
}

impl NodeProgress {
    /// Read the typed chair disposition retained on the reviewed node.
    pub fn delivery_review_disposition(&self) -> Option<DeliveryReviewDisposition> {
        self.delivery_review_disposition.clone()
    }

    /// Store a validated disposition without changing the original review
    /// output or its exact-head settlement.
    pub fn set_delivery_review_disposition(&mut self, disposition: &DeliveryReviewDisposition) {
        self.delivery_review_disposition = Some(disposition.clone());
    }
}

/// Fallback after provider launch is safe only for a confined read-only node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    #[default]
    ReadOnly,
    WorktreeWrite,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
// Bump STATE_FORMAT_VERSION for changes an older or newer binary cannot read.
pub struct GraphCheckpoint {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    /// Durable queue-control intents retained with the graph checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_queue_controls: Option<super::QueueControlLedger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation_request_receipt: Option<CancellationRequestReceipt>,
    /// Worktree creation intents saved before the host performs Git effects.
    #[serde(
        default,
        rename = "pending_writer_provisioning",
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub pending_writer_provisioning: std::collections::BTreeMap<String, PendingWriterProvisioning>,
    #[serde(default, skip_serializing_if = "PendingSteerQueue::is_empty")]
    pub pending_steers: PendingSteerQueue,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expansions: Vec<Expansion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<RemainingBudgets>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub delivery_required: bool,
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<String>,
    /// Runtime projection of the execution binding. It is hydrated from
    /// GraphExecution and never stored in the checkpoint.
    #[serde(skip)]
    pub bases: Option<GraphBaseBinding>,
    /// Runtime projection of execution.document.subject; never stored.
    #[serde(skip)]
    pub subject: Option<provenant_records::subject::PinnedSubject>,
    /// Integration head pinned when the first integration source was resolved.
    /// Synthesis and writers that start from that commit stop if it moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration_pin: Option<String>,
    /// Durable admission fence. Resume observes the same attempt keys.
    #[serde(default)]
    pub cancelled: bool,
    /// Host/project `on_stop` defaults resolved once at admission. A node's
    /// own `on_stop` entry wins over these; old checkpoints decode to empty.
    #[serde(default, skip_serializing_if = "provenant_records::OnStop::is_empty")]
    pub on_stop_defaults: provenant_records::OnStop,
    /// Review behavior resolved once at admission. A legacy checkpoint with
    /// no value uses the deterministic shipped default on replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_policy: Option<ReviewPolicy>,
    /// Exact-head evidence that permits replay-safe release after conflict recovery.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivery_ci_superseded: Vec<DeliveryCiSupersession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    /// Why the graph waits for the chair, with the cause typed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause: Option<provenant_records::pause::Pause>,
    /// Usage fields unavailable for settled attempts, including partial
    /// telemetry. Only the newest lines are kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_usage: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unknown_usage_omitted: usize,
    /// Durable, deduplicated observations of unavailable attempt telemetry,
    /// newest last. Older events beyond the cap are counted, not kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage_events: Vec<UnknownUsageEvent>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub usage_events_omitted: u64,
    /// Attempts settled so far, which orders each attempt's `settled`.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub settlements: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
    /// Links to the inbox requests raised by loops, decide nodes, lands and
    /// pauses, by ask ID. The inbox holds the question and the answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<AskLink>,
    /// Actor every ask is raised under, recorded before the first ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_actor: Option<String>,
    /// Earliest ask, running gate, launch retry or custody re-observation wake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_at: Option<provenant_core::WallTime>,
    /// Pause asks raised so far, which numbers the next one.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub pause_asks: u64,
    /// Warnings about ignored document limit overrides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limit_notes: Vec<String>,
    pub schema_version: u64,
    pub graph_id: String,
    /// Digest of the validated, normalised plan, including prompt bytes.
    pub plan_digest: String,
    /// Nodes are stored in topological order.
    pub nodes: Vec<NodeProgress>,
}

pub(super) fn not_delivered(delivered: &bool) -> bool {
    !delivered
}

/// Approved planner failure facts, without captured fragment text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "limit", rename_all = "snake_case")]
pub enum PlanFailureFact {
    MissingBlock,
    MissingResult,
    InvalidBlock,
    InvalidFragment,
    InvalidContinuation,
    Schema,
    InvalidGraph,
    OutputKind,
    Structural(GraphStructuralLimit),
    Envelope(GraphEnvelopeLimit),
}

impl std::fmt::Display for PlanFailureFact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingBlock => f.write_str("fragment block missing"),
            Self::MissingResult => f.write_str("planner result missing"),
            Self::InvalidBlock => f.write_str("invalid fragment block; check its format and size"),
            Self::InvalidFragment => {
                f.write_str("invalid fragment; check the declared graph constraints")
            }
            Self::InvalidContinuation => {
                f.write_str("invalid writer continuation; inspect the handoff")
            }
            Self::Schema => f.write_str("schema version"),
            Self::InvalidGraph => {
                f.write_str("expanded graph is invalid; check the declared graph constraints")
            }
            Self::OutputKind => f.write_str("expanded graph selects an unavailable output kind"),
            Self::Structural(limit) => write!(f, "{limit}"),
            Self::Envelope(limit) => write!(f, "{limit}"),
        }
    }
}

/// Scheduler-owned causes whose decisions must not depend on rendered prose.
/// Paused or truncated checkpoints require a finish-first drain before this
/// checkpoint meaning is installed; no legacy cause reader is provided.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeDecisionCause {
    LoopPaused,
    LoopAskClosed,
    InvalidLoopDecision,
    PlanExpansionPaused {
        active: bool,
        fallback: bool,
        fragment_error: Option<PlanFailureFact>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        structural_limit: Option<GraphStructuralLimit>,
    },
    CompositeFindingsTruncated {
        warning_indices: Vec<usize>,
        notice_lines: usize,
    },
}

impl NodeDecisionCause {
    pub(super) fn from_pause(cause: PauseCause) -> Option<Self> {
        match cause {
            PauseCause::LoopPaused => Some(Self::LoopPaused),
            PauseCause::LoopAskClosed => Some(Self::LoopAskClosed),
            PauseCause::InvalidLoopDecision => Some(Self::InvalidLoopDecision),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeProgress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_loop: Option<provenant_records::graph::DeliveryLoopProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<provenant_records::graph::EscalationProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_hygiene: Option<DeliveryHygieneProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_publication: Option<DeliveryPublicationProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_park: Option<DeliveryParkProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<ci::ConflictEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_adoption: Option<super::queue_adoption::DeliveryAdoptionProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_review_disposition: Option<DeliveryReviewDisposition>,
    /// Full, chain-owned review evidence retained in one externalisable blob.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "typed_finding_ledger_blob"
    )]
    pub finding_ledger: Option<FindingLedger>,
    /// Prior adjudication receipts retained when the stable lane is continued
    /// with newly settled same-head panels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_adjudication_receipts: Vec<ReviewAdjudicationReceipt>,
    /// Scope verified against the producer's Git ancestry before staging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_round_scope: Option<ReviewRoundScope>,
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    /// Direct children of a composite, whose individual evidence stays available.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<String>,
    /// Declared source selection, including upstream sources still pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_binding: Option<SourceBinding>,
    /// Minimum declared by this composite, retained for outcome reporting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_successful: Option<usize>,
    /// Resolved once before launch and retained across retries and replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    /// Canonical verified writer worktree and its head at binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_binding: Option<WriterWorktreeBinding>,
    /// An expanded writer whose worktree has not yet become available to bind.
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub writer_binding_pending: bool,
    /// Node-specific review base resolved before the first attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_base: Option<String>,
    /// Review base awaiting a source location that has not yet been bound.
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub review_base_pending: bool,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub settled_dependency_snapshots: std::collections::BTreeMap<String, NodeProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_worktree_base: Option<String>,
    /// The host has notified the owner about the repair-scope decision.
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub owner_notified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryAllowance>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub quota_redraw_spent: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub quota_redraw_archived: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub container_retry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_growth: Option<RepairGrowth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisioned_source: Option<String>,
    /// Nested creation authority survives clearing the pending effect fence
    /// and follows runtime fallback/recovery through the same provisioner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisioned_owner: Option<provenant_core::Digest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<provenant_records::Warning>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_requirements: Vec<RemovedRequirement>,
    /// Every direct child of this parent was cancelled with its subtree.
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub children_cancelled: bool,
    /// A detached child keeps running when its graph is cancelled.
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub detached_from_graph_cancel: bool,
    /// The parent whose subtree cancellation this child is settling under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtree_cancel: Option<String>,
    /// A running child yielded its concurrency slot while it waits.
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub yielded_slot: bool,
    /// The stop fence was observed; the node takes no further step.
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub stop_fence: bool,
    /// Bounded planner JSON retained until admission succeeds, including across resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragment: Option<String>,
    /// The writer's unfinished handoff, kept for its continuation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<provenant_records::handoff::Handoff>,
    /// The stopped writer's handoff says `blocked`, read once at settlement.
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub blocked: bool,
    /// The decisions a review node made on its findings, each bound to the
    /// head and base it reviewed. A decision without a base carries no
    /// approval over, but is stored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<provenant_records::FindingDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expansion_pause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expansion_cause: Option<NodeDecisionCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_pause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_pause_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_cause: Option<NodeDecisionCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_cause: Option<NodeDecisionCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<LoopRound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateResult>,
    /// Which family separation applied, when the node asked for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub separation: Option<FamilySeparation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci: Option<CiEvidence>,
    /// A land node's pinned subject, tier policy and authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<LandRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Retain the writer checkout for chair inspection after a failed launch.
    pub worktree: Option<String>,
    pub id: String,
    pub state: NodeState,
    /// Reason a queued node is waiting: "cap" or "after".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_reason: Option<String>,
    /// State to restore when a cancelled graph is resumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled_from: Option<NodeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    /// An actionable admission or settlement failure, retained for status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advance_note: Option<String>,
    /// Stable cause of an admission or settlement failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advance_code: Option<String>,
    /// Code from the owner whose launch refusal produced the disposition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advance_owner_code: Option<String>,
    /// Launch retry wait for the current attempt after a transient launch
    /// error. Cleared when the attempt is observed again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_retry: Option<LaunchRetry>,
    /// Brief wait for local custody release after a pre-launch refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_evidence_retry: Option<FallbackEvidenceRetry>,
    /// Final retry budget and cause retained when launch retries are exhausted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_launch_retry: Option<LaunchRetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<NodeOutputs>,
    /// Machine-readable review verdict and the exact subject reviewed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_settlement: Option<ReviewSettlement>,
    /// Checkpointed retry budget and eligible routes for this review leaf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_retry: Option<Box<ReviewRetryState>>,
    /// Immutable evidence from redos and continuations, included in budgets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_attempts: Vec<GraphAttempt>,
    /// Current attempt on each route actually tried, in route order.
    pub attempts: Vec<GraphAttempt>,
}

/// Normalised review severity used by acceptance thresholds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Nit,
    Low,
    Medium,
    High,
    Blocking,
}

/// The highest unresolved severity a review may accept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptBelow {
    Off,
    Nit,
    Low,
    Medium,
    High,
    Blocking,
}

/// Review evidence retained for a particular reviewed head.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingLedger {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub heads: std::collections::BTreeMap<String, FindingHead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reviewed_head: Option<String>,
}

/// Findings, dispositions and coverage for one exact head.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingHead {
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub round: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<Finding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<Finding>,
    /// Structural source identity for each displayed finding ID. Retaining
    /// this map keeps IDs stable when later rounds add a colliding raw ID.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub finding_origins: std::collections::BTreeMap<String, FindingOrigin>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub dispositions: std::collections::BTreeMap<String, String>,
    /// Lenses that completed against this head.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub covered_lenses: std::collections::BTreeSet<String>,
    /// Lenses that did not produce usable evidence against this head.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub unavailable_lenses: std::collections::BTreeSet<String>,
    /// Invariant name to the lenses that covered it.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub invariant_coverage: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
}

/// Immutable structural origin for one materialised finding identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingOrigin {
    pub source: String,
    pub id: String,
}

/// Bounded identity and digest for a superseded adjudication attempt. The full
/// output remains available from its immutable attempt reference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewAdjudicationReceipt {
    #[serde(default)]
    pub head: Option<String>,
    /// Panels whose outputs produced the superseded verdict.
    #[serde(default)]
    pub panels: Vec<String>,
    /// New panels admitted in the continuation that superseded that verdict.
    #[serde(default)]
    pub added_panels: Vec<String>,
    /// Full output superseded by continuation. It remains replayable even
    /// when the provider supplied no immutable attempt reference.
    #[serde(default)]
    pub prior_outputs: NodeOutputs,
    pub attempt_key: AttemptKey,
    pub attempt_ref: Option<String>,
    pub verdict: String,
    pub output_digest: String,
}

/// Timing breakdown for a lane launch, in milliseconds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchTimings {
    pub admission_ms: u64,
    pub census_ms: u64,
    pub git_ms: u64,
    pub worktree_ms: u64,
    pub prepare_ms: u64,
    pub total_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterWorktreeBinding {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    /// Whether the host examined carry state when provisioning this writer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub carry_examined: bool,
    /// Paths carried into this writer checkout from the chair's snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub carried_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_directory_identity: Option<provenant_records::run::SourceIdentity>,
    /// Host-granted sharing of the owning lane's exact checkout incarnation.
    /// Shared writers observe its live branch; they never reset/advance it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_worktree: Option<provenant_records::custody::Subject>,
    pub worktree: String,
    pub head: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphAttempt {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    /// Peer placement sealed before launch so recovery can route a lost reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement_host_id: Option<provenant_core::HostId>,
    pub launched: bool,
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub host_refused_before_acceptance: bool,
    /// This attempt replaces a settled failed review member on its next route.
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub review_substitution: bool,
    pub key: AttemptKey,
    /// Sealed tier rung used when this attempt's route was admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation_rung: Option<usize>,
    pub route: GraphRoute,
    pub state: AttemptState,
    pub attempt_ref: Option<String>,
    pub outcome: Option<GraphAttemptOutcome>,
    /// The exact typed cause the run sealed for this attempt, copied from the
    /// terminal record at settlement. Status and `next_step` can name it
    /// without re-reading the run store; the next step still keys on `stop`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<provenant_records::run::CauseKind>,
    /// Actor that first submitted this attempt. Run-store operation replay is
    /// actor-scoped, so a resume submits under it.
    pub launch_actor: String,
    /// Byte cap fixed at admission so operation replay renders the same input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cap: Option<usize>,
    /// The effective graph limits supplied to admission own this cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cap_source: Option<provenant_records::Layer>,
    /// Bounded identifiers describing what was selected and delivered before launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_manifest: Option<AttemptInputManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<AttemptUsage>,
    /// When the attempt settled, as a graph-wide order from 1; zero while it runs.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub settled: u64,
    /// The stop cause the run sealed for this attempt, read at settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<provenant_records::StopCause>,
}

/// Evidence contains identifiers and digests only, never input text or host paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptInputManifest {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub schema_version: u64,
    pub source_commit: Option<String>,
    /// Producer of an upstream source, absent when it cannot be identified.
    #[serde(default)]
    pub source_producer: Option<AttemptKey>,
    /// Writer worktree head observed when its location was bound.
    #[serde(default)]
    pub writer_head: Option<String>,
    pub review_base: Option<String>,
    /// Graph-wide bases are distinct from a node's review base and source.
    #[serde(default)]
    pub graph_review_base: Option<String>,
    pub integration_base: Option<String>,
    /// The integration head selected as an upstream source, if any.
    #[serde(default)]
    pub integration_source: Option<String>,
    pub applied_route: Option<GraphRoute>,
    /// Ordering edges, separate from the outputs selected as context.
    #[serde(default)]
    pub dependencies: Option<Vec<String>>,
    #[serde(default)]
    pub dependencies_omitted: usize,
    pub inputs: Vec<AttemptInputEvidence>,
    pub omitted: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptInputEvidence {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub producer_node: String,
    pub producer_attempt: Option<AttemptKey>,
    pub kind: OutputKind,
    pub required: bool,
    pub producer_result_digest: Option<String>,
    pub commit: Option<String>,
    pub delivery: InputDelivery,
    pub file_delivery: InputDelivery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDelivery {
    Delivered,
    Capped,
    Omitted,
    Unavailable,
    Pending,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptUsage {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_route: Option<AttemptResolvedRoute>,
    pub tokens: Option<u64>,
    pub cost_micro_usd: Option<u64>,
    pub wall_time_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub tokens_partial: bool,
    #[serde(default, skip_serializing_if = "not_delivered")]
    pub cost_partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_unknown_reason: Option<String>,
}

/// The non-sensitive route facts exposed in graph usage summaries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptResolvedRoute {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownUsageEvent {
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    pub node_id: String,
    pub route_index: u16,
    pub metric: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl GraphCheckpoint {
    /// Return the policy sealed at admission, or the historical blocking
    /// threshold for a checkpoint written before convergence settings existed.
    pub fn review_policy(&self) -> ReviewPolicy {
        self.review_policy
            .clone()
            .unwrap_or_else(ReviewPolicy::legacy)
    }

    /// Record the exact queue publication head settled by conflict recovery.
    pub fn record_delivery_ci_supersession(
        &mut self,
        node_id: &str,
        head_sha: &str,
    ) -> Result<(), &'static str> {
        if node_id.is_empty() || head_sha.parse::<provenant_core::GitOid>().is_err() {
            return Err("delivery CI supersession must identify a node and exact Git head");
        }
        if let Some(existing) = self
            .delivery_ci_superseded
            .iter()
            .find(|record| record.node_id == node_id)
        {
            return if existing.head_sha == head_sha {
                Ok(())
            } else {
                Err("one publication node cannot supersede multiple exact CI heads")
            };
        }
        self.delivery_ci_superseded.push(DeliveryCiSupersession {
            node_id: node_id.to_owned(),
            head_sha: head_sha.to_owned(),
        });
        Ok(())
    }

    /// Pause the graph for the chair. The reason is cut to its bound.
    pub fn set_pause(&mut self, cause: provenant_records::pause::PauseCause, reason: &str) {
        let reason = bounded(reason, provenant_records::pause::PAUSE_REASON_BYTES);
        let reason = if reason.trim().is_empty() {
            "paused".into()
        } else {
            reason
        };
        self.pause = provenant_records::pause::Pause::new(cause, None, reason).ok();
    }

    pub fn pause_cause(&self) -> Option<provenant_records::pause::PauseCause> {
        self.pause
            .as_ref()
            .map(provenant_records::pause::Pause::cause)
    }

    pub fn pause_reason(&self) -> Option<&str> {
        self.pause
            .as_ref()
            .map(provenant_records::pause::Pause::reason)
    }

    /// Whether the graph pause and the active expansion pause agree (#4106).
    ///
    /// Only one expansion pause may be active, and when one is it must carry
    /// the graph's typed cause. With no active expansion pause an
    /// `InvalidPlanExpansion` graph pause would have no owner at all. This is
    /// checked both when a stored checkpoint is admitted and when a tick reads
    /// it, so a disagreeing pair is quarantined instead of repeated forever.
    pub(crate) fn expansion_pause_owns_graph_pause(&self) -> bool {
        let active: Vec<_> = self
            .nodes
            .iter()
            .filter(|node| {
                matches!(
                    node.expansion_cause,
                    Some(NodeDecisionCause::PlanExpansionPaused { active: true, .. })
                )
            })
            .collect();
        match active.len() {
            0 => {
                self.pause_cause()
                    != Some(provenant_records::pause::PauseCause::InvalidPlanExpansion)
            }
            1 => Some(plans::expansion_pause_cause(active[0])) == self.pause_cause(),
            _ => false,
        }
    }

    /// Pause the graph for a structural limit, yielding any active expansion
    /// pause so the typed graph pause always has a single consistent owner.
    pub(super) fn pause_structural(&mut self, reason: &str) {
        self.deactivate_expansion_pauses();
        self.set_pause(
            provenant_records::pause::PauseCause::StructuralLimit,
            reason,
        );
    }

    pub(super) fn deactivate_expansion_pauses(&mut self) {
        for node in &mut self.nodes {
            if let Some(NodeDecisionCause::PlanExpansionPaused { active, .. }) =
                &mut node.expansion_cause
            {
                *active = false;
                if node.expansion_pause.is_none() {
                    node.expansion_cause = None;
                }
            }
        }
    }

    pub(super) fn activate_expansion_pause(&mut self, index: usize) {
        self.deactivate_expansion_pauses();
        if let Some(NodeDecisionCause::PlanExpansionPaused { active, .. }) =
            &mut self.nodes[index].expansion_cause
        {
            *active = true;
        }
    }

    /// Classify settled work without relaxing the strict delivery gate.
    pub fn outcome(&self) -> GraphOutcome {
        if self.successful() {
            return GraphOutcome::Succeeded;
        }
        if self
            .nodes
            .iter()
            .any(|node| node.min_successful.is_some() && !self.node_successful(node))
        {
            return GraphOutcome::Failed;
        }
        let mut covered = std::collections::BTreeSet::new();
        let mut pending: Vec<_> = self
            .nodes
            .iter()
            .filter(|node| node.min_successful.is_some() && node.state == NodeState::Succeeded)
            .flat_map(|node| node.children.iter())
            .collect();
        while let Some(id) = pending.pop() {
            if covered.insert(id)
                && let Some(node) = self.nodes.iter().find(|node| &node.id == id)
            {
                pending.extend(node.children.iter());
            }
        }
        if self
            .nodes
            .iter()
            .any(|node| !self.node_successful(node) && !covered.contains(&node.id))
        {
            GraphOutcome::Failed
        } else {
            GraphOutcome::Partial
        }
    }

    /// Failed gates are handled only when their recovery path succeeds.
    pub fn successful(&self) -> bool {
        if self.nodes.iter().any(|n| n.expansion_pause.is_some()) {
            return false;
        }
        self.nodes.iter().all(|node| self.node_successful(node))
    }

    pub(super) fn node_successful(&self, node: &NodeProgress) -> bool {
        if loops::handled_gate(self, node) || repair::handled_panel(self, node) {
            return true;
        }
        let mut current = node;
        for depth in 0..self.nodes.len() {
            match current.state {
                NodeState::Succeeded => return true,
                NodeState::Skipped => return depth == 0,
                NodeState::Failed => {
                    let Some(target) = current
                        .gate
                        .as_ref()
                        .filter(|gate| !gate.passed)
                        .and_then(|gate| gate.on_fail.as_ref())
                        .and_then(|target| self.nodes.iter().find(|node| &node.id == target))
                    else {
                        return false;
                    };
                    current = target;
                }
                _ => return false,
            }
        }
        false
    }
}

impl NodeProgress {
    /// The note status shows for this node. A launch awaiting retry has no
    /// advance note yet, so its retry reason names the cause, such as an
    /// unconfirmed guardian handshake.
    pub fn status_note(&self) -> Option<&str> {
        self.advance_note
            .as_deref()
            .or(self.skip_reason.as_deref())
            .or_else(|| {
                self.launch_retry
                    .as_ref()
                    .and_then(|retry| retry.reason.as_deref())
            })
    }

    /// All attempt evidence in WorkKey order, including redos and continuations.
    pub fn recorded_attempts(&self) -> impl DoubleEndedIterator<Item = &GraphAttempt> {
        let mut attempts: Vec<_> = self
            .previous_attempts
            .iter()
            .chain(&self.attempts)
            .collect();
        attempts.sort_by_key(|attempt| attempt.key.attempt);
        attempts.into_iter()
    }

    pub(super) fn truncation(&self) -> Option<(&[usize], usize)> {
        match self.truncation_cause.as_ref()? {
            NodeDecisionCause::CompositeFindingsTruncated {
                warning_indices,
                notice_lines,
            } => Some((warning_indices, *notice_lines)),
            _ => None,
        }
    }

    pub(super) fn truncation_warnings(&self) -> Vec<&String> {
        let Some((indices, _)) = self.truncation() else {
            return Vec::new();
        };
        let Some(outputs) = &self.outputs else {
            return Vec::new();
        };
        indices
            .iter()
            .filter_map(|index| outputs.warnings.get(*index))
            .collect()
    }

    pub(super) fn truncation_notices(&self) -> Vec<&str> {
        let Some((_, lines)) = self.truncation() else {
            return Vec::new();
        };
        self.outputs
            .as_ref()
            .and_then(|outputs| outputs.result.as_ref())
            .map_or_else(Vec::new, |result| {
                result.excerpt.lines().take(lines).collect()
            })
    }

    /// Attempt-less evidence for final graph delivery.
    pub fn deterministic_summary(&self) -> Option<String> {
        if let Some(reason) = self
            .outputs
            .as_ref()
            .and_then(|outputs| outputs.plan.as_ref())
            .map(|plan| plan.fallback_reason.as_str())
        {
            return Some(format!(
                "Node {}: planner fallback\nReason: {reason}\n\n",
                self.id
            ));
        }
        let decision = self
            .outputs
            .as_ref()
            .and_then(|outputs| outputs.result.as_ref())
            .filter(|_| self.attempts.is_empty() && self.children.is_empty());
        if self.state == NodeState::Skipped {
            Some(format!("Node {}: skipped\n\n", self.id))
        } else if let Some(decision) = decision {
            Some(format!("Node {}: {}\n\n", self.id, decision.excerpt))
        } else if self.attempts.is_empty() && self.outputs.is_some() && self.gate.is_none() {
            Some(format!(
                "Node {}: {} {:?}\n\n",
                self.id,
                if self.children.is_empty() {
                    "loop"
                } else {
                    "composite"
                },
                self.state
            ))
        } else {
            self.gate.as_ref().map(|gate| {
                format!(
                    "Node {}: gate {}, reason: {}, on_fail: {}\n\n",
                    self.id,
                    if gate.passed { "PASS" } else { "FAIL" },
                    gate.reason.as_deref().unwrap_or("condition satisfied"),
                    gate.on_fail.as_deref().unwrap_or("none")
                )
            })
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphRun {
    pub status: GraphStatus,
    pub outcome: Option<GraphOutcome>,
    pub checkpoint: GraphCheckpoint,
    /// Why the last automatic advance failed, as recorded for `status`.
    pub advance_note: Option<String>,
}

impl Serialize for GraphRun {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let fields =
            3 + usize::from(self.outcome.is_some()) + usize::from(self.advance_note.is_some());
        let mut state = serializer.serialize_struct("GraphRun", fields)?;
        state.serialize_field("status", &self.status)?;
        if let Some(outcome) = &self.outcome {
            state.serialize_field("outcome", outcome)?;
        }
        // Steering text is durable graph input, but generic graph status is a
        // redacted projection and must never echo it.
        let mut checkpoint = self.checkpoint.clone();
        checkpoint.pending_steers = Default::default();
        state.serialize_field("checkpoint", &GraphCheckpointProjection::from(&checkpoint))?;
        if let Some(error) = &self.advance_note {
            state.serialize_field("advance_note", error)?;
        }
        state.serialize_field("waits", &super::graph_waits(&self.checkpoint))?;
        state.end()
    }
}

#[derive(Serialize)]
struct GraphCheckpointProjection<'a> {
    #[serde(flatten)]
    checkpoint: &'a GraphCheckpoint,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<&'a provenant_records::subject::PinnedSubject>,
    /// Slot for a later result-read or settlement head comparison; status
    /// reads stored data only in this batch, so it is always `None` here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_check: Option<provenant_records::subject::HeadCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound_review_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound_integration_base: Option<String>,
}

impl<'a> From<&'a GraphCheckpoint> for GraphCheckpointProjection<'a> {
    fn from(checkpoint: &'a GraphCheckpoint) -> Self {
        Self {
            checkpoint,
            subject: checkpoint.subject.as_ref(),
            head_check: None,
            bound_review_base: checkpoint
                .bases
                .and_then(|bases| bases.review)
                .map(|base| base.to_string()),
            bound_integration_base: checkpoint
                .bases
                .and_then(|bases| bases.integration)
                .map(|base| base.to_string()),
        }
    }
}

/// What the checkpoint already knows about an attempt.
#[derive(Clone, Copy, Debug)]
pub struct Replay<'a> {
    pub delivery: Option<&'a provenant_records::run::DeliveryMode>,
    /// The delivery branch a continuing writer must push to. The host refuses
    /// a worktree on any other branch.
    pub branch: Option<&'a str>,
    /// An integration may only fast-forward its target onto the round's head.
    /// It never merges, so a target that moved refuses the delivery.
    pub fast_forward_only: bool,
    /// Reference to the accepted attempt, once saved.
    pub stored_ref: Option<&'a str>,
    /// Actor to submit under when no reference was saved.
    pub launch_actor: &'a str,
}

/// User-facing content for a graph node's submitted task.
pub struct NodeInput<'a> {
    /// Whether submission recorded an explicit retained-edit warning.
    pub writer_dirty_preflight: bool,
    /// Review identity of the expanded node being launched.
    pub review_launch: bool,
    pub require_skill_location: bool,
    /// Remaining portion of the graph's single infrastructure allowance.
    pub settlement_retries: Option<u8>,
    /// Models selected for earlier attempts of this node.
    pub prior_attempts: &'a [String],
    /// Sibling families to avoid where possible, never a routing requirement.
    pub family_peers: &'a [String],
    pub context: provenant_records::run::WorkContext,
    pub read_roots: &'a [String],
    pub attachments: &'a [String],
    /// The graph node's declared worktree path. A caller path is sender-local
    /// and must not cross a peer boundary; a peer-owned writer names only a
    /// branch and a base ref in its attempt spec, never a path.
    pub worktree: Option<&'a str>,
    /// Project-relative fixture the host stages into the lane's scratch.
    pub fixture: Option<&'a str>,
    /// Already-staged fixture bytes carried across a peer boundary.
    pub fixture_bytes: Option<&'a provenant_records::run::StagedFixture>,
    pub capabilities: Option<&'a [String]>,
    pub capability_sources: Option<&'a provenant_records::run::CapabilitySources>,
    /// The node's attempt spec: an account for routes that name none, and
    /// build weight. Capabilities are already folded into `capabilities`.
    pub attempt: Option<&'a AttemptSpec>,
    /// Attempts of the source writer whose model families must be avoided.
    pub distinct_from_attempts: &'a [String],
    /// Refuse a route inside distinct_from_attempts' families. family_peers
    /// remain a preference even when writer separation is enforced.
    pub require_distinct: bool,
    pub source_commit: Option<&'a str>,
    pub review_base: Option<&'a str>,
    pub title: &'a str,
    pub prompt: &'a str,
    pub required_verdict: Option<&'a str>,
    pub deadline_seconds: Option<u64>,
    /// Host directory holding this attempt's materialised upstream results.
    /// The lane receives read access to it and nothing else of the host's
    /// private state.
    pub inputs_dir: Option<&'a std::path::Path>,
}

/// One upstream result a node's prompt points at as a file. `attempt_ref` is
/// the host-qualified attempt that produced it, absent when none was recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputRequest {
    pub label: String,
    pub attempt_ref: Option<String>,
    /// Origin identity of the attempt that produced this input.
    pub attempt_key: Option<AttemptKey>,
    /// Launch actor bound to the selected upstream attempt.
    pub launch_actor: Option<String>,
    /// Findings from a non-attempt member, such as a CI gate with no result file.
    pub inline_findings: Option<Vec<Finding>>,
    /// Composite qualification to apply to IDs in the source result.
    pub finding_prefix: Option<String>,
}

/// What became of one requested upstream result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaterialisedInput {
    /// Written in full, or cut at the per-node cap when `omitted` is non-zero.
    File {
        label: String,
        path: std::path::PathBuf,
        bytes: u64,
        omitted: u64,
    },
    /// Not written because the per-node cap was already reached.
    Capped { label: String },
    /// Not available here; the reason is shown to the node.
    Unavailable { label: String, reason: String },
}

/// The host's answer: one entry per request, in request order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MaterialisedInputs {
    pub directory: Option<std::path::PathBuf>,
    /// Optional index of all inputs when the prompt cannot list every source.
    pub index: Option<std::path::PathBuf>,
    pub entries: Vec<MaterialisedInput>,
}

/// Host polling policy. Defaults observe pending gates once per tick; hosts
/// can select a longer exponential backoff independently for each gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CiPollBackoff {
    pub initial_seconds: u64,
    pub max_seconds: u64,
}

impl CiPollBackoff {
    pub(super) fn delay_seconds(self, pending_observations: u64) -> u64 {
        provenant_core::retry::Backoff::new(
            std::time::Duration::from_secs(self.initial_seconds),
            2,
            std::time::Duration::from_secs(self.max_seconds),
        )
        .delay(pending_observations)
        .as_secs()
    }
}

#[cfg(test)]
#[path = "model/tests.rs"]
mod subject_wire_tests;
