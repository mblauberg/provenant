//! The binary edge registers the closed aggregate of landed domain owners.
use provenant_config::{DomainConfig, DomainSection, DomainSections, FieldMetadata, SectionError};
use provenant_records::landing::STRATEGY_CHOICES;
pub use provenant_records::landing::{Compose, GateKind, Strategy};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Domains {
    #[serde(default)]
    pub policy: provenant_config::policy::Settings,
    #[serde(default)]
    pub steward: crate::steward::Settings,
    #[serde(default)]
    pub wait: crate::wait::Settings,
    #[serde(default)]
    pub smoke: crate::smoke::Settings,
    pub adapter: crate::adapter_capabilities::Settings,
    pub accounts: provenant_providers::accounts::Settings,
    pub quota: provenant_quota::Settings,
    pub routing: provenant_routing::RoutingConfig,
    pub review: provenant_fabric_runtime::config::ReviewSettings,
    pub fabric: provenant_fabric_runtime::config::FabricConfig,
    #[serde(default)]
    pub run: provenant_confinement::run_config::RunConfig,
    #[serde(default)]
    pub pr: PrSettings,
    #[serde(default)]
    pub lanes: LanesSettings,
    #[serde(default)]
    pub hooks: provenant_config::HookSettings,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PrSettings {
    pub land: LandSettings,
}
pub const DEFAULT_LAND_POLL_SECONDS: u64 = 30;
pub const DEFAULT_LAND_PROGRESS_SECONDS: u64 = 60;

// Config reference: [domains.pr.land] selects one declared strategy. Optional
// [domains.pr.land.compose] overrides plan dimensions; [[domains.pr.land.branches]]
// selects the last matching target rule. Defaults < repository < host < project
// < target rule < risk tier < run/CLI. Resolution and capability choices are stored.

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LandSettings {
    pub poll_seconds: u64,
    /// Seconds between progress lines while a gate is awaited.
    pub progress_seconds: u64,
    /// Skip the gate when the candidate tree already passed the required checks.
    pub reuse_tested_tree: bool,
    pub strategy: Strategy,
    pub compose: Compose,
    pub branches: Vec<LandBranch>,
    pub batch_size: u64,
    pub batch_wait_seconds: u64,
    pub approval_sources: Vec<ApprovalSource>,
    pub approval_tier: ApprovalTier,
    /// Independent approvals may cross these narrowly classified deltas.
    pub approval_carry: Vec<ApprovalCarry>,
    pub candidate_ref_prefix: String,
    pub max_rebuilds: u64,
    pub publish_settle_seconds: u64,
    pub publish_unknown_warn_seconds: u64,
    pub gate: GateSettings,
    pub pr_ci: PrCiSettings,
    pub publish: Publication,
    pub method: MergeMethod,
    /// Whether land may retry a review-requirement 405 with the owner's admin
    /// authority. Honoured only when set in the owner's host config file.
    pub admin_publication: AdminPublication,
    pub post_merge: PostMergeSettings,
    pub budget: BudgetSettings,
    pub local_gate: LocalGateSettings,
    pub projects: std::collections::BTreeMap<String, LandOverride>,
    pub tiers: std::collections::BTreeMap<String, LandOverride>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LandOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reuse_tested_tree: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<Strategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compose: Option<Compose>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<Vec<LandBranch>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_wait_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_sources: Option<Vec<ApprovalSource>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_tier: Option<ApprovalTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_carry: Option<Vec<ApprovalCarry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_ref_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_rebuilds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_settle_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_unknown_warn_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_ci: Option<PrCiOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish: Option<Publication>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<MergeMethod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_publication: Option<AdminPublication>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_merge: Option<PostMergeOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_gate: Option<LocalGateOverride>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalCarry {
    CleanMerge,
    Format,
}

impl std::fmt::Display for ApprovalCarry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CleanMerge => write!(f, "clean_merge"),
            Self::Format => write!(f, "format"),
        }
    }
}

/// Last matching target pattern wins, after project and before tier overrides.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LandBranch {
    pub target: String,
    pub strategy: Option<Strategy>,
    pub compose: Option<Compose>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GateOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<GateKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_passthrough: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PrCiOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<PrCiMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PostMergeOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bisect: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revert_forward: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_micros_per_minute: Option<std::collections::BTreeMap<String, u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advisory_micros: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cap_micros: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalGateOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<LocalGateMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

macro_rules! land_enum {
    ($(#[$meta:meta])* $name:ident, $default:ident, $($variant:ident),+ $(,)?) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { #[default] $default, $($variant),+ }
    };
}

land_enum!(Publication, Auto, RestOrdered, FastForward);
land_enum!(MergeMethod, Merge, Squash, Rebase);
land_enum!(
    /// When a ruleset demands a review the authenticated owner cannot satisfy,
    /// `when_review_unavailable` lets land retry with admin authority — but only
    /// after land's own gate passed, and only when granted in the host layer.
    AdminPublication,
    Never,
    WhenReviewUnavailable
);
land_enum!(PrCiMode, Always, OptIn, Affected, None);
land_enum!(LocalGateMode, Warn, Enforce, Off);
land_enum!(
    /// What stands as a pull request's approval for batch landing: an approving
    /// forge review or an independent Provenant review on the exact head.
    ApprovalSource,
    ProvenantReview,
    Forge
);
land_enum!(
    /// What approval a pull request needs. `auto` is `none` for a pull request
    /// that touches only tests, docs or review-exempt paths and `carry`
    /// otherwise. `none`: CI only. `carry` and `delta` require approval on the
    /// exact head.
    ApprovalTier,
    Auto,
    None,
    Carry,
    Delta
);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GateSettings {
    pub kind: GateKind,
    pub checks: Vec<String>,
    pub issuer: Option<String>,
    pub commands: Vec<String>,
    pub executor: Option<String>,
    pub pool: Option<String>,
    pub env_passthrough: Vec<String>,
    pub timeout_seconds: u64,
    pub coverage: Vec<String>,
}
impl Default for GateSettings {
    fn default() -> Self {
        Self {
            kind: GateKind::Checks,
            checks: vec!["ci-status".into()],
            issuer: None,
            commands: Vec::new(),
            executor: None,
            pool: None,
            env_passthrough: Vec::new(),
            timeout_seconds: 3600,
            coverage: Vec::new(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PrCiSettings {
    pub mode: PrCiMode,
    pub label: Option<String>,
}
impl Default for PrCiSettings {
    fn default() -> Self {
        Self {
            mode: PrCiMode::Always,
            label: None,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PostMergeSettings {
    pub checks: Vec<String>,
    pub bisect: bool,
    pub revert_forward: bool,
    pub pool: Option<String>,
    pub timeout_seconds: u64,
}
impl Default for PostMergeSettings {
    fn default() -> Self {
        Self {
            checks: Vec::new(),
            bisect: false,
            revert_forward: false,
            pool: None,
            timeout_seconds: 3600,
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetSettings {
    /// Pool price in millionths of the configured currency per minute.
    pub rate_micros_per_minute: std::collections::BTreeMap<String, u64>,
    /// Advisory threshold in millionths of the configured currency.
    pub advisory_micros: Option<u64>,
    /// Spending cap in millionths of the configured currency.
    pub cap_micros: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalGateSettings {
    pub mode: LocalGateMode,
    pub commands: Vec<String>,
    pub timeout_seconds: u64,
}
impl Default for LocalGateSettings {
    fn default() -> Self {
        Self {
            mode: LocalGateMode::Warn,
            commands: Vec::new(),
            timeout_seconds: 60,
        }
    }
}
impl Default for LandSettings {
    fn default() -> Self {
        Self {
            poll_seconds: DEFAULT_LAND_POLL_SECONDS,
            progress_seconds: DEFAULT_LAND_PROGRESS_SECONDS,
            reuse_tested_tree: true,
            strategy: Strategy::default(),
            compose: Compose::default(),
            branches: Vec::new(),
            batch_size: 8,
            batch_wait_seconds: 0,
            approval_sources: vec![ApprovalSource::ProvenantReview, ApprovalSource::Forge],
            approval_tier: ApprovalTier::Auto,
            approval_carry: vec![ApprovalCarry::CleanMerge, ApprovalCarry::Format],
            candidate_ref_prefix: "land/".into(),
            max_rebuilds: 3,
            publish_settle_seconds: 30,
            publish_unknown_warn_seconds: 3600,
            gate: GateSettings::default(),
            pr_ci: PrCiSettings::default(),
            publish: Publication::Auto,
            method: MergeMethod::Merge,
            admin_publication: AdminPublication::Never,
            post_merge: PostMergeSettings::default(),
            budget: BudgetSettings::default(),
            local_gate: LocalGateSettings::default(),
            projects: Default::default(),
            tiers: Default::default(),
        }
    }
}
// A PR number is appended to the configured prefix before it becomes a ref.
fn valid_candidate_ref_prefix(prefix: &str) -> bool {
    if prefix.is_empty()
        || prefix.starts_with('/')
        || prefix.contains("..")
        || prefix.contains("@{")
    {
        return false;
    }
    let name = format!("{prefix}1");
    !name
        .chars()
        .any(|c| c.is_ascii_control() || c == ' ' || "~^:?*[\\".contains(c))
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}
impl DomainConfig for PrSettings {
    fn validate(&self) -> Vec<SectionError> {
        let mut errors = Vec::new();
        let mut check = |invalid, field: &str, code| {
            if invalid {
                errors.push(SectionError {
                    detail: None,
                    field: field.into(),
                    code,
                });
            }
        };
        let land = &self.land;
        check(
            land.post_merge.timeout_seconds == 0,
            "land.post_merge.timeout_seconds",
            "range",
        );
        check(land.poll_seconds == 0, "land.poll_seconds", "range");
        check(land.progress_seconds == 0, "land.progress_seconds", "range");
        check(land.batch_size == 0, "land.batch_size", "range");
        check(
            land.gate.timeout_seconds == 0,
            "land.gate.timeout_seconds",
            "range",
        );
        check(
            land.local_gate.timeout_seconds == 0,
            "land.local_gate.timeout_seconds",
            "range",
        );
        check(
            !valid_candidate_ref_prefix(&land.candidate_ref_prefix),
            "land.candidate_ref_prefix",
            "invalid",
        );
        check(
            land.gate.kind == GateKind::Checks
                && (land.gate.checks.is_empty()
                    || land.gate.checks.iter().any(|check| check.trim().is_empty())),
            "land.gate.checks",
            "required",
        );
        check(
            land.gate.kind == GateKind::Commands
                && (land.gate.commands.is_empty()
                    || land
                        .gate
                        .commands
                        .iter()
                        .any(|command| command.trim().is_empty())
                    || land.gate.executor.as_deref().is_none_or(str::is_empty)),
            "land.gate.commands",
            "required",
        );
        check(
            land.pr_ci.mode == PrCiMode::OptIn
                && land.pr_ci.label.as_deref().is_none_or(str::is_empty),
            "land.pr_ci.label",
            "required",
        );
        for (layer, overrides) in [("projects", &land.projects), ("tiers", &land.tiers)] {
            for (name, value) in overrides {
                let prefix = format!("land.{layer}.{name}");
                for (field, invalid) in [
                    (
                        "post_merge.timeout_seconds",
                        value.post_merge.as_ref().and_then(|p| p.timeout_seconds) == Some(0),
                    ),
                    ("poll_seconds", value.poll_seconds == Some(0)),
                    ("progress_seconds", value.progress_seconds == Some(0)),
                    ("batch_size", value.batch_size == Some(0)),
                    (
                        "gate.timeout_seconds",
                        value.gate.as_ref().and_then(|gate| gate.timeout_seconds) == Some(0),
                    ),
                    (
                        "local_gate.timeout_seconds",
                        value
                            .local_gate
                            .as_ref()
                            .and_then(|gate| gate.timeout_seconds)
                            == Some(0),
                    ),
                ] {
                    if invalid {
                        errors.push(SectionError {
                            detail: None,
                            field: format!("{prefix}.{field}"),
                            code: "range",
                        });
                    }
                }
                if value
                    .candidate_ref_prefix
                    .as_deref()
                    .is_some_and(|prefix| !valid_candidate_ref_prefix(prefix))
                {
                    errors.push(SectionError {
                        detail: None,
                        field: format!("{prefix}.candidate_ref_prefix"),
                        code: "invalid",
                    });
                }
            }
        }
        errors
    }
}
const TIERS: &[&str] = &["auto", "none", "carry", "delta"];
const PR_SECTION: DomainSection = DomainSection::new::<PrSettings>("pr", |_| {
    static DEFAULTS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DEFAULTS
        .get_or_init(|| {
            r#"[land]
poll_seconds = 30
progress_seconds = 60
reuse_tested_tree = true
strategy = "$strategy"
batch_size = 8
batch_wait_seconds = 0
approval_sources = ["provenant_review", "forge"]
approval_tier = "auto"
approval_carry = ["clean_merge", "format"]
candidate_ref_prefix = "land/"
max_rebuilds = 3
publish_settle_seconds = 30
publish_unknown_warn_seconds = 3600
publish = "auto"
method = "merge"
admin_publication = "never"
[land.gate]
kind = "checks"
checks = ["ci-status"]
commands = []
env_passthrough = []
timeout_seconds = 3600
coverage = []
[land.pr_ci]
mode = "always"
[land.post_merge]
checks = []
bisect = false
revert_forward = false
timeout_seconds = 3600
[land.budget.rate_micros_per_minute]
[land.local_gate]
mode = "warn"
commands = []
timeout_seconds = 60
"#
            .replace("$strategy", Strategy::default().declaration().name)
        })
        .as_str()
})
.with_fields(&[
    FieldMetadata::int("land.poll_seconds", 1, i64::MAX),
    FieldMetadata::int("land.progress_seconds", 1, i64::MAX),
    FieldMetadata::new("land.reuse_tested_tree", "bool"),
    FieldMetadata::int("land.projects.{project}.progress_seconds", 1, i64::MAX),
    FieldMetadata::int("land.tiers.{tier}.progress_seconds", 1, i64::MAX),
    FieldMetadata::new("land.projects.{project}.reuse_tested_tree", "bool"),
    FieldMetadata::new("land.tiers.{tier}.reuse_tested_tree", "bool"),
    FieldMetadata::enumeration("land.strategy", STRATEGY_CHOICES),
    FieldMetadata::new("land.compose", "table"),
    FieldMetadata::new("land.branches", "array"),
    FieldMetadata::new("land.compose.dependencies", "string"),
    FieldMetadata::new("land.compose.candidate", "string"),
    FieldMetadata::new("land.compose.schedule", "string"),
    FieldMetadata::new("land.compose.publication", "string"),
    FieldMetadata::new("land.compose.completion", "string"),
    FieldMetadata::new("land.projects.{project}.compose", "table"),
    FieldMetadata::new("land.projects.{project}.branches", "array"),
    FieldMetadata::new("land.projects.{project}.compose.candidate", "string"),
    FieldMetadata::new("land.projects.{project}.compose.completion", "string"),
    FieldMetadata::new("land.projects.{project}.compose.dependencies", "string"),
    FieldMetadata::new("land.projects.{project}.compose.publication", "string"),
    FieldMetadata::new("land.projects.{project}.compose.schedule", "string"),
    FieldMetadata::new("land.tiers.{tier}.compose", "table"),
    FieldMetadata::new("land.tiers.{tier}.branches", "array"),
    FieldMetadata::new("land.tiers.{tier}.compose.candidate", "string"),
    FieldMetadata::new("land.tiers.{tier}.compose.completion", "string"),
    FieldMetadata::new("land.tiers.{tier}.compose.dependencies", "string"),
    FieldMetadata::new("land.tiers.{tier}.compose.publication", "string"),
    FieldMetadata::new("land.tiers.{tier}.compose.schedule", "string"),
    FieldMetadata::int("land.batch_size", 1, i64::MAX),
    FieldMetadata::new("land.batch_wait_seconds", "int"),
    FieldMetadata::new("land.approval_sources", "array"),
    FieldMetadata::enumeration("land.approval_tier", TIERS),
    FieldMetadata::new("land.approval_carry", "string_list"),
    FieldMetadata::new("land.projects.{project}.approval_carry", "string_list"),
    FieldMetadata::new("land.tiers.{tier}.approval_carry", "string_list"),
    FieldMetadata::new("land.candidate_ref_prefix", "string"),
    FieldMetadata::new("land.max_rebuilds", "int"),
    FieldMetadata::new("land.publish_settle_seconds", "int"),
    FieldMetadata::new("land.publish_unknown_warn_seconds", "int"),
    FieldMetadata::enumeration("land.gate.kind", &["checks", "commands"]),
    FieldMetadata::new("land.gate.checks", "array"),
    FieldMetadata::new("land.gate.issuer", "string"),
    FieldMetadata::new("land.gate.commands", "array"),
    FieldMetadata::new("land.gate.executor", "string"),
    FieldMetadata::new("land.gate.pool", "string"),
    FieldMetadata::new("land.gate.env_passthrough", "array"),
    FieldMetadata::int("land.gate.timeout_seconds", 1, i64::MAX),
    FieldMetadata::new("land.gate.coverage", "array"),
    FieldMetadata::enumeration("land.pr_ci.mode", &["always", "opt_in", "affected", "none"]),
    FieldMetadata::new("land.pr_ci.label", "string"),
    FieldMetadata::enumeration("land.publish", &["auto", "rest_ordered", "fast_forward"]),
    FieldMetadata::enumeration("land.method", &["merge", "squash", "rebase"]),
    FieldMetadata::enumeration(
        "land.admin_publication",
        &["never", "when_review_unavailable"],
    ),
    FieldMetadata::new("land.post_merge.pool", "string"),
    FieldMetadata::int("land.post_merge.timeout_seconds", 1, i64::MAX),
    FieldMetadata::new("land.post_merge.checks", "array"),
    FieldMetadata::new("land.post_merge.bisect", "bool"),
    FieldMetadata::new("land.post_merge.revert_forward", "bool"),
    FieldMetadata::new("land.budget.rate_micros_per_minute.{pool}", "int"),
    FieldMetadata::new("land.budget.advisory_micros", "int"),
    FieldMetadata::new("land.budget.cap_micros", "int"),
    FieldMetadata::enumeration("land.local_gate.mode", &["warn", "enforce", "off"]),
    FieldMetadata::new("land.local_gate.commands", "array"),
    FieldMetadata::int("land.local_gate.timeout_seconds", 1, i64::MAX),
    FieldMetadata::int("land.projects.{project}.poll_seconds", 1, i64::MAX),
    FieldMetadata::int("land.tiers.{tier}.poll_seconds", 1, i64::MAX),
    FieldMetadata::enumeration("land.projects.{project}.strategy", STRATEGY_CHOICES),
    FieldMetadata::enumeration("land.tiers.{tier}.strategy", STRATEGY_CHOICES),
    FieldMetadata::int("land.projects.{project}.batch_size", 1, i64::MAX),
    FieldMetadata::int("land.tiers.{tier}.batch_size", 1, i64::MAX),
    FieldMetadata::new("land.projects.{project}.batch_wait_seconds", "int"),
    FieldMetadata::new("land.tiers.{tier}.batch_wait_seconds", "int"),
    FieldMetadata::new("land.projects.{project}.approval_sources", "array"),
    FieldMetadata::new("land.tiers.{tier}.approval_sources", "array"),
    FieldMetadata::enumeration("land.projects.{project}.approval_tier", TIERS),
    FieldMetadata::enumeration("land.tiers.{tier}.approval_tier", TIERS),
    FieldMetadata::new("land.projects.{project}.candidate_ref_prefix", "string"),
    FieldMetadata::new("land.tiers.{tier}.candidate_ref_prefix", "string"),
    FieldMetadata::new("land.projects.{project}.max_rebuilds", "int"),
    FieldMetadata::new("land.tiers.{tier}.max_rebuilds", "int"),
    FieldMetadata::new("land.projects.{project}.publish_settle_seconds", "int"),
    FieldMetadata::new(
        "land.projects.{project}.publish_unknown_warn_seconds",
        "int",
    ),
    FieldMetadata::new("land.tiers.{tier}.publish_settle_seconds", "int"),
    FieldMetadata::new("land.tiers.{tier}.publish_unknown_warn_seconds", "int"),
    FieldMetadata::enumeration("land.projects.{project}.gate.kind", &["checks", "commands"]),
    FieldMetadata::enumeration("land.tiers.{tier}.gate.kind", &["checks", "commands"]),
    FieldMetadata::new("land.projects.{project}.gate.checks", "array"),
    FieldMetadata::new("land.tiers.{tier}.gate.checks", "array"),
    FieldMetadata::new("land.projects.{project}.gate.issuer", "string"),
    FieldMetadata::new("land.tiers.{tier}.gate.issuer", "string"),
    FieldMetadata::new("land.projects.{project}.gate.commands", "array"),
    FieldMetadata::new("land.tiers.{tier}.gate.commands", "array"),
    FieldMetadata::new("land.projects.{project}.gate.pool", "string"),
    FieldMetadata::new("land.projects.{project}.gate.env_passthrough", "array"),
    FieldMetadata::new("land.tiers.{tier}.gate.pool", "string"),
    FieldMetadata::new("land.tiers.{tier}.gate.env_passthrough", "array"),
    FieldMetadata::new("land.projects.{project}.gate.executor", "string"),
    FieldMetadata::new("land.tiers.{tier}.gate.executor", "string"),
    FieldMetadata::int("land.projects.{project}.gate.timeout_seconds", 1, i64::MAX),
    FieldMetadata::int("land.tiers.{tier}.gate.timeout_seconds", 1, i64::MAX),
    FieldMetadata::new("land.projects.{project}.gate.coverage", "array"),
    FieldMetadata::new("land.tiers.{tier}.gate.coverage", "array"),
    FieldMetadata::enumeration(
        "land.projects.{project}.pr_ci.mode",
        &["always", "opt_in", "affected", "none"],
    ),
    FieldMetadata::enumeration(
        "land.tiers.{tier}.pr_ci.mode",
        &["always", "opt_in", "affected", "none"],
    ),
    FieldMetadata::new("land.projects.{project}.pr_ci.label", "string"),
    FieldMetadata::new("land.tiers.{tier}.pr_ci.label", "string"),
    FieldMetadata::enumeration(
        "land.projects.{project}.publish",
        &["auto", "rest_ordered", "fast_forward"],
    ),
    FieldMetadata::enumeration(
        "land.tiers.{tier}.publish",
        &["auto", "rest_ordered", "fast_forward"],
    ),
    FieldMetadata::enumeration(
        "land.projects.{project}.method",
        &["merge", "squash", "rebase"],
    ),
    FieldMetadata::enumeration("land.tiers.{tier}.method", &["merge", "squash", "rebase"]),
    FieldMetadata::enumeration(
        "land.projects.{project}.admin_publication",
        &["never", "when_review_unavailable"],
    ),
    FieldMetadata::enumeration(
        "land.tiers.{tier}.admin_publication",
        &["never", "when_review_unavailable"],
    ),
    FieldMetadata::new("land.projects.{project}.post_merge.pool", "string"),
    FieldMetadata::int(
        "land.projects.{project}.post_merge.timeout_seconds",
        1,
        i64::MAX,
    ),
    FieldMetadata::new("land.tiers.{tier}.post_merge.pool", "string"),
    FieldMetadata::int("land.tiers.{tier}.post_merge.timeout_seconds", 1, i64::MAX),
    FieldMetadata::new("land.projects.{project}.post_merge.checks", "array"),
    FieldMetadata::new("land.tiers.{tier}.post_merge.checks", "array"),
    FieldMetadata::new("land.projects.{project}.post_merge.bisect", "bool"),
    FieldMetadata::new("land.tiers.{tier}.post_merge.bisect", "bool"),
    FieldMetadata::new("land.projects.{project}.post_merge.revert_forward", "bool"),
    FieldMetadata::new("land.tiers.{tier}.post_merge.revert_forward", "bool"),
    FieldMetadata::new(
        "land.projects.{project}.budget.rate_micros_per_minute.{pool}",
        "int",
    ),
    FieldMetadata::new(
        "land.tiers.{tier}.budget.rate_micros_per_minute.{pool}",
        "int",
    ),
    FieldMetadata::new("land.projects.{project}.budget.advisory_micros", "int"),
    FieldMetadata::new("land.tiers.{tier}.budget.advisory_micros", "int"),
    FieldMetadata::new("land.projects.{project}.budget.cap_micros", "int"),
    FieldMetadata::new("land.tiers.{tier}.budget.cap_micros", "int"),
    FieldMetadata::enumeration(
        "land.projects.{project}.local_gate.mode",
        &["warn", "enforce", "off"],
    ),
    FieldMetadata::enumeration(
        "land.tiers.{tier}.local_gate.mode",
        &["warn", "enforce", "off"],
    ),
    FieldMetadata::new("land.projects.{project}.local_gate.commands", "array"),
    FieldMetadata::new("land.tiers.{tier}.local_gate.commands", "array"),
    FieldMetadata::int(
        "land.projects.{project}.local_gate.timeout_seconds",
        1,
        i64::MAX,
    ),
    FieldMetadata::int("land.tiers.{tier}.local_gate.timeout_seconds", 1, i64::MAX),
]);

pub use provenant_records::UserSkillsMode;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LanesSettings {
    pub user_skills: UserSkillsMode,
    pub skill_stage_max_bytes: u64,
    #[serde(default)]
    pub projects: std::collections::BTreeMap<String, ProjectLanesConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectLanesConfig {
    #[serde(default)]
    pub user_skills: Option<UserSkillsMode>,
    #[serde(default)]
    pub shared_paths: Vec<PathBuf>,
    /// Existing paths this project's writers may read but not write.
    #[serde(default)]
    pub read_paths: Vec<PathBuf>,
    /// Capability grants for this project's writer lanes.
    #[serde(default)]
    pub grants: Vec<String>,
    #[serde(default)]
    pub exec_roots: Vec<PathBuf>,
}

impl Default for LanesSettings {
    fn default() -> Self {
        Self {
            user_skills: UserSkillsMode::default(),
            skill_stage_max_bytes: 16 * 1024 * 1024,
            projects: Default::default(),
        }
    }
}

impl LanesSettings {
    pub fn user_skills_for(&self, project: Option<&str>) -> UserSkillsMode {
        project
            .and_then(|id| self.projects.get(id))
            .and_then(|p| p.user_skills)
            .unwrap_or(self.user_skills)
    }
}

impl DomainConfig for LanesSettings {
    fn validate(&self) -> Vec<SectionError> {
        Vec::new()
    }
}

const LANES_SECTION: DomainSection = DomainSection::new::<LanesSettings>(
    "lanes",
    |_| "user_skills = \"discover\"\nskill_stage_max_bytes = 16777216\n",
)
.with_fields(&[
    FieldMetadata::enumeration("user_skills", &["discover", "off"]),
    FieldMetadata::new("skill_stage_max_bytes", "int"),
    FieldMetadata::enumeration("projects.{project}.user_skills", &["discover", "off"]),
    FieldMetadata::new("projects.{project}.shared_paths", "array"),
    FieldMetadata::new("projects.{project}.read_paths", "array"),
    FieldMetadata::new("projects.{project}.grants", "array"),
    FieldMetadata::new("projects.{project}.exec_roots", "array"),
]);

// A slice keeps the section count derived from the entries themselves. A
// hand-maintained array length went stale when two branches each added a
// section, breaking the build; there is no length here to forget to update.
static ENTRIES: &[DomainSection] = &[
    provenant_config::policy::SECTION,
    crate::wait::SECTION,
    crate::smoke::SECTION,
    crate::adapter_capabilities::SECTION,
    provenant_providers::accounts::SECTION,
    provenant_quota::SECTION,
    provenant_routing::SECTION,
    provenant_fabric_runtime::config::REVIEW_SECTION,
    provenant_fabric_runtime::config::SECTION,
    provenant_confinement::run_config::SECTION,
    PR_SECTION,
    LANES_SECTION,
    crate::steward::SECTION,
    provenant_config::HOOKS_SECTION,
];
pub static SECTIONS: DomainSections<Domains> = DomainSections::new(ENTRIES);

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config_shape::{covered_by, typed_paths};
    use provenant_core::{PathResolver, Roots};
    use serde_json::json;
    use std::path::Path;

    fn registry_declarations() -> Vec<String> {
        let registry: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../config/harness-knobs.json"))
                .expect("registry parses");
        let mut declared = Vec::new();
        fn collect(section: &serde_json::Value, declared: &mut Vec<String>) {
            match section {
                serde_json::Value::Object(map) => {
                    if let Some(path) = map.get("path").and_then(|value| value.as_str()) {
                        match map.get("settings").and_then(|value| value.as_object()) {
                            Some(settings) => {
                                declared.extend(settings.keys().map(|key| format!("{path}.{key}")));
                            }
                            None => declared.push(path.to_owned()),
                        }
                    }
                    for value in map.values() {
                        collect(value, declared);
                    }
                }
                serde_json::Value::Array(values) => {
                    for value in values {
                        collect(value, declared);
                    }
                }
                _ => {}
            }
        }
        collect(&registry, &mut declared);
        declared
    }

    // Probe each owner separately: a custom deserializer in one domain can
    // stop an aggregate probe before it reaches later domains.
    fn typed_setting_paths() -> Vec<String> {
        [
            (
                "policy",
                typed_paths::<provenant_config::policy::Settings>(),
            ),
            ("wait", typed_paths::<crate::wait::Settings>()),
            ("smoke", typed_paths::<crate::smoke::Settings>()),
            (
                "adapter",
                typed_paths::<crate::adapter_capabilities::Settings>(),
            ),
            (
                "accounts",
                typed_paths::<provenant_providers::accounts::Settings>(),
            ),
            ("quota", typed_paths::<provenant_quota::Settings>()),
            ("routing", typed_paths::<provenant_routing::RoutingConfig>()),
            (
                "review",
                typed_paths::<provenant_fabric_runtime::config::ReviewSettings>(),
            ),
            (
                "fabric",
                typed_paths::<provenant_fabric_runtime::config::FabricConfig>(),
            ),
            (
                "run",
                typed_paths::<provenant_confinement::run_config::RunConfig>(),
            ),
            ("pr", typed_paths::<PrSettings>()),
            ("lanes", typed_paths::<LanesSettings>()),
            ("steward", typed_paths::<crate::steward::Settings>()),
            ("hooks", typed_paths::<provenant_config::HookSettings>()),
        ]
        .into_iter()
        .flat_map(|(name, paths)| {
            paths
                .into_iter()
                .map(move |path| format!("domains.{name}.{path}"))
        })
        .collect()
    }

    // An integration that drops a section silently loses its defaults and
    // origins. Pin the full set by name so a merge cannot keep only one side's
    // additions (the smoke and hooks sections are the two that collided).
    #[test]
    fn every_domain_section_is_registered_once() {
        let expected = [
            "policy", "wait", "smoke", "accounts", "quota", "routing", "review", "fabric", "run",
            "pr", "lanes", "steward", "hooks",
        ];
        for name in expected {
            let count = SECTIONS
                .entries
                .iter()
                .filter(|section| section.name == name)
                .count();
            assert_eq!(count, 1, "domain section {name} must be registered once");
        }
    }

    // Spec: docs/specs/cli.md#configuration-schema-completeness
    #[test]
    fn every_domain_setting_has_field_metadata() {
        let metadata: Vec<String> = SECTIONS
            .entries
            .iter()
            .flat_map(|section| {
                section
                    .fields
                    .iter()
                    .map(move |field| format!("domains.{}.{}", section.name, field.path))
            })
            .collect();
        let typed = typed_setting_paths();
        let missing: Vec<&str> = typed
            .iter()
            .filter(|path| !covered_by(&metadata, path))
            .map(|path| path.as_str())
            .collect();
        assert!(
            missing.is_empty(),
            "deserializable domain settings without field metadata:\n{}",
            missing.join("\n")
        );
    }

    #[test]
    fn adapter_capability_settings_are_registered() {
        assert!(SECTIONS.entries.iter().any(|section| {
            section.name == "adapter"
                && section
                    .fields
                    .iter()
                    .any(|field| field.path == "capabilities.measurements")
        }));
    }

    // Spec: docs/specs/cli.md#configuration-schema-completeness
    #[test]
    fn every_domain_setting_is_declared_in_the_registry() {
        let declared = registry_declarations();
        let typed = typed_setting_paths();
        let missing: Vec<&str> = typed
            .iter()
            .filter(|path| !covered_by(&declared, path))
            .map(|path| path.as_str())
            .collect();
        assert!(
            missing.is_empty(),
            "deserializable domain settings missing from config/harness-knobs.json:\n{}",
            missing.join("\n")
        );
    }

    // Every registered section publishes FieldMetadata, so this walk covers
    // every domain that declares a setting. A section registered later with an
    // empty `fields` slice declares no settings and is intentionally absent
    // from the walk, not silently skipped here.
    #[test]
    fn every_domain_field_is_declared_in_the_registry() {
        let registry: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../config/harness-knobs.json"))
                .expect("registry parses");
        let mut declared = std::collections::BTreeSet::new();
        for section in registry.as_object().expect("registry object").values() {
            let Some(path) = section.get("path").and_then(|value| value.as_str()) else {
                continue;
            };
            match section.get("settings").and_then(|value| value.as_object()) {
                Some(settings) => {
                    for key in settings.keys() {
                        declared.insert(format!("{path}.{key}"));
                    }
                }
                None => {
                    // A section without `settings` declares its whole path.
                    declared.insert(path.to_owned());
                }
            }
        }
        let missing: Vec<String> = SECTIONS
            .entries
            .iter()
            .flat_map(|section| {
                section
                    .fields
                    .iter()
                    .map(move |field| format!("domains.{}.{}", section.name, field.path))
            })
            .filter(|key| !declared.contains(key))
            .collect();
        assert!(
            missing.is_empty(),
            "domain fields missing from config/harness-knobs.json:\n{}",
            missing.join("\n")
        );
    }

    // Registry entries which name an editable scalar or collection must pass
    // through the same single-setting editor used by `config set`.
    #[test]
    fn documented_settable_settings_are_accepted_by_the_config_editor() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        let current = provenant_config::read_with_domains(&roots, &SECTIONS).unwrap();
        let schema = provenant_config::schema(&current, &SECTIONS, String::new()).unwrap();
        let registry: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../config/harness-knobs.json")).unwrap();
        let mut names = std::collections::BTreeSet::new();
        names.extend(registry["knobs"].as_object().unwrap().keys().cloned());
        for section in registry.as_object().unwrap().values() {
            if let (Some(path), Some(settings)) = (
                section.get("path").and_then(|v| v.as_str()),
                section.get("settings").and_then(|v| v.as_object()),
            ) {
                names.extend(settings.keys().map(|key| format!("{path}.{key}")));
            }
        }
        let concrete = |path: &str| {
            path.split('.')
                .map(|segment| {
                    if segment.starts_with('{') && segment.ends_with('}') {
                        "probe"
                    } else {
                        segment
                    }
                })
                .collect::<Vec<_>>()
                .join(".")
        };
        let matches = |pattern: &str, name: &str| {
            pattern
                .split('.')
                .zip(name.split('.'))
                .all(|(a, b)| a == b || (a.starts_with('{') && a.ends_with('}')))
                && pattern.split('.').count() == name.split('.').count()
        };
        let mut failures = Vec::new();
        for name in names {
            let Some(field) = schema
                .fields
                .iter()
                .find(|field| matches(&field.path, &name))
            else {
                continue;
            };
            let name = concrete(&name);
            let value = if field.value.is_null() || field.kind == "table" {
                match field.kind {
                    "bool" => json!(false),
                    "int" | "fraction" => json!(field.min.unwrap_or(1).max(1)),
                    "float" => json!(1.0),
                    "array" | "list" | "string_list" | "census_ignore_list" => json!([]),
                    "table" => json!({"dependencies": "independent"}),
                    "enum" => json!(field.values.first().cloned().unwrap_or_default()),
                    "string" if name == "domains.routing.model_policy.defaults.result.fallback" => {
                        json!("codex/gpt-6-luna")
                    }
                    _ => json!("probe"),
                }
            } else {
                field.value.clone()
            };
            let text = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            let mut document = toml_edit::DocumentMut::new();
            if let Err(error) = provenant_config::apply_edit(
                provenant_config::KnobEdit::Set {
                    name: &name,
                    value: &text,
                },
                &mut document,
                &current,
                &SECTIONS,
            ) {
                failures.push(format!("{name}: {error}"));
            }
        }
        assert!(
            failures.is_empty(),
            "documented settings rejected by config set:\n{}",
            failures.join("\n")
        );
        let edited = edit(
            &roots,
            json!({"domains.routing.opencode_go.min_monthly_allowance_usd": 42}),
        )
        .unwrap();
        assert_eq!(
            edited
                .config
                .domains
                .routing
                .opencode_go
                .min_monthly_allowance_usd,
            42
        );
    }

    // Medium: actual config loader and editor, with no tracker or providers.
    #[test]
    fn steward_host_config_is_opt_in_and_validates_cadence() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        let config = provenant_config::read_with_domains(&roots, &SECTIONS).unwrap();
        assert!(config.domains.steward.repositories.is_empty());
        let edited = edit(
            &roots,
            json!({
                "domains.steward.repositories.tracker.directory": "/checkout",
                "domains.steward.repositories.tracker.cadence_seconds": 3600,
            }),
        )
        .unwrap();
        assert_eq!(
            edited.config.domains.steward.repositories["tracker"].cadence_seconds,
            3600
        );
        for patch in [
            json!({"domains.steward.repositories.tracker.cadence_seconds":0}),
            json!({"domains.steward.repositories.tracker.directory":"relative"}),
        ] {
            assert!(edit(&roots, patch).is_err());
        }
    }

    struct Resolver;
    impl PathResolver for Resolver {
        fn resolve_existing_ancestor(&self, path: &Path) -> std::io::Result<std::path::PathBuf> {
            Ok(path.into())
        }
    }
    fn roots(temp: &tempfile::TempDir) -> Roots {
        let mut inputs =
            provenant_core::RootInputs::new(temp.path().join("home"), temp.path().join("checkout"));
        inputs.state_dir = Some(temp.path().join("state"));
        inputs.resolve(&Resolver).unwrap()
    }
    fn edit(
        roots: &Roots,
        patch: serde_json::Value,
    ) -> Result<provenant_config::Edited<Domains>, provenant_config::ConfigError> {
        provenant_config::edit_config(
            roots,
            &SECTIONS,
            &provenant_config::EditOptions::new("test"),
            |document, current| provenant_config::apply_patch(&patch, document, current, &SECTIONS),
        )
    }

    #[test]
    fn wait_head_settings_show_host_and_project_sources() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        std::fs::create_dir_all(roots.state.as_path()).unwrap();
        let edited = edit(
            &roots,
            json!({
                "domains.wait.pr_head_policy": "follow_latest",
                "domains.wait.pr_head_source": "forge",
                "domains.wait.pr_head_unpinned": "refuse",
                "domains.wait.projects.demo.pr_head_policy": "pinned",
            }),
        )
        .unwrap();
        let current = provenant_config::read_with_domains(&roots, &SECTIONS).unwrap();
        let schema = provenant_config::schema(&current, &SECTIONS, String::new()).unwrap();
        let field = |path: &str| {
            schema
                .fields
                .iter()
                .find(|field| field.path == path)
                .unwrap()
        };
        for path in [
            "domains.wait.pr_head_policy",
            "domains.wait.pr_head_source",
            "domains.wait.pr_head_unpinned",
        ] {
            assert_eq!(field(path).source, provenant_config::Layer::Host, "{path}");
        }
        let effective = edited.config.domains.wait.effective_pr_head(Some("demo"));
        assert_eq!(
            effective.policy,
            provenant_records::subject::SubjectPolicy::Pinned,
            "a project row beats the host value"
        );
        assert_eq!(
            effective.policy_key,
            "domains.wait.projects.demo.pr_head_policy"
        );
        assert!(
            matches!(
                edited.config.origins.get(&effective.policy_key),
                Some(provenant_config::Origin::User { .. })
            ),
            "the source names the project row's file"
        );
    }

    #[test]
    fn login_warning_default_and_override_report_their_origins() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        std::fs::create_dir_all(roots.state.as_path()).unwrap();
        let default = provenant_config::read_with_domains(&roots, &SECTIONS).unwrap();
        assert_eq!(
            default.domains.quota.login_expiry_warning_seconds,
            10 * 24 * 60 * 60
        );
        assert!(matches!(
            default.origins["domains.quota.login_expiry_warning_seconds"],
            provenant_config::Origin::Compiled { .. }
        ));
        std::fs::write(
            roots.state.as_path().join("config.toml"),
            "schema_version = 1\n[domains.quota]\nlogin_expiry_warning_seconds = 90\n",
        )
        .unwrap();
        let configured = provenant_config::read_with_domains(&roots, &SECTIONS).unwrap();
        assert_eq!(configured.domains.quota.login_expiry_warning_seconds, 90);
        assert!(matches!(
            configured.origins["domains.quota.login_expiry_warning_seconds"],
            provenant_config::Origin::User { .. }
        ));
    }

    // Small: each owner-declared enumeration against its runtime type.
    #[test]
    fn every_declared_enum_value_is_one_the_runtime_accepts() {
        let declared = provenant_config::declared_enums(&SECTIONS);
        let schema_refusal = |errors: &[String]| errors.iter().any(|e| e.ends_with(": schema"));
        let mut typed = Vec::new();
        for entry in &declared {
            let path = entry
                .path
                .split('.')
                .map(|part| if part.starts_with('{') { "probe" } else { part })
                .collect::<Vec<_>>()
                .join(".");
            // A keyed row whose other fields are required cannot hold one
            // field alone; its shape, not this value, refuses the probe.
            if schema_refusal(&provenant_config::probe_field(
                &SECTIONS,
                &path,
                &json!(null),
            )) {
                continue;
            }
            for value in entry.values {
                let errors = provenant_config::probe_field(&SECTIONS, &path, &json!(value));
                assert!(
                    !schema_refusal(&errors),
                    "{} refuses declared {value}: {errors:?}",
                    entry.path
                );
            }
            // A value outside the declaration shows the probe reaches a typed
            // field. Optional host policy resolves its network at launch, so
            // this holds per owner rather than for every field.
            if schema_refusal(&provenant_config::probe_field(
                &SECTIONS,
                &path,
                &json!("undeclared-value"),
            )) {
                typed.push(entry.path.as_str());
            }
            if let Some(default) = &entry.default {
                assert!(
                    entry
                        .values
                        .iter()
                        .any(|value| default.as_str() == Some(*value)),
                    "{} defaults outside its values",
                    entry.path
                );
            }
        }
        for owner in ["gc.", "domains."] {
            assert!(typed.iter().any(|path| path.starts_with(owner)), "{owner}");
        }
    }

    #[test]
    fn schema_reports_real_domain_bounds_enums_and_keyed_shapes() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        let (config, revision) = provenant_config::show(&roots, &SECTIONS).unwrap();
        let schema = provenant_config::schema(&config, &SECTIONS, revision).unwrap();
        let field = |path: &str| {
            schema
                .fields
                .iter()
                .find(|field| field.path == path)
                .unwrap()
        };
        let parallel = field("domains.quota.max_parallel");
        assert_eq!(
            (parallel.kind, parallel.min, parallel.max),
            ("int", Some(1), Some(16))
        );
        let headline = field("domains.quota.display.headline");
        assert_eq!(headline.kind, "enum");
        assert_eq!(headline.values, ["auto", "5h", "weekly"]);
        let history = field("domains.quota.history_max_bytes");
        assert_eq!(
            (history.kind, history.min, history.max, &history.default),
            ("int", Some(65_536), Some(134_217_728), &json!(4_194_304))
        );
        let wait = field("domains.wait.timeout_seconds");
        assert_eq!(
            (wait.min, wait.max, &wait.default),
            (Some(1), Some(u32::MAX as i64), &json!(300))
        );
        let max_targets = field("domains.wait.max_targets");
        assert_eq!(
            (max_targets.min, max_targets.max, &max_targets.default),
            (Some(1), Some(1024), &json!(64))
        );
        let pr_complete = field("domains.wait.pr_complete_timeout_seconds");
        assert_eq!(
            (pr_complete.min, pr_complete.max, &pr_complete.default),
            (Some(1), Some(u32::MAX as i64), &json!(3600))
        );
        let pr_read = field("domains.wait.pr_read_timeout_seconds");
        assert_eq!(
            (pr_read.min, pr_read.max, &pr_read.default),
            (Some(1), Some(600), &json!(60))
        );
        let grace = field("domains.wait.actions_grace_seconds");
        assert_eq!(
            (grace.min, grace.max, &grace.default),
            (Some(0), Some(600), &json!(60))
        );
        let pr_head_policy = field("domains.wait.pr_head_policy");
        assert_eq!(
            (pr_head_policy.kind, &pr_head_policy.default),
            ("enum", &json!("pinned"))
        );
        let pr_head_source = field("domains.wait.pr_head_source");
        assert_eq!(
            (pr_head_source.kind, &pr_head_source.default),
            ("enum", &json!("auto"))
        );
        let pr_head_unpinned = field("domains.wait.pr_head_unpinned");
        assert_eq!(
            (pr_head_unpinned.kind, &pr_head_unpinned.default),
            ("enum", &json!("first_sample"))
        );
        for path in [
            "domains.wait.projects.{project}.pr_head_policy",
            "domains.wait.projects.{project}.pr_head_source",
            "domains.wait.projects.{project}.pr_head_unpinned",
        ] {
            assert_eq!(field(path).kind, "enum");
        }
        let adapter_samples = field("domains.adapter.capabilities.measurement_samples");
        assert_eq!(adapter_samples.kind, "int");
        assert_eq!(
            (adapter_samples.min, adapter_samples.max),
            (Some(1), Some(2000))
        );
        let idle = field("gc.idle");
        assert_eq!(
            (idle.kind, idle.min, idle.max, &idle.default),
            ("string", None, None, &json!("6h"))
        );
        let graph_retention = field("gc.graph_checkpoint_days");
        assert_eq!(graph_retention.source, provenant_config::Layer::Default);
        assert_eq!(
            (
                graph_retention.kind,
                graph_retention.min,
                graph_retention.max,
                &graph_retention.default
            ),
            ("int", Some(1), Some(3650), &json!(90))
        );
        assert!(
            schema.fields.iter().any(
                |field| field.path == "domains.quota.polling_intervals.{adapter}.timer_seconds"
            )
        );
        assert!(
            schema
                .fields
                .iter()
                .any(|field| field.path == "gc.projects.{project}.foreign_worktrees")
        );
    }

    #[test]
    fn calibration_entry_is_created_by_one_patch() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        let edited = edit(
            &roots,
            json!({
                "domains.quota.calibration.codex.five_hour": 40,
                "domains.quota.calibration.codex.expires": "2030-01-01T00:00:00Z",
            }),
        )
        .unwrap();
        assert_eq!(
            edited.config.domains.quota.calibration["codex"].five_hour,
            Some(40)
        );
        let (config, revision) = provenant_config::show(&roots, &SECTIONS).unwrap();
        let schema = provenant_config::schema(&config, &SECTIONS, revision).unwrap();
        assert!(schema.fields.iter().any(|field| {
            field.path == "domains.quota.calibration.codex.five_hour"
                && (field.kind, field.min, field.max) == ("int", Some(0), Some(100))
        }));
    }

    #[test]
    fn mixed_valid_invalid_domain_patch_writes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        let first = edit(&roots, json!({"domains.quota.max_parallel": 4})).unwrap();
        assert_eq!(first.config.domains.quota.max_parallel, 4);
        let path = roots.state.as_path().join("config.toml");
        let before = std::fs::read_to_string(&path).unwrap();
        let entries = provenant_config::history(&roots, None, 10).unwrap().len();
        let error = edit(
            &roots,
            json!({"domains.quota.max_parallel": 8, "domains.quota.display.headline": "invalid"}),
        )
        .err()
        .unwrap();
        assert!(
            matches!(
                error,
                provenant_config::ConfigError::Domain { .. }
                    | provenant_config::ConfigError::Schema { .. }
            ),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(
            provenant_config::history(&roots, None, 10).unwrap().len(),
            entries
        );
        let edited = edit(&roots, json!({"domains.quota.history_max_bytes": 131_072})).unwrap();
        assert_eq!(edited.config.domains.quota.history_max_bytes, 131_072);
        let edited = edit(
            &roots,
            json!({"domains.quota.polling_intervals.claude.timer_seconds": 17}),
        )
        .unwrap();
        assert_eq!(
            edited.config.domains.quota.polling_intervals["claude"].timer_seconds,
            Some(17)
        );
    }

    #[test]
    fn retired_cloud_keys_warn_and_do_not_refuse_the_file() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        let text = "schema_version = 1\n[providers.codex.cloud]\ntransport = 'x'\ncommand = ['y']\n[domains.lanes.cloud_targets.main]\nid = 'z'\n[projects.demo]\ncloud_target = 'main'\n";
        let config = provenant_config::load_with_domains(
            &roots,
            Some(std::io::Cursor::new(text.as_bytes())),
            &SECTIONS,
        )
        .unwrap();
        assert!(
            config
                .warnings
                .iter()
                .all(|warning| warning.rule == "unknown_key"),
            "{:?}",
            config.warnings
        );
        for line in [2, 5, 7] {
            assert!(
                config.warnings.iter().any(|warning| warning.line == line),
                "no warning at line {line}: {:?}",
                config.warnings
            );
        }
    }

    #[test]
    fn lanes_user_skills_defaults_to_discover_and_supports_project_overrides() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);

        // Default value is discover.
        let (config, revision) = provenant_config::show(&roots, &SECTIONS).unwrap();
        let schema = provenant_config::schema(&config, &SECTIONS, revision).unwrap();
        let field = schema
            .fields
            .iter()
            .find(|field| field.path == "domains.lanes.user_skills")
            .unwrap();
        assert_eq!(field.default, json!("discover"));
        assert_eq!(field.source, provenant_config::Layer::Default);
        assert_eq!(field.values, ["discover", "off"]);
        assert_eq!(config.domains.lanes.user_skills, UserSkillsMode::Discover);
        assert_eq!(
            config.domains.lanes.user_skills_for(None),
            UserSkillsMode::Discover
        );
        assert_eq!(
            config.domains.lanes.user_skills_for(Some("proj-a")),
            UserSkillsMode::Discover
        );

        // Can be switched to "off".
        let edited = edit(&roots, json!({"domains.lanes.user_skills": "off"})).unwrap();
        assert_eq!(edited.config.domains.lanes.user_skills, UserSkillsMode::Off);
        assert_eq!(
            edited.config.domains.lanes.user_skills_for(None),
            UserSkillsMode::Off
        );

        assert!(matches!(
            edited.config.origins.get("domains.lanes.user_skills"),
            Some(provenant_config::Origin::User { .. })
        ));
        // Project override overrides host default.
        let edited = edit(
            &roots,
            json!({
                "domains.lanes.user_skills": "off",
                "domains.lanes.projects.my-proj.user_skills": "discover",
            }),
        )
        .unwrap();
        assert_eq!(edited.config.domains.lanes.user_skills, UserSkillsMode::Off);
        assert_eq!(
            edited.config.domains.lanes.user_skills_for(Some("my-proj")),
            UserSkillsMode::Discover
        );
        assert_eq!(
            edited
                .config
                .domains
                .lanes
                .user_skills_for(Some("other-proj")),
            UserSkillsMode::Off
        );
    }

    #[test]
    fn project_paths_and_skill_stage_bound_have_defaults_and_user_origins() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        let (config, _) = provenant_config::show(&roots, &SECTIONS).unwrap();
        assert_eq!(config.domains.lanes.skill_stage_max_bytes, 16 * 1024 * 1024);
        assert!(ProjectLanesConfig::default().shared_paths.is_empty());
        assert!(ProjectLanesConfig::default().read_paths.is_empty());
        assert!(ProjectLanesConfig::default().grants.is_empty());
        assert!(ProjectLanesConfig::default().exec_roots.is_empty());
        let edited = edit(
            &roots,
            json!({
                "domains.lanes.projects.example.shared_paths": ["shared/locks", "~/locks"],
                "domains.lanes.projects.example.read_paths": ["host-scripts"],
                "domains.lanes.projects.example.grants": ["postgres"],
                "domains.lanes.projects.example.exec_roots": ["vendor-tools"],
                "domains.lanes.skill_stage_max_bytes": 1024,
            }),
        )
        .unwrap();
        let project = &edited.config.domains.lanes.projects["example"];
        assert_eq!(
            project.shared_paths,
            [PathBuf::from("shared/locks"), PathBuf::from("~/locks")]
        );
        assert_eq!(project.read_paths, [PathBuf::from("host-scripts")]);
        assert_eq!(project.exec_roots, [PathBuf::from("vendor-tools")]);
        assert_eq!(project.grants, ["postgres"]);
        assert_eq!(edited.config.domains.lanes.skill_stage_max_bytes, 1024);
        for key in [
            "domains.lanes.projects.example.shared_paths",
            "domains.lanes.projects.example.read_paths",
            "domains.lanes.projects.example.grants",
            "domains.lanes.projects.example.exec_roots",
            "domains.lanes.skill_stage_max_bytes",
        ] {
            assert!(matches!(
                edited.config.origins.get(key),
                Some(provenant_config::Origin::User { .. })
            ));
        }
    }
    #[test]
    fn landing_settings_defaults_and_validation() {
        let mut settings = PrSettings::default();
        assert_eq!(settings.land.strategy, Strategy::Batch);
        assert_eq!(settings.land.batch_size, 8);
        assert_eq!(settings.land.batch_wait_seconds, 0);
        assert_eq!(settings.land.gate.checks, ["ci-status"]);
        assert_eq!(settings.land.publish, Publication::Auto);
        assert!(!settings.land.post_merge.revert_forward);
        assert!(settings.validate().is_empty());
        assert!(valid_candidate_ref_prefix("queue-"));
        assert!(!valid_candidate_ref_prefix("land/../"));
        assert!(!valid_candidate_ref_prefix("land//"));
        settings.land.batch_size = 0;
        settings.land.pr_ci.mode = PrCiMode::OptIn;
        settings.land.gate.kind = GateKind::Commands;
        let errors = settings.validate();
        for field in ["land.batch_size", "land.pr_ci.label", "land.gate.commands"] {
            assert!(errors.iter().any(|error| error.field == field));
        }
    }

    #[test]
    fn landing_partial_overrides_load_and_reject_invalid_ranges() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        let edited = edit(
            &roots,
            json!({
                "domains.pr.land.projects.demo.batch_size": 3,
                "domains.pr.land.projects.demo.gate.timeout_seconds": 42,
                "domains.pr.land.tiers.high.publish": "rest_ordered"
            }),
        )
        .unwrap();
        let land = &edited.config.domains.pr.land;
        assert_eq!(land.projects["demo"].batch_size, Some(3));
        assert_eq!(
            land.projects["demo"].gate.as_ref().unwrap().timeout_seconds,
            Some(42)
        );
        assert_eq!(land.tiers["high"].publish, Some(Publication::RestOrdered));
        let mut settings = PrSettings::default();
        settings.land.projects.insert(
            "demo".into(),
            LandOverride {
                batch_size: Some(0),
                ..LandOverride::default()
            },
        );
        assert!(
            settings
                .validate()
                .iter()
                .any(|error| error.field == "land.projects.demo.batch_size")
        );
    }

    #[test]
    fn landing_settings_round_trip_and_origins() {
        let temp = tempfile::tempdir().unwrap();
        let roots = roots(&temp);
        let (config, _) = provenant_config::show(&roots, &SECTIONS).unwrap();
        assert_eq!(config.domains.pr.land, LandSettings::default());
        let edited = edit(
            &roots,
            json!({
                "domains.pr.land.strategy": "direct",
                "domains.pr.land.batch_size": 4,
                "domains.pr.land.gate.checks": ["test"],
            }),
        )
        .unwrap();
        assert_eq!(edited.config.domains.pr.land.strategy, Strategy::Direct);
        assert_eq!(edited.config.domains.pr.land.gate.checks, ["test"]);
        assert!(matches!(
            edited.config.origins.get("domains.pr.land.batch_size"),
            Some(provenant_config::Origin::User { .. })
        ));
    }
}
