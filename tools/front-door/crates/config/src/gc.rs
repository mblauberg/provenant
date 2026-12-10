//! Lane cache collection settings shared by the CLI and scheduled agent.
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

/// Retention policy routing. Owners alone interpret eligibility and remove bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionTrigger {
    Custody,
    Gc,
    Pressure,
    FullGc,
    Settlement,
    MergeObservation,
    Install,
    Append,
    Never,
}

/// Whether the current owner has declared the conditions for removing a class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionEligibility {
    Declared,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ByteObservation {
    Measured {
        bytes: u64,
    },
    /// Observed bytes cover only part of the class or are best-effort.
    Partial {
        bytes: u64,
    },
    Unknown,
}

/// A retention operation which could not observe or remove its named path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionIssue {
    pub path: PathBuf,
    pub operation: String,
    pub cause: String,
}

/// A GC byte observation with explicit completeness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionBytes {
    pub class: RetentionKind,
    pub observation: ByteObservation,
}

/// Owning subsystem, rather than an unchecked source path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionOwner {
    Confinement,
    Telemetry,
    FabricStore,
    Run,
    Workflow,
    FabricRuntime,
    Install,
    Cli,
    Config,
}

#[derive(Clone, Copy, Debug)]
pub struct RetentionClass {
    pub class: RetentionKind,
    pub owner: RetentionOwner,
    pub adapter: RetentionAdapter,
    pub eligibility: RetentionEligibility,
    pub eligibility_detail: &'static str,
    /// Effective schema paths; keyed maps use the schema's placeholder.
    pub settings: &'static [&'static str],
    pub triggers: &'static [RetentionTrigger],
}

const GC: &[RetentionTrigger] = &[RetentionTrigger::Gc, RetentionTrigger::Pressure];
const GC_AGE: &[RetentionTrigger] = &[RetentionTrigger::Gc];
const FULL_GC: &[RetentionTrigger] = &[RetentionTrigger::FullGc];
const GC_SETTLEMENT: &[RetentionTrigger] = &[
    RetentionTrigger::Gc,
    RetentionTrigger::Pressure,
    RetentionTrigger::Settlement,
];
const GC_SETTLEMENT_MERGE: &[RetentionTrigger] = &[
    RetentionTrigger::Gc,
    RetentionTrigger::Pressure,
    RetentionTrigger::Settlement,
    RetentionTrigger::MergeObservation,
];
const INSTALL: &[RetentionTrigger] = &[RetentionTrigger::Install];
const APPEND: &[RetentionTrigger] = &[RetentionTrigger::Append];
const NEVER: &[RetentionTrigger] = &[RetentionTrigger::Never];

macro_rules! retention_classes {
    ($($kind:ident => {
        owner: $owner:ident,
        adapter: $adapter:ident,
        eligibility: $eligibility:ident,
        detail: $detail:literal,
        settings: [$($setting:literal),* $(,)?],
        triggers: $triggers:ident
    }),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum RetentionKind { $($kind),+ }

        /// Required operations are generated from the declaration, with no default
        /// implementation that could silently skip a newly added class.
        pub trait RetentionCollector {
            type Error;
            $(fn $adapter(&mut self) -> Result<(), Self::Error>;)+
        }
        pub trait RetentionMeasurements {
            $(fn $adapter(&self) -> ByteObservation;)+
        }
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum RetentionAdapter { $($kind),+ }
        impl RetentionAdapter {
            pub const fn kind(self) -> RetentionKind {
                match self { $(Self::$kind => RetentionKind::$kind),+ }
            }
            pub fn collect<C: RetentionCollector>(self, context: &mut C) -> Result<(), C::Error> {
                match self { $(Self::$kind => context.$adapter()),+ }
            }
            pub fn measure<M: RetentionMeasurements>(self, context: &M) -> ByteObservation {
                match self { $(Self::$kind => context.$adapter()),+ }
            }
        }

        /// The single declaration of every retained byte class, owner and effective policy.
        pub const RETENTION_CLASSES: &[RetentionClass] = &[
            $(RetentionClass {
                class: RetentionKind::$kind,
                owner: RetentionOwner::$owner,
                adapter: RetentionAdapter::$kind,
                eligibility: RetentionEligibility::$eligibility,
                eligibility_detail: $detail,
                settings: &[$($setting),*],
                triggers: $triggers,
            }),+
        ];
    };
}

retention_classes! {
    LaneCargoCaches => {
        owner: Confinement,
        adapter: lane_cargo_caches,
        eligibility: Declared,
        detail: "legacy cache left before lane builds were removed; verified owner and free writer custody",
        settings: ["gc.idle", "lanes.cargo_cache_max"],
        triggers: GC_SETTLEMENT
    },
    ObservationLedgers => {
        owner: Telemetry,
        adapter: observation_ledgers,
        eligibility: Declared,
        detail: "permanent attempt evidence",
        settings: [],
        triggers: NEVER
    },
    RetirementRecords => {
        owner: FabricStore,
        adapter: retirement_records,
        eligibility: Declared,
        detail: "durable retirement intent and step outcomes for audit and recovery",
        settings: [],
        triggers: NEVER
    },
    RefGenerationSequences => {
        owner: Confinement,
        adapter: ref_generation_sequences,
        eligibility: Declared,
        detail: "permanent repository ref generation high-water marks",
        settings: [],
        triggers: NEVER
    },
    Staging => {
        owner: Cli,
        adapter: staging,
        eligibility: Declared,
        detail: "free ingest/install item lock and idle age",
        settings: ["gc.idle"],
        triggers: GC
    },
    AttemptScratch => {
        owner: Run,
        adapter: attempt_scratch,
        eligibility: Declared,
        detail: "released, unreserved attempt; finished work, unowned idle lifetime, over-cap scratch or unreadable record past the grace; a launched writer's private Git the host may lack is kept",
        settings: ["gc.idle", "gc.attempt_scratch_max", "gc.scratch_grace"],
        triggers: GC
    },
    ProviderState => {
        owner: Run,
        adapter: provider_state,
        eligibility: Declared,
        detail: "terminal; free publication/writer custody; no retained private Git",
        settings: ["retention.provider_state_days", "retention.logs_days"],
        triggers: GC_AGE
    },
    ChairLogs => {
        owner: Workflow,
        adapter: chair_logs,
        eligibility: Declared,
        detail: "owner transaction after replay horizon",
        settings: ["retention.chair_log_days", "retention.chair_log_replay_days", "retention.chair_log_entries", "retention.chair_log_bytes"],
        triggers: FULL_GC
    },
    BuildDirectories => {
        owner: Run,
        adapter: build_directories,
        eligibility: Declared,
        detail: "GC boundary and free Cargo profile locks",
        settings: ["lanes.cargo_cache_max", "domains.fabric.lanes.build_dir_grace_seconds", "gc.free_floor"],
        triggers: GC
    },
    GitWorktrees => {
        owner: Confinement,
        adapter: git_worktrees,
        eligibility: Declared,
        detail: "free custody and census; clean Git; subsumed tip or idle retirement",
        settings: ["gc.idle", "gc.projects.{project}.regenerable", "gc.projects.{project}.keep", "gc.projects.{project}.foreign_worktrees", "gc.projects.{project}.integration_branches", "gc.projects.{project}.keep_paths", "gc.projects.{project}.remote_branches", "gc.projects.{project}.remote_min_tip_age_days"],
        triggers: GC_SETTLEMENT_MERGE
    },
    QuotaHistory => {
        owner: Cli,
        adapter: quota_history,
        eligibility: Declared,
        detail: "whole-line append and atomic rotation",
        settings: [],
        triggers: APPEND
    },
    Usage => {
        owner: Telemetry,
        adapter: usage,
        eligibility: Declared,
        detail: "whole-line append and atomic rotation",
        settings: [],
        triggers: APPEND
    },
    GraphCheckpoints => {
        owner: FabricRuntime,
        adapter: graph_checkpoints,
        eligibility: Declared,
        detail: "terminal checkpoint older than configured retention; stale open graphs are offered for stop",
        settings: ["gc.graph_checkpoint_days", "gc.stale_graph_age"],
        triggers: FULL_GC
    },
    ManagedReleases => {
        owner: Install,
        adapter: managed_releases,
        eligibility: Declared,
        detail: "inactive managed release not in use",
        settings: [],
        triggers: INSTALL
    },
    PayloadCap => {
        owner: Run,
        adapter: payload_cap,
        eligibility: Declared,
        detail: "unpinned payload above the configured cap",
        settings: ["retention.payload_cap_bytes"],
        triggers: GC
    },
    PortReceipts => {
        owner: Config,
        adapter: port_receipts,
        eligibility: Declared,
        detail: "admission: terminal attempt and proven release; other commands: declared receipt lifetime",
        settings: [],
        triggers: GC_AGE
    },
    DiscardArchives => {
        owner: Confinement,
        adapter: discard_archives,
        eligibility: Declared,
        detail: "published discard archive older than the configured recovery window",
        settings: ["gc.discard_archive_retention"],
        triggers: GC
    },
}

/// The reclaim phase: classes whose bytes a low-disk pass exists to free. A
/// scheduled pass runs them first, whatever its saved cursor, so no scan or ref
/// retirement can spend the budget before bytes are reclaimed. Every other
/// class is rolling: the cursor resumes it after the reclaim phase.
pub const RECLAIM_PHASE: &[RetentionKind] = &[RetentionKind::AttemptScratch];

impl RetentionClass {
    pub fn is_reclaim(&self) -> bool {
        RECLAIM_PHASE.contains(&self.class)
    }
}

/// One scheduler for retention adapters. Full GC includes regular GC classes;
/// Pressure collection runs only explicitly pressure-safe adapters; it never ages
/// provider state or full-only history and checkpoints. Never ages custody fences.
/// The reclaim phase comes first, then the rolling classes in registry order.
pub fn retention_schedule(
    trigger: RetentionTrigger,
) -> impl Iterator<Item = &'static RetentionClass> {
    let scheduled = move |class: &&'static RetentionClass| {
        class.triggers.contains(&trigger)
            || (trigger == RetentionTrigger::FullGc
                && class.triggers.contains(&RetentionTrigger::Gc))
    };
    RETENTION_CLASSES
        .iter()
        .filter(move |class| scheduled(class) && class.is_reclaim())
        .chain(
            RETENTION_CLASSES
                .iter()
                .filter(move |class| scheduled(class) && !class.is_reclaim()),
        )
}

/// What a pass runs, given the class its saved cursor stopped in. The reclaim
/// phase always runs; a rolling class runs from the saved class on. A saved class
/// this trigger does not schedule resumes at the next scheduled class after it in
/// registry order, so a cursor saved by one trigger carries to another. Nothing
/// saved, a saved reclaim class, an unknown name or `complete` (the previous cycle
/// finished) restarts the rolling classes.
pub fn resume_schedule(
    schedule: &[&'static RetentionClass],
    saved: Option<&str>,
) -> Vec<&'static RetentionClass> {
    let order = |kind: RetentionKind| RETENTION_CLASSES.iter().position(|c| c.class == kind);
    let named = |name: &str| {
        RETENTION_CLASSES
            .iter()
            .position(|c| format!("{:?}", c.class) == name)
    };
    let saved_order = saved
        .and_then(named)
        .filter(|&at| !RETENTION_CLASSES[at].is_reclaim());
    let rolling_from = |class: &RetentionClass| match (saved, saved_order) {
        (_, Some(at)) => order(class.class) >= Some(at),
        _ => true,
    };
    schedule
        .iter()
        .copied()
        .filter(|class| class.is_reclaim() || rolling_from(class))
        .collect()
}

/// Kernel pressure level at which new lanes wait. The memory floor is advisory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressureThreshold {
    Warning,
    #[default]
    Critical,
    Never,
}
impl MemoryPressureThreshold {
    pub fn diagnostic_value(self) -> provenant_records::diagnostic::PressureThreshold {
        match self {
            Self::Warning => provenant_records::diagnostic::PressureThreshold::Warning,
            Self::Critical => provenant_records::diagnostic::PressureThreshold::Critical,
            Self::Never => provenant_records::diagnostic::PressureThreshold::Never,
        }
    }

    pub fn defers(self, pressure: provenant_os::sys::resources::MemoryPressure) -> bool {
        use provenant_os::sys::resources::MemoryPressure;
        matches!(
            (self, pressure),
            (
                Self::Warning,
                MemoryPressure::Warning | MemoryPressure::Critical
            ) | (Self::Critical, MemoryPressure::Critical)
        )
    }
}

/// Host-wide build limits, read independently by admission guardians.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LaneBuildSettings {
    /// Milliseconds between starts of the same class; zero unless configured.
    pub start_spacing_ms: Option<u64>,
    /// Kernel pressure threshold for admission; Critical unless set.
    pub memory_pressure_threshold: Option<MemoryPressureThreshold>,
    /// Most lanes of any class live at once across the host.
    #[serde(default, deserialize_with = "deserialize_auto")]
    pub max_lanes: Option<u64>,
    /// Most lanes of any class live at once for one project.
    #[serde(default, deserialize_with = "deserialize_auto")]
    pub max_project_lanes: Option<u64>,
    /// Most writer lanes live at once across the host.
    #[serde(default, deserialize_with = "deserialize_auto")]
    pub max_writer_lanes: Option<u64>,
    /// Most writer lanes live at once for one project.
    #[serde(default, deserialize_with = "deserialize_auto")]
    pub max_project_writer_lanes: Option<u64>,
    /// First port of the range split into per-writer-lane blocks.
    #[serde(default, deserialize_with = "deserialize_auto")]
    pub lane_port_base: Option<u64>,
    /// Ports in each writer lane's block.
    #[serde(default, deserialize_with = "deserialize_auto")]
    pub lane_port_block: Option<u64>,
    /// Blocks in the range; 0 turns port allocation off.
    #[serde(default, deserialize_with = "deserialize_auto")]
    pub lane_port_blocks: Option<u64>,
    /// Allow dependency downloads and source updates in the host Cargo home.
    pub cargo_source_writes: Option<bool>,
    /// Seconds after its newest write during which a profile directory is
    /// never removed, even with its Cargo locks free: test and run binaries
    /// execute after Cargo drops its locks, and Cargo may be opening its lock
    /// files. Only recent writes are protected: a binary that runs longer than the
    /// grace without writing is unprotected unless a Cargo lock is held. 15
    /// minutes unless set.
    pub build_dir_grace_seconds: Option<u64>,
}

/// Longest configurable gap between lane starts: ten minutes.
pub const MAX_START_SPACING_MS: u64 = 600_000;
/// Default lane port space: 64 blocks of 16 ports from 30000, below the
/// ephemeral ranges of macOS and Linux and one block per possible writer lane.
pub const DEFAULT_LANE_PORT_BASE: u64 = 30000;
pub const DEFAULT_LANE_PORT_BLOCK: u64 = 16;
pub const DEFAULT_LANE_PORT_BLOCKS: u64 = 64;
/// Hard ceilings on the configurable lane caps.
pub const WRITER_LANES_CEILING: u64 = 64;
pub const PROJECT_WRITER_LANES_CEILING: u64 = 32;
/// Recency grace for managed Cargo targets, including legacy lane build
/// output, when `build_dir_grace_seconds` is unset.
pub const DEFAULT_BUILD_DIR_GRACE_SECONDS: u64 = 15 * 60;
/// The asset's -1 sentinel selects the host-dependent default.
pub fn deserialize_auto<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    use serde::de::Error;
    let value = Option::<i64>::deserialize(deserializer)?;
    match value {
        None | Some(-1) => Ok(None),
        Some(value) => u64::try_from(value).map(Some).map_err(D::Error::custom),
    }
}
impl LaneBuildSettings {
    /// Resolve the threshold through its family's single declaration, so the
    /// value and its source cannot disagree about which layer won.
    fn resolved_memory_pressure(&self) -> provenant_records::Sourced<MemoryPressureThreshold> {
        use provenant_records::diagnostic::PRESSURE_PRECEDENCE;
        use provenant_records::{Layer, Source, Sourced, warn_ignored};
        let host = self.memory_pressure_threshold.map(|value| Sourced {
            value,
            source: Source {
                layer: Layer::Host,
                origin: None,
            },
        });
        let resolved =
            PRESSURE_PRECEDENCE.merge_over_default(MemoryPressureThreshold::default(), host);
        warn_ignored(&resolved.ignored, "memory pressure threshold");
        resolved.winner
    }

    pub fn memory_pressure_threshold(&self) -> MemoryPressureThreshold {
        self.resolved_memory_pressure().value
    }

    pub fn memory_pressure_source(&self) -> provenant_records::diagnostic::Layer {
        self.resolved_memory_pressure().source.layer
    }
    pub fn read(state: &Path) -> std::io::Result<Self> {
        crate::loader::read_settings(state, "domains.fabric.lanes", |settings: &Self| {
            if settings.invalid_keys().is_empty() {
                Ok(())
            } else {
                Err("invalid_value")
            }
        })
    }
    /// Out-of-range setting names, checked when configuration loads. Admission
    /// never re-validates them: it clamps through the accessors below.
    pub fn invalid_keys(&self) -> Vec<&'static str> {
        let mut invalid = Vec::new();
        let in_range = |value: Option<u64>, max: u64| value.is_none_or(|n| (1..=max).contains(&n));
        if self
            .start_spacing_ms
            .is_some_and(|spacing| spacing > MAX_START_SPACING_MS)
        {
            invalid.push("start_spacing_ms");
        }
        if !in_range(self.max_lanes, WRITER_LANES_CEILING) {
            invalid.push("max_lanes");
        }
        if !in_range(self.max_project_lanes, PROJECT_WRITER_LANES_CEILING)
            || self
                .max_project_lanes
                .is_some_and(|project| project > self.total_lanes())
        {
            invalid.push("max_project_lanes");
        }
        if !in_range(self.max_writer_lanes, WRITER_LANES_CEILING) {
            invalid.push("max_writer_lanes");
        }
        if !in_range(self.max_project_writer_lanes, PROJECT_WRITER_LANES_CEILING)
            || self
                .max_project_writer_lanes
                .is_some_and(|project| project > self.writer_lanes())
        {
            invalid.push("max_project_writer_lanes");
        }
        if self
            .lane_port_base
            .is_some_and(|n| !(1024..=65535).contains(&n))
        {
            invalid.push("lane_port_base");
        }
        if !in_range(self.lane_port_block, 1024) {
            invalid.push("lane_port_block");
        }
        if self.lane_port_blocks.is_some_and(|n| n > 1024) {
            invalid.push("lane_port_blocks");
        }
        if self.lane_port_blocks() > 0
            && !invalid.contains(&"lane_port_base")
            && !invalid.contains(&"lane_port_block")
            && !invalid.contains(&"lane_port_blocks")
            && self.lane_port_base_value() + self.lane_port_block_size() * self.lane_port_blocks()
                > 65536
        {
            invalid.push("lane_port_blocks");
        }
        invalid
    }
    pub fn lane_port_base_value(&self) -> u64 {
        self.lane_port_base.unwrap_or(DEFAULT_LANE_PORT_BASE)
    }
    pub fn lane_port_block_size(&self) -> u64 {
        self.lane_port_block.unwrap_or(DEFAULT_LANE_PORT_BLOCK)
    }
    pub fn lane_port_blocks(&self) -> u64 {
        self.lane_port_blocks.unwrap_or(DEFAULT_LANE_PORT_BLOCKS)
    }
    pub fn build_dir_grace_seconds(&self) -> u64 {
        self.build_dir_grace_seconds
            .unwrap_or(DEFAULT_BUILD_DIR_GRACE_SECONDS)
    }
    /// The automatic build limit for a host with `cores` and `total_bytes`.
    /// A 10-core 16 GiB host with the default 2 jobs gets 2.
    pub fn automatic_builds(cores: u64, jobs: u64, total_bytes: u64) -> u64 {
        let by_cpu = cores / jobs.max(1);
        let by_memory = total_bytes / (6 * 1024_u64.pow(3));
        by_cpu.min(by_memory).clamp(1, 64)
    }

    pub(crate) fn automatic_build_limit(&self, total_bytes: u64) -> u64 {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
        Self::automatic_builds(cores, self.jobs(), total_bytes)
    }
    /// Unconfigured caps are disabled. Explicit settings retain their bounds.
    pub fn total_lanes(&self) -> u64 {
        self.max_lanes
            .map(|limit| limit.clamp(1, WRITER_LANES_CEILING))
            .unwrap_or(u64::MAX)
    }

    pub fn project_total_lanes(&self) -> u64 {
        self.max_project_lanes
            .map(|limit| limit.clamp(1, PROJECT_WRITER_LANES_CEILING))
            .unwrap_or(u64::MAX)
            .min(self.total_lanes())
    }

    pub fn writer_lanes(&self) -> u64 {
        self.max_writer_lanes
            .map(|limit| limit.clamp(1, WRITER_LANES_CEILING))
            .unwrap_or(u64::MAX)
    }
    /// An unset project cap adds no limit beyond the host cap.
    pub fn project_writer_lanes(&self) -> u64 {
        self.max_project_writer_lanes
            .map(|limit| limit.clamp(1, PROJECT_WRITER_LANES_CEILING))
            .unwrap_or(u64::MAX)
            .min(self.writer_lanes())
    }

    pub fn jobs(&self) -> u64 {
        std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 2) as u64)
    }
}

/// Longest configurable store busy timeout, in milliseconds.
pub const STORE_BUSY_TIMEOUT_CEILING_MS: u64 = 600_000;

/// Host-wide store contention settings, read once when a command starts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoreSettings {
    /// Milliseconds a store waits for a contended lock before it reports
    /// contention. Zero fails fast; 30 seconds unless set.
    pub store_busy_timeout_ms: Option<u64>,
}
impl StoreSettings {
    pub fn read(state: &Path) -> std::io::Result<Self> {
        crate::loader::read_settings(state, "domains.fabric.limits", |settings: &Self| {
            if settings
                .store_busy_timeout_ms
                .is_some_and(|ms| ms > STORE_BUSY_TIMEOUT_CEILING_MS)
            {
                Err("invalid_value")
            } else {
                Ok(())
            }
        })
    }
    /// The configured wait, or `None` for the store's compiled default.
    pub fn busy_timeout(&self) -> Option<std::time::Duration> {
        self.store_busy_timeout_ms
            .map(std::time::Duration::from_millis)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GcSettings {
    pub schedule: bool,
    pub idle: String,
    /// Maximum wall time for one host-wide collection pass.
    pub sweep_budget: String,
    /// Age after which a paused/pending graph with landed work is offered for stop.
    pub stale_graph_age: String,
    pub graph_checkpoint_days: u64,
    pub discard_archive_retention: String,
    /// Age after which a private Cargo target no build has used is collected.
    pub cargo_target_idle: String,
    /// Per-attempt scratch size above which a settled attempt's scratch is
    /// collectible without waiting out `idle`. Zero disables the cap.
    pub attempt_scratch_max: String,
    /// Bounded grace after an unreadable, invalid or custody-unproven run
    /// record before its scratch becomes collectible. The grace starts at the
    /// scratch tree's newest write, so a live writer keeps its own lifetime.
    /// Zero collects as soon as the record cannot prove custody.
    pub scratch_grace: String,
    /// Wall time allowed for a read-only GC preview before it reports that the
    /// remaining attempts need an applied pass. Distinct from `sweep_budget`,
    /// which bounds an applied collection.
    pub preview_budget: String,
    /// Fraction of measured free space above which attempt scratch raises a
    /// `check` warning. `0` disables the warning.
    pub scratch_warning_share: f64,
    pub free_floor: Option<String>,
    /// Only this small critical threshold may stop new builds; free_floor warns.
    pub critical_free: Option<String>,
    pub alert_below: Option<String>,
    pub projects: BTreeMap<String, ProjectGcSettings>,
}

impl Default for GcSettings {
    fn default() -> Self {
        Self {
            schedule: true,
            idle: "6h".into(),
            sweep_budget: "5m".into(),
            stale_graph_age: "1d".into(),
            graph_checkpoint_days: 90,
            discard_archive_retention: "14d".into(),
            cargo_target_idle: "30d".into(),
            attempt_scratch_max: "2G".into(),
            scratch_grace: "1d".into(),
            preview_budget: "1s".into(),
            scratch_warning_share: 0.25,
            free_floor: None,
            critical_free: None,
            alert_below: None,
            projects: BTreeMap::new(),
        }
    }
}

/// Resolved once by the host and shared by dispatch and new builds.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct DiskLimits {
    pub free_floor: u64,
    pub free_floor_source: provenant_records::diagnostic::Layer,
    pub critical_free: u64,
    pub critical_free_source: provenant_records::diagnostic::Layer,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskLevel {
    Ready,
    Warning,
    Critical,
}
impl DiskLimits {
    pub fn level(&self, free: u64) -> DiskLevel {
        if free < self.critical_free {
            DiskLevel::Critical
        } else if free < self.free_floor {
            DiskLevel::Warning
        } else {
            DiskLevel::Ready
        }
    }
    pub fn detail(&self, free: u64) -> String {
        format!(
            "{free} bytes available; gc.free_floor is {} bytes (source: {}); gc.critical_free is {} bytes (source: {})",
            self.free_floor,
            self.free_floor_source.description(),
            self.critical_free,
            self.critical_free_source.description()
        )
    }
}

/// Policy rule that decides measured free space below `gc.critical_free`.
pub const DISK_FLOOR: &str = "DISK_FLOOR";

/// The disk thresholds plus the effective [`DISK_FLOOR`] strength and the
/// layer that set it: everything a dispatch, admission or new-build decision
/// needs. Built by the host and serialised unchanged into the build shim, so
/// every consumer takes the same decision.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct DiskGate {
    pub limits: DiskLimits,
    pub strength: provenant_records::policy::Strength,
    pub source: provenant_records::Layer,
}
impl DiskGate {
    pub fn new(limits: DiskLimits, policy: &provenant_records::policy::Policy) -> Self {
        let rule = policy.rule(DISK_FLOOR);
        Self {
            limits,
            strength: rule.rule.strength,
            source: rule.source.layer,
        }
    }

    /// The one deciding point for measured low space. Below `gc.free_floor`
    /// it warns and proceeds; below `gc.critical_free` the declared
    /// `DISK_FLOOR` rule decides (warn by default; `refuse` or `off` when
    /// configured). Every message names the figures, their sources and the
    /// remedy. A failure to write a record is an integrity error elsewhere,
    /// never this decision.
    pub fn decide(&self, free: u64) -> provenant_records::policy::Effect {
        use provenant_records::policy::{Effect, Facts, Policy};
        use provenant_records::warning::{DISK_FLOOR_LOW, Warning};
        let level = self.limits.level(free);
        let detail = format!(
            "{}; next: run `provenant gc --free-floor {}B`",
            self.limits.detail(free),
            self.limits.free_floor
        );
        match level {
            DiskLevel::Ready => Effect::Proceed,
            DiskLevel::Warning => Effect::Warn(Box::new(Warning::new(
                DISK_FLOOR_LOW,
                detail,
                provenant_records::warning::detected_source(DISK_FLOOR_LOW),
            ))),
            DiskLevel::Critical => {
                let mut policy = Policy::default();
                policy.overlay(
                    &BTreeMap::from([(DISK_FLOOR.to_owned(), self.strength)]),
                    self.source,
                );
                policy.check(DISK_FLOOR, Facts::violation(detail))
            }
        }
    }
}

impl GcSettings {
    /// Resolve the idle-only retention age, expressed in seconds.
    pub fn idle_seconds(&self) -> Result<u64, &'static str> {
        parse_gc_idle_duration(&self.idle)
    }

    /// Resolve the bounded duration for one host-wide sweep.
    pub fn sweep_budget_seconds(&self) -> Result<u64, &'static str> {
        parse_gc_idle_duration(&self.sweep_budget)
    }

    /// Resolve the retention duration for discard archives, expressed in seconds.
    pub fn discard_archive_retention_seconds(&self) -> Result<u64, &'static str> {
        parse_gc_idle_duration(&self.discard_archive_retention)
    }

    /// Age after which an unused managed Cargo target is collected, in seconds.
    pub fn cargo_target_idle_seconds(&self) -> Result<u64, &'static str> {
        parse_gc_idle_duration(&self.cargo_target_idle)
    }

    /// Size above which a settled attempt's scratch becomes collectible before
    /// `gc.idle`; zero disables the cap.
    pub fn attempt_scratch_max_bytes(&self) -> Result<u64, &'static str> {
        parse_cache_size(&self.attempt_scratch_max)
    }

    /// Bounded grace for unreadable or custody-unproven scratch, in seconds.
    pub fn scratch_grace_seconds(&self) -> Result<u64, &'static str> {
        parse_gc_idle_duration(&self.scratch_grace)
    }

    /// Wall time allowed for one read-only preview, in seconds.
    pub fn preview_budget_seconds(&self) -> Result<u64, &'static str> {
        parse_gc_idle_duration(&self.preview_budget)
    }

    /// Effective fraction of free space that triggers a scratch warning.
    pub fn scratch_warning_share_value(&self) -> f64 {
        if self.scratch_warning_share.is_finite() {
            self.scratch_warning_share.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Age after which gc offers to stop a stale graph, in seconds.
    pub fn stale_graph_age_seconds(&self) -> Result<u64, &'static str> {
        parse_gc_idle_duration(&self.stale_graph_age)
    }

    pub fn disk_limits(&self, state: &Path) -> std::io::Result<DiskLimits> {
        use provenant_records::diagnostic::Layer;
        Ok(DiskLimits {
            free_floor: self.free_floor_bytes(state)?,
            free_floor_source: if self.free_floor.is_some() {
                Layer::Host
            } else {
                Layer::Default
            },
            critical_free: self
                .critical_free
                .as_deref()
                .map(parse_cache_size)
                .transpose()
                .map_err(std::io::Error::other)?
                .unwrap_or(2 * 1024_u64.pow(3)),
            critical_free_source: if self.critical_free.is_some() {
                Layer::Host
            } else {
                Layer::Default
            },
        })
    }

    /// Resolve a project's explicit settings, or its language-specific default.
    pub fn project_settings(&self, project: &str, root: &Path) -> ProjectGcSettings {
        self.projects.get(project).cloned().unwrap_or_else(|| {
            let mut settings = ProjectGcSettings::default();
            if root.join("Cargo.toml").is_file() {
                settings.regenerable.push("target".into());
            }
            settings
        })
    }

    /// Read the owning section without resolving unrelated domain settings.
    /// Invalid optional settings warn and fall back to compiled defaults.
    pub fn read(state: &Path) -> std::io::Result<Self> {
        crate::loader::read_settings(state, "gc", Self::validate)
    }

    /// The configured floor, or 1% of the state volume capped at 5 GiB.
    /// Installation can render before the state directory has been created.
    pub fn free_floor_bytes(&self, state: &Path) -> std::io::Result<u64> {
        if let Some(size) = &self.free_floor {
            return parse_cache_size(size).map_err(std::io::Error::other);
        }
        let mut path = state;
        loop {
            match provenant_os::fs::Directory::open_anchor(path) {
                Ok(volume) => return Ok(default_free_floor(volume.total_bytes()?)),
                Err(error) if error.is_not_found() => {
                    path = path.parent().ok_or_else(|| std::io::Error::other(error))?;
                }
                Err(error) => return Err(std::io::Error::other(error)),
            }
        }
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        self.idle_seconds()?;
        self.sweep_budget_seconds()?;
        self.discard_archive_retention_seconds()?;
        self.cargo_target_idle_seconds()?;
        self.attempt_scratch_max_bytes()?;
        self.scratch_grace_seconds()?;
        self.preview_budget_seconds()?;
        if !self.scratch_warning_share.is_finite()
            || !(0.0..=1.0).contains(&self.scratch_warning_share)
        {
            return Err("scratch_warning_share_range");
        }
        self.stale_graph_age_seconds()?;
        if !(1..=3650).contains(&self.graph_checkpoint_days) {
            return Err("graph_checkpoint_days_range");
        }
        if let Some(size) = &self.free_floor {
            parse_cache_size(size)?;
        }
        if let Some(size) = &self.critical_free {
            parse_cache_size(size)?;
        }
        if let Some(size) = &self.alert_below {
            parse_cache_size(size)?;
        }
        for project in self.projects.values() {
            project.validate()?;
        }
        Ok(())
    }
}

/// Parse a GC age duration. Unsuffixed numbers are seconds; supported suffixes
/// are s, m, h, d and w. Zero is valid for an immediate idle-age cutoff.
pub fn parse_gc_idle_duration(text: &str) -> Result<u64, &'static str> {
    let (digits, multiplier) = match text.as_bytes().last() {
        Some(b's') => (&text[..text.len() - 1], 1_u64),
        Some(b'm') => (&text[..text.len() - 1], 60),
        Some(b'h') => (&text[..text.len() - 1], 3_600),
        Some(b'd') => (&text[..text.len() - 1], 86_400),
        Some(b'w') => (&text[..text.len() - 1], 604_800),
        _ => (text, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("invalid_gc_idle_duration");
    }
    let seconds = digits
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(multiplier))
        .filter(|seconds| *seconds <= i64::MAX as u64)
        .ok_or("invalid_gc_idle_duration")?;
    Ok(seconds)
}

fn default_free_floor(total_bytes: u64) -> u64 {
    (total_bytes / 100).min(5 * 1024_u64.pow(3))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectGcSettings {
    pub regenerable: Vec<String>,
    pub keep: Vec<String>,
    pub foreign_worktrees: ForeignWorktrees,
    pub integration_branches: Vec<String>,
    pub keep_paths: Vec<String>,
    pub remote_branches: RemoteBranches,
    pub remote_min_tip_age_days: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForeignWorktrees {
    Keep,
    #[default]
    Collect,
}
impl ForeignWorktrees {
    /// The configuration spellings. Schema metadata and the generated
    /// reference read this one declaration; a schema test deserialises each.
    pub const NAMES: [&'static str; 2] = ["keep", "collect"];
}

/// Remote deletion is independent of local preservation evidence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteBranches {
    Never,
    #[default]
    Managed,
}
impl RemoteBranches {
    /// The configuration spellings, declared once like [`ForeignWorktrees::NAMES`].
    pub const NAMES: [&'static str; 2] = ["never", "managed"];
}

impl Default for ProjectGcSettings {
    fn default() -> Self {
        Self {
            regenerable: Vec::new(),
            keep: Vec::new(),
            foreign_worktrees: ForeignWorktrees::Collect,
            integration_branches: Vec::new(),
            keep_paths: Vec::new(),
            remote_branches: RemoteBranches::Managed,
            remote_min_tip_age_days: None,
        }
    }
}

impl ProjectGcSettings {
    pub fn remote_min_tip_age_days(&self) -> u64 {
        self.remote_min_tip_age_days.unwrap_or(1)
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.remote_min_tip_age_days.is_some_and(|days| days > 3650) {
            return Err("remote_min_tip_age_days_range");
        }
        let worktree_roots = crate::PortTable::builtin().worktree_layout.roots;
        for name in &self.regenerable {
            let path = Path::new(name);
            if !safe_relative(name)
                || path.components().count() != 1
                || name == ".git"
                || worktree_roots.iter().any(|root| root.starts_with(path))
            {
                return Err("regenerable_directory_name");
            }
        }
        if self.keep.iter().any(|path| !safe_relative(path)) {
            return Err("gc_keep_relative_path");
        }
        Ok(())
    }
}

fn safe_relative(text: &str) -> bool {
    !text.is_empty()
        && !text.contains('\0')
        && Path::new(text)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// Whole binary sizes; an unsuffixed number is GiB, as is `G` or `GiB`.
pub fn parse_cache_size(text: &str) -> Result<u64, &'static str> {
    let split = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let multiplier = match unit.to_ascii_lowercase().as_str() {
        "b" => 1,
        "k" | "kib" => 1024,
        "m" | "mib" => 1024_u64.pow(2),
        "" | "g" | "gib" => 1024_u64.pow(3),
        "t" | "tib" => 1024_u64.pow(4),
        _ => return Err("invalid_cache_size"),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(multiplier))
        .ok_or("invalid_cache_size")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEDULED: [RetentionTrigger; 3] = [
        RetentionTrigger::Gc,
        RetentionTrigger::Pressure,
        RetentionTrigger::FullGc,
    ];

    fn schedule(trigger: RetentionTrigger) -> Vec<&'static RetentionClass> {
        retention_schedule(trigger).collect()
    }

    fn names(classes: &[&RetentionClass]) -> Vec<RetentionKind> {
        classes.iter().map(|class| class.class).collect()
    }

    // Spec: docs/specs/disk.md#bounded-sweeps
    #[test]
    fn reclaim_phase_is_scheduled_before_every_rolling_class() {
        for kind in RECLAIM_PHASE {
            let class = RETENTION_CLASSES.iter().find(|c| c.class == *kind).unwrap();
            for trigger in SCHEDULED {
                assert!(
                    retention_schedule(trigger).any(|c| c.class == *kind),
                    "{kind:?} must run on {trigger:?}"
                );
            }
            assert!(class.is_reclaim());
        }
        for trigger in SCHEDULED {
            let classes = schedule(trigger);
            let reclaim = classes.iter().take_while(|c| c.is_reclaim()).count();
            assert!(reclaim > 0, "{trigger:?}");
            assert!(
                classes[reclaim..].iter().all(|c| !c.is_reclaim()),
                "{trigger:?} lists a reclaim class after a rolling one"
            );
            let registry: Vec<_> = RETENTION_CLASSES
                .iter()
                .filter(|c| !c.is_reclaim() && classes.iter().any(|s| s.class == c.class))
                .map(|c| c.class)
                .collect();
            assert_eq!(names(&classes[reclaim..]), registry, "{trigger:?}");
        }
    }

    // Spec: docs/specs/disk.md#bounded-sweeps
    #[test]
    fn a_saved_cursor_never_skips_the_reclaim_phase() {
        let saved = RETENTION_CLASSES
            .iter()
            .map(|c| Some(format!("{:?}", c.class)))
            .chain([None, Some("complete".into()), Some("Renamed".into())]);
        for saved in saved {
            for trigger in SCHEDULED {
                let full = schedule(trigger);
                let run = resume_schedule(&full, saved.as_deref());
                let reclaim = full.iter().filter(|c| c.is_reclaim()).count();
                assert_eq!(
                    names(&run[..reclaim]),
                    names(&full[..reclaim]),
                    "{saved:?} on {trigger:?} skipped the reclaim phase"
                );
                let rolling = names(&run[reclaim..]);
                let expected = names(&full[reclaim..]);
                assert!(
                    expected.ends_with(&rolling),
                    "{saved:?} on {trigger:?} must resume a suffix of the rolling classes"
                );
            }
        }
    }

    // Spec: docs/specs/disk.md#bounded-sweeps
    #[test]
    fn a_saved_class_resumes_across_triggers_at_the_next_scheduled_class() {
        for trigger in SCHEDULED {
            let full = schedule(trigger);
            let rolling: Vec<&RetentionClass> =
                full.iter().copied().filter(|c| !c.is_reclaim()).collect();
            for (at, class) in RETENTION_CLASSES.iter().enumerate() {
                if class.is_reclaim() {
                    continue;
                }
                let run = resume_schedule(&full, Some(&format!("{:?}", class.class)));
                let after: Vec<&RetentionClass> =
                    run.iter().copied().filter(|c| !c.is_reclaim()).collect();
                let expected: Vec<&RetentionClass> = rolling
                    .iter()
                    .copied()
                    .filter(|c| {
                        RETENTION_CLASSES
                            .iter()
                            .position(|r| r.class == c.class)
                            .unwrap()
                            >= at
                    })
                    .collect();
                assert_eq!(
                    names(&after),
                    names(&expected),
                    "{:?} on {trigger:?}",
                    class.class
                );
            }
        }
        // A cursor saved by a pressure pass in a class only full GC schedules
        // still resumes after it, not at the top.
        let pressure = schedule(RetentionTrigger::Pressure);
        let only_full = RETENTION_CLASSES
            .iter()
            .rfind(|c| !c.is_reclaim() && !pressure.iter().any(|p| p.class == c.class))
            .unwrap();
        let run = resume_schedule(&pressure, Some(&format!("{:?}", only_full.class)));
        let order = |k: RetentionKind| RETENTION_CLASSES.iter().position(|c| c.class == k).unwrap();
        assert!(
            run.iter()
                .filter(|c| !c.is_reclaim())
                .all(|c| order(c.class) > order(only_full.class))
        );
    }

    #[test]
    fn gc_idle_duration_accepts_zero_and_units_without_overflow() {
        for (input, expected) in [
            ("0", 0),
            ("6h", 21_600),
            ("14d", 1_209_600),
            ("2w", 1_209_600),
        ] {
            assert_eq!(super::parse_gc_idle_duration(input), Ok(expected));
        }
        for input in ["", "-1", "1x", "18446744073709551615w"] {
            assert!(super::parse_gc_idle_duration(input).is_err(), "{input}");
        }
    }

    // Spec: docs/specs/disk.md#bounded-sweeps
    #[test]
    fn sweep_budget_uses_duration_units_and_allows_immediate_checkpoint() {
        let mut settings = super::GcSettings::default();
        assert_eq!(settings.sweep_budget_seconds(), Ok(300));
        settings.sweep_budget = "2m".into();
        assert_eq!(settings.sweep_budget_seconds(), Ok(120));
        assert_eq!(settings.validate(), Ok(()));
        settings.sweep_budget = "0".into();
        assert_eq!(settings.sweep_budget_seconds(), Ok(0));
        assert_eq!(settings.validate(), Ok(()));
    }

    #[test]
    fn attempt_scratch_cap_uses_size_units_and_rejects_bad_values() {
        let mut settings = super::GcSettings::default();
        assert_eq!(
            settings.attempt_scratch_max_bytes(),
            Ok(2 * 1024_u64.pow(3))
        );
        assert_eq!(settings.validate(), Ok(()));
        settings.attempt_scratch_max = "512M".into();
        assert_eq!(
            settings.attempt_scratch_max_bytes(),
            Ok(512 * 1024_u64.pow(2))
        );
        assert_eq!(settings.validate(), Ok(()));
        settings.attempt_scratch_max = "0".into();
        assert_eq!(settings.attempt_scratch_max_bytes(), Ok(0));
        settings.attempt_scratch_max = "bogus".into();
        assert_eq!(
            settings.attempt_scratch_max_bytes(),
            Err("invalid_cache_size")
        );
        assert_eq!(settings.validate(), Err("invalid_cache_size"));
    }

    #[test]
    // Spec: docs/specs/disk.md#bounded-sweeps
    fn scratch_grace_preview_budget_and_warning_share_are_configurable() {
        let mut settings = super::GcSettings::default();
        assert_eq!(settings.scratch_grace_seconds(), Ok(86_400));
        assert_eq!(settings.preview_budget_seconds(), Ok(1));
        assert_eq!(settings.scratch_warning_share_value(), 0.25);
        assert_eq!(settings.validate(), Ok(()));
        settings.scratch_grace = "0".into();
        settings.preview_budget = "5s".into();
        settings.scratch_warning_share = 0.5;
        assert_eq!(settings.scratch_grace_seconds(), Ok(0));
        assert_eq!(settings.preview_budget_seconds(), Ok(5));
        assert_eq!(settings.scratch_warning_share_value(), 0.5);
        assert_eq!(settings.validate(), Ok(()));
        for bad in ["", "1x", "18446744073709551615w"] {
            settings.scratch_grace = bad.into();
            assert_eq!(
                settings.validate(),
                Err("invalid_gc_idle_duration"),
                "{bad}"
            );
            settings.scratch_grace = "1d".into();
            settings.preview_budget = bad.into();
            assert_eq!(
                settings.validate(),
                Err("invalid_gc_idle_duration"),
                "{bad}"
            );
            settings.preview_budget = "1s".into();
        }
        for share in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            settings.scratch_warning_share = share;
            assert_eq!(settings.validate(), Err("scratch_warning_share_range"));
        }
        settings.scratch_warning_share = 0.0;
        assert_eq!(settings.validate(), Ok(()));
    }

    #[test]
    fn retention_registry_rows_round_trip_to_declared_kinds() {
        use super::*;
        for class in RETENTION_CLASSES {
            let encoded = serde_json::to_vec(&class.eligibility).unwrap();
            let decoded: RetentionEligibility = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, class.eligibility);
            let encoded = serde_json::to_vec(&class.class).unwrap();
            let decoded: RetentionKind = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, class.class);
            assert!(!class.eligibility_detail.is_empty());
            assert_eq!(class.adapter.kind(), class.class);
            let bytes = RetentionBytes {
                class: class.class,
                observation: ByteObservation::Measured { bytes: 0 },
            };
            let encoded = serde_json::to_vec(&bytes).unwrap();
            let decoded: RetentionBytes = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, bytes);
        }
        for observation in [
            ByteObservation::Measured { bytes: 17 },
            ByteObservation::Partial { bytes: 19 },
            ByteObservation::Unknown,
        ] {
            let encoded = serde_json::to_vec(&observation).unwrap();
            let decoded: ByteObservation = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, observation);
        }
    }

    #[test]
    fn start_spacing_above_the_ceiling_is_invalid() {
        let spacing = |ms| super::LaneBuildSettings {
            start_spacing_ms: Some(ms),
            ..Default::default()
        };
        assert!(
            spacing(super::MAX_START_SPACING_MS)
                .invalid_keys()
                .is_empty()
        );
        assert_eq!(
            spacing(super::MAX_START_SPACING_MS + 1).invalid_keys(),
            ["start_spacing_ms"]
        );
    }

    #[test]
    fn direct_settings_reads_recover_invalid_optional_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join("config.toml"),
            "schema_version=1\n[gc]\nidle='invalid'\nschedule=false\nfuture_option=true\n[domains.fabric.lanes]\nmax_lanes=-2\nmemory_pressure_threshold='unknown'\n",
        )?;
        let gc = super::GcSettings::read(temp.path())?;
        assert_eq!(gc.idle, super::GcSettings::default().idle);
        assert!(!gc.schedule);
        let lanes = super::LaneBuildSettings::read(temp.path())?;
        assert_eq!(lanes.max_lanes, None);
        assert_eq!(
            lanes.memory_pressure_threshold(),
            super::MemoryPressureThreshold::Critical
        );
        assert!(lanes.invalid_keys().is_empty());
        Ok(())
    }

    #[test]
    fn store_settings_read_the_busy_timeout_and_drop_an_out_of_range_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        assert_eq!(
            super::StoreSettings::read(temp.path())?.busy_timeout(),
            None
        );
        for (text, expected) in [
            ("store_busy_timeout_ms=250\nbody_bytes=1", Some(250)),
            ("store_busy_timeout_ms=0", Some(0)),
            ("store_busy_timeout_ms=600001", None),
            ("store_busy_timeout_ms='soon'", None),
        ] {
            std::fs::write(
                temp.path().join("config.toml"),
                format!("schema_version=1\n[domains.fabric.limits]\n{text}\n"),
            )?;
            assert_eq!(
                super::StoreSettings::read(temp.path())?.busy_timeout(),
                expected.map(std::time::Duration::from_millis),
                "{text}"
            );
        }
        Ok(())
    }

    #[test]
    fn direct_settings_reads_keep_syntax_size_and_version_errors_hard()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        for invalid in [
            "schema_version=2",
            "schema_version=1\n[gc",
            "schema_version='1'",
        ] {
            std::fs::write(temp.path().join("config.toml"), invalid)?;
            assert!(super::GcSettings::read(temp.path()).is_err());
            assert!(super::LaneBuildSettings::read(temp.path()).is_err());
        }
        std::fs::write(
            temp.path().join("config.toml"),
            " ".repeat(provenant_records::Limits::CONFIG.max_bytes as usize + 1),
        )?;
        assert!(super::GcSettings::read(temp.path()).is_err());
        assert!(super::LaneBuildSettings::read(temp.path()).is_err());
        Ok(())
    }

    #[test]
    fn direct_settings_reads_isolate_quoted_keys_and_invalid_project_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join("config.toml"),
            "schema_version=1\n[gc]\nschedule=false\n\"future.option\"=true\n[gc.projects.good]\nkeep=['cache']\n[gc.projects.bad]\nkeep=['../outside']\n",
        )?;
        let settings = super::GcSettings::read(temp.path())?;
        assert!(!settings.schedule);
        assert_eq!(settings.projects["good"].keep, ["cache"]);
        assert!(
            settings
                .projects
                .get("bad")
                .is_none_or(|row| row.keep.is_empty())
        );
        Ok(())
    }

    #[test]
    fn direct_settings_reads_preserve_siblings_of_nested_quoted_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join("config.toml"),
            "schema_version=1\n[gc]\nschedule=false\n[gc.projects.'bad.row']\nfuture=true\n[gc.projects.good]\nkeep=['cache']\n",
        )?;
        let settings = super::GcSettings::read(temp.path())?;
        assert!(!settings.schedule);
        assert_eq!(settings.projects["good"].keep, ["cache"]);
        Ok(())
    }

    #[test]
    fn foreign_collection_requires_the_explicit_merged_clean_value() {
        let defaults: super::ProjectGcSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.foreign_worktrees, super::ForeignWorktrees::Collect);
        let opted: super::ProjectGcSettings =
            serde_json::from_str(r#"{"foreign_worktrees":"collect"}"#).unwrap();
        assert_eq!(opted.foreign_worktrees, super::ForeignWorktrees::Collect);
        assert!(
            serde_json::from_str::<super::ProjectGcSettings>(r#"{"foreign_worktrees":"all"}"#)
                .is_err()
        );
    }

    #[test]
    fn gc_project_defaults_cargo_output_only_without_an_override()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut settings = super::GcSettings::default();
        assert!(
            settings
                .project_settings("p", root.path())
                .regenerable
                .is_empty()
        );
        std::fs::write(root.path().join("Cargo.toml"), "[workspace]\n")?;
        assert_eq!(
            settings.project_settings("p", root.path()).regenerable,
            ["target"]
        );
        settings.projects.insert(
            "p".into(),
            super::ProjectGcSettings {
                regenerable: vec!["build".into()],
                ..Default::default()
            },
        );
        assert_eq!(
            settings.project_settings("p", root.path()).regenerable,
            ["build"]
        );
        settings.projects.get_mut("p").unwrap().regenerable.clear();
        assert!(
            settings
                .project_settings("p", root.path())
                .regenerable
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn cache_sizes_accept_binary_suffixes_and_plain_gib_and_refuse_overflow() {
        for size in ["20", "20G", "20GiB", "20gib"] {
            assert_eq!(super::parse_cache_size(size), Ok(20 * 1024_u64.pow(3)));
        }
        assert_eq!(super::parse_cache_size("512M"), Ok(512 * 1024_u64.pow(2)));
        for size in ["-1", "1.5G", "20GB", "", "G", "18446744073709551615G"] {
            assert!(super::parse_cache_size(size).is_err());
        }
    }
}

#[cfg(test)]
mod build_tests {
    use super::LaneBuildSettings;
    #[test]
    fn memory_pressure_accepts_host_policy() {
        use provenant_os::sys::resources::MemoryPressure;
        use provenant_records::diagnostic::Layer;
        assert_eq!(
            LaneBuildSettings::default().memory_pressure_source(),
            Layer::Default
        );
        let defaults: LaneBuildSettings =
            toml_edit::de::from_str("memory_pressure_threshold = 'critical'").unwrap();
        assert_eq!(defaults.memory_pressure_source(), Layer::Host);
        assert!(
            !defaults
                .memory_pressure_threshold()
                .defers(MemoryPressure::Warning)
        );
        assert!(
            defaults
                .memory_pressure_threshold()
                .defers(MemoryPressure::Critical)
        );
        let warning: LaneBuildSettings =
            toml_edit::de::from_str("memory_pressure_threshold = 'warning'").unwrap();
        assert!(
            warning
                .memory_pressure_threshold()
                .defers(MemoryPressure::Warning)
        );
        assert!(
            !warning
                .memory_pressure_threshold()
                .defers(MemoryPressure::Normal)
        );
        let never: LaneBuildSettings =
            toml_edit::de::from_str("memory_pressure_threshold = 'never'").unwrap();
        assert!(
            !never
                .memory_pressure_threshold()
                .defers(MemoryPressure::Critical)
        );
        assert!(
            toml_edit::de::from_str::<LaneBuildSettings>("memory_pressure_threshold = 'invalid'")
                .is_err()
        );
    }
    #[test]
    fn automatic_and_invalid_lane_values() {
        let automatic: LaneBuildSettings = toml_edit::de::from_str("max_lanes = -1").unwrap();
        assert_eq!(automatic, LaneBuildSettings::default());
        let invalid: LaneBuildSettings = toml_edit::de::from_str("max_lanes = 65").unwrap();
        assert_eq!(invalid.invalid_keys(), ["max_lanes"]);
        assert!(toml_edit::de::from_str::<LaneBuildSettings>("max_lanes = -2").is_err());
    }
    #[test]
    fn lane_port_space_defaults_validates_and_can_be_switched_off() {
        let defaults = LaneBuildSettings::default();
        assert!(defaults.invalid_keys().is_empty());
        assert!(
            defaults.lane_port_base_value()
                + defaults.lane_port_block_size() * defaults.lane_port_blocks()
                <= u16::MAX as u64 + 1
        );
        let off: LaneBuildSettings = toml_edit::de::from_str("lane_port_blocks = 0").unwrap();
        assert!(off.invalid_keys().is_empty());
        assert_eq!(off.lane_port_blocks(), 0);
        let low: LaneBuildSettings = toml_edit::de::from_str("lane_port_base = 80").unwrap();
        assert_eq!(low.invalid_keys(), ["lane_port_base"]);
        let past_the_end: LaneBuildSettings =
            toml_edit::de::from_str("lane_port_base = 65000\nlane_port_block = 64").unwrap();
        assert_eq!(past_the_end.invalid_keys(), ["lane_port_blocks"]);
        let huge: LaneBuildSettings =
            toml_edit::de::from_str("lane_port_block = 1025\nlane_port_blocks = 1025").unwrap();
        assert!(huge.invalid_keys().contains(&"lane_port_block"));
        assert!(huge.invalid_keys().contains(&"lane_port_blocks"));
        let overflow: LaneBuildSettings =
            toml_edit::de::from_str("lane_port_block = 9223372036854775807").unwrap();
        assert_eq!(overflow.invalid_keys(), ["lane_port_block"]);
    }
    #[test]
    fn writer_caps_and_wait_validate_and_default() {
        let defaults = LaneBuildSettings::default();
        assert!(defaults.invalid_keys().is_empty());
        assert_eq!(defaults.writer_lanes(), u64::MAX);
        assert_eq!(defaults.project_writer_lanes(), u64::MAX);
        assert_eq!(defaults.start_spacing_ms.unwrap_or(0), 0);
        let invalid: LaneBuildSettings =
            toml_edit::de::from_str("max_writer_lanes = 65\nmax_project_writer_lanes = 0").unwrap();
        assert_eq!(
            invalid.invalid_keys(),
            ["max_writer_lanes", "max_project_writer_lanes",]
        );
        let wider: LaneBuildSettings =
            toml_edit::de::from_str("max_writer_lanes = 8\nmax_project_writer_lanes = 9").unwrap();
        assert_eq!(wider.invalid_keys(), ["max_project_writer_lanes"]);
        let fine: LaneBuildSettings =
            toml_edit::de::from_str("max_writer_lanes = 8\nmax_project_writer_lanes = 8").unwrap();
        assert!(fine.invalid_keys().is_empty());
        // Only the host cap set: the unset project key is not blamed, and its
        // effective cap follows the host cap down.
        let only_host: LaneBuildSettings =
            toml_edit::de::from_str("max_writer_lanes = 20").unwrap();
        assert!(only_host.invalid_keys().is_empty());
        assert_eq!(only_host.writer_lanes(), 20);
        assert_eq!(only_host.project_writer_lanes(), 20);
        let roomy: LaneBuildSettings = toml_edit::de::from_str("max_writer_lanes = 50").unwrap();
        assert_eq!(
            roomy.project_writer_lanes(),
            defaults.project_writer_lanes().min(50)
        );
    }
    #[test]
    fn automatic_build_slots_follow_cores_jobs_and_memory() {
        let gib = 1024_u64.pow(3);
        // A 10-core 16 GiB host with 5 jobs per build: 2 by cores, 2 by memory.
        assert_eq!(LaneBuildSettings::automatic_builds(10, 5, 16 * gib), 2);
        assert_eq!(LaneBuildSettings::automatic_builds(10, 5, 64 * gib), 2);
        assert_eq!(LaneBuildSettings::automatic_builds(32, 4, 64 * gib), 8);
        assert_eq!(LaneBuildSettings::automatic_builds(32, 4, 12 * gib), 2);
        assert_eq!(LaneBuildSettings::automatic_builds(2, 8, 4 * gib), 1);
    }
    #[test]
    fn automatic_build_jobs_default_to_a_small_bound() {
        assert!((1..=2).contains(&LaneBuildSettings::default().jobs()));
        assert!(LaneBuildSettings::default().automatic_build_limit(0) >= 1);
    }
    #[test]
    fn total_lane_caps_are_optional_and_validate_host_policy() {
        let defaults = LaneBuildSettings::default();
        assert_eq!(defaults.total_lanes(), u64::MAX);
        assert_eq!(defaults.project_total_lanes(), u64::MAX);
        let configured: LaneBuildSettings =
            toml_edit::de::from_str("max_lanes = 12\nmax_project_lanes = 5").unwrap();
        assert!(configured.invalid_keys().is_empty());
        assert_eq!(configured.total_lanes(), 12);
        assert_eq!(configured.project_total_lanes(), 5);
        let invalid: LaneBuildSettings =
            toml_edit::de::from_str("max_lanes = 3\nmax_project_lanes = 4").unwrap();
        assert!(invalid.invalid_keys().contains(&"max_project_lanes"));
        let host_only: LaneBuildSettings = toml_edit::de::from_str("max_lanes = 3").unwrap();
        assert_eq!(host_only.project_total_lanes(), 3);
    }

    #[test]
    fn build_dir_grace_defaults_and_overrides() {
        let settings = LaneBuildSettings::default();
        assert_eq!(settings.build_dir_grace_seconds(), 900);
        let settings: LaneBuildSettings =
            toml_edit::de::from_str("build_dir_grace_seconds = 0").unwrap();
        assert_eq!(settings.build_dir_grace_seconds(), 0);
        assert!(settings.invalid_keys().is_empty());
    }
}

#[cfg(test)]
mod disk_limit_tests {
    use super::*;
    use provenant_records::diagnostic::Layer;
    #[test]
    fn disk_levels_follow_the_declared_thresholds_and_keep_their_sources() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        for (floor, critical) in [(100, 50), (100, 0), (50, 100)] {
            let settings = GcSettings {
                free_floor: Some(format!("{floor}B")),
                critical_free: Some(format!("{critical}B")),
                ..Default::default()
            };
            let limits = settings.disk_limits(temp.path())?;
            for free in [0, 49, 50, 99, 100, u64::MAX] {
                let expected = if free < critical {
                    DiskLevel::Critical
                } else if free < floor {
                    DiskLevel::Warning
                } else {
                    DiskLevel::Ready
                };
                assert_eq!(limits.level(free), expected);
            }
            let detail = limits.detail(17);
            for fact in [
                "17 bytes",
                &format!("gc.free_floor is {floor} bytes"),
                &format!("gc.critical_free is {critical} bytes"),
                limits.free_floor_source.description(),
                limits.critical_free_source.description(),
            ] {
                assert!(detail.contains(fact));
            }
            let encoded = serde_json::to_vec(&limits)?;
            let decoded: DiskLimits = serde_json::from_slice(&encoded)?;
            assert_eq!(
                decoded.free_floor_source,
                provenant_records::diagnostic::Layer::Host
            );
            assert_eq!(
                decoded.critical_free_source,
                provenant_records::diagnostic::Layer::Host
            );
        }
        let defaults = GcSettings::default().disk_limits(temp.path())?;
        assert_eq!(
            defaults.critical_free_source,
            provenant_records::diagnostic::Layer::Default
        );
        Ok(())
    }

    /// Low space warns by default; the declared rule alone can make it
    /// refuse or silence it, and every report carries figures, sources and remedy.
    #[test]
    fn disk_gate_effect_follows_the_declared_disk_floor_rule()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_records::policy::{Effect, Policy, Strength};
        let temp = tempfile::tempdir()?;
        let limits = GcSettings {
            free_floor: Some("100B".into()),
            critical_free: Some("50B".into()),
            ..Default::default()
        }
        .disk_limits(temp.path())?;
        let shipped = DiskGate::new(limits, &Policy::default());
        assert_eq!(shipped.strength, Strength::Warn);
        assert_eq!(shipped.source, Layer::Default);
        for strength in provenant_records::policy::table()
            .iter()
            .find(|rule| rule.code == DISK_FLOOR)
            .ok_or("DISK_FLOOR is declared")?
            .strengths()
        {
            let mut policy = Policy::default();
            policy.overlay(
                &BTreeMap::from([(DISK_FLOOR.to_owned(), strength)]),
                Layer::Host,
            );
            let gate = DiskGate::new(limits, &policy);
            assert_eq!((gate.strength, gate.source), (strength, Layer::Host));
            let decoded: DiskGate = serde_json::from_slice(&serde_json::to_vec(&gate)?)?;
            for free in [0, 49, 50, 99, 100] {
                let effect = decoded.decide(free);
                let expected_kind = match limits.level(free) {
                    DiskLevel::Ready => "proceed",
                    DiskLevel::Warning => "warn",
                    DiskLevel::Critical => match strength {
                        Strength::Refuse => "stop",
                        Strength::Warn => "warn",
                        Strength::Off => "proceed",
                    },
                };
                let kind = match &effect {
                    Effect::Proceed => "proceed",
                    Effect::Warn(_) => "warn",
                    Effect::Refuse(_) => "refuse",
                    Effect::Stop(_) => "stop",
                };
                assert_eq!(kind, expected_kind, "{strength:?} at {free}");
                if let Some(message) = effect.message() {
                    for fact in [
                        &format!("{free} bytes"),
                        "gc.free_floor",
                        "gc.critical_free",
                        limits.critical_free_source.description(),
                        "provenant gc",
                    ] {
                        assert!(message.contains(fact), "{fact}: {message}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn cargo_target_idle_parses_duration_and_defaults_to_30_days() {
        let defaults = GcSettings::default();
        assert_eq!(defaults.cargo_target_idle, "30d");
        assert_eq!(defaults.cargo_target_idle_seconds(), Ok(30 * 86_400));
        let mut custom = GcSettings {
            cargo_target_idle: "2w".into(),
            ..GcSettings::default()
        };
        assert_eq!(custom.cargo_target_idle_seconds(), Ok(14 * 86_400));
        assert!(custom.validate().is_ok());
        custom.cargo_target_idle = "soon".into();
        assert!(custom.cargo_target_idle_seconds().is_err());
        assert!(custom.validate().is_err());
    }

    #[test]
    fn discard_archive_retention_parses_duration_and_defaults_to_14_days() {
        let defaults = GcSettings::default();
        assert_eq!(defaults.discard_archive_retention, "14d");
        assert_eq!(
            defaults.discard_archive_retention_seconds(),
            Ok(14 * 86_400)
        );

        let mut custom = GcSettings {
            discard_archive_retention: "48h".into(),
            ..GcSettings::default()
        };
        assert_eq!(custom.discard_archive_retention_seconds(), Ok(48 * 3600));

        custom.discard_archive_retention = "invalid".into();
        assert!(custom.discard_archive_retention_seconds().is_err());
    }
}
