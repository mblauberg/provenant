//! Fabric owns domain policy and complete compiled profile assets.
use provenant_config::{DomainConfig, DomainSection, FieldMetadata, Profile, SectionError};
use provenant_core::HostId;
use provenant_records::{Layer, Precedence};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FabricConfig {
    pub agent_label: String,
    pub client_label: String,
    /// Host-configured argv selected by adapter route name.
    #[serde(default)]
    pub commands: BTreeMap<String, CommandConfig>,
    /// Optional bounded host features, selected by a host-native route name.
    #[serde(default)]
    pub host_native: BTreeMap<String, HostNativeConfig>,
    #[serde(default, deserialize_with = "deserialize_ssh_executable")]
    pub ssh_executable: Option<std::path::PathBuf>,
    pub home_hosts: BTreeMap<String, HostId>,
    pub peers: BTreeMap<String, Peer>,
    pub limits: Limits,
    #[serde(default)]
    pub graph: GraphConfig,
    #[serde(default)]
    pub lanes: Lanes,
    #[serde(default)]
    pub implement: ImplementConfig,
    #[serde(default)]
    pub batch: BatchConfig,
    /// Defaults for durable delivery queues.
    #[serde(default)]
    pub queue: QueueConfig,
    /// The planner front-end: whether `provenant run --preset` runs a planner.
    #[serde(default)]
    pub plan: PlanConfig,
    /// Behaviour when same-session steering cannot continue because state is unavailable.
    #[serde(default)]
    pub steer: SteerConfig,
}

/// Defaults for implementation templates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImplementConfig {
    pub plan: bool,
}

/// Defaults for batch templates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BatchConfig {
    pub max_parallel: usize,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self { max_parallel: 4 }
    }
}

/// Defaults for the durable delivery queue. Zero CI slots disables its
/// advisory admission cap; queue item concurrency must remain positive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueueConfig {
    pub max_parallel: usize,
    pub ci_slots: usize,
    pub prep_retries: usize,
}

/// Domain settings that govern review convergence across admitted graphs.
/// Sources are retained when the graph owner seals them into its checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewSettings {
    pub later_rounds: crate::graph::ReviewRounds,
    pub adjudicator_route: String,
    pub accept_below: crate::graph::AcceptBelow,
    pub evidence_retries: usize,
    pub lens_retry: usize,
}

impl Default for ReviewSettings {
    fn default() -> Self {
        Self {
            later_rounds: crate::graph::ReviewRounds::Delta,
            adjudicator_route: "principal".into(),
            accept_below: crate::graph::AcceptBelow::High,
            evidence_retries: 2,
            lens_retry: 1,
        }
    }
}

impl DomainConfig for ReviewSettings {
    fn validate(&self) -> Vec<SectionError> {
        if self.adjudicator_route.is_empty()
            || self.adjudicator_route.len() > 128
            || provenant_core::valid_name(&self.adjudicator_route).is_none()
        {
            return vec![SectionError {
                detail: None,
                field: "adjudicator_route".into(),
                code: "invalid",
            }];
        }
        Vec::new()
    }
}

pub const REVIEW_SECTION: DomainSection = DomainSection::new::<ReviewSettings>("review", |_| {
    "later_rounds = \"delta\"\nadjudicator_route = \"principal\"\naccept_below = \"high\"\nevidence_retries = 2\nlens_retry = 1\n"
})
.with_fields(&[
    FieldMetadata::enumeration("later_rounds", &["delta", "full"]),
    FieldMetadata::new("adjudicator_route", "string"),
    FieldMetadata::enumeration(
        "accept_below",
        &["off", "nit", "low", "medium", "high", "blocking"],
    ),
    FieldMetadata::int("evidence_retries", 0, i64::MAX),
    FieldMetadata::int("lens_retry", 0, i64::MAX),
]);

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            max_parallel: 4,
            ci_slots: 1,
            prep_retries: 2,
        }
    }
}

/// How an accepted steer reaches a running attempt. Queued delivery keeps the
/// attempt running and applies the text at its next turn boundary; `now`
/// interrupts through custody once the session identity is durable, then
/// resumes that same session with the text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerDelivery {
    /// Keep the attempt running; deliver at the next turn boundary.
    #[default]
    Queued,
    /// Interrupt through custody and resume the same session with the text.
    Now,
}

impl SteerDelivery {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "queued" => Some(Self::Queued),
            "now" => Some(Self::Now),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Now => "now",
        }
    }
}

/// Fallback after an accepted steer cannot resume its provider session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerFallback {
    /// Start fresh with the accepted brief, handoff and steering text.
    #[default]
    FreshWithHandoff,
    /// Leave the steering text recorded without starting a successor.
    Refuse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SteerConfig {
    /// Default delivery mode. `provenant steer --now` overrides it for one call.
    pub delivery: SteerDelivery,
    pub fallback: SteerFallback,
    /// Minimum spacing between steer restart launches, in milliseconds. Steered
    /// lanes that settle close together queue behind this gate instead of
    /// racing the launch lock. Zero disables the stagger.
    pub restart_spacing_ms: u64,
}

impl Default for SteerConfig {
    fn default() -> Self {
        Self {
            delivery: SteerDelivery::Queued,
            fallback: SteerFallback::FreshWithHandoff,
            restart_spacing_ms: 2_000,
        }
    }
}

/// Whether a preset run puts a principal planner in front of its graph.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanMode {
    /// Plan large or underspecified work; skip small or fully specified work.
    #[default]
    Auto,
    On,
    Off,
}

impl PlanMode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "auto" => Some(Self::Auto),
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// `[domains.fabric.plan]`. The planner never widens authority: the route is
/// a pool alias, and every bound below only narrows what a plan may express.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanConfig {
    /// The default for `--plan`.
    pub mode: PlanMode,
    /// Route alias the planner node runs on.
    pub route: String,
    /// Most nodes and pattern instances one plan may emit.
    pub max_nodes: usize,
    pub auto: PlanAuto,
}

/// Thresholds for the `auto` rule; a subject past any one turns planning on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanAuto {
    /// More acceptance items than this in the brief.
    pub acceptance_items: usize,
    /// Write scope spanning more crates than this.
    pub write_crates: usize,
    /// At least this many distinct issues named in one brief.
    pub batch_issues: usize,
}

impl Default for PlanAuto {
    fn default() -> Self {
        Self {
            acceptance_items: 6,
            write_crates: 2,
            batch_issues: 2,
        }
    }
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            mode: PlanMode::Auto,
            route: "principal".into(),
            max_nodes: 24,
            auto: PlanAuto::default(),
        }
    }
}

/// Named command policy supplied by host configuration, never by task prompts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandConfig {
    pub argv: Vec<String>,
    /// Absolute interpreter paths, granted execution only.
    #[serde(default)]
    pub runtimes: Vec<std::path::PathBuf>,
}

/// Only verified headless interfaces belong here. Each kind reuses its
/// provider's launch, account, confinement and output contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum HostNativeConfig {
    ClaudeAgent {
        model: String,
        #[serde(default)]
        effort: Option<String>,
        description: String,
        prompt: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GraphConfig {
    /// General command launch and read/wait allowance.
    pub launch_wait_seconds: u64,
    /// Allowance for one writer provisioning, independent of a reader wait.
    /// This also bounds launch contention: a concurrent launch holds writer
    /// custody across its whole worktree setup, so the wait must cover a full
    /// provisioning rather than only the reader's shorter launch allowance.
    pub writer_provision_seconds: u64,
    pub limits: GraphLimits,
    pub budget: GraphBudget,
    /// Backoff for pending CI observations; node overrides take precedence.
    pub ci_poll_backoff: crate::graph::CiPollBackoff,
    pub ci_poll_overrides: BTreeMap<String, crate::graph::CiPollBackoff>,
    /// Absolute host directories graph nodes may read besides the project's own
    /// registered worktrees. Empty confines read roots to the project.
    pub allowed_read_roots: Vec<String>,
    /// What a graph `land` node does at each risk tier.
    pub land: GraphLand,
    /// Host default next step for each stop cause, resolved once at graph
    /// admission and sealed in the checkpoint. A node's own `on_stop` wins.
    #[serde(skip_serializing_if = "provenant_records::OnStop::is_empty")]
    pub on_stop: provenant_records::OnStop,
    /// Per-project graph defaults, keyed by Fabric project ID.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub projects: BTreeMap<String, GraphProject>,
}

/// One project's graph defaults. Each entry overrides the host entry of the
/// same name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GraphProject {
    #[serde(skip_serializing_if = "provenant_records::OnStop::is_empty")]
    pub on_stop: provenant_records::OnStop,
}

impl Default for GraphConfig {
    fn default() -> Self {
        Self {
            launch_wait_seconds: 55,
            writer_provision_seconds: 120,
            limits: Default::default(),
            budget: Default::default(),
            ci_poll_backoff: Default::default(),
            ci_poll_overrides: Default::default(),
            allowed_read_roots: Default::default(),
            land: Default::default(),
            on_stop: Default::default(),
            projects: Default::default(),
        }
    }
}

/// What a graph `land` node does once its PR is reviewed and green.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandPolicy {
    /// Merge through the repository's `land` workflow.
    Auto,
    /// Observe only: the chair merges the pull request by hand.
    Chair,
}

/// One policy per risk tier. An unset tier falls through to the next layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LandTiers {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routine: Option<LandPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub substantial: Option<LandPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crucial: Option<LandPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<LandPolicy>,
}

impl LandTiers {
    fn get(&self, tier: provenant_records::workflow::RiskTier) -> Option<LandPolicy> {
        use provenant_records::workflow::RiskTier;
        match tier {
            RiskTier::Routine => self.routine,
            RiskTier::Substantial => self.substantial,
            RiskTier::Crucial => self.crucial,
            RiskTier::Terminal => self.terminal,
        }
    }
}

/// Host-wide tier policy, with per-project overrides keyed by Fabric project ID.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GraphLand {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routine: Option<LandPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub substantial: Option<LandPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crucial: Option<LandPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<LandPolicy>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub projects: BTreeMap<String, LandTiers>,
}

/// The layers a land policy can come from, lowest first. A project entry
/// overrides the host entry, which overrides the compiled default.
/// Spec: docs/specs/state.md#every-setting-reports-its-layer
pub const LAND_PRECEDENCE: Precedence = Precedence(&[Layer::Default, Layer::Host, Layer::Project]);

/// Admin publication is a host-only authority grant: the bundled `never` and
/// the owner's host config are the only layers that may set it. A grant from
/// any other layer lands in [`provenant_records::Merge::ignored`] so the caller
/// can warn with its source rather than silently honouring it.
/// Spec: docs/specs/cli.md#landing-adds-no-merge-authority
pub const ADMIN_PUBLICATION_PRECEDENCE: Precedence = Precedence(&[Layer::Default, Layer::Host]);

/// The effective policy for one tier and the layer it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandChoice {
    pub policy: LandPolicy,
    pub source: Layer,
}

impl GraphLand {
    /// Routine and substantial land automatically; crucial and terminal wait
    /// for the chair.
    pub fn default_policy(tier: provenant_records::workflow::RiskTier) -> LandPolicy {
        use provenant_records::workflow::RiskTier;
        match tier {
            RiskTier::Routine | RiskTier::Substantial => LandPolicy::Auto,
            RiskTier::Crucial | RiskTier::Terminal => LandPolicy::Chair,
        }
    }

    /// Project entry, then host entry, then the compiled default, resolved
    /// through the family's one precedence declaration.
    pub fn choose(
        &self,
        project: Option<&str>,
        tier: provenant_records::workflow::RiskTier,
    ) -> LandChoice {
        use provenant_records::{Source, Sourced, warn_ignored};
        let host = LandTiers {
            routine: self.routine,
            substantial: self.substantial,
            crucial: self.crucial,
            terminal: self.terminal,
        };
        let mut candidates: Vec<Sourced<LandPolicy>> = Vec::new();
        if let Some(policy) = host.get(tier) {
            candidates.push(Sourced {
                value: policy,
                source: Source {
                    layer: Layer::Host,
                    origin: None,
                },
            });
        }
        if let Some(policy) = project
            .and_then(|id| self.projects.get(id))
            .and_then(|tiers| tiers.get(tier))
        {
            candidates.push(Sourced {
                value: policy,
                source: Source {
                    layer: Layer::Project,
                    origin: None,
                },
            });
        }
        let resolved = LAND_PRECEDENCE.merge_over_default(Self::default_policy(tier), candidates);
        warn_ignored(&resolved.ignored, "land policy");
        let winner = resolved.winner;
        LandChoice {
            policy: winner.value,
            source: winner.source.layer,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GraphLimits {
    pub continuations: usize,
    pub nodes: usize,
    pub edges: usize,
    pub routes_per_node: usize,
    /// Maximum substitutions after settled failures per review member.
    pub review_substitutions: usize,
    pub node_prompt_bytes: usize,
    pub graph_prompt_bytes: usize,
    pub expansion_depth: usize,
    pub fan_out_width: usize,
    /// Advisory start threshold; policy decides whether an occupied cap warns or refuses.
    #[serde(
        deserialize_with = "deserialize_concurrency",
        serialize_with = "serialise_concurrency"
    )]
    pub concurrency: Option<usize>,
}

/// One named host graph limit, including its configuration owner.
pub struct GraphBound<'a> {
    pub name: &'a str,
    pub maximum: usize,
    pub owner: &'static str,
}

impl GraphBound<'_> {
    pub fn maximum_u64(&self) -> u64 {
        u64::try_from(self.maximum).unwrap_or(u64::MAX)
    }

    pub fn refusal(&self, actual: usize) -> Option<String> {
        (actual > self.maximum).then(|| {
            format!(
                "limits.{}={} reached ({}); set by {}",
                self.name, self.maximum, actual, self.owner
            )
        })
    }
}

impl GraphLimits {
    /// `limits.continuations` with its value, where the value comes from and
    /// the key that changes it, for the reason a restart or pause gives.
    pub fn continuations_note(&self) -> String {
        let default = Self::default().continuations;
        if self.continuations == default {
            format!(
                "limits.continuations={default} (default; set domains.fabric.graph.limits.continuations to change)"
            )
        } else {
            format!(
                "limits.continuations={} (configured in domains.fabric.graph.limits; default {default})",
                self.continuations
            )
        }
    }

    /// Maximum size of a persisted graph document accepted by graph readers.
    pub fn document_bytes_bound() -> GraphBound<'static> {
        GraphBound {
            name: "graph_document_bytes",
            maximum: 8_388_608,
            owner: "graph document reader",
        }
    }

    /// Internal node bound used while expanding a graph before admission.
    pub fn composite_expansion_safety_nodes(&self) -> usize {
        self.nodes.max(16_384)
    }

    /// Internal expansion safety bound used before configured graph limits are
    /// applied to the flattened graph.
    pub fn composite_expansion_safety_depth(&self) -> usize {
        self.expansion_depth.max(64)
    }

    pub fn bound<'a>(&self, name: &'a str, maximum: usize) -> GraphBound<'a> {
        GraphBound {
            name,
            maximum,
            owner: "domains.fabric.graph.limits",
        }
    }

    pub fn nodes_bound(&self) -> GraphBound<'static> {
        self.bound("nodes", self.nodes)
    }

    pub fn expansion_depth_bound(&self) -> GraphBound<'static> {
        self.bound("expansion_depth", self.expansion_depth)
    }

    /// Independent safety ceiling for materialising all loop rounds.
    pub fn loop_expansion_nodes_bound() -> GraphBound<'static> {
        GraphBound {
            name: "loop_expansion_nodes",
            maximum: 16_384,
            owner: "internal loop expansion safety",
        }
    }

    /// Maximum round allowance accepted by loop expansion.
    pub fn loop_expansion_rounds_bound() -> GraphBound<'static> {
        GraphBound {
            name: "loop_expansion_rounds",
            maximum: 1024,
            owner: "internal loop expansion safety",
        }
    }

    /// Maximum number of extension rounds a loop may request at once.
    pub fn loop_extension_rounds_bound() -> GraphBound<'static> {
        GraphBound {
            name: "loop_extension_rounds",
            maximum: 1024,
            owner: "internal loop expansion safety",
        }
    }

    /// Bound for transient construction using an internal safety minimum.
    fn composite_bound(name: &'static str, maximum: usize) -> GraphBound<'static> {
        GraphBound {
            name,
            maximum,
            owner: "composite expansion (domains.fabric.graph.limits and internal safety minima)",
        }
    }

    pub fn composite_nodes_bound(maximum: usize) -> GraphBound<'static> {
        Self::composite_bound("nodes", maximum)
    }

    pub fn composite_safety_nodes_bound(&self) -> GraphBound<'static> {
        Self::composite_nodes_bound(self.composite_expansion_safety_nodes())
    }

    pub fn composite_safety_depth_bound(&self) -> GraphBound<'static> {
        Self::composite_bound("expansion_depth", self.composite_expansion_safety_depth())
    }
}
fn serialise_concurrency<S: serde::Serializer>(
    value: &Option<usize>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_u64(value.unwrap_or(0) as u64)
}
fn deserialize_concurrency<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<usize>::deserialize(deserializer)?.filter(|value| *value != 0))
}
impl Default for GraphLimits {
    #[allow(clippy::expect_used)] // The bundled asset is validated by tests.
    fn default() -> Self {
        static DEFAULT: std::sync::OnceLock<GraphLimits> = std::sync::OnceLock::new();
        DEFAULT
            .get_or_init(|| {
                let asset: toml_edit::DocumentMut = defaults(Profile::Balanced)
                    .parse()
                    .expect("bundled fabric defaults are valid TOML");
                let limits = &asset["graph"]["limits"];
                let number = |name: &str| -> usize {
                    limits[name]
                        .as_integer()
                        .and_then(|value| usize::try_from(value).ok())
                        .expect("bundled graph limit is a non-negative integer")
                };
                Self {
                    continuations: number("continuations"),
                    nodes: number("nodes"),
                    edges: number("edges"),
                    routes_per_node: number("routes_per_node"),
                    review_substitutions: number("review_substitutions"),
                    node_prompt_bytes: number("node_prompt_bytes"),
                    graph_prompt_bytes: number("graph_prompt_bytes"),
                    expansion_depth: number("expansion_depth"),
                    fan_out_width: number("fan_out_width"),
                    concurrency: match number("concurrency") {
                        0 => None,
                        value => Some(value),
                    },
                }
            })
            .clone()
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Lanes {
    /// Milliseconds between starts of the same class; zero unless set.
    pub start_spacing_ms: Option<u64>,
    pub memory_pressure_threshold: provenant_config::MemoryPressureThreshold,
    pub priority: LanePriority,
    /// Source directories in host CARGO_HOME are read-only unless enabled.
    pub cargo_source_writes: Option<bool>,
    #[serde(default, deserialize_with = "provenant_config::deserialize_auto")]
    pub max_lanes: Option<u64>,
    #[serde(default, deserialize_with = "provenant_config::deserialize_auto")]
    pub max_project_lanes: Option<u64>,
    #[serde(default, deserialize_with = "provenant_config::deserialize_auto")]
    pub max_writer_lanes: Option<u64>,
    #[serde(default, deserialize_with = "provenant_config::deserialize_auto")]
    pub max_project_writer_lanes: Option<u64>,
    #[serde(default, deserialize_with = "provenant_config::deserialize_auto")]
    pub lane_port_base: Option<u64>,
    #[serde(default, deserialize_with = "provenant_config::deserialize_auto")]
    pub lane_port_block: Option<u64>,
    #[serde(default, deserialize_with = "provenant_config::deserialize_auto")]
    pub lane_port_blocks: Option<u64>,
    /// Seconds after its newest write during which a profile directory is
    /// never removed; 15 minutes unless set.
    pub build_dir_grace_seconds: Option<u64>,
    /// What a settled lane tells the chair that dispatched it.
    pub settlement: Settlement,
}

/// Reactions to a lane settling, which run once per attempt. Each is a switch
/// with a default; none changes the outcome or any lane's authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settlement {
    /// Post one terse notice to the dispatching chair's inbox.
    pub notice: bool,
    /// Also notify for read-only lanes, which are probes by default.
    pub notice_read_only: bool,
    /// Append an entry to the dispatching chair's session log.
    pub chair_log: bool,
}
impl Default for Settlement {
    fn default() -> Self {
        Self {
            notice: true,
            notice_read_only: false,
            chair_log: true,
        }
    }
}

impl Lanes {
    pub fn build_settings(&self) -> provenant_config::LaneBuildSettings {
        provenant_config::LaneBuildSettings {
            start_spacing_ms: self.start_spacing_ms,
            memory_pressure_threshold: Some(self.memory_pressure_threshold),
            cargo_source_writes: self.cargo_source_writes,
            build_dir_grace_seconds: self.build_dir_grace_seconds,
            max_lanes: self.max_lanes,
            max_project_lanes: self.max_project_lanes,
            max_writer_lanes: self.max_writer_lanes,
            max_project_writer_lanes: self.max_project_writer_lanes,
            lane_port_base: self.lane_port_base,
            lane_port_block: self.lane_port_block,
            lane_port_blocks: self.lane_port_blocks,
        }
    }
}

/// Nice values applied by the host before entering lane confinement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct LanePriority {
    pub writer: u8,
    pub read_only: u8,
    pub build_heavy: u8,
}

impl Default for LanePriority {
    fn default() -> Self {
        Self {
            writer: provenant_records::run::DEFAULT_WRITER_PRIORITY,
            read_only: provenant_records::run::DEFAULT_READER_PRIORITY,
            build_heavy: provenant_records::run::DEFAULT_BUILD_HEAVY_PRIORITY,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GraphBudget {
    pub unknown_usage: UnknownUsage,
    pub per_node: BudgetLimit,
    pub per_graph: BudgetLimit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownUsage {
    #[default]
    Warn,
    Pause,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetLimit {
    pub tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub wall_time_seconds: Option<u64>,
}

impl LanePriority {
    pub fn for_lane(&self, writer: bool, build_heavy: bool) -> u8 {
        if build_heavy {
            self.build_heavy
        } else if writer {
            self.writer
        } else {
            self.read_only
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub host: HostId,
    pub destination: String,
    #[serde(default)]
    pub remote_executable: Option<std::path::PathBuf>,
    #[serde(default = "default_connect_timeout_seconds")]
    pub connect_timeout_seconds: u64,
    /// Whether this host may upgrade the peer. `false` keeps a peer at a fixed
    /// version: the fleet skips it and names the setting.
    #[serde(default = "default_true")]
    pub upgrade: bool,
    /// Whether this host sends event traffic to the peer. `false` leaves a
    /// peer with no event consumer out of the event fan-out.
    #[serde(default = "default_true")]
    pub events: bool,
}
fn default_connect_timeout_seconds() -> u64 {
    10
}
fn default_true() -> bool {
    true
}
impl FabricConfig {
    /// Peers that accept event traffic, in configured order. A peer with no
    /// event consumer opts out and is never driven by the others.
    pub fn event_peers(&self) -> impl Iterator<Item = (&String, &Peer)> {
        self.peers.iter().filter(|(_, peer)| peer.events)
    }
}
fn deserialize_ssh_executable<'de, D>(
    deserializer: D,
) -> Result<Option<std::path::PathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<std::path::PathBuf>::deserialize(deserializer)?
        .filter(|path| !path.as_os_str().is_empty()))
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub body_bytes: u64,
    pub input_frame_bytes: u64,
    pub json_depth: u64,
    pub page_rows: u64,
    pub output_lines: u64,
    pub output_bytes: u64,
    pub result_bytes: u64,
    pub peer_seconds: u64,
    #[serde(default = "default_graph_timeout_seconds")]
    pub graph_timeout_seconds: u64,
    /// Milliseconds a store waits for a contended lock; read through
    /// `provenant_config::StoreSettings` when a command starts.
    #[serde(default = "default_store_busy_timeout_ms")]
    pub store_busy_timeout_ms: u64,
}
fn default_graph_timeout_seconds() -> u64 {
    14_400
}
fn default_store_busy_timeout_ms() -> u64 {
    30_000
}

impl DomainConfig for FabricConfig {
    fn validate(&self) -> Vec<SectionError> {
        let mut errors = Vec::new();
        let mut reject = |field: String| {
            errors.push(SectionError {
                detail: None,
                field,
                code: "range",
            })
        };
        for (name, label) in [
            (
                "agent_label",
                if self.agent_label.is_empty() {
                    None
                } else {
                    Some(self.agent_label.as_str())
                },
            ),
            ("client_label", Some(self.client_label.as_str())),
        ] {
            if label.is_some_and(|value| crate::identity::validate_label(value).is_err()) {
                reject(name.into());
            }
        }
        for (name, command) in &self.commands {
            let argv = &command.argv;
            if name.is_empty()
                || name.contains('\0')
                || argv.is_empty()
                || argv[0].is_empty()
                || argv.iter().any(|arg| arg.contains('\0'))
                || command.runtimes.iter().any(|path| {
                    !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0)
                })
            {
                reject(format!("commands.{name}"));
            }
        }
        for (name, native) in &self.host_native {
            let HostNativeConfig::ClaudeAgent {
                model,
                effort,
                description,
                prompt,
            } = native;
            let text =
                |value: &str, max| !value.is_empty() && value.len() <= max && !value.contains('\0');
            if !crate::graph::valid_identifier(name)
                || !model
                    .strip_prefix("claude/")
                    .is_some_and(|id| text(id, 256))
                || effort.as_deref().is_some_and(|value| !text(value, 64))
                || !text(description, 1024)
                || !text(prompt, 65_536)
            {
                reject(format!("host_native.{name}"));
            }
        }
        for (name, peer) in &self.peers {
            if crate::identity::validate_label(name).is_err()
                || peer.destination.is_empty()
                || peer.destination.len() > 255
                || peer.destination.starts_with('-')
                || !peer
                    .destination
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
            {
                reject(format!("peers.{name}"));
            }
            if peer
                .remote_executable
                .as_deref()
                .is_some_and(|path| !valid_executable_override(path))
            {
                reject(format!("peers.{name}.remote_executable"));
            }
            if !(1..=30).contains(&peer.connect_timeout_seconds) {
                reject(format!("peers.{name}.connect_timeout_seconds"));
            }
        }
        if self
            .ssh_executable
            .as_deref()
            .is_some_and(|path| !valid_executable_override(path))
        {
            reject("ssh_executable".into());
        }
        if self.queue.max_parallel == 0 {
            reject("queue.max_parallel".into());
        }
        for key in self.home_hosts.keys() {
            if key.len() != 64
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                reject("home_hosts".into());
            }
        }
        let l = &self.limits;
        for (field, value, cap) in [
            ("body_bytes", l.body_bytes, 65536),
            ("input_frame_bytes", l.input_frame_bytes, 1048576),
            ("json_depth", l.json_depth, 64),
            ("page_rows", l.page_rows, 100),
            ("output_lines", l.output_lines, 500),
            ("output_bytes", l.output_bytes, 65536),
            ("result_bytes", l.result_bytes, 1048576),
            ("peer_seconds", l.peer_seconds, 30),
        ] {
            if value == 0 || value > cap {
                reject(format!("limits.{field}"));
            }
        }
        if l.graph_timeout_seconds == 0 || l.graph_timeout_seconds > 14_400 {
            reject("limits.graph_timeout_seconds".into());
        }
        if l.store_busy_timeout_ms > provenant_config::STORE_BUSY_TIMEOUT_CEILING_MS {
            reject("limits.store_busy_timeout_ms".into());
        }
        if self
            .graph
            .allowed_read_roots
            .iter()
            .any(|root| !std::path::Path::new(root).is_absolute())
        {
            reject("graph.allowed_read_roots".into());
        }
        for project in self.graph.land.projects.keys() {
            if !crate::graph::valid_identifier(project) {
                reject(format!("graph.land.projects.{project}"));
            }
        }
        for project in self.graph.projects.keys() {
            if !crate::graph::valid_identifier(project) {
                reject(format!("graph.projects.{project}"));
            }
        }
        let plan = &self.plan;
        if !crate::graph::valid_identifier(&plan.route) {
            reject("plan.route".into());
        }
        if !(1..=512).contains(&plan.max_nodes) {
            reject("plan.max_nodes".into());
        }
        for (name, value) in [
            ("acceptance_items", plan.auto.acceptance_items),
            ("write_crates", plan.auto.write_crates),
            ("batch_issues", plan.auto.batch_issues),
        ] {
            if value == 0 {
                reject(format!("plan.auto.{name}"));
            }
        }
        for (key, seconds, maximum) in [
            (
                "launch_wait_seconds",
                self.graph.launch_wait_seconds,
                14_400,
            ),
            (
                "writer_provision_seconds",
                self.graph.writer_provision_seconds,
                14_400,
            ),
        ] {
            if !(1..=maximum).contains(&seconds) {
                reject(format!("graph.{key}"));
            }
        }
        let limits = &self.graph.limits;
        for (name, value) in [
            ("nodes", limits.nodes),
            ("edges", limits.edges),
            ("routes_per_node", limits.routes_per_node),
            ("node_prompt_bytes", limits.node_prompt_bytes),
            ("graph_prompt_bytes", limits.graph_prompt_bytes),
            ("expansion_depth", limits.expansion_depth),
            ("fan_out_width", limits.fan_out_width),
        ] {
            if value == 0 {
                reject(format!("graph.limits.{name}"));
            }
        }
        for (name, budget) in [
            ("per_node", &self.graph.budget.per_node),
            ("per_graph", &self.graph.budget.per_graph),
        ] {
            if budget.tokens == Some(0) {
                reject(format!("graph.budget.{name}.tokens"));
            }
            if budget.wall_time_seconds == Some(0) {
                reject(format!("graph.budget.{name}.wall_time_seconds"));
            }
            if budget
                .cost_usd
                .is_some_and(|cost| !cost.is_finite() || cost <= 0.0)
            {
                reject(format!("graph.budget.{name}.cost_usd"));
            }
        }
        for (name, value) in [
            ("writer", self.lanes.priority.writer),
            ("read-only", self.lanes.priority.read_only),
            ("build-heavy", self.lanes.priority.build_heavy),
        ] {
            if value > 19 {
                reject(format!("lanes.priority.{name}"));
            }
        }
        for key in self.lanes.build_settings().invalid_keys() {
            reject(format!("lanes.{key}"));
        }
        errors
    }
}
pub(crate) fn valid_executable_override(path: &std::path::Path) -> bool {
    path.is_absolute()
        && path.to_str().is_some_and(|value| {
            value.len() <= 4096
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
        })
}
fn defaults(_profile: Profile) -> &'static str {
    include_str!("../assets/fabric.toml")
}
/// Protocol caps, graph limits and budgets, read roots and executables are a
/// boundary: recovery could raise a cap, lift a budget or swap a binary. Labels,
/// peers' addresses and lane tuning recover to defaults.
pub const FIELD_METADATA: &[FieldMetadata] = &[
    FieldMetadata::new("agent_label", "string"),
    FieldMetadata::new("client_label", "string"),
    FieldMetadata::new("host_native", "table"),
    FieldMetadata::new("ssh_executable", "string"),
    FieldMetadata::new("limits", "table"),
    FieldMetadata::new("implement", "table"),
    FieldMetadata::new("plan", "table"),
    FieldMetadata::int("graph.launch_wait_seconds", 1, 14_400),
    FieldMetadata::int("graph.writer_provision_seconds", 1, 14_400),
    FieldMetadata::int("batch.max_parallel", 1, 64),
    FieldMetadata::enumeration("steer.delivery", &["queued", "now"]),
    FieldMetadata::int("queue.max_parallel", 1, 64),
    FieldMetadata::int("queue.ci_slots", 0, 64),
    FieldMetadata::int("queue.prep_retries", 0, 64),
    FieldMetadata::enumeration("steer.fallback", &["fresh_with_handoff", "refuse"]),
    FieldMetadata::int("steer.restart_spacing_ms", 0, 600_000),
    FieldMetadata::enumeration(
        "lanes.memory_pressure_threshold",
        &["warning", "critical", "never"],
    ),
    FieldMetadata::int("lanes.start_spacing_ms", 0, 600_000),
    FieldMetadata::int("lanes.build_dir_grace_seconds", 0, i64::MAX),
    FieldMetadata::new("lanes.cargo_source_writes", "bool"),
    FieldMetadata::int("lanes.max_lanes", 1, 64),
    FieldMetadata::int("lanes.max_project_lanes", 1, 32),
    FieldMetadata::int("lanes.max_writer_lanes", 1, 64),
    FieldMetadata::int("lanes.max_project_writer_lanes", 1, 32),
    FieldMetadata::int("lanes.lane_port_base", 1024, 65535),
    FieldMetadata::int("lanes.lane_port_block", 1, 1024),
    FieldMetadata::int("lanes.lane_port_blocks", 0, 1024),
    FieldMetadata::int("peers.{peer}.connect_timeout_seconds", 1, 30),
    FieldMetadata::new("peers.{peer}.upgrade", "bool"),
    FieldMetadata::new("peers.{peer}.events", "bool"),
    FieldMetadata::new("commands.{name}.argv", "array"),
    FieldMetadata::new("commands.{name}.runtimes", "array"),
    FieldMetadata::new("home_hosts.{host}", "string"),
];
fn boundary(error: &SectionError) -> bool {
    if error.code.starts_with("retired.") {
        return false;
    }
    if error.code == "unknown_key"
        && (error.field.starts_with("graph.") || error.field.starts_with("plan."))
    {
        return false;
    }
    boundary_existing(error)
}

pub const SECTION: DomainSection = DomainSection::new::<FabricConfig>("fabric", defaults)
    .with_boundary_check(boundary)
    .with_fields(FIELD_METADATA);

fn boundary_existing(error: &SectionError) -> bool {
    let field = error.field.as_str();
    let under = |path: &str| {
        field == path
            || field.starts_with(&format!("{path}."))
            // A malformed ancestor would drop the boundary value with it.
            || path.starts_with(&format!("{field}."))
            || field.is_empty()
    };
    [
        "limits",
        "graph.launch_wait_seconds",
        "graph.writer_provision_seconds",
        "graph.limits",
        "graph.budget",
        "graph.allowed_read_roots",
        "plan.max_nodes",
        "ssh_executable",
        "home_hosts",
    ]
    .into_iter()
    .any(under)
        || field
            .strip_prefix("peers.")
            .and_then(|rest| rest.split_once('.'))
            .is_some_and(|(_, leaf)| leaf == "remote_executable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn launch_allowances_validate_independently() {
        let mut config = config();
        for field in ["launch_wait_seconds", "writer_provision_seconds"] {
            for seconds in [0, 14_401] {
                config.graph = GraphConfig::default();
                if field == "launch_wait_seconds" {
                    config.graph.launch_wait_seconds = seconds;
                } else {
                    config.graph.writer_provision_seconds = seconds;
                }
                assert!(
                    config
                        .validate()
                        .iter()
                        .any(|error| error.field == format!("graph.{field}"))
                );
            }
        }
        config.graph.launch_wait_seconds = 2;
        config.graph.writer_provision_seconds = 120;
        assert!(config.validate().is_empty());
    }

    #[test]
    fn graph_document_bound_reports_its_name_and_owner() {
        let bound = GraphLimits::document_bytes_bound();
        assert_eq!(bound.maximum, 8_388_608);
        assert!(bound.refusal(bound.maximum).is_none());
        let reason = bound.refusal(bound.maximum + 1).unwrap();
        assert!(reason.contains("graph_document_bytes"), "{reason}");
        assert!(reason.contains("graph document reader"), "{reason}");
    }

    #[test]
    fn configured_commands_keep_literal_argv_and_validate_executable_and_nuls() {
        let mut config = config();
        config.commands.insert(
            "fmt-check".into(),
            CommandConfig {
                argv: vec!["cargo".into(), "fmt".into(), "a b;$(literal)".into()],
                runtimes: vec!["/opt/check/bin/python3".into()],
            },
        );
        assert!(config.validate().is_empty());
        assert_eq!(
            serde_json::from_value::<FabricConfig>(serde_json::to_value(&config).unwrap()).unwrap(),
            config
        );
        for argv in [
            vec![],
            vec![String::new()],
            vec!["cargo\0".into()],
            vec!["cargo".into(), "arg\0".into()],
        ] {
            config.commands.get_mut("fmt-check").unwrap().argv = argv;
            assert!(
                config
                    .validate()
                    .iter()
                    .any(|error| error.field == "commands.fmt-check")
            );
        }
    }

    #[test]
    fn configured_command_runtimes_require_absolute_paths() {
        let mut config = config();
        let command: CommandConfig = serde_json::from_value(serde_json::json!({
            "argv": ["./check.py"],
            "runtimes": ["/opt/check/bin/python3", "/opt/check/bin/ruby"]
        }))
        .unwrap();
        config.commands.insert("check".into(), command);
        assert!(config.validate().is_empty());
        let defaulted: CommandConfig = serde_json::from_value(serde_json::json!({
            "argv": ["cargo", "fmt"]
        }))
        .unwrap();
        assert!(defaulted.runtimes.is_empty());
        for path in ["python3", "./bin/python3", "/opt/check/bin/python3\0"] {
            config.commands.get_mut("check").unwrap().runtimes = vec![path.into()];
            assert!(
                config
                    .validate()
                    .iter()
                    .any(|error| error.field == "commands.check")
            );
        }
        assert!(
            serde_json::from_value::<CommandConfig>(serde_json::json!(["cargo", "fmt"])).is_err()
        );
        assert!(
            serde_json::from_value::<CommandConfig>(serde_json::json!({
                "argv": ["cargo"], "runtime": ["/opt/check/bin/python3"]
            }))
            .is_err()
        );
    }

    #[test]
    fn cargo_source_write_setting_reaches_the_launch_settings() {
        for setting in [None, Some(false), Some(true)] {
            let value = setting
                .map(|value| serde_json::json!({"cargo_source_writes": value}))
                .unwrap_or_else(|| serde_json::json!({}));
            let lanes: Lanes = serde_json::from_value(value).unwrap();
            assert_eq!(lanes.build_settings().cargo_source_writes, setting);
        }
    }

    #[test]
    fn lane_settings_validate_shared_bounds_and_auto() {
        let lanes: Lanes = serde_json::from_str(r#"{"max_lanes": -1}"#).unwrap();
        assert_eq!(lanes.max_lanes, None);
        let mut config = config();
        config.lanes.max_lanes = Some(65);
        config.lanes.max_project_lanes = Some(0);
        config.lanes.max_writer_lanes = Some(65);
        config.lanes.max_project_writer_lanes = Some(0);
        let errors = config.validate();
        for key in [
            "max_lanes",
            "max_project_lanes",
            "max_writer_lanes",
            "max_project_writer_lanes",
        ] {
            assert!(errors.iter().any(|e| e.field == format!("lanes.{key}")));
        }
    }

    #[test]
    fn inbox_identity_uses_agent_then_harness_then_client_defaults() {
        use crate::identity::{Address, inbox_address};
        use std::ffi::OsStr;
        let host = HostId::from_bytes([1; 16]);
        let mut config = config();
        config.agent_label = "configured-chair".into();
        let address = |config: &FabricConfig, agent, client| {
            inbox_address(host, config, agent, client).unwrap()
        };
        assert_eq!(
            address(&config, Some(OsStr::new("explicit-chair")), Some("codex")),
            Address::new(host, "explicit-chair").unwrap()
        );
        assert_eq!(
            address(&config, Some(OsStr::new("")), Some("codex")),
            Address::new(host, "configured-chair").unwrap()
        );
        config.agent_label.clear();
        assert_eq!(
            address(&config, None, Some("codex")),
            Address::new(host, "codex").unwrap()
        );
        assert_eq!(
            address(&config, None, None),
            Address::new(host, "agent").unwrap()
        );
    }

    /// #4244: a peer receives upgrade and event traffic unless its own entry
    /// opts out, and each explicit opt-out is recorded with its origin.
    #[test]
    fn peer_upgrade_and_events_default_on_and_can_be_opted_out() {
        #[derive(Serialize, Deserialize)]
        struct Domains {
            fabric: FabricConfig,
        }
        struct Resolver;
        impl provenant_core::PathResolver for Resolver {
            fn resolve_existing_ancestor(
                &self,
                path: &std::path::Path,
            ) -> std::io::Result<PathBuf> {
                Ok(path.to_owned())
            }
        }
        let mut inputs =
            provenant_core::RootInputs::new("/fixture/home".into(), "/fixture/checkout".into());
        inputs.state_dir = Some("/fixture/state".into());
        let roots = inputs.resolve(&Resolver).unwrap();
        let sections = provenant_config::DomainSections::<Domains>::new(&[SECTION]);
        let load = |text: &[u8]| {
            provenant_config::load_with_domains(&roots, Some(text), &sections)
                .unwrap()
                .domains
                .fabric
                .peers
                .remove("worker")
                .unwrap()
        };
        let plain = load(
            b"schema_version = 1\n[domains.fabric.peers.worker]\nhost = '00000000000000000000000000000001'\ndestination = 'worker'\n",
        );
        assert!(plain.upgrade && plain.events, "both default on");
        let opted_out = load(
            b"schema_version = 1\n[domains.fabric.peers.worker]\nhost = '00000000000000000000000000000001'\ndestination = 'worker'\nupgrade = false\nevents = false\n",
        );
        assert!(!opted_out.upgrade);
        assert!(!opted_out.events);
        let origins = provenant_config::load_with_domains(
            &roots,
            Some(
                &b"schema_version = 1\n[domains.fabric.peers.worker]\nhost = '00000000000000000000000000000001'\ndestination = 'worker'\nupgrade = false\n"[..],
            ),
            &sections,
        )
        .unwrap()
        .origins;
        assert!(matches!(
            origins.get("domains.fabric.peers.worker.upgrade"),
            Some(provenant_config::Origin::User { .. })
        ));
    }

    /// #4244: event traffic follows the peer's own opt-out.
    #[test]
    fn an_event_opt_out_peer_is_not_in_the_event_fan_out() {
        let mut config = config();
        assert!(config.event_peers().any(|(name, _)| name == "worker"));
        config.peers.get_mut("worker").unwrap().events = false;
        assert!(!config.event_peers().any(|(name, _)| name == "worker"));
    }

    #[test]
    fn host_native_entries_are_opt_in_and_validate_their_declared_kind() {
        let mut value = serde_json::to_value(config()).unwrap();
        value["host_native"] = serde_json::json!({"ci-fixer": {
            "kind": "claude-agent", "model": "claude/claude-sonnet-5-5",
            "effort": "medium", "description": "Repair CI", "prompt": "Fix the failing checks."
        }});
        let parsed: FabricConfig = serde_json::from_value(value.clone()).unwrap();
        let errors = parsed.validate();
        assert!(errors.is_empty(), "{errors:?}");
        for (field, invalid) in [
            ("model", "codex/model"),
            ("effort", ""),
            ("description", ""),
            ("prompt", "bad\0prompt"),
        ] {
            let mut invalid_value = value.clone();
            invalid_value["host_native"]["ci-fixer"][field] = invalid.into();
            let parsed: FabricConfig = serde_json::from_value(invalid_value).unwrap();
            assert!(
                parsed
                    .validate()
                    .iter()
                    .any(|error| error.field == "host_native.ci-fixer"),
                "{field}"
            );
        }
        value["host_native"]["ci-fixer"]["kind"] = "unverified-fixer".into();
        assert!(serde_json::from_value::<FabricConfig>(value).is_err());
    }

    fn config() -> FabricConfig {
        let host = HostId::from_bytes([1; 16]);
        FabricConfig {
            agent_label: "agent".into(),
            client_label: "agent".into(),
            commands: BTreeMap::new(),
            host_native: BTreeMap::new(),
            home_hosts: BTreeMap::new(),
            peers: BTreeMap::from([(
                "worker".into(),
                Peer {
                    host,
                    destination: "worker".into(),
                    remote_executable: Some(PathBuf::from("/opt/provenant/bin/provenant")),
                    connect_timeout_seconds: 10,
                    upgrade: true,
                    events: true,
                },
            )]),
            ssh_executable: Some(PathBuf::from("/opt/homebrew/bin/ssh")),
            graph: GraphConfig::default(),
            lanes: Lanes::default(),
            plan: Default::default(),
            implement: Default::default(),
            batch: Default::default(),
            queue: Default::default(),
            steer: Default::default(),
            limits: Limits {
                body_bytes: 65536,
                input_frame_bytes: 1048576,
                json_depth: 64,
                page_rows: 100,
                output_lines: 500,
                output_bytes: 65536,
                result_bytes: 1048576,
                peer_seconds: 30,
                graph_timeout_seconds: 14400,
                store_busy_timeout_ms: 30_000,
            },
        }
    }

    #[test]
    fn queue_defaults_and_host_values_are_loaded_with_their_origins() {
        #[derive(Serialize, Deserialize)]
        struct Domains {
            fabric: FabricConfig,
        }
        struct Resolver;
        impl provenant_core::PathResolver for Resolver {
            fn resolve_existing_ancestor(
                &self,
                path: &std::path::Path,
            ) -> std::io::Result<PathBuf> {
                Ok(path.to_owned())
            }
        }

        let mut inputs =
            provenant_core::RootInputs::new("/fixture/home".into(), "/fixture/checkout".into());
        inputs.state_dir = Some("/fixture/state".into());
        let roots = inputs.resolve(&Resolver).unwrap();
        let sections = provenant_config::DomainSections::<Domains>::new(&[SECTION]);
        let configured = provenant_config::load_with_domains(
            &roots,
            Some(
                &b"schema_version = 1\n[domains.fabric.queue]\nmax_parallel = 7\nci_slots = 0\nprep_retries = 3\n"[..],
            ),
            &sections,
        )
        .unwrap();
        assert_eq!(configured.domains.fabric.queue.max_parallel, 7);
        assert_eq!(configured.domains.fabric.queue.ci_slots, 0);
        assert_eq!(configured.domains.fabric.queue.prep_retries, 3);
        for key in [
            "domains.fabric.queue.max_parallel",
            "domains.fabric.queue.ci_slots",
            "domains.fabric.queue.prep_retries",
        ] {
            assert!(matches!(
                configured.origins.get(key),
                Some(provenant_config::Origin::User { .. })
            ));
        }

        let defaults =
            provenant_config::load_with_domains(&roots, None::<&[u8]>, &sections).unwrap();
        assert_eq!(defaults.domains.fabric.queue, QueueConfig::default());
        for key in [
            "domains.fabric.queue.max_parallel",
            "domains.fabric.queue.ci_slots",
            "domains.fabric.queue.prep_retries",
        ] {
            assert!(matches!(
                defaults.origins.get(key),
                Some(provenant_config::Origin::Compiled { .. })
            ));
        }

        let mut invalid = config();
        invalid.queue.max_parallel = 0;
        assert!(
            invalid
                .validate()
                .iter()
                .any(|error| error.field == "queue.max_parallel")
        );
        invalid.queue.max_parallel = 64;
        invalid.queue.ci_slots = 0;
        invalid.queue.prep_retries = 0;
        assert!(invalid.validate().is_empty());
    }

    // Spec: docs/specs/fabric.md#session-ready-steering
    #[test]
    fn steer_delivery_defaults_to_queued_and_can_be_overridden() {
        let config = config();
        assert_eq!(config.steer.delivery, SteerDelivery::Queued);
        let mut encoded = serde_json::to_value(config).unwrap();
        encoded["steer"]["delivery"] = "now".into();
        let decoded: FabricConfig = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.steer.delivery, SteerDelivery::Now);
        assert_eq!(SteerDelivery::parse("queued"), Some(SteerDelivery::Queued));
        assert_eq!(SteerDelivery::parse("now"), Some(SteerDelivery::Now));
        assert_eq!(SteerDelivery::parse("unknown"), None);
        assert_eq!(SteerDelivery::Queued.name(), "queued");
        assert_eq!(SteerDelivery::Now.name(), "now");
    }

    // Spec: docs/specs/fabric.md#session-ready-steering
    #[test]
    fn steer_fallback_defaults_to_fresh_with_handoff_and_can_be_overridden() {
        let config = config();
        assert_eq!(config.steer.fallback, SteerFallback::FreshWithHandoff);
        let mut encoded = serde_json::to_value(config).unwrap();
        encoded["steer"]["fallback"] = "refuse".into();
        let decoded: FabricConfig = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.steer.fallback, SteerFallback::Refuse);
    }

    // Spec: docs/specs/fabric.md#session-ready-steering
    #[test]
    fn steer_restart_spacing_defaults_and_can_be_overridden() {
        let config = config();
        assert_eq!(config.steer.restart_spacing_ms, 2_000);
        let mut encoded = serde_json::to_value(config).unwrap();
        encoded["steer"]["restart_spacing_ms"] = 7_500.into();
        let decoded: FabricConfig = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(decoded.steer.restart_spacing_ms, 7_500);
        encoded["steer"]["restart_spacing_ms"] = 0.into();
        let decoded: FabricConfig = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.steer.restart_spacing_ms, 0);
    }

    #[test]
    fn lane_priority_defaults_and_bounds() {
        let mut config = config();
        assert_eq!(config.lanes.priority.for_lane(true, false), 10);
        assert_eq!(config.lanes.priority.for_lane(false, false), 5);
        assert_eq!(config.lanes.priority.for_lane(true, true), 15);
        assert_eq!(config.lanes.priority.for_lane(false, true), 15);
        let value = serde_json::to_value(&config).unwrap();
        assert_eq!(
            serde_json::from_value::<FabricConfig>(value)
                .unwrap()
                .lanes
                .priority,
            LanePriority {
                writer: 10,
                read_only: 5,
                build_heavy: 15
            }
        );
        config.lanes.priority.writer = 20;
        assert!(
            config
                .validate()
                .iter()
                .any(|e| e.field == "lanes.priority.writer")
        );
        config.lanes.priority.writer = 0;
        config.lanes.priority.read_only = 19;
        assert!(config.validate().is_empty());
    }

    #[test]
    fn ssh_host_overrides_require_absolute_safe_paths_and_bounded_timeout() {
        let mut config = config();
        assert!(config.validate().is_empty());

        let mut value = serde_json::to_value(&config).unwrap();
        value["ssh_executable"] = serde_json::Value::String(String::new());
        assert_eq!(
            serde_json::from_value::<FabricConfig>(value)
                .unwrap()
                .ssh_executable,
            None
        );
        config.ssh_executable = None;
        let encoded = serde_json::to_vec(&config).unwrap();
        assert_eq!(
            serde_json::from_slice::<FabricConfig>(&encoded).unwrap(),
            config
        );
        config.ssh_executable = Some(PathBuf::from("/opt/homebrew/bin/ssh"));

        config.ssh_executable = Some(PathBuf::from("ssh"));
        assert!(!config.validate().is_empty());
        config.ssh_executable = Some(PathBuf::from("/opt/custom dir/ssh"));
        assert!(!config.validate().is_empty());
        config.ssh_executable = Some(PathBuf::from("/opt/homebrew/bin/ssh"));

        config.peers.get_mut("worker").unwrap().remote_executable =
            Some(PathBuf::from("relative/provenant"));
        assert!(!config.validate().is_empty());
        config.peers.get_mut("worker").unwrap().remote_executable =
            Some(PathBuf::from("/opt/provenant path/provenant"));
        assert!(!config.validate().is_empty());
        {
            let peer = config.peers.get_mut("worker").unwrap();
            peer.remote_executable = Some(PathBuf::from("/opt/provenant/bin/provenant"));
            peer.connect_timeout_seconds = 31;
        }
        assert!(!config.validate().is_empty());
    }

    #[test]
    fn graph_limits_match_asset_and_registry() {
        let asset: toml_edit::DocumentMut = defaults(Profile::Balanced).parse().unwrap();
        let registry: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../config/harness-knobs.json")).unwrap();
        let limits = serde_json::to_value(GraphLimits::default()).unwrap();
        let entries = limits.as_object().unwrap();
        let documented_limits = registry["host_graph_settings"]["settings"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|name| name.starts_with("limits."))
            .count();
        assert_eq!(entries.len(), documented_limits, "registry limit coverage");
        assert_eq!(
            entries.len(),
            asset["graph"]["limits"].as_table().unwrap().len(),
            "asset limit coverage"
        );
        for (name, value) in entries {
            let asset_value = asset["graph"]["limits"][name].as_integer().unwrap();
            assert_eq!(value.as_u64().unwrap(), asset_value as u64, "asset {name}");
            let documented = registry["host_graph_settings"]["settings"][format!("limits.{name}")]
                ["default"]
                .as_str()
                .unwrap();
            assert_eq!(value.to_string(), documented, "registry {name}");
        }
    }

    #[test]
    fn retired_graph_ceiling_is_rejected() {
        let mut value = serde_json::to_value(config()).unwrap();
        value["graph"]["limit_ceiling"] = serde_json::json!({"nodes": 1});
        let error = serde_json::from_value::<FabricConfig>(value).unwrap_err();
        assert!(error.to_string().contains("unknown field `limit_ceiling`"));
        for pointer in ["graph", "limits", "peers"] {
            let mut unknown = serde_json::to_value(config()).unwrap();
            unknown[pointer]["unexpected"] = serde_json::json!({"nodes": 1});
            assert!(serde_json::from_value::<FabricConfig>(unknown).is_err());
        }
        let mut unknown = serde_json::to_value(config()).unwrap();
        unknown["graph"]["limits"]["unexpected"] = true.into();
        assert!(serde_json::from_value::<FabricConfig>(unknown).is_err());
    }

    #[test]
    fn land_policy_layers_project_then_host_then_default() {
        use provenant_records::workflow::RiskTier;
        let mut land = GraphLand::default();
        let choose = |land: &GraphLand, project, tier| land.choose(project, tier);
        assert_eq!(
            choose(&land, None, RiskTier::Routine),
            LandChoice {
                policy: LandPolicy::Auto,
                source: Layer::Default
            }
        );
        assert_eq!(
            choose(&land, None, RiskTier::Substantial).policy,
            LandPolicy::Auto
        );
        assert_eq!(
            choose(&land, None, RiskTier::Crucial).policy,
            LandPolicy::Chair
        );
        assert_eq!(
            choose(&land, None, RiskTier::Terminal).policy,
            LandPolicy::Chair
        );
        land =
            serde_json::from_str(r#"{"crucial":"auto","projects":{"p1":{"substantial":"chair"}}}"#)
                .unwrap();
        assert_eq!(
            choose(&land, Some("p1"), RiskTier::Substantial),
            LandChoice {
                policy: LandPolicy::Chair,
                source: Layer::Project
            }
        );
        assert_eq!(
            choose(&land, Some("p2"), RiskTier::Substantial).source,
            Layer::Default
        );
        assert_eq!(
            choose(&land, Some("p1"), RiskTier::Crucial),
            LandChoice {
                policy: LandPolicy::Auto,
                source: Layer::Host
            }
        );
        assert!(serde_json::from_str::<GraphLand>(r#"{"crucial":"never"}"#).is_err());
        // The retired `ask` value does not decode; the config loader warns and
        // falls back rather than silently treating it as `chair`.
        assert!(serde_json::from_str::<GraphLand>(r#"{"crucial":"ask"}"#).is_err());
        assert!(serde_json::from_str::<GraphLand>(r#"{"urgent":"chair"}"#).is_err());
    }

    #[test]
    fn graph_policy_defaults_and_validation() {
        let mut config = config();
        assert!(config.validate().is_empty());
        let default_busy_timeout = config.limits.store_busy_timeout_ms;
        config.limits.store_busy_timeout_ms = 0;
        assert!(config.validate().is_empty());
        config.limits.store_busy_timeout_ms = 600_001;
        assert!(
            config
                .validate()
                .iter()
                .any(|e| e.field == "limits.store_busy_timeout_ms")
        );
        config.limits.store_busy_timeout_ms = default_busy_timeout;
        config.graph.limits.review_substitutions = 0;
        assert!(config.validate().is_empty());
        config.graph.limits.continuations = 0;
        assert!(config.validate().is_empty());
        assert!(config.graph.budget.per_graph.tokens.is_none());
        config.graph.limits.nodes = 513;
        assert!(config.validate().is_empty());
        config.graph.budget.per_node.cost_usd = Some(-1.0);
        assert!(
            config
                .validate()
                .iter()
                .any(|e| e.field == "graph.budget.per_node.cost_usd")
        );
    }

    #[test]
    fn configured_graph_limits_and_diagnostics_survive_config_layering() {
        #[derive(Serialize, Deserialize)]
        struct Domains {
            fabric: FabricConfig,
        }
        struct Resolver;
        impl provenant_core::PathResolver for Resolver {
            fn resolve_existing_ancestor(
                &self,
                path: &std::path::Path,
            ) -> std::io::Result<PathBuf> {
                Ok(path.to_owned())
            }
        }
        let mut inputs =
            provenant_core::RootInputs::new("/fixture/home".into(), "/fixture/checkout".into());
        inputs.state_dir = Some("/fixture/state".into());
        let roots = inputs.resolve(&Resolver).unwrap();
        let sections = provenant_config::DomainSections::<Domains>::new(&[SECTION]);
        for stale in [
            "[domains.fabric.pipelines.experiment.trial]\ncontrol='private-sentinel'",
            "[domains.fabric.pipelines.experiment]",
            "[domains.fabric.pipelines]\ntypo=true",
            "[domains.fabric]\npipelines={experiment={trial={control='private-sentinel'}}}",
        ] {
            let text = format!("schema_version=1\n{stale}\n");
            let loaded =
                provenant_config::load_with_domains(&roots, Some(text.as_bytes()), &sections)
                    .unwrap();
            assert!(loaded.warnings.iter().any(|warning| {
                warning.rule == "unknown_key"
                    && warning.message.starts_with("domains.fabric.pipelines:")
            }));
            assert!(!format!("{:?}", loaded.warnings).contains("private-sentinel"));
        }
        let text = b"schema_version = 1\n[domains.fabric.graph.limits]\nnodes = 10\nedges = 20\n[domains.fabric.graph.ci_poll_backoff]\ninitial_seconds = 60\nmax_seconds = 300\n[domains.fabric.graph.ci_poll_overrides.build]\ninitial_seconds = 120\nmax_seconds = 600\n";
        let retired = b"schema_version = 1\n[domains.fabric.graph.limit_ceiling]\nnodes = 1\n";
        let loaded =
            provenant_config::load_with_domains(&roots, Some(&retired[..]), &sections).unwrap();
        assert!(format!("{:?}", loaded.warnings).contains("limit_ceiling"));
        let retired = b"schema_version=1\n[domains.fabric.graph]\nwriter_launch_seconds=123\n";
        let loaded =
            provenant_config::load_with_domains(&roots, Some(&retired[..]), &sections).unwrap();
        let warning = loaded
            .warnings
            .iter()
            .find(|warning| warning.message.contains("writer_launch_seconds"))
            .unwrap();
        // The retired key is named and ignored; the replacement keys keep defaults.
        assert!(warning.message.contains("retired"));
        assert_eq!(
            loaded.domains.fabric.graph.launch_wait_seconds,
            config().graph.launch_wait_seconds
        );
        assert_eq!(
            loaded.domains.fabric.graph.writer_provision_seconds,
            config().graph.writer_provision_seconds
        );
        // The retired land policy value warns and falls back to the tier default.
        let retired = b"schema_version=1\n[domains.fabric.graph.land]\ncrucial='ask'\n";
        let loaded =
            provenant_config::load_with_domains(&roots, Some(&retired[..]), &sections).unwrap();
        let warning = loaded
            .warnings
            .iter()
            .find(|warning| warning.message.contains("retired.land_ask"))
            .unwrap();
        assert!(warning.message.contains("retired"));
        assert_eq!(
            loaded
                .domains
                .fabric
                .graph
                .land
                .choose(None, provenant_records::workflow::RiskTier::Crucial)
                .policy,
            LandPolicy::Chair
        );
        let unknown =
            b"schema_version = 1\n[domains.fabric.graph.limits]\nunknown_limit = 1\nnodes = 10\n";
        let loaded =
            provenant_config::load_with_domains(&roots, Some(&unknown[..]), &sections).unwrap();
        assert_eq!(loaded.domains.fabric.graph.limits.nodes, 10);
        for section in ["graph.budget", "plan"] {
            let unknown =
                format!("schema_version = 1\n[domains.fabric.{section}]\nunknown_field = 1\n");
            let loaded =
                provenant_config::load_with_domains(&roots, Some(unknown.as_bytes()), &sections)
                    .unwrap();
            assert!(!loaded.warnings.is_empty());
        }
        let config =
            provenant_config::load_with_domains(&roots, Some(&text[..]), &sections).unwrap();
        assert_eq!(config.domains.fabric.graph.limits.nodes, 10);
        assert_eq!(config.domains.fabric.graph.limits.edges, 20);
        assert_eq!(
            config.domains.fabric.graph.ci_poll_backoff.initial_seconds,
            60
        );
        assert_eq!(config.domains.fabric.graph.ci_poll_backoff.max_seconds, 300);
        assert_eq!(
            config.domains.fabric.graph.ci_poll_overrides["build"].initial_seconds,
            120
        );
        assert!(matches!(
            config.origins["domains.fabric.graph.ci_poll_backoff.initial_seconds"],
            provenant_config::Origin::User { .. }
        ));
        assert!(matches!(
            config.origins["domains.fabric.graph.ci_poll_overrides.build.max_seconds"],
            provenant_config::Origin::User { .. }
        ));
        let defaults =
            provenant_config::load_with_domains(&roots, None::<&[u8]>, &sections).unwrap();
        assert!(matches!(
            defaults.origins["domains.fabric.graph.ci_poll_backoff.initial_seconds"],
            provenant_config::Origin::Compiled { .. }
        ));

        for (text, key, rejected, should_echo, rule) in [
            (
                "schema_version = 1\n[domains.fabric.graph.limits]\nnodes = 0\n",
                "graph.limits.nodes",
                "rejected value: 0",
                true,
                "range",
            ),
            (
                "schema_version = 1\n[domains.fabric.graph.limits]\nnodes = 'private-sentinel'\n",
                "graph.limits.nodes",
                "private-sentinel",
                false,
                "type",
            ),
            (
                "schema_version = 1\n[domains.fabric.graph.budget]\nunknown_usage = 'bad'\n",
                "graph.budget.unknown_usage",
                "bad",
                false,
                "range",
            ),
            // A zero budget must not recover to unlimited.
            (
                "schema_version = 1\n[domains.fabric.graph.budget.per_graph]\ntokens = 0\n",
                "graph.budget.per_graph.tokens",
                "rejected value: 0",
                true,
                "range",
            ),
            (
                "schema_version = 1\n[domains.fabric.graph.budget.per_node]\nwall_time_seconds = 0\n",
                "graph.budget.per_node.wall_time_seconds",
                "rejected value: 0",
                true,
                "range",
            ),
        ] {
            let error =
                provenant_config::load_with_domains(&roots, Some(text.as_bytes()), &sections)
                    .err()
                    .unwrap();
            let provenant_config::ConfigError::Domain { source, .. } = &error else {
                panic!("unexpected refusal: {error:?}");
            };
            assert_eq!(source.field, format!("domains.fabric.{key}"), "{error}");
            assert_eq!(source.code, rule, "{error}");
            assert_eq!(error.to_string().contains(rejected), should_echo, "{error}");
        }

        // Lane tuning is not a boundary: it recovers with a warning that names
        // the field, keeping a valid budget beside it.
        let config = provenant_config::load_with_domains(
            &roots,
            Some(&b"schema_version = 1\n[domains.fabric.lanes.priority]\nwriter = 40\n[domains.fabric.graph.budget.per_graph]\ntokens = 1000\n"[..]),
            &sections,
        )
        .unwrap();
        assert_eq!(config.domains.fabric.lanes.priority.writer, 10);
        assert_eq!(
            config.domains.fabric.graph.budget.per_graph.tokens,
            Some(1000)
        );
        assert!(
            config.warnings[0]
                .message
                .starts_with("domains.fabric.lanes.priority.writer:")
        );
    }

    #[test]
    fn retired_lane_build_cap_reports_the_ordinary_unknown_key_warning() {
        #[derive(Serialize, Deserialize)]
        struct Domains {
            fabric: FabricConfig,
        }
        struct Resolver;
        impl provenant_core::PathResolver for Resolver {
            fn resolve_existing_ancestor(
                &self,
                path: &std::path::Path,
            ) -> std::io::Result<PathBuf> {
                Ok(path.to_owned())
            }
        }
        let mut inputs =
            provenant_core::RootInputs::new("/fixture/home".into(), "/fixture/checkout".into());
        inputs.state_dir = Some("/fixture/state".into());
        let roots = inputs.resolve(&Resolver).unwrap();
        let sections = provenant_config::DomainSections::<Domains>::new(&[SECTION]);
        let text = b"schema_version=1\n[domains.fabric.lanes]\nmax_concurrent_builds=3\n";
        let loaded =
            provenant_config::load_with_domains(&roots, Some(&text[..]), &sections).unwrap();
        let warning = loaded
            .warnings
            .iter()
            .find(|warning| warning.rule == "unknown_key")
            .expect("retired build cap is an unknown key");
        assert_eq!(
            warning.message,
            "domains.fabric.lanes.max_concurrent_builds: unknown configuration key; ignored"
        );
    }
    /// Spec: docs/specs/state.md#every-setting-reports-its-layer
    #[test]
    fn land_precedence_ranks_default_then_host_then_project() {
        assert_eq!(
            LAND_PRECEDENCE.0,
            &[Layer::Default, Layer::Host, Layer::Project]
        );
    }
}
