//! Strict run-store records. Facts are constructed only after store validation.
pub use crate::Layer;
use crate::{
    CanonicalError, CanonicalV1, Cost, FileDigest, PathWire, Precedence, Tokens, UsageSource,
};
use provenant_core::{
    ActorId, AttemptId, DeliveryId, Digest, GitOid, OperationId, ProjectId, WallTime,
};
use serde::{Deserialize, Serialize};

/// Compiled scheduling defaults, also used when configured priority is unavailable.
pub const DEFAULT_WRITER_PRIORITY: u8 = 10;
pub const DEFAULT_READER_PRIORITY: u8 = 5;
pub const DEFAULT_BUILD_HEAVY_PRIORITY: u8 = 15;

pub fn default_lane_priority(writer: bool, build_heavy: bool) -> u8 {
    if build_heavy {
        DEFAULT_BUILD_HEAVY_PRIORITY
    } else if writer {
        DEFAULT_WRITER_PRIORITY
    } else {
        DEFAULT_READER_PRIORITY
    }
}

pub const RECORD_LIMIT: u64 = 1024 * 1024;
/// Default warning threshold for the encoded applied write-grant ledger.
pub const MAX_WRITE_GRANT_BYTES: u64 = 256 * 1024;
/// Maximum configurable warning threshold, independent of record capacity.
pub const MAX_WRITE_GRANT_BYTES_CEILING: u64 = 8 * RECORD_LIMIT;
/// Host-owned attempt and terminal decisions retain the complete diagnostic
/// ledger. Admission thresholds must not become storage refusals. This does
/// not change bounded request, result, capture or provider-input readers.
pub const TERMINAL_RECORD_LIMIT: u64 = u64::MAX;
pub const RESULT_LIMIT: u64 = 4 * 1024 * 1024;
pub const CAPTURE_LIMIT: u64 = 64 * 1024 * 1024;
pub const OUTPUT_LIMIT: u64 = 65536;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalRequest {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    /// Submission proposal only. Readers trust the host-owned Fabric index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chair: Option<crate::custody::Chair>,
    /// A fresh continuation retains the parent for lineage and admission, but
    /// starts the provider without its previous session. The reason is sealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_continuation: Option<String>,
    pub schema_version: u64,
    /// One launch admits exactly one attempt.
    pub task: TaskRequest,
    pub parent: Option<AttemptId>,
    /// Depth assigned to this run when it was dispatched from a lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_depth: Option<u64>,
    /// Attempt whose provider submitted this nested run, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_attempt: Option<AttemptId>,
}
impl CanonicalRequest {
    pub fn digest(&self) -> Result<Digest, CanonicalError> {
        CanonicalV1::record_digest("run-request", 1, self)
    }
}
/// A one-shot budget continuation allowance carried by its successor request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetWrapUp {
    pub remaining: u64,
}

/// Effective dispatch inputs, sealed with the request and copied to each attempt.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessProfile {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub name: String,
    pub knobs: std::collections::BTreeMap<String, serde_json::Value>,
    pub overrides: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confidential: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parent_sandboxed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_by: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub knob_sources: std::collections::BTreeMap<String, Layer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_wrap_up: Option<BudgetWrapUp>,
    /// Dispatch-level policy overrides after typed validation.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub policy_overrides: std::collections::BTreeMap<String, crate::policy::Strength>,
    /// Explicit `--checks`/`--strict` mode, retained separately from policy
    /// dispatch values so its source and precedence survive recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_mode: Option<String>,
    /// Project key used to resolve project-scoped policy at launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_project: Option<ProjectId>,
    /// Repository classification sealed before the provider is selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_policy: Option<LaunchPolicy>,
    /// Declared project-relative write scope for writer lanes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_scope: Vec<String>,
    /// Require the adapter to expose its own skill location.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_skill_location: bool,
    /// Remaining settlement retries sealed for a graph task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_retry_limit: Option<u8>,
}
impl HarnessProfile {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
    pub fn knob_u64(&self, name: &str) -> Option<u64> {
        self.knobs.get(name).and_then(serde_json::Value::as_u64)
    }
}
/// Work labels and host-stamped graph provenance. Labels are at most 256 UTF-8 bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkContext {
    /// Sources of writer budget fields, retained by graph compilation.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub budget_sources: std::collections::BTreeMap<String, crate::Layer>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_kind: Option<String>,
    /// Pull request associated with this work item, when it is a PR review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// Review lens requested by the work item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    /// The graph's one-based launch order within the node. With `graph_id`
    /// and `node_id` it is the attempt's work key; the store never assigns it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// Stamped by trusted graph launch admission, never inferred from labels.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub graph_template_launch: bool,
    /// Stamped by graph launch admission: the attempt's node is a review, by
    /// role, template behaviour or delivery review alike. A receiver that runs
    /// a placed node keeps this one identity and derives the review range in
    /// its own checkout, as the origin would have.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review_launch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment_arm: Option<String>,
    /// The candidate assigned while the control executed under shadow mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_source: Option<String>,
    /// Requested capability tier (for example `senior`) of a graph node's attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Template the attempt's graph node was compiled from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Node that admitted the attempt's node through a patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_node: Option<String>,
    /// Host-verified graph writer predecessor, checked again under launch custody.
    /// Graph retry lineage remains independent of run-policy `retry_of`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_predecessor: Option<AttemptId>,
    /// Host-stamped permission to adopt a retained writer owned by a prior
    /// graph while running the delivery queue. The owner still verifies the
    /// prior attempt, exact writer identity and released custody at launch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivery_queue_writer_adoption: bool,
}
impl WorkContext {
    /// A new request names only the fixed fields; stored records keep unknown ones for forward compatibility.
    pub fn accepted(&self) -> bool {
        self.extra.is_empty()
            && self.valid()
            && (!self.graph_template_launch || (self.graph_id.is_some() && self.node_id.is_some()))
            && (!self.delivery_queue_writer_adoption || self.graph_template_launch)
    }
    pub fn valid(&self) -> bool {
        [
            &self.work_item,
            &self.risk_tier,
            &self.task_kind,
            &self.lens,
            &self.graph_id,
            &self.node_id,
            &self.preset,
            &self.pattern,
            &self.role,
            &self.role_digest,
            &self.experiment_arm,
            &self.shadow_of,
            &self.selection_source,
            &self.tier,
            &self.template,
            &self.parent_node,
        ]
        .into_iter()
        .flatten()
        .all(|s| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
            && self.attempt != Some(0)
            && self.pr != Some(0)
    }
}
/// A small, portable file staged into a lane's candidate scratch by the host.
///
/// Unlike a path grant, the bytes cross a host boundary with the task, so a
/// peer can stage the same fixture without inheriting a caller-local path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedFixture {
    /// A plain file name, never a path: the receiving host places it in its
    /// own candidate scratch.
    pub name: String,
    pub content: Vec<u8>,
}

impl StagedFixture {
    /// Fixtures are small, text-sized inputs; a larger file belongs in the
    /// project checkout or the host-written Git context, not on the wire.
    pub const MAX_BYTES: usize = 64 * 1024;

    pub fn is_valid(&self) -> bool {
        !self.name.is_empty()
            && !self.name.contains(['/', '\\'])
            && self.name != "."
            && self.name != ".."
            && self.content.len() <= Self::MAX_BYTES
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<WorkContext>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    /// Named limit increases requested by `retry --extend`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub limit_extensions: std::collections::BTreeMap<String, u64>,
    /// Select the build-heavy scheduling priority for this task.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub build_heavy: bool,
    /// Human-supplied task title, when provided at submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "HarnessProfile::is_empty")]
    pub profile: HarnessProfile,
    pub prompt_digest: FileDigest,
    /// Chair-verified review head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Original pinned source commit when a continuation advances head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_head: Option<String>,
    /// Git base for host-written attempt context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// A portable fixture staged into every candidate scratch, so a peer
    /// places the same bytes as the host without inheriting a caller path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixture: Option<StagedFixture>,
    /// The caller's Git ref, retained for idempotent operation identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    pub route: RequestedRoute,
    /// Optional dispatch override; normal placement comes from routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Digest of the verified confinement/authority plan supplied by the edge.
    pub authority_digest: Digest,
    #[serde(default)]
    pub writer: Option<WriterRequest>,
    /// Explicit authority for host delivery, separate from the writer sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver: Option<WriterDeliveryRequest>,
    pub provider_timeout_seconds: u64,
    pub delivery_id: Option<DeliveryId>,
    /// Dispatch-time access beyond the mode's defaults.
    #[serde(default, skip_serializing_if = "LaneAccessRequest::is_default")]
    pub access: LaneAccessRequest,
}

/// Network reach for a lane's provider and the tools it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkAccess {
    /// Only the provider's own recorded API endpoints.
    Provider,
    /// Provider endpoints plus localhost services: TCP and Postgres sockets.
    Local,
    /// Any outbound host plus localhost services.
    Open,
}

/// Capability name to the source that enabled it, shared by graph and access records.
pub type CapabilitySources = std::collections::BTreeMap<String, String>;

/// The kind of explicit access path retained from dispatch input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneAccessGrantKind {
    ReadRoot,
    Attachment,
    WriteRoot,
}

impl LaneAccessGrantKind {
    pub fn flag(self) -> &'static str {
        match self {
            Self::ReadRoot | Self::Attachment => "--read-root",
            Self::WriteRoot => "--write-root",
        }
    }

    pub fn is_read(self) -> bool {
        !matches!(self, Self::WriteRoot)
    }
}

/// Canonical access path and its display spelling, retained until route
/// policy resolves whether credential overlap is allowed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneAccessGrant {
    pub kind: LaneAccessGrantKind,
    pub path: std::path::PathBuf,
    pub given: String,
}

/// Access a dispatch adds to its mode's defaults, sealed in the authority
/// digest. Paths are canonical directories checked at the submission edge.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneAccessRequest {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub capability_sources: CapabilitySources,
    /// Host-granted shared writer incarnation, retained through preparation
    /// and checked again after acquiring worktree occupancy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_worktree: Option<crate::custody::Subject>,
    /// Explicit network reach; absent defaults to open network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkAccess>,
    /// Explicit PostgreSQL capability; never inferred from network or write access.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub database_ipc: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_roots: Vec<std::path::PathBuf>,
    /// Canonical image files explicitly supplied to this lane.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_roots: Vec<std::path::PathBuf>,
    /// Explicit CLI/Fabric grant spellings retained for route-time refusal
    /// messages. The canonical path lists above remain the authority used by
    /// planning and confinement.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatch_grants: Vec<LaneAccessGrant>,
    /// A graph node's materialised upstream results, read-only. The host
    /// grants it from its own graph-inputs directory under the state root,
    /// where a `--read-root` may not reach; any other path is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs_root: Option<std::path::PathBuf>,
    /// Host-verified graph source checkout for a read-only launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_root: Option<std::path::PathBuf>,
    /// Use the verified source checkout directly, without a writer lease.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_live: bool,
    /// Filesystem identity of the bound source directory at admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_identity: Option<SourceIdentity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceIdentity {
    pub device: u64,
    pub inode: u64,
}
/// One reader for the persisted host publishing grant. A non-boolean or absent
/// lane knob follows the registry default; restricted network always disables push.
pub fn host_publishing_requested(
    network: NetworkAccess,
    knobs: &std::collections::BTreeMap<String, serde_json::Value>,
) -> bool {
    network == NetworkAccess::Open
        && knobs
            .get("lanes.publish")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true)
}

impl LaneAccessRequest {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
    /// Every lane defaults to open network; explicit flags may restrict it.
    pub fn network(&self, _writer: bool) -> NetworkAccess {
        self.network.unwrap_or(NetworkAccess::Open)
    }
}

/// The intended same-host access model for a lane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneAccess {
    #[default]
    Host,
    Isolated,
}

impl LaneAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Isolated => "isolated",
        }
    }

    pub fn is_isolated(self) -> bool {
        self == Self::Isolated
    }
}

/// The layers lane access accepts, lowest first. The resolved route's policy
/// outranks the launch inputs that selected it.
/// Spec: docs/specs/state.md#every-setting-reports-its-layer
pub const LANE_ACCESS_PRECEDENCE: Precedence = Precedence(&[
    Layer::Default,
    Layer::Host,
    Layer::Project,
    Layer::Tier,
    Layer::Template,
    Layer::Route,
    Layer::Launch,
]);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneAccessReceipt {
    pub access: LaneAccess,
    pub source: Layer,
    pub key: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

/// Whether a lane discovers the host's user skills read-only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserSkillsMode {
    #[default]
    Discover,
    Off,
}

impl UserSkillsMode {
    pub fn is_discover(&self) -> bool {
        matches!(self, Self::Discover)
    }
}

/// Canonical repository and linked worktree selected at the submission edge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterRequest {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_project: Option<ProjectId>,
    pub project: std::path::PathBuf,
    pub worktree: std::path::PathBuf,
}

/// Where a delivery publishes: a named remote, or the local repository.
///
/// This is the one typed destination for a delivery request and its sealed
/// binding. It is parsed once on decode with the single `RemoteName` grammar,
/// so a name the resolver accepts is also a name delivery can use. The wire
/// form is `null` for `Local` and a name string for `Remote`; an empty string
/// is malformed and fails decoding rather than spelling a third, nameless
/// destination.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Option<String>", into = "Option<String>")]
pub enum Destination {
    #[default]
    Local,
    Remote(provenant_core::RemoteName),
}

impl Destination {
    /// A local repository destination, with no remote.
    pub fn local() -> Self {
        Self::Local
    }

    /// A destination named by a validated remote.
    pub fn remote(name: provenant_core::RemoteName) -> Self {
        Self::Remote(name)
    }

    /// Parse a destination from a remote name, refusing a malformed one.
    pub fn from_name(name: &str) -> Result<Self, provenant_core::RemoteNameError> {
        Ok(Self::Remote(provenant_core::RemoteName::new(name)?))
    }

    /// The bound remote, or `None` when the destination is local.
    pub fn remote_name(&self) -> Option<&provenant_core::RemoteName> {
        match self {
            Self::Local => None,
            Self::Remote(name) => Some(name),
        }
    }

    /// The bound remote name as text, or `None` when the destination is local.
    pub fn as_str(&self) -> Option<&str> {
        self.remote_name().map(|name| name.as_str())
    }

    /// Whether this destination names no remote.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }
}

impl TryFrom<Option<String>> for Destination {
    type Error = provenant_core::RemoteNameError;

    fn try_from(value: Option<String>) -> Result<Self, Self::Error> {
        match value {
            None => Ok(Self::Local),
            Some(name) => Ok(Self::Remote(provenant_core::RemoteName::new(name)?)),
        }
    }
}

impl From<Destination> for Option<String> {
    fn from(destination: Destination) -> Self {
        match destination {
            Destination::Local => None,
            Destination::Remote(name) => Some(name.into_string()),
        }
    }
}

impl From<provenant_core::RemoteName> for Destination {
    fn from(name: provenant_core::RemoteName) -> Self {
        Self::Remote(name)
    }
}

impl std::fmt::Display for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => f.write_str("local"),
            Self::Remote(name) => f.write_str(name.as_str()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterDeliveryRequest {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    /// Push is the default delivery mode; integration never checks out either head.
    #[serde(default, skip_serializing_if = "DeliveryMode::is_push")]
    pub mode: DeliveryMode,
    /// The typed destination: a configured remote name, never a URL supplied
    /// by a provider, or a local repository.
    pub remote: Destination,
    /// Short destination branch name; the host pushes an explicit full refspec.
    pub branch: String,
    #[serde(default)]
    pub open_pr: bool,
    /// An integration may only advance its target to the delivered head.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast_forward_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum DeliveryMode {
    None,
    #[default]
    Push,
    Integrate(String),
    Pr,
}
impl DeliveryMode {
    pub fn is_push(&self) -> bool {
        matches!(self, Self::Push)
    }
}
impl std::str::FromStr for DeliveryMode {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "none" => Ok(Self::None),
            "push" => Ok(Self::Push),
            "pr" => Ok(Self::Pr),
            value => value
                .strip_prefix("integrate:")
                .filter(|branch| {
                    !branch.is_empty()
                        && !branch.starts_with('-')
                        && branch.len() <= 240
                        && !branch
                            .contains([' ', '\n', '\r', '\0', ':', '~', '^', '?', '*', '[', '\\'])
                        && !branch.contains("..")
                        && !branch.contains("@{")
                        && !branch.ends_with(['/', '.'])
                })
                .map(|branch| Self::Integrate(branch.to_owned()))
                .ok_or_else(|| "expected none, push, integrate:<branch> or pr".into()),
        }
    }
}
impl TryFrom<String> for DeliveryMode {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}
impl From<DeliveryMode> for String {
    fn from(mode: DeliveryMode) -> Self {
        match mode {
            DeliveryMode::None => "none".into(),
            DeliveryMode::Push => "push".into(),
            DeliveryMode::Pr => "pr".into(),
            DeliveryMode::Integrate(branch) => format!("integrate:{branch}"),
        }
    }
}
impl std::fmt::Display for DeliveryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&String::from(self.clone()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriterDeliveryStage {
    Prepare,
    Head,
    Push,
    Fetch,
    Upstream,
    Verify,
    PullRequest,
    Interrupted,
    Integrate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WriterDeliveryState {
    Delivered {
        #[serde(flatten)]
        extra: crate::ExtraFields,
        pull_request: Option<String>,
    },
    /// Delivery was requested but the lane head equals the head at launch, so
    /// nothing was pushed. The lane is not failed; the chair sees no commit.
    NoNewCommits {
        #[serde(flatten)]
        extra: crate::ExtraFields,
    },
    /// Delivery was requested but no host delivery ran for this attempt (for
    /// example a recovered terminal), so nothing was pushed and the chair must
    /// deliver the head by hand.
    NotAttempted {
        #[serde(flatten)]
        extra: crate::ExtraFields,
    },
    /// The writer succeeded, but host delivery needs chair pickup. No retry.
    Failed {
        #[serde(flatten)]
        extra: crate::ExtraFields,
        stage: WriterDeliveryStage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterReviewAcceptance {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub actor: ActorId,
    pub protected_paths: Vec<PathWire>,
}

/// The receipt's destination is typed; the run-store migration rewrites
/// legacy empty local destinations before decoding stored attempt records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterDeliveryReceipt {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub schema_version: u64,
    pub remote: Destination,
    pub branch: String,
    pub head: Option<GitOid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_acceptance: Option<WriterReviewAcceptance>,
    pub state: WriterDeliveryState,
    /// The destination ref's tips around a delivered push or integration.
    /// Absent when this receipt did not publish to a destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<WriterIntegration>,
}

/// The ref delivery changed, read back from the endpoint the host bound at
/// launch. `previous` is the tip delivery leased or found; it is absent when
/// delivery created the ref. `integrated` is the tip read back after the
/// update: the delivered head, or the merge commit integration made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterIntegration {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    /// The bound destination: a remote name, or local for a repository ref.
    pub remote: Destination,
    /// Credential-free identity of the bound push URL; absent for a local ref.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_url: Option<String>,
    /// Full destination ref, such as `refs/heads/main`.
    pub target: String,
    pub previous: Option<GitOid>,
    pub integrated: GitOid,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestedRoute {
    /// A named configuration entry executed by a model-less adapter.
    Adapter {
        #[serde(flatten)]
        extra: crate::ExtraFields,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_family: Option<String>,
        provider: String,
        name: String,
    },
    Model {
        #[serde(flatten)]
        extra: crate::ExtraFields,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_family: Option<String>,
        provider: String,
        model: String,
        effort: Option<String>,
    },
    Named {
        #[serde(flatten)]
        extra: crate::ExtraFields,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_family: Option<String>,
        name: String,
        effort: Option<String>,
    },
    /// Pool selection with families already used by this review group.
    Review {
        #[serde(flatten)]
        extra: crate::ExtraFields,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_family: Option<String>,
        name: String,
        effort: Option<String>,
        excluded_families: Vec<String>,
        distinct_families: bool,
        /// Additional families to avoid when possible, without weakening required exclusions.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        preferred_families: Vec<String>,
        /// Refuse a route inside an excluded family instead of substituting one.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        require_distinct: bool,
    },
}
impl RequestedRoute {
    pub fn required_family(&self) -> Option<&str> {
        match self {
            Self::Adapter {
                required_family, ..
            }
            | Self::Model {
                required_family, ..
            }
            | Self::Named {
                required_family, ..
            }
            | Self::Review {
                required_family, ..
            } => required_family.as_deref(),
        }
    }

    pub fn set_required_family(&mut self, family: Option<String>) {
        match self {
            Self::Adapter {
                required_family, ..
            }
            | Self::Model {
                required_family, ..
            }
            | Self::Named {
                required_family, ..
            }
            | Self::Review {
                required_family, ..
            } => *required_family = family,
        }
    }

    pub fn workload(
        &self,
        profile: &HarnessProfile,
    ) -> Result<crate::route_selection::Workload, serde_json::Error> {
        if matches!(self, Self::Review { .. }) {
            return Ok(crate::route_selection::Workload::Review);
        }
        profile
            .knobs
            .get("routing.workload")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map(|value| value.unwrap_or_default())
    }
    pub fn projection(self) -> crate::RouteFact {
        match self {
            Self::Adapter { provider, .. } => crate::RouteFact {
                provider: Some(provider),
                model: None,
                effort: None,
                account_label: None,
                account_key: None,
            },
            Self::Model {
                provider,
                model,
                effort,
                ..
            } => crate::RouteFact {
                provider: Some(provider),
                model: Some(model),
                effort,
                account_label: None,
                account_key: None,
            },
            Self::Named { effort, .. } | Self::Review { effort, .. } => crate::RouteFact {
                provider: None,
                model: None,
                effort,
                account_label: None,
                account_key: None,
            },
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_context: Option<crate::route_selection::RouteAttemptContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_native: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_warning: Option<crate::route_selection::EffortWarning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability_warning: Option<String>,
    /// Human-readable, host-generated warnings retained with the applied route.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch_warnings: Vec<String>,
    /// The route layer of settlement policy the matched model policy set,
    /// sealed at launch so the holder resolves the same value `--explain` showed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settlement: Vec<crate::settlement::policy::RouteLayerValue>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub account_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_selection: Option<crate::RouteSelectionReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_source: Option<AccountSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_token: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered_lane_token: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_paths: Option<ProjectPathsReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv_prompt_limit: Option<ArgvPromptLimitReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency_preparation: Option<DependencyPreparationReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_skills: Option<UserSkillsReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_access: Option<LaneAccessReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_home: Option<CargoHomeReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_closure: Option<Vec<ToolClosureReceipt>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_access: Option<AppliedAccessReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_warnings: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_credential: Option<GitHubCredentialReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_scope: Option<CiScopeReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_verification: Option<LaneVerificationReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_policy: Option<PrPolicyReceipt>,
    /// The project's declared no-build checks and the layer/key that declared
    /// them, carried on the launch receipt beside `ci_scope` and `pr_policy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_checks: Option<StaticChecksReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxModeReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_admission: Option<SandboxAdmissionReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_grant_limit: Option<WriteGrantLimitReceipt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountSource {
    Continuation,
    Pin,
    Automatic,
}

/// The layers a sandbox mode accepts, lowest first. A knob's actual layer
/// replaces the old `knob` spelling (Spec: docs/specs/state.md#every-setting-reports-its-layer).
pub const SANDBOX_PRECEDENCE: Precedence =
    Precedence(&[Layer::Default, Layer::Host, Layer::Route, Layer::Parent]);

/// Why a sandbox cap was imposed. A cap explains *what* limits the lane, not
/// *where a value came from*, so it stays beside the layer instead of being
/// folded into it (Spec: docs/specs/state.md#every-setting-reports-its-layer).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxConstraint {
    /// Explicit network or path denials require kernel enforcement.
    Restriction,
    /// The host platform does not implement sandbox confinement.
    Platform,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxModeReceipt {
    #[serde(default)]
    pub requested: bool,
    #[serde(default)]
    pub effective: bool,
    pub source: Layer,
    /// A cap from a restriction or the platform, kept apart from provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraint: Option<SandboxConstraint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxFloorStrength {
    Off,
    #[default]
    Warn,
    Strict,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxAdmissionReceipt {
    pub parent_sandboxed: bool,
    pub boundary: crate::policy::Boundary,
    pub strength: SandboxFloorStrength,
    pub knob: String,
    pub source: crate::Layer,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OriginReceipt {
    Compiled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        #[serde(flatten)]
        extra: crate::ExtraFields,
    },
    User {
        path: crate::PathWire,
        #[serde(flatten)]
        extra: crate::ExtraFields,
    },
}

impl Default for OriginReceipt {
    fn default() -> Self {
        Self::Compiled {
            profile: None,
            extra: Default::default(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArgvPromptLimitReceipt {
    #[serde(default)]
    pub value: u64,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub origin: OriginReceipt,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteGrantLimitOrigin {
    Configuration,
    #[default]
    CompiledDefault,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WriteGrantLimitReceipt {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: u64,
    #[serde(default)]
    pub origin: WriteGrantLimitOrigin,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectPathEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub source: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectPathWarning {
    pub code: Option<String>,
    pub source: Option<String>,
    pub key: Option<String>,
    pub reason: Option<String>,
    pub policy_code: Option<String>,
    pub policy_message: Option<String>,
    pub credential_source: Option<String>,
    pub path: Option<String>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPathsReceipt {
    #[serde(default)]
    pub shared_paths: Vec<ProjectPathEntry>,
    #[serde(default)]
    pub read_paths: Vec<ProjectPathEntry>,
    #[serde(default)]
    pub exec_roots: Vec<ProjectPathEntry>,
    #[serde(default)]
    pub cache_env: Vec<ProjectPathEntry>,
    #[serde(default)]
    pub warnings: Vec<ProjectPathWarning>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DependencyPreparationReceipt {
    pub command: Option<String>,
    pub outcome: Option<String>,
    pub reason: Option<String>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSkillWarningReceipt {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub path: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSkillsSourceReceipt {
    pub route_policy: Option<Vec<String>>,
    pub key: Option<String>,
    pub origin: Option<OriginReceipt>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSkillsReceipt {
    #[serde(default)]
    pub mode: crate::UserSkillsMode,
    #[serde(default)]
    pub exposed: bool,
    #[serde(default)]
    pub directory: Option<String>,
    #[serde(default)]
    pub staged_file_count: usize,
    #[serde(default)]
    pub warnings: Vec<UserSkillWarningReceipt>,
    #[serde(default)]
    pub source: UserSkillsSourceReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_max_bytes: Option<ArgvPromptLimitReceipt>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CargoHomeReceipt {
    #[serde(default)]
    pub path: std::path::PathBuf,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub source_writes: bool,
    #[serde(default)]
    pub source_writes_source: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolClosureReceipt {
    pub tool: String,
    pub outcome: String,
    pub reason: Option<String>,
    pub reasons: Vec<String>,
    pub unresolved: Vec<String>,
    pub libraries: Vec<String>,
    pub already_covered: Vec<String>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppliedAccessGrantReceipt {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub scope: PathScope,
    #[serde(default)]
    pub path_id: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OmittedAccessReceipt {
    pub code: String,
    pub reason: String,
    pub credential_source: Option<String>,
    pub path: String,
    pub path_id: String,
    pub source: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppliedAccessReceipt {
    pub libraries: Vec<AppliedAccessGrantReceipt>,
    pub staged_content: Option<String>,
    pub toolchain_roots: Vec<AppliedAccessGrantReceipt>,
    pub omitted_grants: Vec<OmittedAccessReceipt>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubCredentialReceipt {
    pub identity: Option<String>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub delivery: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub mediation: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CiScopeReceipt {
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub source: crate::Layer,
    #[serde(default)]
    pub key: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

/// The valid project-declared checks included in a writer's launch brief.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneVerificationReceipt {
    pub checks: Vec<LaneVerificationCheckReceipt>,
    pub source: crate::Source,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

/// One tier and command from `verify.lane`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneVerificationCheckReceipt {
    pub tier: String,
    pub argv: Vec<String>,
    pub scope: String,
}

/// The lane's effective pull-request policy and the layer that set it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrPolicyReceipt {
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub source: crate::Layer,
    #[serde(default)]
    pub key: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

/// One project-declared no-build check recorded on the launch receipt.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StaticCheckReceipt {
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub timeout_seconds: u64,
    /// The layer and file/key that declared this check.
    #[serde(default)]
    pub source: crate::Layer,
    #[serde(default)]
    pub key: String,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}

/// The no-build checks declared for a writer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StaticChecksReceipt {
    #[serde(default)]
    pub checks: Vec<StaticCheckReceipt>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}
/// The identity of the provider session a route resumes: provider, model,
/// effort, account and host-native lane. Excludes route-selection history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SessionIdentity<'a> {
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub account_key: Option<&'a str>,
    pub host_native: Option<&'a str>,
}

impl RouteRecord {
    /// Project the session identity, ignoring how the route was selected.
    pub fn session_identity(&self) -> SessionIdentity<'_> {
        SessionIdentity {
            provider: self.provider.as_deref(),
            model: self.model.as_deref(),
            effort: self.effort.as_deref(),
            account_key: self.account_key.as_deref(),
            host_native: self.host_native.as_deref(),
        }
    }
    /// Copy the resolved routing decision into the launch record.
    pub fn from_resolved(
        route: &crate::ResolvedRoute,
        account_label: Option<&str>,
        source: &str,
    ) -> Self {
        Self {
            extra: Default::default(),
            selection_context: Some(route.selection_context.clone()),
            host_native: None,
            effort_warning: route.diagnostics.effort_warning.clone(),
            availability_warning: None,
            launch_warnings: route.diagnostics.launch_warnings.clone(),
            provider: Some(route.adapter.clone()),
            model: Some(format!("{}/{}", route.adapter, route.model)),
            effort: route.effort.clone(),
            account_label: account_label.map(str::to_owned),
            account_key: route.account_key.clone(),
            pool_selection: route.pool_selection.clone(),
            source: Some(source.into()),
            ..Default::default()
        }
    }
}
impl From<RouteRecord> for crate::RouteFact {
    fn from(r: RouteRecord) -> Self {
        Self {
            provider: r.provider,
            model: r.model,
            effort: r.effort,
            account_label: r.account_label,
            account_key: r.account_key,
        }
    }
}
impl UsageRecord {
    /// Fresh tokens the writer token budget counts: input with cache reads
    /// removed, cache writes and output (including reasoning). Cache reads are
    /// excluded because each call re-reads the whole context, so counting them
    /// would exhaust the budget on rereads instead of new work. `None` means
    /// the provider reported none of these categories, which is not zero.
    pub fn fresh_tokens(&self) -> Option<u64> {
        [
            self.tokens.input,
            self.tokens.cache_write,
            self.tokens.output,
            self.tokens.reasoning,
        ]
        .into_iter()
        .try_fold(None, |sum: Option<u64>, part| match part {
            Some(n) => Some(Some(sum.unwrap_or(0).saturating_add(n))),
            None => Some(sum),
        })
        .flatten()
    }

    /// Input the provider reported, including cached reads and writes. This
    /// is the provider's own input figure, not the budget's unit; it is
    /// reported beside the counted figure so the units cannot be confused.
    /// `None` when the provider reported no input categories.
    pub fn input_including_cache(&self) -> Option<u64> {
        [
            self.tokens.input,
            self.tokens.cache_read,
            self.tokens.cache_write,
        ]
        .into_iter()
        .try_fold(None, |sum: Option<u64>, part| match part {
            Some(n) => Some(Some(sum.unwrap_or(0).saturating_add(n))),
            None => Some(sum),
        })
        .flatten()
    }
}

/// One attempt's usage, in the shared token and cost shape. Buckets stay
/// absent until a provider states them; the source is typed, never a guessed
/// string. `extra` keeps forward-compatible fields, not usage semantics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    /// Token buckets as merged by the adapter's declared semantics.
    #[serde(default)]
    pub tokens: Tokens,
    /// A stated or priced cost, when the adapter observed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    /// Where this record was observed.
    #[serde(default = "UsageRecord::default_source")]
    pub source: UsageSource,
    pub context_basis_points: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_attempt: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_total: Option<Box<UsageRecord>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gh_invocations: Option<GhInvocationReceipt>,
    /// Why an adapter that should report usage did not: evidence beside the
    /// typed source, never a substitute for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absence_reason: Option<String>,
}

impl Default for UsageRecord {
    fn default() -> Self {
        Self {
            extra: crate::ExtraFields::new(),
            tokens: Tokens::default(),
            cost: None,
            source: Self::default_source(),
            context_basis_points: None,
            per_attempt: None,
            session_total: None,
            gh_invocations: None,
            absence_reason: None,
        }
    }
}

impl UsageRecord {
    /// An unmarked record is one the provider stream reported. Callers that
    /// observe usage elsewhere set the typed source explicitly.
    fn default_source() -> UsageSource {
        UsageSource::Stream
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GhInvocationReceipt {
    #[serde(default)]
    pub count: u64,
    pub budget: Option<u64>,
    pub source: Option<crate::Layer>,
    #[serde(default)]
    pub over_budget: bool,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
}
impl From<UsageRecord> for crate::Usage {
    fn from(u: UsageRecord) -> Self {
        Self {
            uncached_input: u.tokens.input,
            cache_read: u.tokens.cache_read,
            cache_write: u.tokens.cache_write,
            cache_write_1h: u.tokens.cache_write_1h,
            output_excluding_reasoning: u.tokens.output,
            reasoning: u.tokens.reasoning,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    Prepared,
    Accepted,
    Terminal,
    /// Dispatch was refused before a run was admitted.
    Refused,
    LaunchUnknown,
    /// Launch preparation failed and custody could not be released.
    Blocked,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Dispatch,
    Resume,
    Cancel,
}
/// The persisted notification policy resolved at refusal time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalNotice {
    Inbox,
    Off,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecord {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_digest_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_notice: Option<RefusalNotice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_code: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refusal_notice_done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_intent_digest: Option<Digest>,
    pub schema_version: u64,
    pub project_id: ProjectId,
    pub actor_id: ActorId,
    pub operation_id: OperationId,
    pub kind: OperationKind,
    pub request_digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_attempt: Option<AttemptId>,
    pub state: OperationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// Safe diagnostic retained for a pre-admission refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<crate::diagnostic::Diagnostic>,
    /// Worktree identifier, not an absolute host path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_at: Option<WallTime>,
    /// Chair bound at submission, retained for refusal notice recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_chair: Option<crate::custody::Chair>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    ReviewRequired,
    Failed,
    Rejected,
    Cancelled,
    TimedOut,
    RateLimited,
    QuotaLimited,
    AuthRequired,
    ModelUnavailable,
    PermissionDenied,
    Quarantined,
    Lost,
    /// Terminal, but the evidence is insufficient to establish another outcome.
    Unsettled,
    /// A writer succeeded but left uncommitted edits and no new commit.
    Uncommitted,
    InputRequired,
    Unclassified,
}
impl Outcome {
    /// A safe status reason derived only from the typed terminal outcome.
    pub fn diagnostic_reason(self) -> &'static str {
        use crate::diagnostic::ProviderFailureFact;
        match self {
            Self::Succeeded => "the lane completed; inspect its result",
            Self::ReviewRequired => "the lane needs review; inspect its result and evidence",
            Self::Failed => "the lane failed; inspect its result and local evidence",
            Self::Rejected => "the lane was refused; inspect the request and access policy",
            Self::Cancelled => {
                "the lane was cancelled; inspect its status before taking further action"
            }
            Self::TimedOut => {
                "the lane timed out; inspect its result and runtime limit before resuming"
            }
            Self::RateLimited => ProviderFailureFact::RateLimit.reason(),
            Self::QuotaLimited => ProviderFailureFact::Quota { free_pool: false }.reason(),
            Self::AuthRequired => ProviderFailureFact::AuthRequired.reason(),
            Self::ModelUnavailable => {
                "the model is unavailable; check the selected model or wait for capacity"
            }
            Self::PermissionDenied => {
                "access was denied; check the declared grants and filesystem permissions"
            }
            Self::Quarantined => {
                "the lane is quarantined; inspect its evidence before further action"
            }
            Self::Lost | Self::Unsettled => {
                "the lane outcome is uncertain; inspect its status before retrying"
            }
            Self::Uncommitted => {
                "the writer has uncommitted changes; preserve or commit the edits before retrying"
            }
            Self::InputRequired => {
                "the lane needs input; inspect its request and provide the missing input"
            }
            Self::Unclassified => {
                "the provider reported an unclassified error; retrying or falling back to another route"
            }
        }
    }
}

/// Safe cause of a terminal decision, independent of provider text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CauseKind {
    /// The pinned source view of an isolated lane could not be built.
    SourceViewRefused,
    /// A project-binding state directory failed its local owner or mode guard.
    ProjectBindingDirectoryUnsafe,
    AccountLoginRequired,
    RouteResolutionRefused,
    AccessPolicyRefused,
    DiskFloor,
    DiskObservationUnavailable,
    StoredPromptUnreadable,
    /// A request stored before cloud placement was removed names `cloud`;
    /// it never runs under the local supervisor.
    CloudPlacementRemoved,
    WriteGrantsRefused,
    WorktreeBusy,
    LaunchHandoffRefused,
    /// A local launch preparation step refused the attempt before custody.
    /// The attempt's `preparation_failure` names the step; its note carries the
    /// host's bounded reason and the correction that reason implies. A real
    /// host handoff refusal keeps [`Self::LaunchHandoffRefused`] and its reconcile remedy.
    PreparationRefused,
    /// A retry's writer head does not match the graph's pinned source commit.
    /// It is a pin problem, not a failed launch handoff.
    WriterPinMismatch {
        pinned: GitOid,
        head: GitOid,
    },
    RetainedWriterImport,
    UnsupportedPlatform,
    UnknownPacingAccount,
    UnregisteredAccount,
    DeliveryPrepareCredentialHelper,
    SpawnFailure,
    ProcessCrash,
    TokenBudget,
    SettlementFailure,
    ProviderEarlyStop,
    /// The opt-in stall policy stopped a live attempt that had been silent
    /// past `providers.<id>.stall_after_seconds`. Detection itself only warns.
    ProviderStalled,
    /// The opt-in `retry` stall policy stopped a silent provider and asks the
    /// graph to continue on its next route.
    ProviderStalledRetry,
    FreePoolQuota,
    CommandUnavailable,
    HostNativeUnconfigured,
    IdentityMismatch,
    /// A retained provider frame could not be replayed; no task result was read.
    ProviderCaptureDefect {
        line: u64,
    },
    /// A writer declared unfinished work and its pinned head equals its base.
    StoppedNoWork,
    /// A writer finished without a final message.
    EmptyWriterResult,
    /// The host stopped a writer at its context handoff threshold so a fresh
    /// attempt continues from its handoff on the same worktree.
    ContextHandoff,
    /// A writer's handoff says `blocked`; the stop carries its note.
    Blocked,
    /// The lane's launch-time access token was refused at start before doing
    /// any work.
    LaneTokenRefused,
    /// The lane's launch-time access token was revoked or expired mid-run
    /// while the account login stayed usable.
    LaneTokenLost,
    /// The connection to the provider's service dropped mid-run (a reset or a
    /// closed socket). Transient and the provider's own.
    ProviderTransportLost,
    /// The provider's own local store failed (a database statement or a full
    /// disk). A host fault that a retry on the same route would repeat.
    ProviderStoreFailed,
    /// The host interrupted this attempt to deliver a queued steering turn.
    Steered,
    /// A refused attempt whose record names no cause. The host states that
    /// the cause is unknown rather than naming one it did not observe.
    Unrecorded,
}

/// Whether provider stream activity was observed in the captured output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamWork {
    Observed,
    Absent,
    #[default]
    Unknown,
}

impl CauseKind {
    /// Bounded label for human status rows. Structured results use `detail`.
    pub fn reason(self) -> &'static str {
        match self {
            Self::SourceViewRefused => "source view refused; provenant output ID",
            Self::ProjectBindingDirectoryUnsafe => {
                "project binding state directory unsafe; provenant output ID"
            }
            Self::AccountLoginRequired => "login required; provenant output ID",
            Self::RouteResolutionRefused => "route refused; provenant output ID",
            Self::AccessPolicyRefused => "access policy refused; provenant output ID",
            Self::DiskFloor => "disk below gc.critical_free; provenant output ID",
            Self::DiskObservationUnavailable => "disk probe unavailable; provenant output ID",
            Self::StoredPromptUnreadable => "stored prompt unreadable; provenant output ID",
            Self::CloudPlacementRemoved => "cloud placement removed; provenant output ID",
            Self::WriteGrantsRefused => "write grants refused; provenant output ID",
            Self::WorktreeBusy => "worktree busy; provenant output ID",
            Self::LaunchHandoffRefused => "launch handoff refused; provenant output ID",
            Self::PreparationRefused => "launch preparation refused; provenant output ID",
            Self::WriterPinMismatch { .. } => "writer source pin mismatch; provenant output ID",
            Self::RetainedWriterImport => "writer import retained; provenant output ID",
            Self::UnsupportedPlatform => "sandbox unavailable; provenant output ID",
            Self::UnknownPacingAccount => "pacing account unknown; provenant output ID",
            Self::UnregisteredAccount => "account unregistered; provenant output ID",
            Self::DeliveryPrepareCredentialHelper => {
                "Prepare (credential helper) failed; provenant output ID"
            }
            Self::SpawnFailure => "provider spawn failed; provenant output ID",
            Self::ProcessCrash => "provider crashed; provenant output ID",
            Self::TokenBudget => "token budget exhausted; provenant output ID",
            Self::SettlementFailure => "settlement failed; provenant output ID",
            Self::ProviderEarlyStop => "provider stopped early; provenant output ID",
            Self::ProviderStalled => "provider stalled (no output); provenant output ID",
            Self::ProviderStalledRetry => "provider stalled (no output); retry next route",
            Self::FreePoolQuota => "free-pool quota exhausted; provenant output ID",
            Self::CommandUnavailable => "command unavailable; provenant output ID",
            Self::HostNativeUnconfigured => "host-native unconfigured; provenant output ID",
            Self::IdentityMismatch => "provider identity mismatch; provenant output ID",
            Self::ProviderCaptureDefect { .. } => {
                "provider capture evidence defect; provenant output ID"
            }
            Self::StoppedNoWork => "stopped with no work (no new commit); provenant output ID",
            Self::EmptyWriterResult => "empty final message; review writer commit",
            Self::ContextHandoff => "context handoff threshold; provenant output ID",
            Self::Blocked => "blocked; provenant output ID",
            Self::LaneTokenRefused => "lane token refused at start; provenant output ID",
            Self::LaneTokenLost => "lane token lost; provenant output ID",
            Self::ProviderTransportLost => "provider connection lost; provenant output ID",
            Self::ProviderStoreFailed => "provider local store failed; provenant output ID",
            Self::Steered => "steering interruption; provenant output ID",
            Self::Unrecorded => "refused, cause not recorded; provenant output ID",
        }
    }

    /// Render only typed host facts, never the terminal state's free text.
    pub fn diagnostic(self, detail: bool) -> String {
        match self {
            Self::ProviderCaptureDefect { line } if detail => format!(
                "provider capture evidence defect at stdout.log line {line}; replay incomplete"
            ),
            Self::WriterPinMismatch { pinned, head } if detail => format!(
                "writer source pin mismatch: pinned commit {pinned}, current head {head}; retry re-pins to the head when it descends from the pinned commit"
            ),
            _ => if detail { self.detail() } else { self.reason() }.to_owned(),
        }
    }

    /// Full safe cause and remedy for structured results and error responses.
    pub fn detail(self) -> &'static str {
        match self {
            Self::AccountLoginRequired => {
                crate::diagnostic::ProviderFailureFact::AuthRequired.reason()
            }
            Self::SourceViewRefused => {
                "the pinned source view of the lane could not be built; the step and cause follow. Run `provenant retry` or raise domains.run.source_view_seconds, source_view_entries or source_view_bytes when the cause names a limit"
            }
            Self::ProjectBindingDirectoryUnsafe => {
                "the project binding state directory is unsafe; ask the host owner to check its ownership and private permissions, then run `provenant retry`"
            }
            Self::RouteResolutionRefused => {
                "route resolution refused the lane; check the model, effort, exclusions and availability with `provenant route resolve` and `provenant quota tick`"
            }
            Self::DiskFloor => {
                "the host writer disk precheck refused launch below gc.critical_free; free disk space or run `provenant gc --apply` before retrying"
            }
            Self::DiskObservationUnavailable => {
                "the host writer disk precheck could not observe free space; restore the host disk observation before retrying"
            }
            Self::AccessPolicyRefused => {
                "launch access policy refused the lane; correct the request and declared access grants with `provenant retry` before retrying"
            }
            Self::StoredPromptUnreadable => {
                "launch preparation could not read the stored prompt; inspect local files and run `provenant retry`"
            }
            Self::CloudPlacementRemoved => {
                "this attempt was stored with cloud placement, which was removed, so it never runs locally; relaunch the brief with `provenant cloud launch --file BRIEF`"
            }
            Self::WriteGrantsRefused => {
                "launch preparation refused the write grants; check grant paths and run `provenant retry` before retrying"
            }
            Self::WorktreeBusy => {
                "the worktree is busy; wait for its writer to finish or run `provenant reconcile`"
            }
            Self::LaunchHandoffRefused => {
                "the host refused the launch handoff; run `provenant reconcile` before retrying"
            }
            Self::PreparationRefused => {
                "launch preparation refused; correct the named local setup before retrying"
            }
            Self::WriterPinMismatch { .. } => {
                "the writer worktree head does not match the commit pinned for this continuation; retry re-pins when the head descends from the pinned commit, otherwise restore that lineage"
            }
            Self::RetainedWriterImport => {
                "a retained writer import blocks launch; run `provenant reconcile` before retrying"
            }
            Self::UnsupportedPlatform => {
                "sandbox backend is unavailable: UnsupportedPlatform; select a host with a supported sandbox backend, then run `provenant retry`"
            }
            Self::UnknownPacingAccount => {
                "pacing configuration references an unregistered account; correct the pacing profile"
            }
            Self::UnregisteredAccount => {
                "the selected account is not registered for the requested route; run `provenant accounts list`"
            }
            Self::DeliveryPrepareCredentialHelper => {
                "host writer delivery failed at Prepare (credential helper); check the host credential helper configuration"
            }
            Self::SpawnFailure => "the provider could not start; inspect local launch evidence",
            Self::ProcessCrash => {
                "the provider process crashed; inspect local evidence before retrying"
            }
            Self::TokenBudget => {
                "the host stopped the provider at its token budget; inspect the retained work before retrying"
            }
            Self::SettlementFailure => "lane settlement failed; inspect local recovery evidence",
            Self::ProviderEarlyStop => {
                "provider stopped early; inspect the result and resume if needed"
            }
            Self::ProviderStalled => {
                "the provider went silent past its stall_after_seconds threshold; inspect the last-event time in status, then retry or steer the attempt"
            }
            Self::ProviderStalledRetry => {
                "the provider went silent past its stall_after_seconds threshold; the graph will try the next route"
            }
            Self::FreePoolQuota => {
                crate::diagnostic::ProviderFailureFact::Quota { free_pool: true }.reason()
            }
            Self::CommandUnavailable => {
                "the configured command could not be resolved; correct its argv in domains.fabric.commands"
            }
            Self::HostNativeUnconfigured => {
                "the requested host-native route is not configured in domains.fabric.host_native; select a configured route"
            }
            Self::IdentityMismatch => {
                "observed provider identity differs from the requested route; inspect the local session evidence"
            }
            Self::ProviderCaptureDefect { .. } => {
                "provider capture evidence defect; replay incomplete; inspect the raw local stdout.log"
            }
            Self::StoppedNoWork => {
                "the writer stopped with no work: its branch has no new commit; acceptance remains unmet"
            }
            Self::EmptyWriterResult => {
                "the provider ended with an empty final message; its commit is kept for review"
            }
            Self::ContextHandoff => {
                "the host stopped the writer at lanes.context_handoff_tokens; a fresh attempt continues from its handoff on the same worktree"
            }
            Self::Blocked => {
                "the writer declared itself blocked and could not proceed; its handoff's blocked_on says whether an owner decision, a missing capability, an environment problem or a dependency blocked it, and its note says what"
            }
            Self::LaneTokenRefused => {
                "the lane's access token was refused at start before doing any work; the lane re-reads the account's current token and starts once more with the same configuration, then settles for the chair if refused again"
            }
            Self::LaneTokenLost => {
                "the lane's access token was revoked or expired mid-run while the account login stayed usable; a writer continues from its handoff on a new token"
            }
            Self::ProviderTransportLost => {
                "the connection to the provider dropped mid-run; the attempt is retried once on the same route, then on the next eligible route"
            }
            Self::ProviderStoreFailed => {
                "the provider's local store failed (a database statement or a full disk); free disk space and check the provider's local state before relaunching; it is not retried on the same route"
            }
            Self::Steered => {
                "the host interrupted this attempt for a queued steering turn; continuation requires the retained session for this provider, model and account"
            }
            Self::Unrecorded => {
                "the lane was refused and its record names no cause; inspect the attempt's local launch evidence and request before retrying"
            }
        }
    }

    /// The safe note for a preparation refusal: the correction implied by the
    /// host's reason, followed by the reason's salient clause. Fixed text and
    /// bounded host facts only; provider output never reaches a typed note.
    pub fn preparation_note(reason: &str) -> String {
        let salient = reason.split(';').next().unwrap_or(reason).trim();
        let remedy = if salient.contains("no Git remote is declared") {
            "declare `ports.git.remote` or set the branch's upstream, then retry"
        } else if salient.contains("writer lineage") {
            "check the retained writer worktree's owner, source and head against its sealed predecessor, then retry"
        } else {
            "correct the local launch preparation failure and retry"
        };
        crate::diagnostic::safe_text(&format!("{remedy}; {salient}"))
    }
}

/// Why a running lane yielded while its graph children were active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildWait {
    Children,
    Admission,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AttemptState {
    Queued {
        #[serde(flatten)]
        extra: crate::ExtraFields,
    },
    Starting {
        #[serde(flatten)]
        extra: crate::ExtraFields,
    },
    Running {
        #[serde(flatten)]
        extra: crate::ExtraFields,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_wait: Option<ChildWait>,
    },
    Settling {
        #[serde(flatten)]
        extra: crate::ExtraFields,
        publication_pending: bool,
    },
    Terminal {
        #[serde(flatten)]
        extra: crate::ExtraFields,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<CauseKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal_note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop: Option<crate::Stop>,
        outcome: Outcome,
        exit_code: Option<i64>,
        finished_at: WallTime,
        reason: Option<String>,
    },
}
impl AttemptState {
    /// Read the sealed typed stop. Malformed wire values fail while the record
    /// is decoded, before they can be observed as an absent stop.
    pub fn stop(&self) -> Option<crate::Stop> {
        match self {
            Self::Terminal { stop, .. } => stop.clone(),
            _ => None,
        }
    }

    pub fn cause(&self) -> Option<CauseKind> {
        match self {
            Self::Terminal { cause, .. } => *cause,
            _ => None,
        }
    }

    pub fn terminal_note(&self) -> Option<&str> {
        match self {
            Self::Terminal { terminal_note, .. } => terminal_note.as_deref(),
            _ => None,
        }
    }
}

/// A typed refusal made during local provider preparation, before custody.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreparationFailure {
    AuthRequired,
    UsageLimited,
    AdapterUnavailable,
    /// Local Git setup refused before custody. Not an adapter failure: route
    /// fallback cannot declare a remote or set an upstream.
    GitSetup,
}

/// Why a fallback candidate did not launch. Typed so `lanes` and `output` can
/// show a skipped leg without reading prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipKind {
    /// Readiness, adapter, policy or executable unavailable for the route.
    Unavailable,
    /// The account was unregistered, unreadable or unavailable to probe.
    Account,
    /// The account needs sign-in or its credential refresh failed.
    AuthRequired,
    /// Per-candidate state or setup could not be prepared.
    Setup,
    /// Confinement, continuation or provider preparation refused the candidate.
    Refused,
}
impl SkipKind {
    /// Safe, actionable reason when a skipped route has no more specific fact.
    pub fn diagnostic(self) -> crate::diagnostic::Diagnostic {
        use crate::diagnostic::Diagnostic;
        let (detail, next) = match self {
            Self::Unavailable => (
                "the selected route is unavailable",
                "check route readiness with `provenant quota tick`",
            ),
            Self::Account => (
                "the selected account could not be observed",
                "check the account and run `provenant quota tick`",
            ),
            Self::AuthRequired => (
                "the selected account requires login",
                crate::diagnostic::ProviderFailureFact::AuthRequired.reason(),
            ),
            Self::Setup => (
                "the selected route could not be prepared",
                "inspect local setup and retry after correcting it",
            ),
            Self::Refused => (
                "the selected route was refused during preparation",
                "inspect the request and access policy before retrying",
            ),
        };
        Diagnostic::new("REFUSED")
            .category("refused")
            .detail(detail)
            .next(next)
    }
}

/// A pinned account's recorded offer list excludes the requested model. The
/// account, model, offers and observation age are safe owner-facing facts;
/// provider output and paths never enter this projection.
/// Spec: docs/specs/routing.md#provider-model-discovery
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountOfferMismatch {
    pub account: String,
    pub model: String,
    pub offered_models: Vec<String>,
    /// Whole seconds between the recorded observation and the refusal.
    pub age_seconds: u64,
}
impl AccountOfferMismatch {
    /// The one safe rendering of the fact, used by both resolve and launch.
    pub fn detail(&self) -> String {
        use crate::diagnostic::safe_text;
        let offers = self
            .offered_models
            .iter()
            .map(|model| safe_text(model))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "account {} does not offer {} (recorded offers: {}; recorded {}s ago)",
            safe_text(&self.account),
            safe_text(&self.model),
            offers,
            self.age_seconds
        )
    }
    /// The repair shared by resolve and preparation.
    pub const NEXT: &'static str =
        "select an account that offers the model, or refresh discovery with `provenant quota tick`";
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedRoute {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_accounts: Vec<crate::SkippedAccount>,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    /// `adapter/model`, or the adapter alone for an account-level skip.
    pub route: String,
    pub kind: SkipKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_error: Option<crate::diagnostic::PlanFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_boundary: Option<crate::policy::Boundary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_resource: Option<crate::diagnostic::ResourceFact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confinement_guard: Option<crate::diagnostic::ConfinementGuard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation_guard: Option<crate::diagnostic::ContinuationGuard>,
    /// Typed readiness cause, when the router supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<crate::RouteExclusionReason>,
    /// Typed offer mismatch, when a pinned account does not offer the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_mismatch: Option<AccountOfferMismatch>,
    pub detail: String,
}
impl SkippedRoute {
    pub fn set_continuation_guard(&mut self, guard: crate::diagnostic::ContinuationGuard) {
        self.continuation_guard = Some(guard);
        let diagnostic = self.diagnostic();
        self.detail = format!(
            "{}; {}",
            diagnostic.detail.unwrap_or_default(),
            diagnostic.next.unwrap_or_default()
        );
    }

    /// Attach a typed cause and persist only its bounded safe projection.
    pub fn set_cause(&mut self, cause: crate::RouteExclusionReason) {
        self.cause = Some(cause);
        let diagnostic = self.diagnostic();
        self.detail = format!(
            "{}; {}",
            diagnostic.detail.unwrap_or_default(),
            diagnostic.next.unwrap_or_default()
        );
    }

    /// Attach a typed offer mismatch and persist its safe projection. The
    /// account, model, recorded offers and age replace the generic refusal.
    pub fn set_offer_mismatch(&mut self, mismatch: AccountOfferMismatch) {
        self.offer_mismatch = Some(mismatch);
        let diagnostic = self.diagnostic();
        self.detail = format!(
            "{}; {}",
            diagnostic.detail.unwrap_or_default(),
            diagnostic.next.unwrap_or_default()
        );
    }

    /// Preserve an individual candidate's safe guard facts across fallback.
    pub fn set_guard_facts(
        &mut self,
        boundary: Option<crate::policy::Boundary>,
        resource: Option<crate::diagnostic::ResourceFact>,
    ) -> Result<(), serde_json::Error> {
        self.guard_boundary = boundary;
        self.guard_resource = resource;
        Ok(())
    }

    /// Describe a refused route for public output without provider or OS text.
    pub fn describe(&self) -> String {
        let diagnostic = self.diagnostic();
        // Only this closed combination may expose the separately formatted
        // AnchorMismatchAt path; arbitrary detail remains hidden.
        let anchor_detail = (self.plan_error
            == Some(crate::diagnostic::PlanFailure::AnchorMismatch)
            && self.guard_boundary.is_some()
            && self.confinement_guard
                == Some(crate::diagnostic::ConfinementGuard::PathAnchorChanged)
            && self.cause == Some(crate::RouteExclusionReason::ConfinementUnavailable))
        .then_some(self.detail.as_str())
        .filter(|detail| {
            let prefix = format!(
                "{} at ",
                crate::diagnostic::PlanFailure::AnchorMismatch.detail()
            );
            let Some((path, stage)) = detail
                .strip_prefix(&prefix)
                .and_then(|suffix| suffix.rsplit_once(" ("))
            else {
                return false;
            };
            let Some(stage) = stage.strip_suffix(')') else {
                return false;
            };
            (path == "~" || path.starts_with("~/") || path.starts_with('/'))
                && !path.is_empty()
                && !stage.is_empty()
                && stage.len() <= 128
                && stage
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() || byte == b' ')
                && !detail.chars().any(char::is_control)
        });
        let detail = anchor_detail
            .or(diagnostic.detail.as_deref())
            .unwrap_or("the route was refused");
        let mut reason = format!(
            "{}: {}",
            crate::diagnostic::safe_text(&self.route),
            crate::diagnostic::safe_text(detail)
        );
        if let Some(next) = diagnostic.next {
            reason.push_str("; ");
            reason.push_str(&next);
        }
        // A monthly hold carries a trusted router assessment in `detail`.
        // Preserve its window and sourced setting in refusal output while
        // keeping arbitrary provider and OS details hidden for other causes.
        if self.cause == Some(crate::RouteExclusionReason::PacingReserve)
            && let Some((_, monthly)) = self.detail.split_once("monthly policy=")
        {
            reason.push_str("; monthly policy=");
            reason.push_str(&crate::diagnostic::safe_text(monthly));
        }
        let accounts = &self.skipped_accounts;
        if !accounts.is_empty() {
            reason.push_str("; accounts skipped: ");
            reason.push_str(&crate::SkippedAccount::describe(accounts));
        }
        reason
    }

    /// Project typed facts only; `detail` may contain provider or OS text.
    pub fn diagnostic(&self) -> crate::diagnostic::Diagnostic {
        let mut diagnostic = self
            .cause
            .as_ref()
            .map(|cause| cause.diagnostic("REFUSED"))
            .unwrap_or_else(|| self.kind.diagnostic());
        if let Some(mismatch) = &self.offer_mismatch {
            diagnostic.detail = Some(mismatch.detail());
            diagnostic.next = Some(AccountOfferMismatch::NEXT.into());
        }
        if self.cause == Some(crate::RouteExclusionReason::ConfinementUnavailable)
            && let Some(guard) = self.confinement_guard
        {
            diagnostic = guard.project(diagnostic);
        }
        // Preserve the preparation diagnostic when both typed fact sets exist.
        if let Some(failure) = self.plan_error {
            diagnostic.detail = Some(failure.detail().into());
        }
        if let Some(guard) = self.continuation_guard {
            diagnostic = guard.project(diagnostic);
        }
        match self.guard_resource.clone() {
            Some(fact) => fact
                .project(diagnostic)
                .fact(crate::diagnostic::DiagnosticFact::Resource(fact)),
            None => diagnostic,
        }
    }
}

impl Default for SkippedRoute {
    fn default() -> Self {
        Self {
            skipped_accounts: Vec::new(),
            extra: Default::default(),
            route: String::new(),
            kind: SkipKind::Unavailable,
            plan_error: None,
            guard_boundary: None,
            guard_resource: None,
            confinement_guard: None,
            continuation_guard: None,
            cause: None,
            offer_mismatch: None,
            detail: String::new(),
        }
    }
}

/// Metadata binds exactly the bytes of one representation, never another.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepresentationMetadata {
    pub digest: FileDigest,
    pub bytes: u64,
}

impl RepresentationMetadata {
    pub fn for_bytes(bytes: &[u8]) -> Self {
        Self {
            digest: CanonicalV1::file_digest(bytes),
            bytes: bytes.len() as u64,
        }
    }
}

#[cfg(test)]
mod publication_metadata_tests {
    use super::*;

    // Spec: docs/specs/run-settlement.md#retention-and-disclosure
    #[test]
    fn each_representation_binds_its_own_bytes() {
        let raw = b"secret value";
        let exported = b"[REDACTED]";
        let metadata = PublicationMetadata {
            raw: RepresentationMetadata::for_bytes(raw),
            exported: RepresentationMetadata::for_bytes(exported),
        };
        assert_eq!(metadata.raw.bytes, raw.len() as u64);
        assert_eq!(metadata.raw.digest, CanonicalV1::file_digest(raw));
        assert_eq!(metadata.exported.bytes, exported.len() as u64);
        assert_eq!(metadata.exported.digest, CanonicalV1::file_digest(exported));
        assert_ne!(metadata.raw.digest, metadata.exported.digest);
    }
}

/// Publication binds the retained representation and the independently projected
/// bytes. Projection failure withholds publication without changing local outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationMetadata {
    pub raw: RepresentationMetadata,
    pub exported: RepresentationMetadata,
}

/// The digest and length describe the bytes stored at `path`; `redacted`
/// describes that representation only, not a future publication projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub path: PathWire,
    pub digest: FileDigest,
    pub bytes: u64,
    pub complete: bool,
    pub redacted: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteGrantRecord {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub source: WriteSource,
    pub path: crate::AbsolutePath,
    pub scope: PathScope,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathScope {
    #[default]
    Exact,
    Subtree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteSource {
    WriteRoot,
    ToolWrite,
    StateWrite,
    CredentialWrite,
    Scratch,
    PrivateState,
    ReadOnlyException,
    GitState,
}

/// Evidence on which a terminal decision was based.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalBasis {
    ProcessExit,
    PreLaunchRefusal,
    EffectiveCancellation,
    /// Host observed cancellation while importing, after the provider exited.
    ImportCancellation,
    Unsettled {
        reason: String,
    },
    /// The holder is proven lost for the supplied reason.
    Lost {
        reason: String,
    },
}

/// Who owns a settlement cause, independently of any completed provider work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CauseSource {
    Provider,
    Host,
    Owner,
    /// Retained terminal data did not carry a valid typed stop or reason.
    Unavailable,
}

/// Whether a settled attempt may release its graph dependants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DependantRelease {
    Release,
    Hold,
}

/// The source and graph result for one settlement reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettlementRule {
    pub class: SettlementClass,
    pub source: CauseSource,
    pub release: DependantRelease,
    pub terminal_outcome: SettlementTerminalOutcome,
    pub stop_cause: Option<crate::stop::StopCause>,
}

/// How a settlement reason normalises a successful-looking provisional outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettlementTerminalOutcome {
    Preserve,
    Succeeded,
    ReviewRequired,
    Uncommitted,
}

impl SettlementTerminalOutcome {
    pub(crate) fn apply(self, observed: Outcome) -> Outcome {
        match self {
            Self::Preserve => observed,
            Self::Succeeded => Outcome::Succeeded,
            Self::ReviewRequired if observed == Outcome::Succeeded => Outcome::ReviewRequired,
            Self::ReviewRequired => observed,
            Self::Uncommitted
                if matches!(observed, Outcome::Succeeded | Outcome::ReviewRequired) =>
            {
                Outcome::Uncommitted
            }
            Self::Uncommitted => observed,
        }
    }
}

/// One declaration owns the durable reasons and their cross-cutting policy.
/// Generated enum, ALL and table cannot drift apart.
macro_rules! settlement_classes {
    ($($(#[$meta:meta])* $reason:ident { code: $code:literal, source: $source:ident, release: $release:ident, outcome: $outcome:ident, stop: $stop:expr }),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum SettlementClass {
            $($(#[$meta])* $reason),+
        }

        impl SettlementClass {
            pub const ALL: &'static [Self] = &[$(Self::$reason),+];

            /// Stable snake_case code for status and advance diagnostics. It is
            /// the same value the sealed serde wire name uses.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$reason => $code),+
                }
            }

            pub const fn rule(self) -> SettlementRule {
                match self {
                    $(Self::$reason => SettlementRule {
                        class: Self::$reason,
                        source: CauseSource::$source,
                        release: DependantRelease::$release,
                        terminal_outcome: SettlementTerminalOutcome::$outcome,
                        stop_cause: $stop,
                    }),+
                }
            }
        }

        pub const SETTLEMENT_CLASS_TABLE: &[SettlementRule] = &[
            $(SettlementRule {
                class: SettlementClass::$reason,
                source: CauseSource::$source,
                release: DependantRelease::$release,
                terminal_outcome: SettlementTerminalOutcome::$outcome,
                stop_cause: $stop,
            }),+
        ];
    };
}

settlement_classes! {
    /// The provider finished and reported its results.
    Completed { code: "completed", source: Provider, release: Release, outcome: Preserve, stop: None },
    /// A complete handoff preceded the host token-budget stop.
    CompletedBeforeBudget { code: "completed_before_budget", source: Host, release: Release, outcome: Succeeded, stop: Some(crate::stop::StopCause::TokenBudget) },
    /// A valid `done` declaration preceded the host's done-exit stop of a
    /// provider that stayed running; the stop's signal exit is not a failure.
    CompletedAfterDone { code: "completed_after_done", source: Host, release: Release, outcome: Succeeded, stop: None },
    /// The provider finished without a final handoff, so nothing was reported.
    HandoffMissing { code: "handoff_missing", source: Provider, release: Hold, outcome: ReviewRequired, stop: Some(crate::stop::StopCause::HandoffMissing) },
    /// A final handoff was present but malformed; retain its field diagnostics.
    HandoffMalformed { code: "handoff_malformed", source: Provider, release: Hold, outcome: ReviewRequired, stop: Some(crate::stop::StopCause::HandoffMalformed) },
    /// The writer exited without a final message.
    EmptyResult { code: "empty_result", source: Provider, release: Hold, outcome: ReviewRequired, stop: Some(crate::stop::StopCause::EmptyResult) },
    /// The lane declared that work remains.
    DeclaredStop { code: "declared_stop", source: Provider, release: Hold, outcome: ReviewRequired, stop: None },
    /// The provider stopped for a reason other than a finished turn.
    ProviderStop { code: "provider_stop", source: Provider, release: Hold, outcome: ReviewRequired, stop: Some(crate::stop::StopCause::ProviderStop) },
    /// A writer left edits it did not commit.
    UncommittedWork { code: "uncommitted_work", source: Provider, release: Hold, outcome: Uncommitted, stop: None },
    /// The bound branch stayed at base while the primary checkout moved with
    /// unaccounted work: the lane's work went to the wrong checkout (#3611).
    StrayWork { code: "stray_work", source: Host, release: Hold, outcome: ReviewRequired, stop: None },
    /// Refused before any process started.
    PreLaunchRefusal { code: "pre_launch_refusal", source: Host, release: Hold, outcome: Preserve, stop: None },
    Cancelled { code: "cancelled", source: Owner, release: Hold, outcome: Preserve, stop: Some(crate::stop::StopCause::Cancelled) },
    /// The host interrupted a run to deliver its queued continuation turn.
    Steered { code: "steered", source: Host, release: Hold, outcome: Preserve, stop: Some(crate::stop::StopCause::Steered) },
    Lost { code: "lost", source: Host, release: Hold, outcome: Preserve, stop: Some(crate::stop::StopCause::Lost) },
    Unsettled { code: "unsettled", source: Host, release: Hold, outcome: Preserve, stop: Some(crate::stop::StopCause::Unsettled) },
    /// The provider reported an unclassified error.
    Unclassified { code: "unclassified", source: Provider, release: Hold, outcome: Preserve, stop: Some(crate::stop::StopCause::Unclassified) },
    /// The provider ran and ended in a non-success outcome.
    Failed { code: "failed", source: Provider, release: Hold, outcome: Preserve, stop: None },
}
impl SettlementClass {
    /// A completed budget boundary retains its host stop without closing
    /// dependants. Other typed stops keep dependants closed.
    pub const fn release(self, stop: Option<crate::stop::StopCause>) -> DependantRelease {
        if stop.is_some()
            && !matches!(
                self.rule().terminal_outcome,
                SettlementTerminalOutcome::Succeeded
            )
        {
            DependantRelease::Hold
        } else {
            self.rule().release
        }
    }
}

/// Independently retried work after a terminal decision.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EffectDisposition {
    #[default]
    Pending,
    Done,
    Cancelled {
        reason: String,
        retryable: bool,
    },
    Failed {
        reason: String,
        retryable: bool,
    },
}

/// Names an independently tracked settlement effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettlementEffect {
    GitImport,
    ManifestConflict,
    CleanupCustodyRelease,
    /// Remote delivery of a succeeded writer lane.
    Delivery,
}

/// Disposition of an explicit cancellation request relative to provider exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationDisposition {
    Effective,
    ImportEffective,
    DeliveryEffective,
    AcknowledgedIneffective,
    Unknown,
}

/// Current receipts for the effects following a terminal decision.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettlementReceipts {
    pub git_import: EffectDisposition,
    pub manifest_conflict: EffectDisposition,
    pub cleanup_custody_release: EffectDisposition,
    pub delivery: EffectDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation: Option<CancellationDisposition>,
    /// A request received after the terminal decision was acknowledged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub late_cancellation_acknowledged: bool,
}

impl SettlementReceipts {
    /// The receipt that tracks `effect`.
    pub fn slot_mut(&mut self, effect: SettlementEffect) -> &mut EffectDisposition {
        match effect {
            SettlementEffect::GitImport => &mut self.git_import,
            SettlementEffect::ManifestConflict => &mut self.manifest_conflict,
            SettlementEffect::CleanupCustodyRelease => &mut self.cleanup_custody_release,
            SettlementEffect::Delivery => &mut self.delivery,
        }
    }
}

fn decode_continuation<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(deserializer)?;
    if value.as_deref() == Some("automatic") {
        return Err(serde::de::Error::custom(
            "automatic continuation was removed",
        ));
    }
    Ok(value)
}

/// Stable identity of a graph hosted by a peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGraph {
    pub host: provenant_core::HostId,
    pub graph_id: String,
}

/// Typed peer graph metadata carried beside an attempt or an output page.
/// Its serde flattening keeps the established wire keys at the owning record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerGraphFields {
    #[serde(rename = "peer_graph", skip_serializing_if = "Option::is_none")]
    pub peer_graph: Option<PeerGraph>,
    #[serde(
        rename = "peer_graph_collected",
        skip_serializing_if = "Option::is_none"
    )]
    pub peer_graph_collected: Option<bool>,
    #[serde(
        rename = "peer_origin_work_key",
        skip_serializing_if = "Option::is_none"
    )]
    pub peer_origin_work_key: Option<crate::WorkKey>,
    #[serde(
        rename = "peer_origin_context",
        skip_serializing_if = "Option::is_none"
    )]
    pub peer_origin_context: Option<WorkContext>,
    #[serde(rename = "peer_subtree", skip_serializing_if = "Option::is_none")]
    pub peer_subtree: Option<PeerGraphSubtree>,
    #[serde(
        rename = "graph_custody_released",
        skip_serializing_if = "Option::is_none"
    )]
    pub graph_custody_released: Option<bool>,
    #[serde(
        rename = "graph_handoff",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "decode_peer_handoff"
    )]
    /// The peer's sealed settlement outcome: a declaration, an explicit
    /// malformed declaration, or none.
    pub graph_handoff: Option<crate::handoff::HandoffResult>,
}

impl PeerGraphFields {
    /// Apply a projection while preserving peer metadata already attached to the record.
    pub fn merge(&mut self, newer: Self) {
        if newer.peer_graph.is_some() {
            self.peer_graph = newer.peer_graph;
        }
        if newer.peer_graph_collected.is_some() {
            self.peer_graph_collected = newer.peer_graph_collected;
        }
        if newer.peer_origin_work_key.is_some() {
            self.peer_origin_work_key = newer.peer_origin_work_key;
        }
        if newer.peer_origin_context.is_some() {
            self.peer_origin_context = newer.peer_origin_context;
        }
        if newer.peer_subtree.is_some() {
            self.peer_subtree = newer.peer_subtree;
        }
        if newer.graph_custody_released.is_some() {
            self.graph_custody_released = newer.graph_custody_released;
        }
        if newer.graph_handoff.is_some() {
            self.graph_handoff = newer.graph_handoff;
        }
    }
}

fn decode_peer_handoff<'de, D>(
    deserializer: D,
) -> Result<Option<crate::handoff::HandoffResult>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(sealed) = Option::<crate::handoff::HandoffResult>::deserialize(deserializer)? else {
        return Ok(None);
    };
    // A sealed declaration was validated on its host; one that no longer
    // validates is corrupt, not evidence.
    match sealed {
        Ok(Some(handoff)) => {
            let bytes = serde_json::to_vec(&handoff).map_err(serde::de::Error::custom)?;
            crate::handoff::Handoff::from_json(&bytes)
                .map(|handoff| Some(Ok(Some(handoff))))
                .map_err(serde::de::Error::custom)
        }
        other => Ok(Some(other)),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGraphSubtree {
    pub status: crate::graph::GraphStatus,
    pub outcome: Option<crate::graph::GraphOutcome>,
    pub next_node: Option<usize>,
    pub checkpoint: PeerGraphCheckpoint,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGraphCheckpoint {
    pub schema_version: u64,
    pub graph_id: String,
    pub plan_digest: String,
    pub cancelled: bool,
    pub nodes: Vec<PeerGraphNode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGraphNode {
    pub id: String,
    pub state: crate::graph::NodeState,
    pub worktree: Option<String>,
    pub attempts: Vec<PeerGraphAttempt>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGraphAttempt {
    pub launched: bool,
    pub key: crate::graph::AttemptKey,
    pub route: PeerGraphRoute,
    pub state: crate::graph::AttemptState,
    pub attempt_ref: Option<String>,
    pub outcome: Option<crate::graph::GraphAttemptOutcome>,
    pub launch_actor: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGraphRoute {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub adapter: Option<String>,
    pub model: Option<String>,
    pub alias: Option<String>,
    pub name: Option<String>,
    pub effort: Option<String>,
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_family: Option<String>,
}

/// Why the host stopped a writer while it still had lane work to preserve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopWorkTrigger {
    WallDeadline,
    TokenBudget,
    ExplicitCancellation,
    Steered,
    ContextHandoff,
}

/// Result of the optional host push of an already committed lane head.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopWorkPush {
    NotGranted,
    NotAttempted,
    NotNeeded,
    Pushed,
    Failed,
}

/// Durable evidence of committed and dirty work present when a writer stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopWorkSummary {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub schema_version: u64,
    pub trigger: StopWorkTrigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<GitOid>,
    /// Commit count ahead of the last verified remote branch observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ahead: Option<u64>,
    /// Uncommitted paths left untouched by host stop handling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty_paths: Option<u64>,
    pub push: StopWorkPush,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<WorkContext>,
    /// The attempt's work identity: graph, node and attempt number.
    pub key: crate::WorkKey,
    #[serde(flatten)]
    pub peer: PeerGraphFields,
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_overrun: Option<crate::limit::BudgetOverrun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_wrap_up_refused: Option<crate::limit::BudgetWrapUpRefused>,
    /// Frozen repository command and lease phase used for admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_admission_binding: Option<RepositoryAdmissionBinding>,
    /// Human-supplied task title, when provided at submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `fresh` when a resume could not use provider continuation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "decode_continuation"
    )]
    pub continuation: Option<String>,
    #[serde(default, skip_serializing_if = "HarnessProfile::is_empty")]
    pub profile: HarnessProfile,
    /// The limits resolved when the attempt was admitted to launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<crate::LaneLimits>,
    pub schema_version: u64,
    pub attempt_id: AttemptId,
    pub project_id: ProjectId,
    pub attempt_number: u64,
    pub revision: u64,
    pub generation: u64,
    pub delivery_id: Option<DeliveryId>,
    pub retry_of: Option<AttemptId>,
    /// Current policy tail on peer observations; absent in durable receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<AttemptId>,
    /// Read-only projection of the host's private steering ledger. This is
    /// populated by RunStore readers and is never persisted in the attempt row.
    #[serde(skip)]
    pub steering: Option<SteeringStatus>,
    pub requested_route: RequestedRoute,
    pub resolved_route: Option<RouteRecord>,
    pub applied_route: Option<RouteRecord>,
    pub observed_route: Option<RouteRecord>,
    pub authority_digest: Digest,
    /// Project-relative write exceptions actually granted before launch.
    pub read_only_writable: Vec<String>,
    /// Explicit write allowances from the plan handed to confinement.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_grants: Vec<WriteGrantRecord>,
    /// Writers only; concrete Git paths stay out of the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_grants_digest: Option<Digest>,
    pub subject: Option<GitOid>,
    pub head: Option<GitOid>,
    pub protected_paths: Vec<PathWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<WriterDeliveryReceipt>,
    /// Host summary of committed and dirty writer work after a stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_work: Option<StopWorkSummary>,
    /// Settlement warnings recorded once in the writer terminal record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub verified_owner: Option<ActorId>,
    pub session: Option<String>,
    pub queued_at: WallTime,
    pub started_at: Option<WallTime>,
    /// Observed nice value of the provider process, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    /// Scheduling priority requested for the provider process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_priority: Option<u8>,
    /// Most recent supervisor-observed stdout/stderr activity while running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at: Option<WallTime>,
    /// First supervisor-observed stdout/stderr activity while running. Absent
    /// when no output was observed; older records never recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_output_at: Option<WallTime>,
    /// Whether the observation checkpoint was absent or could be read and
    /// identity-checked. Used only for live coverage reporting.
    #[serde(skip)]
    pub process_observation_valid: Transient<bool>,
    /// Custody evidence. Absence is an unknown launch state and never authorises a writer retry.
    #[serde(default)]
    pub provider_launched: Option<bool>,
    /// Confirmed pre-custody preparation refusal, sealed with its terminal row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preparation_failure: Option<PreparationFailure>,
    pub provider_ms: Option<u64>,
    pub admission_deadline: Option<WallTime>,
    pub runtime_deadline: Option<WallTime>,
    /// Signals that the lane finished only part of its brief. Empty for a lane
    /// with none, which is not proof that it finished everything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<SettlementSignal>,
    pub state: AttemptState,
    /// Absent on records written before terminal decisions were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_basis: Option<TerminalBasis>,
    /// Why the attempt ended, as a closed set a waiter can match on. Stamped
    /// with every terminal decision, including refusals before launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_class: Option<SettlementClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_progress: Option<crate::settlement::HeadProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_evidence: Option<crate::FileDigest>,
    /// Declaration counts for lanes that owe a handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declarations: Option<crate::declaration::DeclarationCounts>,
    /// Whether the settled handoff was declared by the lane or made by the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration_source: Option<crate::settlement::DeclarationSource>,
    /// The host stop that ended this completed lane's provider, if any; it
    /// excuses the stop's signal or non-zero exit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_stop: Option<crate::settlement::CompletedStop>,
    /// Non-default settlement policy actions that changed the decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settlement_policy_applied: Vec<crate::settlement::policy::AppliedPolicy>,
    /// The cancellation disposition known when the decision was sealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation_disposition: Option<CancellationDisposition>,
    /// Mutable effect receipts, projected independently of the sealed decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_receipts: Option<SettlementReceipts>,
    /// A terminal attempt can still hold its custody fence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_pending: Option<bool>,
    /// Raw provider evidence; readers must use `effective_usage`.
    pub usage: UsageRecord,
    pub prompt: ArtifactRecord,
    pub result: Option<ArtifactRecord>,
    pub publication_error: Option<String>,
    pub exit_evidence: Option<ArtifactRecord>,
    /// Fallback candidates that did not launch before this attempt did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_routes: Vec<SkippedRoute>,
    /// Trace context stamped when the attempt is created.
    pub trace: crate::Trace,
}

/// Outcome visible for an accepted steering turn, without exposing its text.
/// A live session acknowledgement reports `Resumed` promptly; terminal proof
/// can still revise that state to `NotContinued`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteeringState {
    Queued,
    Resumed,
    NotContinued,
}

/// Safe reason an accepted steering turn could not continue the provider
/// session. This projection never carries provider text or local paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteeringCause {
    SessionUnavailable,
    SessionMismatch,
    SessionProofIncomplete,
    TerminalStop,
    ContinuationRefused,
}

impl SteeringCause {
    /// Stable value persisted in the private RunStore outcome ledger.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionUnavailable => "session_unavailable",
            Self::SessionMismatch => "session_mismatch",
            Self::SessionProofIncomplete => "session_proof_incomplete",
            Self::TerminalStop => "terminal_stop",
            Self::ContinuationRefused => "continuation_refused",
        }
    }

    /// Parse the bounded RunStore outcome value.
    pub fn from_code(value: &str) -> Option<Self> {
        match value {
            "session_unavailable" => Some(Self::SessionUnavailable),
            "session_mismatch" => Some(Self::SessionMismatch),
            "session_proof_incomplete" => Some(Self::SessionProofIncomplete),
            "terminal_stop" => Some(Self::TerminalStop),
            "continuation_refused" => Some(Self::ContinuationRefused),
            _ => None,
        }
    }
}

/// Stable identifiers for one accepted steering operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteeringOperation {
    pub operation_id: OperationId,
    pub message_id: provenant_core::MessageId,
}

/// Safe status projection of the private steering ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteeringStatus {
    /// The task continued in a new provider session after a warning fallback.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh_session: bool,
    pub state: SteeringState,
    pub operations: Vec<SteeringOperation>,
    pub successor: Option<AttemptId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<SteeringCause>,
}

impl SteeringStatus {
    /// The typed warning for a note that was accepted but never reached its
    /// lane, naming why in plain words and the remedy. It never carries the
    /// note's text. A queued or resumed note has none.
    pub fn not_continued_warning(&self) -> Option<crate::warning::Warning> {
        if self.state != SteeringState::NotContinued {
            return None;
        }
        let why = match self.cause {
            Some(SteeringCause::TerminalStop) => "the lane had already ended",
            Some(SteeringCause::SessionUnavailable) => "its provider session could not be resumed",
            Some(SteeringCause::SessionMismatch) => "its retained session did not match",
            Some(SteeringCause::SessionProofIncomplete) => {
                "its retained session could not be verified"
            }
            Some(SteeringCause::ContinuationRefused) => "the continuation was refused",
            None => "the lane could not continue",
        };
        Some(crate::warning::Warning::new(
            crate::warning::STEER_NOT_CONTINUED,
            format!("queued note not delivered: {why}; start a new run with the note"),
            crate::warning::detected_source(crate::warning::STEER_NOT_CONTINUED),
        ))
    }
}

/// Encode the public form of an attempt, retaining all public extra metadata.
pub fn public_attempt_value(
    record: &AttemptRecord,
) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(record)?;
    let object = value.as_object_mut().ok_or_else(|| {
        <serde_json::Error as serde::ser::Error>::custom("attempt record must be an object")
    })?;
    object.remove("repository_admission_binding");
    Ok(value)
}

/// Serialize an attempt for read-only owner and peer projections.
pub fn serialise_public_attempt<S: serde::Serializer>(
    record: &AttemptRecord,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    public_attempt_value(record)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

impl AttemptRecord {
    /// Usage attributable to this attempt; session-attributed totals are
    /// zeroed here unless the adapter marked them per attempt.
    pub fn effective_usage(&self) -> UsageRecord {
        if self
            .applied_route
            .as_ref()
            .and_then(|route| route.provider.as_deref())
            .and_then(crate::AdapterSpec::get)
            .is_some_and(|s| {
                s.capabilities.usage_attribution.value == crate::UsageAttribution::Session
            })
            && self.usage.per_attempt != Some(true)
        {
            UsageRecord::default()
        } else {
            self.usage.clone()
        }
    }

    pub fn user_skills(&self) -> Option<&UserSkillsReceipt> {
        self.applied_route.as_ref()?.user_skills.as_ref()
    }

    /// The recorded sandbox of a launched attempt: requested/effective/source.
    pub fn sandbox(&self) -> Option<&SandboxModeReceipt> {
        self.applied_route.as_ref()?.sandbox.as_ref()
    }

    /// Whether this attempt carries a user-enabled sandbox admission floor.
    /// Missing evidence does not enable sandboxing. Children use the selected
    /// warn/off/strict policy rather than treating this as an authority grant.
    pub fn floors_children(&self) -> bool {
        sandbox_floors_children(self.sandbox())
    }
}
/// [`AttemptRecord::floors_children`] for a recorded sandbox mode.
fn sandbox_floors_children(sandbox: Option<&SandboxModeReceipt>) -> bool {
    sandbox.is_some_and(|sandbox| {
        sandbox.effective
            && (sandbox.requested || matches!(sandbox.source, Layer::Parent | Layer::Route))
    })
}
/// Sealed launch classification, shared by local, peer and recovered attempts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchPolicy {
    pub confidential: bool,
    pub sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_config: Option<String>,
}

/// The one sandbox admission floor. The parent fact comes from a host-sealed
/// attempt, never from prompt text. This is advisory policy (boundary None),
/// with warn as its default; strict is an explicit user override.
pub fn admission_floor(
    parent_sandboxed: bool,
    sandbox: Option<&str>,
    strength: &str,
) -> (bool, bool) {
    let applies = parent_sandboxed && sandbox != Some("on");
    (
        applies && strength == "strict",
        applies && strength == "warn",
    )
}
/// A live-only value that is deliberately absent from durable identity and
/// equality. It can decorate a record read without making two reads of that
/// record compare differently.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Transient<T>(pub T);
impl<T> PartialEq for Transient<T> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl<T> Eq for Transient<T> {}

/// Why a settled attempt is flagged as a partial finish. A flag is advice for
/// the chair, who decides whether to resume; it never changes the outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettlementSignal {
    /// Identity evidence is incomplete; usage stays attributed to the requested account.
    IdentityUnobserved,
    /// A successful final answer did not include a final handoff.
    HandoffMissing,
    /// A final handoff was present but malformed.
    HandoffMalformed,
    /// The final answer ends with a valid `handoff` block whose status is
    /// `stopped_early` or `blocked`: the lane's statement that work remains.
    DeclaredStop,
    /// The provider reported a stop reason other than a finished turn.
    ProviderStop,
    /// A writer left edits it did not commit.
    UncommittedWork,
    /// The primary checkout moved during the attempt while the bound branch
    /// stayed at base with unaccounted work: the work was made outside the
    /// bound worktree.
    StrayWork,
    /// The bound branch moved in the host repository while the lane's private
    /// Git view stayed at base or went unrecorded (#4170).
    PrivateViewBypassed,
}
impl SettlementSignal {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IdentityUnobserved => "identity_unobserved",
            Self::HandoffMissing => "handoff_missing",
            Self::HandoffMalformed => "handoff_malformed",
            Self::DeclaredStop => "declared_stop",
            Self::ProviderStop => "provider_stop",
            Self::UncommittedWork => "uncommitted_work",
            Self::StrayWork => "stray_work",
            Self::PrivateViewBypassed => "private_view_bypassed",
        }
    }
}

/// The admission class of a lane: it picks the startup spacing a lane waits
/// out and which earlier starts it is measured against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneClass {
    /// A `worktree-write` lane. A record with no class is a writer, the
    /// conservative reading.
    #[default]
    Writer,
    /// Every other lane.
    ReadOnly,
}
impl LaneClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Writer => "writer",
            Self::ReadOnly => "read_only",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "writer" => Some(Self::Writer),
            "read_only" => Some(Self::ReadOnly),
            _ => None,
        }
    }
}
/// Why a lane is waiting, including the facts needed to render a useful label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaneWaitReason {
    HostStalled,
    Children,
    Admission,
    LaunchPreparation,
    RecoveryWorkerRefused { used: u64, limit: u64 },
}

impl LaneWaitReason {
    pub fn description(&self) -> String {
        match self {
            Self::HostStalled => "host_stalled: supervisor is in uninterruptible sleep".into(),
            Self::Children => "children: host and project admission yielded".into(),
            Self::Admission => "admission: waiting for host or project capacity".into(),
            Self::LaunchPreparation => "launch preparation".into(),
            Self::RecoveryWorkerRefused { used, limit } => format!(
                "launch: last recovery worker refused: user process count {used} of {limit}"
            ),
        }
    }
}

/// Lifecycle phase for a frozen repository admission command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepositoryAdmissionPhase {
    AcquirePending,
    Acquired,
    ReleasePending,
    Released,
}

impl RepositoryAdmissionPhase {
    pub fn command(self) -> Option<&'static str> {
        match self {
            Self::AcquirePending => Some("acquire"),
            Self::ReleasePending => Some("release"),
            Self::Acquired | Self::Released => None,
        }
    }
}

/// The command, source and lifecycle phase frozen with an admitted attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RepositoryAdmissionBinding {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub source: crate::Layer,
    pub command: crate::PortCommand,
    pub command_digest: FileDigest,
    pub lease_epoch: u64,
    pub phase: RepositoryAdmissionPhase,
}

impl<'de> Deserialize<'de> for RepositoryAdmissionBinding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(flatten)]
            extra: crate::ExtraFields,
            source: crate::Layer,
            command: crate::PortCommand,
            command_digest: FileDigest,
            lease_epoch: u64,
            phase: RepositoryAdmissionPhase,
        }
        let wire = Wire::deserialize(deserializer)?;
        let binding = Self {
            extra: wire.extra,
            source: wire.source,
            command: wire.command,
            command_digest: wire.command_digest,
            lease_epoch: wire.lease_epoch,
            phase: wire.phase,
        };
        if !binding.valid() {
            return Err(serde::de::Error::custom(
                "invalid repository admission binding",
            ));
        }
        Ok(binding)
    }
}

impl RepositoryAdmissionBinding {
    pub fn new(source: crate::Layer, command: &crate::PortCommand) -> Self {
        Self {
            extra: Default::default(),
            source,
            command: command.clone(),
            command_digest: command.digest(),
            lease_epoch: 1,
            phase: RepositoryAdmissionPhase::AcquirePending,
        }
    }

    pub fn valid(&self) -> bool {
        self.lease_epoch != 0
            && self.command.is_valid()
            && self.command_digest == self.command.digest()
    }

    pub fn can_transition_to(&self, next: RepositoryAdmissionPhase, active_owner: bool) -> bool {
        matches!(
            (self.phase, next),
            (
                RepositoryAdmissionPhase::AcquirePending,
                RepositoryAdmissionPhase::Acquired
            ) | (
                RepositoryAdmissionPhase::AcquirePending,
                RepositoryAdmissionPhase::ReleasePending
            ) | (
                RepositoryAdmissionPhase::Acquired,
                RepositoryAdmissionPhase::ReleasePending
            ) | (
                RepositoryAdmissionPhase::ReleasePending,
                RepositoryAdmissionPhase::Released
            )
        ) || (active_owner
            && self.phase == RepositoryAdmissionPhase::Released
            && next == RepositoryAdmissionPhase::AcquirePending)
    }
}

/// What a lane that has not started is waiting for, shown by `lanes` and carried
/// over the peer channel so a peer's lanes read like local ones.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneWait {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub attempt_id: AttemptId,
    pub lane_class: LaneClass,
    pub waiting_for: LaneWaitReason,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionTicket {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub schema_version: u64,
    pub attempt_id: AttemptId,
    pub project_id: ProjectId,
    pub sequence: u64,
    pub generation: u64,
    pub holder: Option<ActorId>,
    pub active: bool,
    /// Advisory available-memory floor as basis points of installed memory.
    pub memory_floor_basis_points: u64,
    /// Spacing for this lane's class, fixed at submission.
    pub startup_spacing_ms: u64,
    pub lane_class: LaneClass,
    pub quota_permit: Option<String>,
    pub admission_deadline: WallTime,
    /// The provider's wall-clock allowance once it starts, in seconds.
    pub runtime_seconds: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEvent {
    #[serde(flatten)]
    pub extra: crate::ExtraFields,
    pub schema_version: u64,
    pub sequence: u64,
    pub project_id: ProjectId,
    pub attempt_id: AttemptId,
    pub revision: u64,
    pub change: AttemptState,
    pub trace: crate::Trace,
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_reserve_refusal_names_monthly_window_and_sourced_knob() {
        let mut skipped = SkippedRoute {
            route: "opencode/gpt-go".into(),
            kind: SkipKind::Unavailable,
            cause: Some(crate::RouteExclusionReason::PacingReserve),
            detail: "pacing reserve reached; monthly policy=Pace policy_source=configuration enabled=true source=configuration knob=domains.routing.pacing.monthly; window=thirty_day estimated_bp=9800 next_launch_bp=10000 budget_bp=9000; constrained".into(),
            guard_resource: Some(crate::diagnostic::ResourceFact::PacingReserve {
                percent: 10,
                setting: crate::diagnostic::PacingReserveSetting::Account,
                origin: crate::Layer::Host,
                hold: Box::new(crate::diagnostic::PacingHold {
                    account: "codex/opaque-account".into(),
                    window: "five_hour".into(),
                    setting_path: "domains.routing.pacing.accounts.codex/opaque-account.reserve.five_hour".into(),
                }),
            }),
            ..Default::default()
        };
        skipped.skipped_accounts.push(crate::SkippedAccount {
            extra: Default::default(),
            account: "OpenCode Go account".into(),
            reason: crate::RouteExclusionReason::PacingReserve,
        });

        let text = skipped.describe();
        assert!(text.contains("opencode/gpt-go"), "{text}");
        assert!(text.contains("OpenCode Go account"), "{text}");
        assert!(text.contains("window=thirty_day"), "{text}");
        assert!(text.contains("domains.routing.pacing.monthly"), "{text}");
        assert!(text.contains("source=configuration"), "{text}");
    }

    #[test]
    // Spec: docs/specs/routing.md#provider-model-discovery
    fn account_offer_mismatch_refusal_names_account_model_offers_age_and_repair() {
        let mut skipped = SkippedRoute {
            route: "agy/gemini-4-hydrogen".into(),
            kind: SkipKind::Refused,
            ..Default::default()
        };
        skipped.set_offer_mismatch(AccountOfferMismatch {
            account: "agy-google-896bb719dc34".into(),
            model: "agy/gemini-4-hydrogen".into(),
            offered_models: vec!["Gemini 3.8 Flash".into(), "Claude Sonnet 4.6".into()],
            age_seconds: 1800,
        });

        let text = skipped.describe();
        assert!(
            text.contains("account agy-google-896bb719dc34 does not offer agy/gemini-4-hydrogen"),
            "{text}"
        );
        assert!(
            text.contains("Gemini 3.8 Flash, Claude Sonnet 4.6"),
            "{text}"
        );
        assert!(text.contains("1800s ago"), "{text}");
        assert!(
            text.contains("select an account that offers the model"),
            "{text}"
        );
        assert!(text.contains("provenant quota tick"), "{text}");
        assert!(
            !text.contains("inspect the request and access policy"),
            "{text}"
        );
    }

    #[test]
    fn a_pin_mismatch_has_its_own_honest_cause_text() {
        let pinned = GitOid::parse(&"a".repeat(40)).expect("pinned");
        let head = GitOid::parse(&"b".repeat(40)).expect("head");
        let cause = CauseKind::WriterPinMismatch { pinned, head };
        let text = cause.diagnostic(true);
        assert!(text.contains(&pinned.to_string()), "{text}");
        assert!(text.contains(&head.to_string()), "{text}");
        assert!(
            !text.contains(CauseKind::LaunchHandoffRefused.detail()),
            "a pin mismatch must not blame the launch handoff: {text}"
        );
        let detail = cause.detail();
        assert!(detail.contains("re-pins"), "{detail}");
        assert!(!detail.contains("host configuration"), "{detail}");
    }

    #[test]
    fn attempt_state_fields_round_trip_and_reject_malformed_values() {
        let base = serde_json::json!({
            "state":"terminal",
            "outcome":"failed",
            "exit_code":1,
            "finished_at":serde_json::to_value(WallTime::from_micros(1).unwrap()).unwrap(),
            "reason":"fixture"
        });
        for (base, field, value, malformed) in [
            (
                base.clone(),
                "cause",
                serde_json::json!("token_budget"),
                serde_json::json!("unknown"),
            ),
            (
                base.clone(),
                "terminal_note",
                serde_json::json!("bounded reason"),
                serde_json::json!(17),
            ),
            (
                serde_json::json!({"state":"running"}),
                "child_wait",
                serde_json::json!("children"),
                serde_json::json!("unknown"),
            ),
            (
                serde_json::json!({"state":"running"}),
                "child_wait",
                serde_json::json!("admission"),
                serde_json::json!({"kind":"children"}),
            ),
        ] {
            let mut wire = base;
            wire[field] = value;
            let bytes = serde_json::to_vec(&wire).unwrap();
            let decoded: AttemptState =
                crate::json::decode(bytes.as_slice(), crate::json::Limits::default()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
            wire[field] = malformed;
            let bytes = serde_json::to_vec(&wire).unwrap();
            assert!(matches!(
                crate::json::decode::<AttemptState, _>(
                    bytes.as_slice(),
                    crate::json::Limits::default()
                ),
                Err(crate::json::DecodeError::Typed { .. })
            ));
        }
    }

    #[test]
    fn only_a_user_enabled_sandbox_floors_children() -> Result<(), Box<dyn std::error::Error>> {
        let project = ProjectId::from_bytes([1; 16]);
        let mut record: AttemptRecord = serde_json::from_value(serde_json::json!({
            "schema_version":1, "key":crate::WorkKey::new(project, "sandbox-test", "lane", 1)?,
            "attempt_id":AttemptId::from_bytes([2; 16]), "project_id":project,
            "attempt_number":1, "revision":1, "generation":1,
            "requested_route":{"kind":"named","name":"fixture"},
            "authority_digest":Digest::from_bytes([3; 32]), "queued_at":WallTime::from_micros(1)?,
            "state":{"state":"queued"}, "usage":{}, "trace":{},
            "read_only_writable":[], "protected_paths":[],
            "prompt":{"path":{"encoding":"utf8","path":"prompt"},
                "digest":CanonicalV1::file_digest(b"fixture"),"bytes":7,"complete":true,"redacted":false}
        }))?;
        assert!(!record.floors_children());
        let mut floors = |source: Layer, requested: bool, effective: bool| {
            record.applied_route = Some(RouteRecord {
                sandbox: Some(SandboxModeReceipt {
                    requested,
                    effective,
                    source,
                    constraint: None,
                    warning: None,
                    extra: Default::default(),
                }),
                ..Default::default()
            });
            record.floors_children()
        };
        for (source, parent_derived) in [
            (Layer::Route, true),
            (Layer::Parent, true),
            (Layer::Host, false), // a knob's actual layer
            (Layer::Default, false),
        ] {
            for requested in [false, true] {
                for effective in [false, true] {
                    let expected = effective && (requested || parent_derived);
                    assert_eq!(floors(source, requested, effective), expected);
                }
            }
        }
        assert!(!floors(Layer::Default, false, false));
        // A platform or restriction cap is not a source and never floors children.
        for constraint in [SandboxConstraint::Platform, SandboxConstraint::Restriction] {
            record.applied_route = Some(RouteRecord {
                sandbox: Some(SandboxModeReceipt {
                    requested: false,
                    effective: true,
                    source: Layer::Host,
                    constraint: Some(constraint),
                    warning: None,
                    extra: Default::default(),
                }),
                ..Default::default()
            });
            assert!(!record.floors_children());
        }
        Ok(())
    }

    /// Spec: docs/specs/state.md#every-setting-reports-its-layer
    #[test]
    fn lane_access_and_sandbox_precedence_preserve_the_documented_order() {
        use crate::{Source, Sourced};
        fn candidate(layer: Layer) -> Sourced<&'static str> {
            Sourced {
                value: layer.as_str(),
                source: Source {
                    layer,
                    origin: None,
                },
            }
        }
        let access =
            LANE_ACCESS_PRECEDENCE.merge(LANE_ACCESS_PRECEDENCE.0.iter().copied().map(candidate));
        assert_eq!(
            access.winner.as_ref().map(|winner| winner.value),
            Some("launch")
        );
        assert_eq!(access.shadowed.len(), LANE_ACCESS_PRECEDENCE.0.len() - 1);
        assert!(access.ignored.is_empty());

        let sandbox = SANDBOX_PRECEDENCE.merge(SANDBOX_PRECEDENCE.0.iter().copied().map(candidate));
        assert_eq!(
            sandbox.winner.as_ref().map(|winner| winner.value),
            Some("parent")
        );
        assert_eq!(sandbox.shadowed.len(), SANDBOX_PRECEDENCE.0.len() - 1);
        // A knob's host layer is listed; a route-policy layer unknown to a
        // family would be reported as ignored, not silently ranked.
        assert_eq!(
            crate::diagnostic::PRESSURE_PRECEDENCE.0,
            &[Layer::Default, Layer::Host]
        );
    }

    #[test]
    fn preparation_plan_diagnostics_use_closed_facts_after_round_trip()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut skipped: SkippedRoute = serde_json::from_value(serde_json::json!({
            "route": "fixture", "kind": "refused", "detail": "SECRET_SENTINEL",
            "plan_error": "protected_overlap", "guard_boundary": "authority",
            "cause": "confinement_unavailable", "confinement_guard": "protected_path_overlap"
        }))?;
        skipped = serde_json::from_slice(&serde_json::to_vec(&skipped)?)?;
        assert_eq!(
            skipped.guard_boundary,
            Some(crate::policy::Boundary::Authority)
        );
        assert_eq!(
            skipped.diagnostic().detail.as_deref(),
            Some(crate::diagnostic::PlanFailure::ProtectedOverlap.detail())
        );
        let mut malformed = serde_json::to_value(&skipped)?;
        malformed["plan_error"] = serde_json::json!("SECRET_SENTINEL");
        assert!(serde_json::from_value::<SkippedRoute>(malformed).is_err());
        assert!(!serde_json::to_string(&skipped.diagnostic())?.contains("SECRET_SENTINEL"));
        Ok(())
    }

    #[test]
    fn work_context_pr_and_lens_round_trip_and_reject_wrong_types()
    -> Result<(), Box<dyn std::error::Error>> {
        let value = serde_json::json!({"pr":3078,"lens":"architecture","future":true});
        let context: WorkContext = serde_json::from_value(value.clone())?;
        assert_eq!(
            (context.pr, context.lens.as_deref()),
            (Some(3078), Some("architecture"))
        );
        assert_eq!(serde_json::to_value(&context)?, value);
        for malformed in [
            serde_json::json!({"pr":"3078"}),
            serde_json::json!({"lens":7}),
        ] {
            assert!(serde_json::from_value::<WorkContext>(malformed).is_err());
        }
        Ok(())
    }

    #[test]
    fn requested_route_required_family_round_trips_and_rejects_wrong_type()
    -> Result<(), Box<dyn std::error::Error>> {
        let value = serde_json::json!({"kind":"named","name":"fixture","effort":null,
            "required_family":"claude","future":true});
        let route: RequestedRoute = serde_json::from_value(value.clone())?;
        assert_eq!(route.required_family(), Some("claude"));
        assert_eq!(serde_json::to_value(&route)?, value);
        let malformed = serde_json::json!({"kind":"named","name":"fixture","effort":null,
            "required_family":7});
        assert!(serde_json::from_value::<RequestedRoute>(malformed).is_err());
        Ok(())
    }

    #[test]
    fn peer_graph_route_required_family_round_trips_and_rejects_wrong_type()
    -> Result<(), Box<dyn std::error::Error>> {
        let value = serde_json::json!({
            "adapter":"codex","required_family":"openai","future":true
        });
        let route: PeerGraphRoute = serde_json::from_value(value.clone())?;
        assert_eq!(route.required_family.as_deref(), Some("openai"));
        let encoded = serde_json::to_value(&route)?;
        let decoded: PeerGraphRoute = serde_json::from_value(encoded.clone())?;
        assert_eq!(decoded, route);
        assert_eq!(encoded["required_family"], "openai");
        assert_eq!(encoded["future"], true);
        assert!(
            serde_json::from_value::<PeerGraphRoute>(serde_json::json!({
                "required_family":7
            }))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn route_metadata_fields_round_trip_and_reject_wrong_types()
    -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            ("account_source", serde_json::json!("continuation")),
            ("lane_token", serde_json::json!(true)),
            ("registered_lane_token", serde_json::json!(true)),
            (
                "project_paths",
                serde_json::json!({
                    "shared_paths":[{"path":"./shared","source":"domains.lanes.projects.x.shared_paths[0]"}],
                    "read_paths":[],"exec_roots":[],"warnings":[],"future_nested":{"kept":true}
                }),
            ),
            (
                "argv_prompt_limit",
                serde_json::json!({
                    "value":65536,"key":"domains.run.argv_prompt_limit_bytes","origin":{"kind":"compiled"}
                }),
            ),
            (
                "dependency_preparation",
                serde_json::json!({
                    "command":"pnpm install --frozen-lockfile","outcome":"warning","reason":"bounded"
                }),
            ),
            (
                "user_skills",
                serde_json::json!({
                    "mode":"discover","exposed":false,"directory":null,"staged_file_count":0,
                    "warnings":[],"source":{"route_policy":["domains.lanes.user_skills"]}
                }),
            ),
            (
                "cargo_home",
                serde_json::json!({
                    "path":"/home/agent/.cargo","source":"host HOME/.cargo","source_writes":true,
                    "source_writes_source":"compiled default"
                }),
            ),
            (
                "tool_closure",
                serde_json::json!([{
                    "tool":"cargo","outcome":"complete","reason":null,"reasons":[],
                    "unresolved":[],"libraries":[],"already_covered":[]
                }]),
            ),
            (
                "applied_access",
                serde_json::json!({
                    "libraries":[],"staged_content":null,"toolchain_roots":[],"omitted_grants":[]
                }),
            ),
            (
                "discovery_warnings",
                serde_json::json!(["omitted optional grant"]),
            ),
            (
                "github_credential",
                serde_json::json!({
                    "identity":"user","source":"default","delivery":"ambient","detail":"host login",
                    "mediation":"none"
                }),
            ),
            (
                "ci_scope",
                serde_json::json!({"value":"none","source":"default","key":"lanes.ci_scope"}),
            ),
            (
                "lane_verification",
                serde_json::json!({
                    "checks":[{"tier":"T1","argv":["cargo","test"],"scope":"crate tests"}],
                    "source":{"layer":"project","origin":".provenant/ports.json#verify.lane"}
                }),
            ),
            (
                "static_checks",
                serde_json::json!({
                    "checks":[{
                        "argv":["scripts/check-extra-fields"],"cwd":".","timeout_seconds":30,
                        "source":"project","key":".provenant/ports.json#verify.static_checks",
                        "future_nested":{"kept":true}
                    }],
                    "future_nested":{"kept":true}
                }),
            ),
            (
                "sandbox",
                serde_json::json!({
                    "requested":true,"effective":true,"source":"route","warning":null
                }),
            ),
            (
                "sandbox_admission",
                serde_json::json!({
                    "parent_sandboxed":false,"boundary":"none","strength":"warn",
                    "knob":"lanes.sandbox_floor","source":"default"
                }),
            ),
            (
                "write_grant_limit",
                serde_json::json!({
                    "key":"domains.run.write_grant_limit_bytes","value":1048576,"origin":"compiled_default"
                }),
            ),
        ];
        for (field, typed) in cases {
            let value = serde_json::json!({(field): typed, "future_route_field": true});
            let route: RouteRecord = serde_json::from_value(value.clone())?;
            let encoded = serde_json::to_value(&route)?;
            let decoded: RouteRecord = serde_json::from_value(encoded.clone())?;
            assert_eq!(decoded, route, "{field}");
            assert_eq!(encoded["future_route_field"], true, "{field}");
            assert!(!route.extra.contains_key(field), "{field}");
            let malformed = serde_json::json!({(field): "not a receipt"});
            assert!(
                serde_json::from_value::<RouteRecord>(malformed).is_err(),
                "{field}"
            );
        }
        Ok(())
    }

    #[test]
    fn skipped_route_guard_fields_round_trip_and_reject_wrong_types()
    -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            ("plan_error", serde_json::json!("protected_overlap")),
            ("guard_boundary", serde_json::json!("authority")),
            (
                "guard_resource",
                serde_json::json!({"kind":"processes","used":4,"limit":3,"reserved":0}),
            ),
            (
                "confinement_guard",
                serde_json::json!("protected_path_overlap"),
            ),
        ];
        for (field, typed) in cases {
            let value = serde_json::json!({
                "route":"fixture","kind":"refused","detail":"safe","future_route_field":true,
                (field):typed
            });
            let route: SkippedRoute = serde_json::from_value(value.clone())?;
            assert_eq!(serde_json::to_value(&route)?, value, "{field}");
            assert!(!route.extra.contains_key(field), "{field}");
            let malformed = serde_json::json!({
                "route":"fixture","kind":"refused","detail":"safe",(field):"wrong type"
            });
            assert!(
                serde_json::from_value::<SkippedRoute>(malformed).is_err(),
                "{field}"
            );
        }
        Ok(())
    }

    #[test]
    fn usage_metadata_round_trips_and_rejects_wrong_types() -> Result<(), Box<dyn std::error::Error>>
    {
        let value = serde_json::json!({
            "per_attempt":true,
            "session_total":{"tokens":{"input":12},"future_nested":true},
            "gh_invocations":{"count":4,"budget":3,"source":"launch","over_budget":true},
            "future":true
        });
        let usage: UsageRecord = serde_json::from_value(value.clone())?;
        assert_eq!(usage.per_attempt, Some(true));
        assert_eq!(
            usage
                .session_total
                .as_deref()
                .and_then(|total| total.tokens.input),
            Some(12)
        );
        assert_eq!(
            usage.gh_invocations.as_ref().map(|receipt| receipt.count),
            Some(4)
        );
        let encoded = serde_json::to_value(&usage)?;
        let decoded: UsageRecord = serde_json::from_value(encoded.clone())?;
        assert_eq!(decoded, usage);
        assert_eq!(encoded["future"], true);
        assert_eq!(encoded["session_total"]["future_nested"], true);
        for malformed in [
            serde_json::json!({"per_attempt":"yes"}),
            serde_json::json!({"session_total":false}),
            serde_json::json!({"gh_invocations":{"count":"4","over_budget":true}}),
        ] {
            assert!(serde_json::from_value::<UsageRecord>(malformed).is_err());
        }
        Ok(())
    }

    #[test]
    fn graph_launch_provenance_is_typed_bound_and_canonical()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(
            !WorkContext {
                graph_template_launch: true,
                ..Default::default()
            }
            .accepted()
        );
        let labels = serde_json::json!({"graph_id":"graph-one", "node_id":"node-one"});
        let mut context: WorkContext = serde_json::from_value(labels.clone())?;
        assert!(context.accepted());
        assert!(!context.graph_template_launch);
        assert_eq!(serde_json::to_value(&context)?, labels);
        let before = CanonicalV1::record_digest("run-request-context", 1, &context)?;
        context.graph_template_launch = true;
        assert!(context.accepted());
        assert_eq!(
            serde_json::to_value(&context)?["graph_template_launch"],
            true
        );
        assert_ne!(
            CanonicalV1::record_digest("run-request-context", 1, &context)?,
            before
        );
        assert_eq!(
            serde_json::from_value::<WorkContext>(serde_json::to_value(&context)?)?,
            context
        );
        context.delivery_queue_writer_adoption = true;
        assert!(context.accepted());
        assert_eq!(
            serde_json::to_value(&context)?["delivery_queue_writer_adoption"],
            true
        );
        for missing in ["graph_id", "node_id"] {
            let mut value = serde_json::to_value(&context)?;
            value
                .as_object_mut()
                .ok_or("context fields")?
                .remove(missing);
            assert!(!serde_json::from_value::<WorkContext>(value)?.accepted());
            let mut empty = serde_json::to_value(&context)?;
            empty[missing] = serde_json::json!("");
            assert!(!serde_json::from_value::<WorkContext>(empty)?.accepted());
        }
        let mut unknown = serde_json::to_value(&context)?;
        unknown["unknown_provenance"] = true.into();
        assert!(!serde_json::from_value::<WorkContext>(unknown)?.accepted());
        let explicit_false: WorkContext = serde_json::from_value(serde_json::json!({
            "graph_id":"graph-one", "node_id":"node-one", "graph_template_launch":false
        }))?;
        assert_eq!(serde_json::to_value(explicit_false)?, labels);
        Ok(())
    }

    #[test]
    fn new_profile_omits_task_class() -> Result<(), Box<dyn std::error::Error>> {
        let profile = HarnessProfile {
            name: "rigorous".into(),
            ..HarnessProfile::default()
        };
        let sealed = serde_json::to_value(&profile)?;
        assert!(sealed.get("task_class").is_none());
        let parsed: HarnessProfile = serde_json::from_value(sealed.clone())?;
        assert_eq!(serde_json::to_value(parsed)?, sealed);
        Ok(())
    }

    #[test]
    fn typed_profile_fields_round_trip_and_reject_malformed_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let profile = HarnessProfile {
            name: "typed".into(),
            confidential: true,
            parent_sandboxed: true,
            admitted_by: Some("parent".into()),
            knob_sources: [("lanes.ci_scope".into(), Layer::Launch)].into(),
            budget_wrap_up: Some(BudgetWrapUp { remaining: 17 }),
            policy_overrides: [("WRITE_SCOPE".into(), crate::policy::Strength::Warn)].into(),
            checks_mode: Some("strict".into()),
            policy_project: Some(ProjectId::from_bytes([7; 16])),
            repository_policy: Some(LaunchPolicy {
                confidential: true,
                sources: vec!["git".into()],
                repository_config: Some(".provenant.toml".into()),
            }),
            write_scope: vec!["src".into()],
            ..HarnessProfile::default()
        };
        let mut wire = serde_json::to_value(&profile)?;
        assert_eq!(
            serde_json::from_value::<HarnessProfile>(wire.clone())?,
            profile
        );
        for (field, malformed) in [
            ("confidential", serde_json::json!("true")),
            ("parent_sandboxed", serde_json::json!(1)),
            ("admitted_by", serde_json::json!(false)),
            (
                "knob_sources",
                serde_json::json!({"lanes.ci_scope":"unowned"}),
            ),
            ("budget_wrap_up", serde_json::json!({"remaining":"17"})),
            (
                "policy_overrides",
                serde_json::json!({"WRITE_SCOPE":"refuse-me"}),
            ),
            ("checks_mode", serde_json::json!(true)),
            ("policy_project", serde_json::json!([])),
            ("repository_policy", serde_json::json!("host")),
            ("write_scope", serde_json::json!([1])),
        ] {
            let mut malformed_value = wire.clone();
            malformed_value[field] = malformed;
            assert!(
                serde_json::from_value::<HarnessProfile>(malformed_value).is_err(),
                "{field}"
            );
        }
        wire["unknown_future_profile_field"] = serde_json::json!(true);
        let decoded: HarnessProfile = serde_json::from_value(wire)?;
        assert!(decoded.extra.contains_key("unknown_future_profile_field"));
        Ok(())
    }

    #[test]
    fn task_limit_extensions_round_trip_and_reject_malformed_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let task = TaskRequest {
            context: None,
            extra: Default::default(),
            limit_extensions: [("token_budget".into(), 5000)].into(),
            build_heavy: false,
            title: None,
            profile: HarnessProfile::default(),
            prompt_digest: CanonicalV1::file_digest(b"typed request"),
            head: None,
            source_head: None,
            base: None,
            fixture: None,
            base_ref: None,
            route: RequestedRoute::Named {
                extra: Default::default(),
                required_family: None,
                name: "junior".into(),
                effort: None,
            },
            account: None,
            authority_digest: Digest::from_bytes([3; 32]),
            writer: None,
            deliver: None,
            provider_timeout_seconds: 60,
            delivery_id: None,
            access: LaneAccessRequest::default(),
        };
        let mut wire = serde_json::to_value(&task)?;
        assert_eq!(serde_json::from_value::<TaskRequest>(wire.clone())?, task);
        wire["limit_extensions"] = serde_json::json!({"token_budget":"5000"});
        assert!(serde_json::from_value::<TaskRequest>(wire).is_err());
        Ok(())
    }

    #[test]
    fn run_request_carries_head_only_and_keeps_a_peer_subject_in_extra()
    -> Result<(), Box<dyn std::error::Error>> {
        let task = TaskRequest {
            context: None,
            extra: Default::default(),
            limit_extensions: Default::default(),
            build_heavy: false,
            title: None,
            profile: HarnessProfile::default(),
            prompt_digest: CanonicalV1::file_digest(b"head only"),
            head: Some("abc".into()),
            source_head: None,
            base: None,
            fixture: None,
            base_ref: None,
            route: RequestedRoute::Named {
                extra: Default::default(),
                required_family: None,
                name: "junior".into(),
                effort: None,
            },
            account: None,
            authority_digest: Digest::from_bytes([7; 32]),
            writer: None,
            deliver: None,
            provider_timeout_seconds: 60,
            delivery_id: None,
            access: LaneAccessRequest::default(),
        };
        let wire = serde_json::to_value(&task)?;
        assert_eq!(wire["head"], serde_json::json!("abc"));
        assert!(
            wire.get("subject").is_none(),
            "the run request carries head, not a duplicate subject"
        );

        // A peer that still declares subject keeps it as an unrecognised field.
        let mut peer_wire = wire;
        peer_wire["subject"] = serde_json::json!({"kind": "commit"});
        let decoded: TaskRequest = serde_json::from_value(peer_wire)?;
        assert_eq!(
            decoded.extra.get("subject"),
            Some(&serde_json::json!({"kind": "commit"}))
        );
        Ok(())
    }

    #[test]
    fn writer_custody_project_round_trips_and_rejects_malformed_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let request = WriterRequest {
            extra: Default::default(),
            custody_project: Some(ProjectId::from_bytes([9; 16])),
            project: "/project".into(),
            worktree: "/project/.worktrees/lane".into(),
        };
        let mut wire = serde_json::to_value(&request)?;
        assert_eq!(
            serde_json::from_value::<WriterRequest>(wire.clone())?,
            request
        );
        wire["custody_project"] = serde_json::json!({"id": "invalid"});
        assert!(serde_json::from_value::<WriterRequest>(wire).is_err());
        Ok(())
    }

    #[test]
    fn lane_access_network_defaults_to_open() {
        let access = LaneAccessRequest::default();
        assert!(!access.database_ipc);
        assert_eq!(access.network(false), NetworkAccess::Open);
        assert_eq!(access.network(true), NetworkAccess::Open);
    }

    #[test]
    fn default_access_denies_database_ipc_and_explicit_access_round_trips() {
        let defaults = LaneAccessRequest::default();
        assert!(!defaults.database_ipc);
        let access = LaneAccessRequest {
            database_ipc: true,
            dispatch_grants: vec![LaneAccessGrant {
                kind: LaneAccessGrantKind::ReadRoot,
                path: std::path::PathBuf::from("/Users/alice/.ssh"),
                given: "/Users/alice/project/../.ssh".into(),
            }],
            ..Default::default()
        };
        let value = serde_json::to_value(&access).expect("access JSON");
        assert_eq!(value["database_ipc"], true);
        assert_eq!(
            value["dispatch_grants"][0]["given"],
            "/Users/alice/project/../.ssh"
        );
        assert_eq!(value["dispatch_grants"][0]["path"], "/Users/alice/.ssh");
        assert_eq!(
            serde_json::from_value::<LaneAccessRequest>(value).expect("access round trip"),
            access
        );
        assert!(!access.is_default());
    }
    #[test]
    fn lane_wait_fields_round_trip_and_reject_malformed_values()
    -> Result<(), Box<dyn std::error::Error>> {
        for reason in [
            LaneWaitReason::HostStalled,
            LaneWaitReason::Children,
            LaneWaitReason::Admission,
            LaneWaitReason::LaunchPreparation,
            LaneWaitReason::RecoveryWorkerRefused { used: 5, limit: 10 },
        ] {
            let wait = LaneWait {
                extra: Default::default(),
                attempt_id: AttemptId::from_bytes([1; 16]),
                lane_class: LaneClass::Writer,
                waiting_for: reason,
            };
            let encoded = serde_json::to_vec(&wait)?;
            let decoded: LaneWait =
                crate::json::decode(encoded.as_slice(), crate::json::Limits::default())?;
            assert_eq!(decoded, wait);
        }
        let malformed = serde_json::to_vec(&serde_json::json!({
            "attempt_id":AttemptId::from_bytes([1; 16]), "lane_class":"writer",
            "waiting_for":{"kind":"recovery_worker_refused", "used":"many", "limit":10}
        }))?;
        assert!(matches!(
            crate::json::decode::<LaneWait, _>(
                malformed.as_slice(),
                crate::json::Limits::default()
            ),
            Err(crate::json::DecodeError::Typed { .. })
        ));
        Ok(())
    }

    #[test]
    fn admission_binding_fields_round_trip_and_reject_malformed_values() {
        let command = crate::PortCommand {
            argv: vec!["admission-check".into()],
            exit_codes: crate::CommandExitCodes {
                success: vec![0],
                unknown: vec![],
                other: crate::ExitDisposition::Refused,
            },
        };
        let binding = RepositoryAdmissionBinding::new(crate::Layer::Project, &command);
        let wire = serde_json::to_value(&binding).unwrap();
        let bytes = serde_json::to_vec(&wire).unwrap();
        let decoded: RepositoryAdmissionBinding =
            crate::json::decode(bytes.as_slice(), crate::json::Limits::default()).unwrap();
        assert_eq!(decoded, binding);
        for (field, invalid) in [
            ("source", serde_json::json!("unknown")),
            (
                "command",
                serde_json::json!({"argv":[],"exit_codes":{"success":[0],"unknown":[],"other":"refused"}}),
            ),
            (
                "command_digest",
                serde_json::json!(CanonicalV1::file_digest(b"wrong command")),
            ),
            ("lease_epoch", serde_json::json!(0)),
            ("phase", serde_json::json!("unknown")),
        ] {
            let mut malformed = wire.clone();
            malformed[field] = invalid;
            let bytes = serde_json::to_vec(&malformed).unwrap();
            assert!(
                matches!(
                    crate::json::decode::<RepositoryAdmissionBinding, _>(
                        bytes.as_slice(),
                        crate::json::Limits::default()
                    ),
                    Err(crate::json::DecodeError::Typed { .. })
                ),
                "{field}"
            );
        }
    }

    #[test]
    fn attempt_host_fields_round_trip_and_reject_malformed_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = ProjectId::from_bytes([1; 16]);
        let base = serde_json::json!({
            "schema_version":1, "key":crate::WorkKey::new(project, "typed-run-fields", "lane", 1)?,
            "attempt_id":AttemptId::from_bytes([2; 16]), "project_id":project,
            "attempt_number":1, "revision":1, "generation":1,
            "requested_route":{"kind":"named","name":"fixture"},
            "authority_digest":Digest::from_bytes([3; 32]), "queued_at":WallTime::from_micros(1)?,
            "state":{"state":"queued"}, "usage":{}, "trace":{},
            "read_only_writable":[], "protected_paths":[],
            "prompt":{"path":{"encoding":"utf8","path":"prompt"},
                "digest":CanonicalV1::file_digest(b"fixture"),"bytes":7,"complete":true,"redacted":false}
        });
        let command: crate::PortCommand = serde_json::from_value(serde_json::json!({
            "argv":["admission-check"],
            "exit_codes":{"success":[0],"unknown":[],"other":"refused"}
        }))?;
        let binding = RepositoryAdmissionBinding::new(crate::Layer::Project, &command);
        let field_values = [
            (
                "stop_work",
                serde_json::json!({
                    "schema_version":1,
                    "trigger":"wall_deadline",
                    "head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "ahead":2,
                    "dirty_paths":3,
                    "push":"not_granted"
                }),
                serde_json::json!({
                    "schema_version":1,
                    "trigger":"not_a_stop",
                    "head":null,
                    "ahead":-1,
                    "dirty_paths":"many",
                    "push":"unknown"
                }),
            ),
            (
                "budget_overrun",
                serde_json::json!({"schema_version":1,"tokens":101,"budget":100}),
                serde_json::json!(false),
            ),
            (
                "budget_wrap_up_refused",
                serde_json::json!({"schema_version":1,"reason":"admission refused"}),
                serde_json::json!(false),
            ),
            (
                "repository_admission_binding",
                serde_json::to_value(binding)?,
                serde_json::json!(false),
            ),
            (
                "peer_graph",
                serde_json::json!({"host":provenant_core::HostId::from_bytes([4;16]),"graph_id":"peer-graph"}),
                serde_json::json!(false),
            ),
            (
                "peer_graph_collected",
                serde_json::json!(true),
                serde_json::json!("yes"),
            ),
            (
                "peer_origin_work_key",
                serde_json::to_value(crate::WorkKey::new(project, "origin", "parent", 1)?)?,
                serde_json::json!(false),
            ),
            (
                "peer_origin_context",
                serde_json::json!({"graph_id":"origin","node_id":"parent","attempt":1}),
                serde_json::json!(false),
            ),
            (
                "peer_subtree",
                serde_json::json!({
                    "status":"complete","outcome":"succeeded","next_node":null,
                    "checkpoint":{"schema_version":1,"graph_id":"peer-graph","plan_digest":"digest","cancelled":false,"nodes":[
                        {"id":"node","state":"succeeded","worktree":null,"attempts":[{
                            "launched":true,"key":{"graph_id":"peer-graph","node_id":"node","attempt":1,"route_index":0},
                            "route":{"adapter":"fixture","model":"fixture/model","alias":null,"name":null,"effort":null,"account":null},
                            "state":"terminal","attempt_ref":"host/attempt","outcome":"succeeded","launch_actor":"actor"
                        }]}
                    ]}
                }),
                serde_json::json!({"status":"complete","checkpoint":{"nodes":[{"state":"unknown"}]}}),
            ),
            (
                "graph_custody_released",
                serde_json::json!(true),
                serde_json::json!("yes"),
            ),
            (
                "graph_handoff",
                serde_json::json!({"Ok":{"schema_version":2,"status":"done","note":"finished","remaining":[],"decisions":[],"verify":[]}}),
                serde_json::json!({"Ok":{"schema_version":1,"status":"done","note":"finished","remaining":[],"decisions":[],"verify":[]}}),
            ),
            (
                "head_progress",
                serde_json::json!("moved"),
                serde_json::json!("not_a_progress"),
            ),
            (
                "settlement_evidence",
                serde_json::json!(format!("sha256:{}", "a".repeat(64))),
                serde_json::json!("not-a-digest"),
            ),
        ];
        for (field, value, malformed_value) in field_values {
            let mut input = base.clone();
            input[field] = value.clone();
            let decoded: AttemptRecord = serde_json::from_value(input)?;
            let round_trip = serde_json::to_value(&decoded)?;
            assert_eq!(round_trip[field], value, "{field}");
            assert!(
                !decoded.extra.contains_key(field),
                "typed host field leaked into ExtraFields: {field}"
            );
            if field == "repository_admission_binding" {
                assert!(
                    decoded
                        .repository_admission_binding
                        .as_ref()
                        .is_some_and(RepositoryAdmissionBinding::valid)
                );
            }
            let mut malformed = base.clone();
            malformed[field] = malformed_value;
            let bytes = serde_json::to_vec(&malformed)?;
            assert!(
                matches!(
                    crate::json::decode::<AttemptRecord, _>(
                        bytes.as_slice(),
                        crate::json::Limits::default()
                    ),
                    Err(crate::json::DecodeError::Typed { .. })
                ),
                "{field}"
            );
        }
        let mut oversized = base.clone();
        oversized["graph_handoff"] = serde_json::json!({"Ok":{
            "schema_version":2,"status":"done","note":"finished","remaining":[],"decisions":[],"verify":[],
            "future_payload":"x".repeat(13_000)
        }});
        let oversized_bytes = serde_json::to_vec(&oversized)?;
        assert!(matches!(
            crate::json::decode::<AttemptRecord, _>(
                oversized_bytes.as_slice(),
                crate::json::Limits::default()
            ),
            Err(crate::json::DecodeError::Typed { .. })
        ));
        let mut future = base;
        future["future_user_field"] = serde_json::json!({"kept":true});
        let decoded: AttemptRecord = serde_json::from_value(future)?;
        assert_eq!(
            decoded.extra.get("future_user_field"),
            Some(&serde_json::json!({"kept":true}))
        );
        Ok(())
    }
}

#[cfg(test)]
mod session_identity_tests {
    use super::*;

    #[test]
    fn identity_ignores_selection_history_but_not_identity() {
        let base = RouteRecord {
            provider: Some("opencode".into()),
            model: Some("m".into()),
            account_key: Some("a".into()),
            source: Some("pool".into()),
            account_source: Some(AccountSource::Automatic),
            ..Default::default()
        };
        let child = RouteRecord {
            source: Some("continuation".into()),
            account_source: Some(AccountSource::Continuation),
            account_label: Some("x".into()),
            ..base.clone()
        };
        assert_eq!(base.session_identity(), child.session_identity());
        for changed in [
            RouteRecord {
                account_key: Some("b".into()),
                ..base.clone()
            },
            RouteRecord {
                model: Some("n".into()),
                ..base.clone()
            },
            RouteRecord {
                provider: Some("x".into()),
                ..base.clone()
            },
            RouteRecord {
                effort: Some("high".into()),
                ..base.clone()
            },
        ] {
            assert_ne!(base.session_identity(), changed.session_identity());
        }
    }
}
