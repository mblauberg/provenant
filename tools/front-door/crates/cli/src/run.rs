//! Attempt execution and retained lane observations: `status`, `output`,
//! `reconcile` and `telemetry stats`, and the provider seam that the
//! same-binary guardian holder shares.
use crate::{Output, Part, PricesRefresh, Reconcile, Stats, Switch, Target, Trace, limits};
#[cfg(test)]
use provenant_core::ActorId;
use provenant_core::{AttemptId, CancelToken, Clock, DeliveryId, OperationId, Roots, WallTime};
use provenant_fabric_runtime::hosts::plain_text;
use provenant_os::clock::SystemClock;
use provenant_providers::{OutcomeStatus, ProviderEvent, REGISTRY};
use provenant_records::{
    CommandError, CommandResult, Outcome as Status, UsageSource,
    warning::{Warning, warn},
};
use provenant_routing::{Fallback, ModelId, RouteChoice, RouteName};
use provenant_run as run;
use provenant_supervisor::custody::ExitObservation;
use run::ErrorKind;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

mod cancel;
mod holder;
mod key;
mod launch;
mod launch_policy;
pub use launch_policy::seal_launch_policy;
pub(crate) mod nested_authority;
mod output;
mod provider;
mod reconcile;
mod remote;
mod resume;
mod status;
mod steer_pacing;
mod submit;
mod telemetry;
mod telemetry_context;
mod worktree;
pub use cancel::*;
pub use holder::HostHolder;
pub use key::{resolve_fail, resolve_target};
pub use launch::*;
pub use output::*;
pub use steer_pacing::pace_steer_restart;
fn absent_usage(reason: &str) -> run::UsageRecord {
    run::UsageRecord {
        absence_reason: Some(reason.to_owned()),
        ..Default::default()
    }
}

pub fn provider_executable(name: &str) -> Result<PathBuf, String> {
    provider::find_executable(name)
}

/// Capture the requester's filtered PATH policy for a project and selected
/// checkout, resolving linked-checkout roots through the verified inventory.
pub fn filtered_requester_lane_path(
    host: Option<&run::HostLaunchContext>,
    project_path: &Path,
    worktree_path: &Path,
    utility: &provenant_confinement::UtilityRuntime,
    executor: &dyn provenant_os::exec::Executor,
    cancel: &CancelToken,
    binding: Option<&provenant_config::ProjectBinding>,
) -> Result<run::FilteredLanePath, String> {
    provider::confinement::filtered_requester_lane_path(
        host,
        project_path,
        worktree_path,
        utility,
        executor,
        cancel,
        binding,
    )
}

#[cfg(feature = "fixture")]
pub use provider::{apply_fixture_setup, prepare_fixture, writer_fixture_plan};
pub use provider::{graph_inputs_directory, graph_node_inputs_directory};
pub use reconcile::*;
pub use resume::*;
pub use status::*;
pub use submit::*;
pub use telemetry::*;
pub use worktree::*;

/// Run route records qualify model IDs with the adapter, while provider stream
/// events carry the bare wire ID. Strip only that exact leading adapter token.
pub(super) fn stream_model(route: &run::RouteRecord) -> Option<String> {
    let provider = route.provider.as_deref()?;
    let model = route.model.as_deref()?;
    model
        .strip_prefix(&format!("{provider}/"))
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
}

/// The first typed refusal is sealed beside the attempt before quota publication.
#[derive(serde::Serialize, serde::Deserialize)]
struct QuotaEvidence {
    pool: Option<String>,
    observed: i64,
    resets: Option<i64>,
    shared: bool,
}
impl QuotaEvidence {
    fn write(&self, attempt: &provenant_os::fs::Directory) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        attempt
            .atomic_write(
                std::ffi::OsStr::new("quota-evidence.json"),
                ".quota-evidence-",
                &bytes,
                provenant_os::fs::PublishMode::NoReplace,
            )
            .and_then(|publication| publication.require_durable())
            .map_err(|e| e.to_string())
    }
    fn read(provider_state: &Path) -> Result<Option<Self>, String> {
        let Some(parent) = provider_state.parent() else {
            return Ok(None);
        };
        let attempt = match provenant_os::fs::Directory::open_anchor(parent) {
            Ok(attempt) => attempt,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        match attempt.read_stable(std::ffi::OsStr::new("quota-evidence.json"), 4096) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| e.to_string()),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }
    fn apply(&self, state: &Path, route: &run::RouteRecord, replay: bool) -> Result<(), String> {
        if self.shared && (self.pool.is_some() || route.account_key.is_some()) {
            crate::quota::persist_provider_refusal_once(
                state,
                route,
                self.pool.as_deref(),
                self.observed,
                self.resets,
                replay,
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// A usage-limit settlement names the spent account and, when the provider
/// gave one, its reset, so a chair need not infer either from several lanes.
fn quota_reason(fact: &str, account: Option<&str>, resets: Option<i64>) -> String {
    let mut reason = fact.to_owned();
    if let Some(account) = account {
        reason.push_str("; account ");
        reason.push_str(account);
    }
    match resets.and_then(|reset| jiff::Timestamp::from_second(reset).ok()) {
        Some(reset) => reason.push_str(&format!("; resets at {reset}")),
        None if account.is_some() => reason.push_str("; reset not stated"),
        None => {}
    }
    reason
}

/// Catalogue family of a provider-qualified model, for family-distinct routing.
pub fn model_family(model: &str) -> Option<String> {
    let catalogue = provenant_routing::Catalogue::bundled().ok()?;
    let id = ModelId::parse(model).ok()?;
    catalogue.model(&id).and_then(|m| m.family.clone())
}

const PROMPT_LIMIT: u64 = 1024 * 1024;

/// Paths the binary resolved for this invocation.
pub struct Edge<'a> {
    pub roots: &'a Roots,
    pub home: &'a Path,
    pub assets: &'a Path,
    pub cwd: &'a Path,
}
/// A rendered owner reply.
pub struct Reply {
    pub result: CommandResult<Value>,
    pub human: String,
    /// The owner's compact view; without one the renderer truncates `human`.
    pub summary: Option<crate::Summary>,
    /// A read that may end quietly if its reader goes away.
    pub read_only: bool,
}
/// A refused or failed owner call: envelope status, stable code and message.
#[derive(Debug)]
pub struct Fail {
    pub status: Status,
    pub kind: ErrorKind,
    pub message: String,
    /// Safe typed detail retained for the command edge, without raw source errors.
    pub detail: Option<Box<provenant_fabric_runtime::coordination::facade::FacadeError>>,
    pub projection: Option<Box<provenant_records::diagnostic::Diagnostic>>,
}
impl Fail {
    pub fn new(status: Status, kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            status,
            kind,
            message: message.into(),
            detail: None,
            projection: None,
        }
    }

    fn config(status: Status, error: provenant_config::ConfigError) -> Self {
        let kind = if error.refusal_code().is_some() {
            ErrorKind::SharedSettingsNeverSynced
        } else {
            ErrorKind::Config
        };
        let mut fail = Self::new(status, kind, error.to_string());
        if kind == ErrorKind::SharedSettingsNeverSynced {
            fail.projection = Some(Box::new(kind.diagnostic()));
        }
        fail
    }
}
impl From<run::RunError> for Fail {
    fn from(error: run::RunError) -> Self {
        let kind = ErrorKind::from(&error);
        let mut projection = error.diagnostic(provenant_records::diagnostic::Destination::Local);
        if projection.detail.is_none() {
            // A refusal's text is its owner's explanation; any other error
            // names only its kind and safe fields, beside any typed fact.
            let cause = if kind.category() == "refused" {
                projection
                    .fact
                    .is_none()
                    .then(|| provenant_core::bounded_line(&error.to_string(), 4096))
            } else {
                safe_cause(&error)
            };
            if let Some(cause) = cause {
                projection = projection.detail(cause);
            }
        }
        let message = projection.detail.as_ref().map_or_else(
            || kind.summary().to_owned(),
            |detail| {
                if matches!(
                    error,
                    run::RunError::Delivery { .. } | run::RunError::DeliveryLimit { .. }
                ) {
                    detail.clone()
                } else {
                    format!("{} {detail}", kind.summary())
                }
            },
        );
        let status = match kind.category() {
            "invalid" => Status::Invalid,
            "refused" => Status::Refused,
            _ => Status::Error,
        };
        Self {
            projection: Some(Box::new(projection)),
            ..Self::new(status, kind, message)
        }
    }
}
fn command_error(fail: &Fail) -> CommandError {
    let cause = fail
        .projection
        .as_ref()
        .and_then(|projection| projection.detail.clone());
    let repair = fail
        .projection
        .as_ref()
        .and_then(|projection| projection.next.clone())
        .or_else(|| fail.kind.diagnostic().next)
        .unwrap_or_else(|| {
            format!(
                "Resolve the {} condition named in the error, then retry the command.",
                fail.kind.code()
            )
        });
    let mut error = CommandError::new(
        fail.kind.code(),
        fail.message.clone(),
        cause.as_deref(),
        vec![provenant_records::command_result::NextStep::condition(
            repair,
        )],
    );
    error.set_diagnostic(fail.projection.as_deref().map(Into::into));
    error
}

/// The pinned commit a read-only lane reads. The `live` default keeps the tree
/// unpinned locally (and pins HEAD on a peer); under `auto` this is the fetched
/// upstream head when the checkout is behind it, and the observed checkout HEAD
/// otherwise. `checkout_head` is kept so a launch can name both the tree
/// the checkout held at admission and the one the lane reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadSourcePin {
    pub commit: provenant_core::GitOid,
    pub reference: String,
    pub behind: u64,
    pub checkout_head: provenant_core::GitOid,
}

/// A read source is either a policy or a caller-supplied Git ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadSource {
    Auto,
    Live,
    DefaultBranch,
    Ref(String),
}

impl ReadSource {
    /// Reject retired spellings and empty values; other nonempty values name refs.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Self::Auto),
            "live" => Ok(Self::Live),
            "default_branch" => Ok(Self::DefaultBranch),
            "" | "checkout" | "local" | "upstream" => {
                Err("expected auto, live, default_branch, or a Git ref".into())
            }
            value if provenant_confinement::repo::GitRevision::new(value).is_ok() => {
                Ok(Self::Ref(value.to_owned()))
            }
            _ => Err("expected auto, live, default_branch, or a Git ref".into()),
        }
    }
}

impl std::fmt::Display for ReadSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Live => f.write_str(provenant_config::READ_SOURCE_LIVE),
            Self::DefaultBranch => f.write_str("default_branch"),
            Self::Ref(value) => f.write_str(value),
        }
    }
}

/// The sourced read policy and its configuration origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadSourceChoice {
    pub source: ReadSource,
    pub fetch_first: bool,
    pub layer: provenant_records::Layer,
    pub origin: Option<String>,
}

impl Default for ReadSourceChoice {
    fn default() -> Self {
        Self {
            source: ReadSource::Live,
            fetch_first: false,
            layer: provenant_records::Layer::Default,
            origin: None,
        }
    }
}

impl ReadSourceChoice {
    /// The explicit auto policy: pin the fetched upstream when the checkout is
    /// behind it, otherwise pin the checkout HEAD observed at admission. The
    /// resolver's configured default is `live`; callers that need the advisory
    /// pin ask for it by name here.
    pub fn automatic() -> Self {
        Self {
            source: ReadSource::Auto,
            ..Self::default()
        }
    }

    /// The knob named whenever this choice is reported.
    pub const KNOB: &'static str = "lanes.read_source";

    /// Where this choice was set, for warnings and receipts.
    pub fn description(&self) -> String {
        match &self.origin {
            Some(origin) => format!("{} ({origin})", self.layer.as_str()),
            None => self.layer.as_str().to_owned(),
        }
    }

    /// The typed source of this choice, as a pinned subject records it.
    pub fn provenance(&self) -> provenant_records::Source {
        provenant_records::Source {
            layer: self.layer,
            origin: self.origin.clone(),
        }
    }
}

/// Resolve the source of a read-only launch through the one resolver. The
/// configured default is `live`, which keeps the tree; under `auto` the upstream
/// is pinned when the checkout is behind it, and the checkout HEAD otherwise.
/// An explicit choice pins its own commit. Missing Git evidence is advisory,
/// never a refusal.
pub fn resolve_read_source(
    state: &Path,
    source: &Path,
    choice: &ReadSourceChoice,
) -> Option<ReadSourcePin> {
    provider::confinement::resolve_read_source(state, source, choice)
}

/// The one configured forge remote for a checkout (port table, then upstream,
/// then the sole remote), or none. Callers never assume `origin`.
pub fn resolved_forge_remote(state: &Path, project: &Path) -> Option<provenant_config::RemoteName> {
    provider::confinement::resolved_forge_remote(state, project)
}

/// Resolve the writer's default-branch base through the same remote discovery
/// as a read source, so a remote named anything other than `origin` is found.
pub fn resolve_default_branch(state: &Path, source: &Path) -> Option<ReadSourcePin> {
    provider::confinement::resolve_default_branch(state, source)
}

/// The warning a read-only launch carries when a source is pinned, naming the
/// ref and commit the lane will read and where that choice came from.
pub fn read_only_source_warning(
    source: &Path,
    selected: &ReadSourcePin,
    choice: &ReadSourceChoice,
) -> String {
    if choice.source == ReadSource::Auto {
        format!(
            "{} is {} commit{} behind {}; read-only lane will read {} ({}) instead of local {} because the checkout is stale",
            source.display(),
            selected.behind,
            if selected.behind == 1 { "" } else { "s" },
            selected.reference,
            selected.reference,
            selected.commit,
            selected.checkout_head
        )
    } else {
        format!(
            "read-only lane will read {} ({}) from {} because {}={} (source: {})",
            selected.reference,
            selected.commit,
            source.display(),
            ReadSourceChoice::KNOB,
            choice.source,
            choice.description()
        )
    }
}

/// The warning for a read-only launch that keeps the local checkout. Under the
/// `auto` policy the observed HEAD itself is the pin, so a later commit cannot
/// move it; the fetched upstream is only the reason it was stale. The `live`
/// default keeps the tree and reports its commit on a peer.
pub fn read_only_local_checkout_warning(source: &Path, selected: &ReadSourcePin) -> String {
    format!(
        "{} is {} commit{} behind {} ({}); read-only lane will read the local checkout ({}) because no upstream source was pinned",
        source.display(),
        selected.behind,
        if selected.behind == 1 { "" } else { "s" },
        selected.reference,
        selected.commit,
        selected.checkout_head
    )
}

pub fn read_only_checkout_warning(
    state: &Path,
    source: &Path,
    choice: &ReadSourceChoice,
) -> Option<String> {
    provider::confinement::read_only_checkout_warning(state, source, choice)
}

fn reply(command: &str, outcome: Result<(Value, String), Fail>) -> Reply {
    reply_with_next(command, outcome, Vec::new())
}

/// `reply` for an owner that suggests commands: the steps go on the envelope
/// so JSON and the edge's one human rendering cannot diverge.
fn reply_with_next(
    command: &str,
    outcome: Result<(Value, String), Fail>,
    next: Vec<provenant_records::command_result::NextStep>,
) -> Reply {
    match outcome {
        Ok((data, human)) => Reply {
            result: CommandResult::new(command, Status::Ok, data).with_next(next),
            human,
            summary: None,
            read_only: false,
        },
        Err(fail) => {
            let mut result = CommandResult::new(command, fail.status, Value::Null);
            result.error = Some(command_error(&fail));
            Reply {
                result,
                human: String::new(),
                summary: None,
                read_only: false,
            }
        }
    }
}

/// Production provider seam. Routing resolves the requested route and its
/// fallback; the first eligible provider launch specification is prepared.
#[derive(Default)]
pub struct Registry<'a> {
    pub roots: Option<&'a Roots>,
    pub home: Option<&'a Path>,
    pub assets: Option<&'a Path>,
    pub cwd: Option<&'a Path>,
    pub state_root: Option<&'a Path>,
    pub project_id: Option<provenant_core::ProjectId>,
    pub host: Option<&'a run::HostLaunchContext>,
    pub cancel: Option<&'a CancelToken>,
    pub repo_facts: provenant_confinement::worktrees::RepoFacts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceAdmissionMode {
    /// A pinned source must be the project checkout or a registered linked worktree.
    Registered,
    /// The caller selected a live directory, which may not be a registered checkout.
    Live,
    /// Explain-only target that may not have been materialised yet.
    Proposed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceWarning {
    pub path: PathBuf,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceAdmission {
    pub path: PathBuf,
    pub warnings: Vec<SourceWarning>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceAdmissionError {
    pub code: &'static str,
    pub reason: String,
}

impl std::fmt::Display for SourceAdmissionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for SourceAdmissionError {}

/// The same source-root decision used by preparation and graph explanation.
/// Pinned roots are verified against the selected project's Git registration;
/// live roots retain their selected location. This pre-route check enforces
/// state boundaries; the resolved route's confinement plan enforces credential
/// policy with its effective lane access.
pub fn admit_source_root(
    cwd: &Path,
    state: &Path,
    source: &Path,
    mode: SourceAdmissionMode,
) -> Result<SourceAdmission, SourceAdmissionError> {
    const CODE: &str = "CONFINEMENT_SOURCE_CWD_AUTHORITY";
    let refuse = |reason: &str| SourceAdmissionError {
        code: CODE,
        reason: reason.to_owned(),
    };
    let candidate = provenant_confinement::permissions::resolve_boundary_path(source)
        .map_err(|_| refuse("graph source checkout is not an allowed read root"))?;
    if !run::access_root_allowed(&candidate, state, true) {
        return Err(refuse("graph source checkout is not an allowed read root"));
    }
    let path = match mode {
        SourceAdmissionMode::Live => {
            if !std::fs::metadata(&candidate).is_ok_and(|metadata| metadata.is_dir()) {
                return Err(refuse("graph source checkout is not an existing directory"));
            }
            candidate
        }
        SourceAdmissionMode::Proposed => candidate,
        SourceAdmissionMode::Registered => run::resolve_reader_source(state, cwd, &candidate)
            .map_err(|_| {
                refuse("graph source checkout is no longer registered with the project")
            })?,
    };
    if !run::access_root_allowed(&path, state, true) {
        return Err(refuse("graph source checkout is not an allowed read root"));
    }
    let mut warnings = Vec::new();
    for ancestor in path.ancestors() {
        if let Some(name) = ancestor.file_name().and_then(std::ffi::OsStr::to_str)
            && provenant_core::PROJECT_AGENT_CONFIG_DIRECTORIES.contains(&name)
        {
            warnings.push(SourceWarning {
                path: ancestor.to_owned(),
                source: format!("project-local agent configuration ({name})"),
            });
        }
    }
    // A source root can contain an agent directory without the candidate
    // itself being below it; that overlap is advisory and keeps its declaration.
    for name in provenant_core::PROJECT_AGENT_CONFIG_DIRECTORIES {
        let config = path.join(name);
        if std::fs::symlink_metadata(&config).is_ok() {
            warnings.push(SourceWarning {
                path: config,
                source: format!("project-local agent configuration ({name})"),
            });
        }
    }
    warnings.sort_by(|left, right| left.path.cmp(&right.path));
    warnings.dedup_by(|left, right| left.path == right.path);
    Ok(SourceAdmission { path, warnings })
}

impl Registry<'_> {
    fn prepare_with_wait(
        &self,
        task: &run::TaskRequest,
        prompt: &str,
        paths: &run::LaunchPaths,
        resume: Option<&run::AttemptRecord>,
        wait: Option<u64>,
    ) -> Result<run::PreparedLaunch, Box<run::PrepareRefusal>> {
        let prepared = provider::prepare(self, task, prompt, paths, resume, wait)?;
        #[cfg(feature = "fixture")]
        let prepared = {
            let mut prepared = prepared;
            if self.host.is_some_and(|host| host.fixture_state_write)
                && let Some(confinement) = &mut prepared.confinement
            {
                confinement.profile.observations.insert(
                    provenant_confinement::permissions::FixtureOperation::StateWrite,
                    provenant_confinement::permissions::FixtureOutcome::Allowed,
                );
            }
            prepared
        };
        Ok(prepared)
    }
    /// Whether any registered adapter can continue a recorded session.
    pub fn continues_sessions(&self) -> bool {
        REGISTRY.iter().any(|entry| {
            provenant_records::AdapterSpec::get(entry.adapter.id())
                .is_some_and(|spec| spec.capabilities.launch.resume.value)
        })
    }
}
const CAPACITY: &str = "provider capacity";

fn capacity_reason(reason: &str) -> bool {
    reason
        .strip_prefix(CAPACITY)
        .is_some_and(|rest| rest.starts_with(": "))
}

fn writer_gc_settings(
    state: &Path,
    policy: &provenant_records::policy::Policy,
) -> provenant_config::GcSettings {
    provenant_config::GcSettings::read(state).unwrap_or_else(|error| {
        if let provenant_records::policy::Effect::Warn(warning) = policy.check(
            "RUN_WRITER_GC_SETTINGS_NONE",
            provenant_records::policy::Facts::violation(format!(
                "gc.free_floor configuration unavailable ({error}); using compiled GC defaults"
            )),
        ) {
            warn(*warning);
        }
        provenant_config::GcSettings::default()
    })
}

fn disk_policy_refusal(error: DiskCheck) -> Box<run::PrepareRefusal> {
    let resource = match &error {
        DiskCheck::Low {
            available,
            floor,
            origin,
            ..
        } => Some(provenant_records::diagnostic::ResourceFact::Disk {
            free: *available,
            floor: *floor,
            origin: *origin,
        }),
        DiskCheck::Unobserved(_) => None,
    };
    let cause = match &error {
        DiskCheck::Low { .. } => provenant_records::run::CauseKind::DiskFloor,
        DiskCheck::Unobserved(_) => provenant_records::run::CauseKind::DiskObservationUnavailable,
    };
    let policy_code = match &error {
        DiskCheck::Low { .. } => None,
        DiskCheck::Unobserved(_) => Some("SUBMIT_CHECK_WRITER_DISK_WITH_COLLECTION_NONE"),
    };
    let mut refusal = run::PrepareRefusal::boxed(cause, String::from(error));
    refusal.policy_code = policy_code.map(str::to_owned);
    refusal.resource = resource;
    refusal
}

impl run::Providers for Registry<'_> {
    fn write_grant_limit(
        &self,
        policy: &provenant_records::policy::Policy,
    ) -> run::WriteGrantLimit {
        let Some(roots) = self.roots else {
            return run::WriteGrantLimit::default();
        };
        match crate::config_reads::read_for(roots, "run") {
            Ok(config) => {
                let origin = if matches!(
                    config.origins.get("domains.run.write_grant_limit_bytes"),
                    Some(provenant_config::Origin::User { .. })
                ) {
                    provenant_records::diagnostic::Layer::Host
                } else {
                    provenant_records::diagnostic::Layer::Default
                };
                run::WriteGrantLimit {
                    bytes: config.domains.run.write_grant_limit_bytes,
                    origin,
                }
            }
            Err(error) => {
                if let provenant_records::policy::Effect::Warn(warning) = policy.check(
                    "WRITE_GRANT_LIMIT_READ_NONE",
                    provenant_records::policy::Facts::violation(format!(
                        "domains.run.write_grant_limit_bytes unavailable ({error}); using compiled default"
                    )),
                ) {
                    warn(*warning);
                }
                run::WriteGrantLimit::default()
            }
        }
    }
    fn priority(&self, task: &run::TaskRequest) -> Result<u8, String> {
        let roots = self.roots.ok_or("routing context is unavailable")?;
        let priority = crate::config_reads::read_for(roots, "run")
            .map_err(|error| error.to_string())?
            .domains
            .fabric
            .lanes
            .priority;
        Ok(priority.for_lane(
            run::Service::has_writes(task.writer.is_some(), &task.access.write_roots),
            task.build_heavy,
        ))
    }
    fn check_policy(&self, task: &run::TaskRequest) -> Result<(), Box<run::PrepareRefusal>> {
        let Some(writer) = &task.writer else {
            return Ok(());
        };
        let project = task
            .profile
            .policy_project
            .map(|project| project.to_string())
            .or_else(|| self.project_id.map(|project| project.to_string()))
            .unwrap_or_default();
        let policy = self
            .roots
            .map_or_else(provenant_records::policy::Policy::default, |roots| {
                run::launch_policy(roots.state.as_path(), &project, task)
            });
        let (Some(roots), Some(home)) = (self.roots, self.home) else {
            if let provenant_records::policy::Effect::Warn(warning) = policy.check(
                "RUN_WRITER_GC_SETTINGS_NONE",
                provenant_records::policy::Facts::violation(
                    "writer disk policy context unavailable; continuing without a disk check",
                ),
            ) {
                warn(*warning);
            }
            return Ok(());
        };
        let settings = writer_gc_settings(roots.state.as_path(), &policy);
        check_writer_disk(
            &settings,
            &policy,
            roots.state.as_path(),
            &writer.worktree,
            home,
        )
        .map_err(disk_policy_refusal)
    }

    fn failure_diagnostic(&self, route: &run::RouteRecord, stderr: &[u8]) -> Option<String> {
        REGISTRY
            .iter()
            .find(|entry| Some(entry.adapter.id()) == route.provider.as_deref())?
            .adapter
            .failure_diagnostic(stderr)
    }
    fn decode_captures(
        &self,
        route: &run::RouteRecord,
        stdout: &[u8],
        stderr: &[u8],
        exit: &ExitObservation,
        provider_state: &Path,
        context: Option<&run::HolderContext>,
    ) -> Result<run::Decoded, String> {
        self.decode_captures_with_continuation(
            route,
            stdout,
            stderr,
            exit,
            provider_state,
            run::ContinuationDecodeContext {
                context,
                expectation: None,
                task: None,
            },
        )
    }

    fn decode_captures_with_continuation(
        &self,
        route: &run::RouteRecord,
        stdout: &[u8],
        stderr: &[u8],
        exit: &ExitObservation,
        provider_state: &Path,
        continuation: run::ContinuationDecodeContext<'_>,
    ) -> Result<run::Decoded, String> {
        let policy = settlement_policy(continuation.context, continuation.task);
        let continuation_session = continuation
            .expectation
            .map(|expectation| expectation.session.as_str());
        let Some(context) = continuation.context else {
            return self.decode_inner_expected(
                route,
                stdout,
                stderr,
                exit,
                provider_state,
                DecodeOptions {
                    host_settlement: false,
                    expected_session: continuation_session,
                    policy: Some(&policy),
                },
            );
        };
        let (configuration_root, _) = context.disk_roots();
        // Every branch carries the holder home: without it the OpenCode
        // identity lookup has no `.local/share` fallback and decodes capture
        // nothing when the launch environment unset `XDG_DATA_HOME`.
        let holder_home = Some(context.roots.home.as_path());
        // Only the configured host store may write shared capacity evidence.
        if configuration_root != context.roots.state_root {
            return Registry {
                home: holder_home,
                ..Default::default()
            }
            .decode_inner_expected(
                route,
                stdout,
                stderr,
                exit,
                provider_state,
                DecodeOptions {
                    host_settlement: false,
                    expected_session: continuation_session,
                    policy: Some(&policy),
                },
            );
        }
        let mut inputs = provenant_core::RootInputs::new(
            context.roots.home.clone(),
            context.roots.checkout.clone(),
        );
        inputs.state_dir = Some(configuration_root.to_path_buf());
        let roots = match inputs.resolve(&provenant_os::fs::SystemPathResolver) {
            Ok(roots) => roots,
            Err(_) => {
                // A failed sealed-root binding must not fall back to this
                // registry's unrelated roots when recording capacity evidence.
                let mut decoded = Registry {
                    home: holder_home,
                    ..Default::default()
                }
                .decode_inner_expected(
                    route,
                    stdout,
                    stderr,
                    exit,
                    provider_state,
                    DecodeOptions {
                        host_settlement: false,
                        expected_session: continuation_session,
                        policy: Some(&policy),
                    },
                )?;
                if decoded.reason.as_deref().is_some_and(capacity_reason) {
                    let reason = decoded.reason.get_or_insert_with(String::new);
                    let mut end = reason
                        .len()
                        .min(8192 - "; capacity cooldown configuration unavailable".len());
                    while !reason.is_char_boundary(end) {
                        end -= 1;
                    }
                    reason.truncate(end);
                    reason.push_str("; capacity cooldown configuration unavailable");
                }
                return Ok(decoded);
            }
        };
        let registry = Registry {
            roots: Some(&roots),
            home: holder_home,
            state_root: Some(configuration_root),
            ..Default::default()
        };
        registry.decode_inner_expected(
            route,
            stdout,
            stderr,
            exit,
            provider_state,
            DecodeOptions {
                host_settlement: true,
                expected_session: continuation_session,
                policy: Some(&policy),
            },
        )
    }
    fn prepare(
        &self,
        task: &run::TaskRequest,
        prompt: &str,
        paths: &run::LaunchPaths,
        resume: Option<&run::AttemptRecord>,
    ) -> Result<run::PreparedLaunch, Box<run::PrepareRefusal>> {
        self.prepare_with_wait(task, prompt, paths, resume, None)
    }

    fn decode(
        &self,
        route: &run::RouteRecord,
        stdout: &[u8],
        exit: &ExitObservation,
        provider_state: &Path,
    ) -> Result<run::Decoded, String> {
        self.decode_inner(route, stdout, &[], exit, provider_state, false)
    }
}

fn settlement_policy(
    context: Option<&run::HolderContext>,
    task: Option<&run::TaskRequest>,
) -> provenant_records::policy::Policy {
    match (context, task) {
        (Some(context), Some(task)) => {
            let (state, _) = context.disk_roots();
            provenant_config::policy::for_task(state, &context.project_id.to_string(), task)
        }
        // Without host roots only the compiled table and the request's sealed
        // dispatch layer apply; the host and project layers need host context.
        (None, Some(task)) => {
            let mut policy = provenant_records::policy::Policy::default();
            policy.overlay(
                &provenant_config::policy::dispatch(&task.profile),
                provenant_records::Layer::Route,
            );
            provenant_config::policy::apply_profile_checks_mode(&mut policy, &task.profile);
            policy
        }
        // No host roots and no sealed task: only the compiled policy table
        // applies, so the compiled default is the owner's resolved layer here.
        _ => provenant_records::policy::Policy::default(),
    }
}

fn strip_final_eof_fragment(stdout: &[u8]) -> &[u8] {
    stdout
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(&[], |newline| &stdout[..=newline])
}

#[derive(Clone, Copy)]
struct DecodeOptions<'a> {
    host_settlement: bool,
    expected_session: Option<&'a str>,
    policy: Option<&'a provenant_records::policy::Policy>,
}

impl Registry<'_> {
    fn decode_inner(
        &self,
        route: &run::RouteRecord,
        stdout: &[u8],
        stderr: &[u8],
        exit: &ExitObservation,
        provider_state: &Path,
        host_settlement: bool,
    ) -> Result<run::Decoded, String> {
        self.decode_inner_expected(
            route,
            stdout,
            stderr,
            exit,
            provider_state,
            DecodeOptions {
                host_settlement,
                expected_session: None,
                policy: None,
            },
        )
    }

    fn decode_inner_expected(
        &self,
        route: &run::RouteRecord,
        stdout: &[u8],
        stderr: &[u8],
        exit: &ExitObservation,
        provider_state: &Path,
        options: DecodeOptions<'_>,
    ) -> Result<run::Decoded, String> {
        let DecodeOptions {
            host_settlement,
            expected_session,
            policy,
        } = options;
        let captured_stdout_len = stdout.len();
        let identity_evidence = run::ProviderIdentityEvidence::classify(
            exit.provider_identity_conflict,
            exit.provider_identity_evidence_incomplete,
            exit.provider_identity_eof_fragment,
            exit.stop_reason,
            exit.cancel_delivered_before_exit,
        );
        let stdout = if identity_evidence.tolerates_final_eof_fragment() {
            strip_final_eof_fragment(stdout)
        } else {
            stdout
        };
        let result_event_usage = route
            .provider
            .as_deref()
            .and_then(provenant_records::AdapterSpec::get)
            .is_some_and(|spec| spec.launch.result_event_usage);
        let failed = |reason: &str| run::Decoded {
            cause: None,
            outcome: run::Outcome::Failed,
            result: String::new(),
            complete: false,
            observed_route: None,
            usage: if result_event_usage {
                absent_usage("absent: no result event")
            } else {
                run::UsageRecord::default()
            },
            session: None,
            reason: Some(reason.into()),
            signals: Vec::new(),
            stream_work: run::StreamWork::Unknown,
            quota_evidence: false,
        };
        let unproven = |reason: &str| run::Decoded {
            cause: None,
            outcome: run::Outcome::Unsettled,
            result: String::new(),
            complete: false,
            observed_route: None,
            usage: run::UsageRecord::default(),
            session: None,
            reason: Some(reason.into()),
            signals: Vec::new(),
            stream_work: run::StreamWork::Unknown,
            quota_evidence: false,
        };
        let capture_defect = |line: usize, error: &str| {
            let line = line.max(1) as u64;
            let mut decoded = unproven(&format!(
                "provider capture evidence defect at stdout.log line {line}; replay incomplete: {}",
                provenant_core::bounded_line(error, 512)
            ));
            decoded.cause = Some(run::CauseKind::ProviderCaptureDefect { line });
            decoded
        };
        // Only lost framing is missing evidence. A complete frame that reports a
        // provider failure, or a stream past its bound, is a definite outcome.
        let provider_failed = |error: &provenant_providers::ProviderError| {
            failed(&provenant_core::bounded_line(&error.to_string(), 512))
        };
        let Some(adapter) = REGISTRY
            .iter()
            .find(|r| Some(r.adapter.id()) == route.provider.as_deref())
            .map(|r| r.adapter)
        else {
            return Ok(failed("route names no registered adapter"));
        };
        let model_observation = provenant_records::AdapterSpec::get(adapter.id())
            .map(|spec| spec.capabilities.answering_model.value)
            .unwrap_or(provenant_records::AnsweringModelSource::Unreported);
        let model = stream_model(route);
        // A caller without a sealed task policy receives the compiled table;
        // there is no host or project layer to overlay in that case.
        let fallback = provenant_records::policy::Policy::default();
        let policy = policy.unwrap_or(&fallback);
        let mut state = match expected_session {
            Some(session) => {
                let Some(model) = model.as_deref() else {
                    return Ok(unproven(
                        "resumed provider route has no model identity for session validation",
                    ));
                };
                match adapter.stream_for_continuation(session, model, policy) {
                    Ok(state) => state,
                    Err(_) => return Ok(failed("provider stream is unavailable")),
                }
            }
            None => {
                let Ok(mut state) = adapter.stream(None, policy) else {
                    return Ok(failed("provider stream is unavailable"));
                };
                if let Some(model) = model.as_deref() {
                    state.expect_model(model);
                }
                state
            }
        };
        // Replay the raw local capture completely before deriving any provider
        // outcome. A damaged frame is missing evidence, not a failed task or a
        // partial answer made from the progress messages preceding that frame.
        let mut events = Vec::new();
        for (index, frame) in stdout.split_inclusive(|byte| *byte == b'\n').enumerate() {
            match adapter.observe(&mut state, frame) {
                Ok(decoded) => events.extend(decoded),
                Err(provenant_providers::ProviderError::IdentityMismatch) => {
                    let mut decoded = failed("provider identity mismatch");
                    decoded.cause = Some(run::CauseKind::IdentityMismatch);
                    return Ok(decoded);
                }
                Err(error @ provenant_providers::ProviderError::MalformedFrame { line }) => {
                    return Ok(capture_defect(line, &error.to_string()));
                }
                Err(
                    error @ (provenant_providers::ProviderError::Malformed
                    | provenant_providers::ProviderError::IncompleteFrame),
                ) => {
                    return Ok(capture_defect(index + 1, &error.to_string()));
                }
                Err(error) => return Ok(provider_failed(&error)),
            }
        }
        // The prepared route key was checked against the provider identity port.
        // Keep it as observed usage identity only while the adapter still sees an authenticated stream.
        let account_key = match adapter.account(&state) {
            Ok(provenant_providers::AccountDetection::Unknown) => route
                .account_key
                .as_deref()
                .filter(|key| {
                    provenant_records::AdapterSpec::get(adapter.id()).is_some_and(|spec| {
                        spec.accounts.registered && !spec.is_unregistered_local(key)
                    })
                })
                .map(str::to_owned),
            Ok(provenant_providers::AccountDetection::AuthRequired) | Err(_) => None,
        };
        let code = match exit.termination {
            Some(provenant_os::exec::Termination::Exit(code)) => Some(code),
            _ => None,
        };
        let timed_out = matches!(
            exit.stop_reason,
            Some(
                provenant_supervisor::machine::StopReason::WallDeadline
                    | provenant_supervisor::machine::StopReason::TokenBudget
                    | provenant_supervisor::machine::StopReason::ContextHandoff
            )
        );
        let outcome = adapter.finish(
            state,
            provenant_providers::ExitObservation { code, timed_out },
        );
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(provenant_providers::ProviderError::IdentityMismatch) => {
                let mut decoded = failed("provider identity mismatch");
                decoded.cause = Some(run::CauseKind::IdentityMismatch);
                return Ok(decoded);
            }
            Err(
                error @ (provenant_providers::ProviderError::Malformed
                | provenant_providers::ProviderError::IncompleteFrame),
            ) => {
                return Ok(capture_defect(
                    stdout.split_inclusive(|byte| *byte == b'\n').count(),
                    &error.to_string(),
                ));
            }
            Err(error) => return Ok(provider_failed(&error)),
        };
        if outcome.status() == OutcomeStatus::Malformed && !outcome.framing_loss() {
            return Ok(failed(&provenant_core::bounded_line(
                outcome
                    .protocol_error()
                    .unwrap_or("provider protocol is malformed"),
                512,
            )));
        }
        if outcome.status() == OutcomeStatus::Malformed {
            return Ok(capture_defect(
                stdout.split_inclusive(|byte| *byte == b'\n').count(),
                outcome
                    .protocol_error()
                    .unwrap_or("provider protocol is malformed"),
            ));
        }
        if expected_session.is_some() && outcome.session().is_none() {
            return Ok(unproven(
                "resumed provider did not report its retained session",
            ));
        }
        events.extend(outcome.final_events().iter().cloned());
        let state_root = self
            .state_root
            .or_else(|| self.roots.map(|roots| roots.state.as_path()));
        let quota_evidence = QuotaEvidence::read(provider_state)?;
        if let Some(evidence) = &quota_evidence {
            if evidence.shared {
                evidence.apply(
                    state_root.ok_or("quota evidence has no state root")?,
                    route,
                    true,
                )?;
            }
            events.insert(
                0,
                ProviderEvent::QuotaLimited {
                    message: String::new(),
                    pool: evidence.pool.clone(),
                    resets_in_seconds: None,
                },
            );
        }

        // Exit-time stderr quota text is evidence only for a run the adapter
        // did not accept. Live structured refusals trigger cleanup separately.
        if provenant_records::AdapterSpec::get(adapter.id())
            .is_some_and(|spec| spec.launch.stderr_quota)
            && !matches!(outcome.status(), OutcomeStatus::Success)
            && let Some(event) = provenant_providers::opencode::stderr_quota(stderr)
        {
            events.push(event);
        }
        let native_codex_home_required = route
            .sandbox
            .as_ref()
            .is_none_or(|sandbox| !sandbox.effective);
        let rollout =
            (model_observation == provenant_records::AnsweringModelSource::Rollout).then(|| {
                outcome
                    .session()
                    .ok_or(provenant_providers::ProviderError::UnknownIdentity)
                    .and_then(|thread| {
                        provider::observe_codex_rollout(
                            provider_state,
                            thread,
                            route,
                            native_codex_home_required,
                        )
                    })
            });
        // The typed reason survives into the terminal record for diagnosis.
        let mut rollout_error = rollout
            .as_ref()
            .and_then(|observed| observed.as_ref().err())
            .map(|_| {
                provenant_records::diagnostic::ProviderFailureFact::CodexIdentity
                    .reason()
                    .to_owned()
            });
        // OpenCode's stream names no model; its session record does.
        let opencode_model = (model_observation
            == provenant_records::AnsweringModelSource::SessionDatabase)
            .then(|| {
                let session = outcome
                    .session()
                    .ok_or(provenant_providers::ProviderError::UnknownIdentity)?;
                provider::observe_opencode_session(provider_state, session, route)
                    .map(|(_, model)| model)
            });
        let opencode_model = match opencode_model {
            Some(Ok(model)) => Some(model),
            Some(Err(_)) => {
                rollout_error = Some(
                    provenant_records::diagnostic::ProviderFailureFact::OpenCodeIdentity
                        .reason()
                        .to_owned(),
                );
                None
            }
            None => None,
        };
        let rollout = rollout.and_then(Result::ok);
        let observed_model = if model_observation
            == provenant_records::AnsweringModelSource::Rollout
        {
            // Missing or invalid rollout evidence cannot fall back to another source.
            rollout.as_ref().map(|turn| turn.model.as_str())
        } else if model_observation == provenant_records::AnsweringModelSource::SessionDatabase {
            opencode_model.as_deref()
        } else {
            outcome.model()
        };
        let capture_loss = exit.stdout.lost_bytes > 0
            || exit.stdout.oversized_frames > 0
            || exit.stdout.decoder_lost_frames > 0
            || exit.stdout.read_failed
            || exit.stdout.retained != exit.stdout.bytes;
        let stream_work = match outcome.stream_work() {
            run::StreamWork::Observed => run::StreamWork::Observed,
            run::StreamWork::Absent if !capture_loss => run::StreamWork::Absent,
            _ => run::StreamWork::Unknown,
        };
        let mut decoded = run::Decoded {
            cause: None,
            outcome: run::Outcome::Failed,
            result: String::new(),
            complete: true,
            observed_route: observed_model.map(|model| run::RouteRecord {
                selection_context: Default::default(),
                host_native: None,
                effort_warning: None,
                availability_warning: None,
                extra: Default::default(),
                provider: Some(adapter.id().into()),
                model: Some(if model.contains('/') {
                    model.into()
                } else {
                    format!("{}/{model}", adapter.id())
                }),
                effort: rollout
                    .as_ref()
                    .map_or_else(|| route.effort.clone(), |turn| turn.effort.clone()),
                account_label: route.account_label.clone(),
                account_key: account_key.clone(),
                source: Some(
                    if rollout.is_some() {
                        "codex_rollout"
                    } else if opencode_model.is_some() {
                        "opencode_session"
                    } else {
                        "provider_stream"
                    }
                    .into(),
                ),
                pool_selection: None,
                ..Default::default()
            }),
            usage: run::UsageRecord::default(),
            session: outcome.session().map(str::to_owned),
            reason: None,
            signals: Vec::new(),
            stream_work,
            quota_evidence: quota_evidence.is_some()
                || events
                    .iter()
                    .any(|e| matches!(e, ProviderEvent::QuotaLimited { .. })),
        };
        let mut has_usage = false;
        // The adapter declares what one report means; the accumulator is the
        // only merge. A name we do not have a spec for reports nothing live.
        let usage_semantics = provenant_records::AdapterSpec::get(adapter.id())
            .map(|spec| spec.launch.usage)
            .unwrap_or_else(|| {
                provenant_records::UsageSemantics::new(
                    provenant_records::UsageScope::Step,
                    false,
                    false,
                )
            });
        let mut accumulator = provenant_providers::UsageAccumulator::new(usage_semantics);
        let mut early_stop = false;
        let mut result_fallback = false;
        for event in &events {
            match event {
                ProviderEvent::ResultFallback => result_fallback = true,
                ProviderEvent::Text(text) => decoded.result.push_str(text),
                ProviderEvent::MessageStart => {
                    if !decoded.result.is_empty() && !decoded.result.ends_with('\n') {
                        decoded.result.push('\n');
                    }
                }
                ProviderEvent::EarlyStop { .. } => {
                    decoded.signals.push(run::SettlementSignal::ProviderStop);
                    early_stop = true;
                }
                ProviderEvent::CaptureSkipped { line, kind } => {
                    warn(
                        Warning::new(
                            provenant_records::warning::PROVIDER_CAPTURE_SKIPPED,
                            format!(
                                "provider capture at stdout.log line {line} was skipped: {kind} item could not be decoded"
                            ),
                            provenant_records::provenance::Source {
                                layer: provenant_records::provenance::Layer::Host,
                                origin: Some("stdout.log".into()),
                            },
                        )
                        .subject(format!("stdout.log:{line}")),
                    );
                }
                ProviderEvent::Usage(report) => {
                    has_usage = true;
                    accumulator.push(report.clone());
                }
                _ => {}
            }
        }
        let (tokens, cost) = accumulator.total();
        decoded.usage.tokens = tokens;
        decoded.usage.cost = cost;
        decoded.usage.source = UsageSource::Stream;
        // Provider config-deprecation notices are advice, not failures. Show
        // each distinct notice once per attempt beside the applied route,
        // naming the config file the provider reported. The same notice can
        // also arrive on stderr; collapsing both channels here keeps one
        // warning even when Codex prints the key twice.
        let scan_stderr = provenant_records::AdapterSpec::get(adapter.id())
            .is_some_and(|spec| spec.launch.stderr_config_notices);
        report_config_notices(&events, stderr, scan_stderr);
        if provenant_records::AdapterSpec::get(adapter.id())
            .is_some_and(|spec| spec.launch.deduplicate_result)
        {
            // The provider can repeat the whole answer across its streamed response and
            // result, or within the result itself. Leave distinct text intact.
            let answer = decoded.result.trim();
            let mut middle = answer.len() / 2;
            while !answer.is_char_boundary(middle) {
                middle -= 1;
            }
            let (left, right) = answer.split_at(middle);
            let first = left.trim_end();
            let second = right.trim_start();
            if !first.is_empty() && first == second && first.len() + second.len() < answer.len() {
                decoded.result = first.to_owned();
            }
        }
        if provenant_records::AdapterSpec::get(adapter.id())
            .is_some_and(|spec| spec.launch.exit_route)
        {
            decoded.observed_route = Some(run::RouteRecord {
                source: Some("command_exit".into()),
                account_key: account_key.clone(),
                ..route.clone()
            });
            if exit.stdout.bytes > captured_stdout_len as u64 {
                decoded
                    .result
                    .insert_str(0, "[output truncated; retained tail]\n");
            }
        }
        if result_event_usage && !has_usage {
            let has_result = stdout.split(|&b| b == b'\n').any(|line| {
                serde_json::from_slice::<serde_json::Value>(line)
                    .is_ok_and(|event| event["type"] == "result")
            });
            decoded.usage.absence_reason = Some(
                if has_result {
                    "absent: result event has no usage"
                } else {
                    "absent: no result event"
                }
                .to_owned(),
            );
        }
        let failure_cause = if events.contains(&ProviderEvent::AuthRequired) {
            provenant_providers::FailureCause::AuthRequired
        } else {
            adapter.failure_cause(stderr)
        };
        let auth = failure_cause == provenant_providers::FailureCause::AuthRequired;
        // The host handed this lane a copy of the account's access token at
        // launch, after its identity probe passed, so a 401 now means the copy
        // was renewed away or expired, not that the account needs a login.
        let lane_token = auth
            && provenant_records::AdapterSpec::get(adapter.id())
                .is_some_and(|spec| spec.launch.launch_token_refresh);
        let provider_failed = outcome.status() == OutcomeStatus::Failed
            && failure_cause == provenant_providers::FailureCause::Provider;
        (decoded.outcome, decoded.reason) = match outcome.status() {
            OutcomeStatus::Success => (run::Outcome::Succeeded, None),
            _ if auth && outcome.status() != OutcomeStatus::Success => {
                let config = self
                    .roots
                    .and_then(|roots| crate::config_reads::read_for(roots, "run").ok());
                let key = route.account_key.as_deref();
                // Preparation marks a route that launched on a registered lane
                // token; a rotating login copy carries no mark.
                let registered_token = route
                    .registered_lane_token
                    .or(route.lane_token)
                    .unwrap_or(false);
                let entries = config
                    .iter()
                    .flat_map(|config| config.domains.accounts.entries.values());
                let reason = if lane_token && registered_token {
                    crate::quota::registered_lane_token_diagnostic(entries, adapter.id(), key)
                } else if lane_token {
                    decoded.cause = Some(run::CauseKind::LaneTokenLost);
                    crate::quota::lane_token_lost_diagnostic(entries, adapter.id(), key)
                } else if config.is_some() {
                    crate::quota::account_login_diagnostic(
                        entries,
                        &[],
                        adapter.id(),
                        key,
                        &provenant_records::RouteExclusionReason::AuthRequired,
                    )
                } else {
                    provenant_records::diagnostic::ProviderFailureFact::AuthRequired
                        .reason()
                        .into()
                };
                (run::Outcome::AuthRequired, Some(reason))
            }
            OutcomeStatus::Refused => (run::Outcome::Rejected, Some("provider refused".into())),
            OutcomeStatus::Failed => (run::Outcome::Failed, Some("provider failed".into())),
            OutcomeStatus::Partial => {
                decoded.complete = false;
                (
                    run::Outcome::Failed,
                    Some("provider output is partial".into()),
                )
            }
            OutcomeStatus::Malformed => {
                decoded.complete = false;
                (
                    run::Outcome::Failed,
                    Some(
                        outcome
                            .protocol_error()
                            .unwrap_or("provider protocol is malformed")
                            .into(),
                    ),
                )
            }
        };
        if decoded.reason.is_none() {
            decoded.reason = rollout_error;
        }
        if result_fallback && decoded.outcome == run::Outcome::Succeeded {
            decoded.reason.get_or_insert_with(|| {
                "result event was empty; used the last non-empty assistant message".into()
            });
        }
        if decoded.outcome == run::Outcome::Succeeded && early_stop {
            decoded.cause = Some(run::CauseKind::ProviderEarlyStop);
            decoded.reason = Some(
                provenant_records::diagnostic::ProviderFailureFact::EarlyStop
                    .reason()
                    .into(),
            );
        }
        if let Some(ProviderEvent::Denied { action }) = events
            .iter()
            .find(|event| matches!(event, ProviderEvent::Denied { .. }))
        {
            if decoded.outcome == run::Outcome::Failed
                && provider_failed
                && code == Some(0)
                && !timed_out
                && !events
                    .iter()
                    .any(|event| matches!(event, ProviderEvent::Error))
            {
                // The provider reported the refusal in a structured field and
                // produced no answer: a distinct failed state, never `succeeded`.
                // The action name is adapter-validated; paths stay in the capture.
                decoded.outcome = run::Outcome::PermissionDenied;
                decoded.reason = Some(format!(
                    "{}; denied action: {action}",
                    provenant_records::diagnostic::ProviderFailureFact::Denied.reason()
                ));
            }
        } else if let Some(ProviderEvent::QuotaLimited {
            message: _,
            pool,
            resets_in_seconds,
        }) = events
            .iter()
            .find(|event| matches!(event, ProviderEvent::QuotaLimited { .. }))
        {
            decoded.outcome = run::Outcome::QuotaLimited;
            if pool.as_deref() == Some("opencode-free") {
                decoded.cause = Some(run::CauseKind::FreePoolQuota);
            }
            let fact = provenant_records::diagnostic::ProviderFailureFact::Quota {
                free_pool: pool.as_deref() == Some("opencode-free"),
            };
            // Routing reads the shared quota store, which a lane can neither
            // read nor write: a lane refusal stays in the attempt reason. A
            // refusal without a pool holds only this model on a known account.
            let lane = std::env::var_os(provenant_core::RUN_STATE_DIRECTORY_ENV).is_some();
            if quota_evidence.is_none() && !lane && (pool.is_some() || route.account_key.is_some())
            {
                if let Some(state_root) = state_root {
                    let now = SystemClock::new().unix_seconds();
                    let resets = resets_in_seconds
                        .and_then(|seconds| i64::try_from(seconds).ok())
                        .and_then(|seconds| now.checked_add(seconds));
                    crate::quota::persist_provider_refusal(
                        state_root,
                        route,
                        pool.as_deref(),
                        now,
                        resets,
                    )
                    .map_err(|e| e.to_string())?;
                } else if self.roots.is_some() {
                    return Err("quota evidence has no state root".into());
                }
            }
            decoded.reason = Some(quota_reason(
                fact.reason(),
                route.account_label.as_deref(),
                quota_evidence.as_ref().map_or_else(
                    || {
                        resets_in_seconds
                            .and_then(|seconds| i64::try_from(seconds).ok())
                            .and_then(|seconds| {
                                SystemClock::new().unix_seconds().checked_add(seconds)
                            })
                    },
                    |evidence| evidence.resets,
                ),
            ));
        } else if let Some((outcome, fact)) = events.iter().find_map(|event| match event {
            ProviderEvent::RateLimited { .. } => Some((
                run::Outcome::RateLimited,
                provenant_records::diagnostic::ProviderFailureFact::RateLimit,
            )),
            ProviderEvent::ModelUnavailable { .. } => Some((
                run::Outcome::ModelUnavailable,
                provenant_records::diagnostic::ProviderFailureFact::ModelUnavailable,
            )),
            ProviderEvent::ModelOverloaded { .. } => Some((
                run::Outcome::ModelUnavailable,
                provenant_records::diagnostic::ProviderFailureFact::Capacity,
            )),
            _ => None,
        }) {
            let mut capacity_config_failed = false;
            if fact == provenant_records::diagnostic::ProviderFailureFact::Capacity
                && (host_settlement
                    || std::env::var_os(provenant_core::RUN_STATE_DIRECTORY_ENV).is_none())
                && let Some(roots) = self.roots
            {
                match crate::config_reads::read_for(roots, "run") {
                    Ok(config) => {
                        let duration = config.domains.routing.capacity_cooldown_seconds;
                        if duration != 0 {
                            // Capacity evidence is advisory; failure must not affect settlement.
                            let _ = crate::quota::persist_capacity_cooldown(
                                self.state_root.unwrap_or_else(|| roots.state.as_path()),
                                route,
                                SystemClock::new().unix_seconds(),
                                duration,
                            );
                        }
                    }
                    Err(_) => capacity_config_failed = true,
                }
            }
            decoded.outcome = outcome;
            let mut reason = fact.reason().to_owned();
            if capacity_config_failed {
                reason.push_str("; capacity cooldown configuration unavailable");
            }
            decoded.reason = Some(reason);
        } else if !auth
            && let Some((typed, message)) = events.iter().find_map(|event| match event {
                ProviderEvent::Unclassified { message } => Some((None, message)),
                // A dropped connection and a failed provider store keep their own
                // typed cause, so the stop table (not the provider's text) decides
                // what follows: one retry for the first, the chair for the second.
                ProviderEvent::TransportLost { message } => {
                    Some((Some(run::CauseKind::ProviderTransportLost), message))
                }
                ProviderEvent::StoreFailed { message } => {
                    Some((Some(run::CauseKind::ProviderStoreFailed), message))
                }
                _ => None,
            })
        {
            decoded.outcome = run::Outcome::Unclassified;
            if typed.is_some() {
                decoded.cause = typed;
            }
            // A diagnostic replaces the provider's untrusted text.
            let diagnosed = provenant_records::AdapterSpec::get(adapter.id())
                .is_some_and(|spec| spec.launch.stdout_error_diagnostic)
                && provenant_providers::opencode::stdout_error_diagnostic(
                    stdout,
                    route.model.as_deref(),
                    route.effort.as_deref(),
                )
                .is_some();
            // The cause names itself; the provider's bounded text follows it
            // unless a diagnostic replaced that text.
            let label = typed.map_or("unclassified provider error", |cause| cause.detail());
            decoded.reason = Some(if message.is_empty() || diagnosed {
                label.into()
            } else {
                format!("{label}: {}", provenant_core::bounded_line(message, 512))
            });
        }
        if provenant_records::AdapterSpec::get(adapter.id())
            .is_some_and(|spec| spec.launch.stdout_error_diagnostic)
            && let Some(note) = provenant_providers::opencode::stdout_error_diagnostic(
                stdout,
                route.model.as_deref(),
                route.effort.as_deref(),
            )
        {
            decoded.reason = Some(match decoded.reason.take() {
                Some(reason) => format!("{reason}; {note}"),
                None => note.clone(),
            });
            if !decoded.result.is_empty() {
                decoded.result.push_str("\n\n");
            }
            decoded.result.push_str(&note);
            decoded.result.push('\n');
        }
        if let Some(ProviderEvent::DeniedNote { .. }) = events
            .iter()
            .find(|event| matches!(event, ProviderEvent::DeniedNote { .. }))
        {
            let note = provenant_records::diagnostic::ProviderFailureFact::Denied.reason();
            decoded.reason = Some(match decoded.reason.take() {
                Some(reason) => format!("{reason}; {note}"),
                None => note.into(),
            });
        }
        if decoded.outcome == run::Outcome::Succeeded
            && std::env::var_os(provenant_core::RUN_STATE_DIRECTORY_ENV).is_none()
            && let Some(state_root) = state_root
        {
            // Housekeeping must not change a successful lane's outcome.
            let _ = crate::quota::persist_provider_success(
                state_root,
                route,
                SystemClock::new().unix_seconds(),
            );
        }
        // Issue #3551: the provider's own refusal is classified as usual when
        // the model does not exist. An uncatalogued model was already tried
        // with a warning at resolve and launch time; no catalogue-specific
        // note is appended here, so the provider's words stand on their own.
        Ok(decoded)
    }
}
fn route_request(task: &run::TaskRequest) -> Result<provenant_routing::RouteRequest, String> {
    let model = |text: &str| ModelId::parse(text).map_err(|error| error.to_string());
    let (choice, effort) = match &task.route {
        run::RequestedRoute::Adapter { .. } => {
            return Err("model-less adapter routes are prepared directly".into());
        }
        run::RequestedRoute::Model {
            model: id, effort, ..
        } => (RouteChoice::Model(model(id)?), effort.clone()),
        run::RequestedRoute::Named { name, effort, .. }
        | run::RequestedRoute::Review { name, effort, .. } => (
            RouteChoice::NamedRoute(RouteName::parse(name).map_err(|error| error.to_string())?),
            effort.clone(),
        ),
    };
    Ok(provenant_routing::RouteRequest {
        intent: provenant_routing::RouteIntent {
            writes: run::Service::has_writes(task.writer.is_some(), &task.access.write_roots),
            network: Some(task.access.network(task.writer.is_some())),
            image_input: !task.access.attachments.is_empty(),
            skill_location: task.profile.require_skill_location,
            workload: task
                .route
                .workload(&task.profile)
                .map_err(|error| error.to_string())?,
        },
        choice,
        effort,
        fallback: Fallback::None,
        confidential: task.profile.confidential,
    })
}

/// An open store and the identity it is scoped to.
pub struct Session {
    pub store: run::RunStore,
    pub context: run::ExecutionContext,
    pub chair: Option<Result<provenant_records::custody::Chair, String>>,
}
impl Session {
    pub fn service(&self) -> run::Service<'_> {
        run::Service::new(&self.store)
    }
}
fn request<'a>(clock: &'a SystemClock, cancel: &'a CancelToken) -> Result<run::Request<'a>, Fail> {
    Ok(run::Request { clock, cancel })
}
fn execution_context(edge: &Edge<'_>) -> Result<run::ExecutionContext, Fail> {
    let (roots, project_id, actor_id) =
        crate::fabric::identity(edge.roots.clone(), edge.home, edge.cwd).map_err(|error| {
            match error {
                // A configuration problem is not an identity problem.
                crate::fabric::EdgeError::Config(error) => Fail::config(Status::Invalid, error),
                error => Fail::new(Status::Error, ErrorKind::Identity, error.to_string()),
            }
        })?;
    Ok(run::ExecutionContext {
        state_root: roots.state.clone(),
        project_id,
        actor_id,
        read_prompts: true,
    })
}
fn open(edge: &Edge<'_>, call: &run::Request<'_>) -> Result<Session, Fail> {
    let fabric = if crate::fabric::in_lane() {
        crate::fabric::Context::open_read_only(edge.roots.clone(), edge.home, edge.cwd)
    } else {
        crate::fabric::Context::open(edge.roots.clone(), edge.home, edge.cwd)
    }
    .map_err(|error| match error {
        crate::fabric::EdgeError::Config(error) => Fail::config(Status::Invalid, error),
        error => Fail::new(Status::Error, ErrorKind::Identity, error.to_string()),
    })?;
    let context = run::ExecutionContext {
        state_root: fabric.roots.state.clone(),
        project_id: fabric.identity.project,
        actor_id: fabric.identity.inbox.actor,
        read_prompts: true,
    };
    let chair = (!fabric.in_lane)
        .then(|| crate::fabric::current_chair(&fabric).map_err(|error| error.to_string()));
    let mut store =
        run::RunStore::open(&context, call)?.with_writer_registry(edge.roots.state.as_path());
    // Inside a lane the host binding may be unreadable; the trace then omits it.
    if let Ok(host) = provenant_config::bind_host(edge.roots) {
        store = store.with_host(host);
    }
    Ok(Session {
        store,
        context,
        chair,
    })
}
fn open_read_only(
    edge: &Edge<'_>,
    call: &run::Request<'_>,
) -> Result<(run::ExecutionContext, Option<run::RunStore>), Fail> {
    let context = execution_context(edge)?;
    let store = read_only_store(&context, edge.roots.state.as_path(), call)?;
    Ok((context, store))
}
/// [`open_read_only`] whose store open waits on a contended store for at most
/// `busy`.
fn open_read_only_within(
    edge: &Edge<'_>,
    call: &run::Request<'_>,
    busy: std::time::Duration,
) -> Result<(run::ExecutionContext, Option<run::RunStore>), Fail> {
    let context = execution_context(edge)?;
    let store = run::RunStore::open_read_only_within(&context, call, busy)?
        .map(|store| store.with_writer_registry(edge.roots.state.as_path()));
    Ok((context, store))
}
/// The read-only open of `context`'s store. Like the writable open, it reads
/// the host admission ledger from the host state root: in a nested lane
/// the store is a child directory with no ledger of its own, and without the
/// host root `lanes` reads no spacing and calls every spacing wait host capacity.
fn read_only_store(
    context: &run::ExecutionContext,
    host_state: &Path,
    call: &run::Request<'_>,
) -> Result<Option<run::RunStore>, Fail> {
    Ok(run::RunStore::open_read_only(context, call)?
        .map(|store| store.with_writer_registry(host_state)))
}
fn now(clock: &dyn Clock) -> Result<WallTime, Fail> {
    clock
        .wall_now()
        .map_err(|error| Fail::new(Status::Error, ErrorKind::Time, error.to_string()))
}

#[cfg(test)]
#[path = "run/tests/pipeline.rs"]
mod pipeline_tests;

/// Report the sheet's review age in JSON and, once stale, in the human text.
fn attach_freshness(
    prices: &provenant_telemetry::PriceTable,
    data: &mut Value,
    human: &mut String,
    next: &mut Vec<provenant_records::command_result::NextStep>,
) -> Result<(), Fail> {
    let today = jiff::Timestamp::from_microsecond(now(&SystemClock::new())?.as_micros())
        .map_err(|error| Fail::new(Status::Error, ErrorKind::Time, error.to_string()))?
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date();
    let freshness = prices.freshness(today);
    if freshness.stale {
        human.insert_str(
            0,
            &format!(
                "price sheet reviewed {} days ago ({}), over the {}-day limit\n",
                freshness.age_days,
                freshness.reviewed_at,
                freshness.max_age_days.unwrap_or(0)
            ),
        );
        next.push(provenant_records::command_result::NextStep::from_command(
            "provenant telemetry prices refresh",
            "review and refresh the stale price sheet",
        ));
    }
    data["price_freshness"] = json!(freshness);
    let sources = prices.sources();
    if !sources.is_empty() {
        data["price_sources"] = json!(sources);
        for source in &sources {
            human.push_str(&format!(
                "price {}/{} source={}\n",
                source.provider, source.model, source.source
            ));
        }
    }
    for warning in prices.warnings() {
        human.push_str(&format!("warning: {warning}\n"));
    }
    Ok(())
}

fn grouped_token_count(
    first: &provenant_telemetry::TokenTotal,
    second: &provenant_telemetry::TokenTotal,
    third: &provenant_telemetry::TokenTotal,
) -> String {
    let known = u128::from(first.known) + u128::from(second.known) + u128::from(third.known);
    let missing =
        u128::from(first.missing) + u128::from(second.missing) + u128::from(third.missing);
    if missing == 0 {
        known.to_string()
    } else {
        format!(">={known} ({missing} unknown)")
    }
}

fn summary_verdict_key(verdict: &str) -> String {
    provenant_records::workflow::ReviewVerdict::from_token(verdict).map_or_else(
        || verdict.to_ascii_lowercase(),
        |verdict| verdict.as_token().to_owned(),
    )
}

#[cfg(test)]
#[test]
fn graph_summary_uses_canonical_review_tokens() {
    for (stored, key) in [
        ("VERDICT: PASS", "APPROVE"),
        ("PASS", "APPROVE"),
        ("VERDICT: APPROVE", "APPROVE"),
        ("VERDICT: FAIL", "REQUEST_CHANGES"),
        ("FAIL", "REQUEST_CHANGES"),
        ("VERDICT: APPROVE_WITH_NITS", "APPROVE_WITH_NITS"),
        ("VERDICT: INCONCLUSIVE", "INCONCLUSIVE"),
        ("repair", "repair"),
        ("LANDED", "landed"),
    ] {
        assert_eq!(summary_verdict_key(stored), key);
    }
}

fn graph_quality_rows(
    facts: &[&provenant_records::AttemptFact],
    store: Option<&run::RunStore>,
    call: &run::Request<'_>,
    state_root: &provenant_core::StateRoot,
    project: provenant_core::ProjectId,
) -> Result<Vec<Value>, Fail> {
    use provenant_fabric_runtime::graph::FileJournal;
    let graph_ids: std::collections::BTreeSet<_> = facts
        .iter()
        .filter_map(|fact| fact.context.as_ref()?.graph_id.clone())
        .collect();
    let mut rows = Vec::new();
    for graph_id in graph_ids {
        let checkpoint =
            match FileJournal::read_materialised_checkpoint(state_root, project, &graph_id) {
                Ok(Some(checkpoint)) => checkpoint,
                Ok(None) => {
                    rows.push(json!({"graph_id": graph_id, "checkpoint": "missing"}));
                    continue;
                }
                Err(_) => {
                    rows.push(json!({"graph_id": graph_id, "checkpoint": "unavailable"}));
                    continue;
                }
            };
        let mut verdicts = BTreeMap::<String, u64>::new();
        let (findings, initial_rounds, repair_rounds) = graph_quality_counts(&checkpoint.nodes);
        for node in &checkpoint.nodes {
            if let Some(gate) = &node.gate {
                *verdicts
                    .entry(
                        if gate.passed {
                            "gate_pass"
                        } else {
                            "gate_fail"
                        }
                        .into(),
                    )
                    .or_default() += 1;
            }
            if let Some(verdict) = node
                .outputs
                .as_ref()
                .and_then(|outputs| outputs.verdict.as_ref())
            {
                *verdicts.entry(summary_verdict_key(verdict)).or_default() += 1;
            }
        }
        let in_graph: Vec<_> = facts
            .iter()
            .copied()
            .filter(|fact| {
                fact.context
                    .as_ref()
                    .and_then(|context| context.graph_id.as_deref())
                    == Some(graph_id.as_str())
            })
            .collect();
        let partial = signals_value(partial_signal_counts(&in_graph, store, call));
        rows.push(json!({
            "graph_id": graph_id,
            "checkpoint": "read",
            "checkpoint_scope": "latest_snapshot",
            "successful": checkpoint.successful(),
            "verdicts": verdicts,
            "findings": findings,
            "initial_rounds": initial_rounds,
            "repair_rounds": repair_rounds,
            "signals": partial,
        }));
    }
    Ok(rows)
}

/// Advisory partial-finish signals by name over the given attempts.
fn partial_signal_counts(
    facts: &[&provenant_records::AttemptFact],
    store: Option<&run::RunStore>,
    call: &run::Request<'_>,
) -> Result<BTreeMap<String, u64>, String> {
    let mut partial = BTreeMap::new();
    if let Some(store) = store {
        for fact in facts {
            let record = store
                .record(fact.attempt_id, call)
                .map_err(|error| unavailable_cause(&error))?;
            for signal in record.signals {
                *partial.entry(signal.as_str().to_owned()).or_default() += 1;
            }
        }
    }
    Ok(partial)
}

/// The bounded cause of a run-store read that could not be completed. Only
/// the error's kind and safe fields are named, never its source text.
fn unavailable_cause(error: &run::RunError) -> String {
    safe_cause(error).unwrap_or_else(|| ErrorKind::from(error).summary().to_owned())
}

/// Why the quota history could not be read, without its source text.
pub(crate) fn history_unavailable_cause(error: &crate::quota::EdgeError) -> String {
    use crate::quota::EdgeError as E;
    use provenant_os::fs::FsError;
    match error {
        E::Run(error) => unavailable_cause(error),
        E::Quota(error) => format!("quota history read failed: {error}"),
        E::Read { source, .. }
        | E::Fs(FsError::Io { source, .. } | FsError::ReadIo { source, .. }) => {
            format!("quota history read failed ({:?})", source.kind())
        }
        E::Encode(_) | E::Permissions | E::Time => {
            format!("quota history read failed: {error}")
        }
        _ => "quota history read failed".to_owned(),
    }
}

/// A non-refused run error's cause, from its variant and typed fields only.
/// Variants whose text carries a source error, a path or caller text name
/// just their safe parts, or nothing; the error code still names the kind.
fn safe_cause(error: &run::RunError) -> Option<String> {
    use provenant_os::fs::FsError;
    use run::RunError as E;
    let fixed = matches!(
        error,
        E::Delivery { .. }
            | E::IntegrationHeadMoved
            | E::IntegrationParentBusy { .. }
            | E::IntegrationConflict { .. }
            | E::OriginDefaultCollision
            | E::ProtectedDeliveryBranch
            | E::GitUnavailable
            | E::AttemptReservationRetained
            | E::Validation(_)
            | E::InvalidTaskTitle(_)
            | E::WriterHeadNotLaneBranch
            | E::WriterSourceMismatch { .. }
            | E::ReviewAcceptanceRequired
            | E::ObjectImportLimit(_)
            | E::PublicationDiverged { .. }
            | E::PublicationConflict { .. }
            | E::PublicationUnrelated { .. }
            | E::PublicationRewound { .. }
            | E::Version(_)
            | E::OperationConflict
            | E::NotFound
            | E::Nonterminal
            | E::ProviderStateExpired
            | E::Conflict
            | E::GenerationConflict { .. }
            | E::TooLarge { .. }
            | E::PromptTooLarge { .. }
            | E::Input { .. }
            | E::TerminalRecoveryRequired
            | E::Refused
            | E::DepthExceeded { .. }
            | E::DepthOverflow
            | E::Capacity
            | E::Contention
            | E::Cancelled
            | E::Publication(_)
            | E::Sqlite(_)
            | E::Path(_)
    );
    let cause = match error {
        _ if fixed => error.to_string(),
        E::OperationIo {
            operation, source, ..
        } => format!("run I/O operation {operation} failed ({:?})", source.kind()),
        E::Filesystem(FsError::Io {
            operation, source, ..
        }) => format!("filesystem {operation} failed ({:?})", source.kind()),
        E::Filesystem(FsError::ReadIo { source, .. }) => {
            format!("filesystem read file failed ({:?})", source.kind())
        }
        E::WorktreeMissing(path) => format!(
            "local worktree {} does not exist; create it with `provenant worktree create`",
            path.display()
        ),
        _ => return None,
    };
    Some(provenant_core::bounded_line(&cause, 512))
}

/// Partial-signal counts, or a named unavailable field with its cause.
fn signals_value(counts: Result<BTreeMap<String, u64>, String>) -> Value {
    match counts {
        Ok(counts) => json!(counts),
        Err(cause) => json!({"unavailable": cause}),
    }
}

fn graph_quality_counts(
    nodes: &[provenant_fabric_runtime::graph::NodeProgress],
) -> (u64, usize, usize) {
    let findings = nodes
        .iter()
        .filter(|node| node.children.is_empty())
        .map(|node| {
            node.outputs
                .as_ref()
                .map_or(0, |outputs| outputs.findings.len() as u64)
        })
        .sum();
    let mut executed = std::collections::BTreeSet::new();
    for node in nodes {
        let Some(round) = &node.round else {
            continue;
        };
        let attempted = node.attempts.iter().any(|attempt| attempt.launched);
        if attempted || node.gate.is_some() {
            executed.insert((round.loop_id.clone(), round.round));
        }
    }
    let initial = executed.iter().filter(|(_, round)| *round == 1).count();
    let repairs = executed.iter().filter(|(_, round)| *round > 1).count();
    (findings, initial, repairs)
}

fn totals_cache_read_share(totals: &provenant_telemetry::Totals) -> Option<f64> {
    let known =
        |total: &provenant_telemetry::TokenTotal| (total.missing == 0).then_some(total.known);
    provenant_routing::cache_read_share(
        known(&totals.usage.uncached_input),
        known(&totals.usage.cache_read),
        known(&totals.usage.cache_write),
    )
}

fn attempts_summary(totals: &provenant_telemetry::Totals) -> String {
    format!("{} attempts\n", totals.attempts)
}

fn stats_summary(report: &provenant_telemetry::StatsReport) -> String {
    let totals = &report.totals;
    let mut text = attempts_summary(totals);
    if totals.attempts == 0
        && let Some(project) = report.window.project
    {
        text.push_str(&format!(
            "no terminal attempts recorded for project {project}; run from its checkout to see its lanes\n"
        ));
    }
    // Only figures that exist: a source with no cache split adds no line, and
    // the JSON carries the counts of what was not reported.
    let mut share = |label: &str, rows: &[provenant_telemetry::CacheGroup]| {
        for row in rows.iter().filter(|row| row.cache.reporting > 0) {
            let name = [&row.provider, &row.model, &row.account]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            let name = if name.is_empty() {
                String::new()
            } else {
                format!(" {}", plain_text(&name, usize::MAX))
            };
            text.push_str(&format!(
                "cache read {label} [{}]{name}: {}\n",
                row.source,
                crate::quota::cache_share(&row.cache)
            ));
        }
    };
    share("by source", &report.cache.by_source);
    share("by model", &report.cache.by_model);
    share("by account", &report.cache.by_account);
    if let Some(chair) = &report.chair {
        let unread: u64 = chair.unread.values().sum();
        text.push_str(&format!(
            "chair: {} sessions on this host ({unread} unread)\n",
            chair.sessions
        ));
    }
    text
}

/// Offline lane timeline: terminal attempts as Chrome Trace Event JSON.
/// Load and validate the bundled price sheet text and table.
fn load_price_sheet(
    edge: &Edge<'_>,
) -> Result<
    (
        provenant_telemetry::ConfiguredPrices,
        provenant_telemetry::PriceTable,
    ),
    Fail,
> {
    let path = edge.assets.join("config/telemetry-prices.toml");
    let text = std::fs::read_to_string(&path).map_err(|error| {
        Fail::new(
            Status::Error,
            ErrorKind::Prices,
            format!("{}: {error}", path.display()),
        )
    })?;
    let config = toml_edit::de::from_str::<provenant_telemetry::ConfiguredPrices>(&text)
        .map_err(|error| Fail::new(Status::Error, ErrorKind::Prices, error.to_string()))?;
    let project = edge.roots.checkout();
    let layered = provenant_telemetry::prices_overlay::load(
        edge.assets,
        edge.roots.state.as_path(),
        Some(project),
    )
    .map_err(|error| Fail::new(Status::Error, ErrorKind::Prices, error.to_string()))?;
    Ok((config, layered.table))
}

/// Read one price document from a file or fetch it over HTTPS.
fn price_document(
    source: provenant_telemetry::refresh::Source,
    file: Option<&Path>,
    home: &Path,
) -> Result<(Value, String), Fail> {
    use provenant_os::exec::{ExecOptions, Executor, StreamPolicy, SystemExecutor, Termination};
    const LIMIT: usize = 64 * 1024 * 1024;
    let io = |message: String| Fail::new(Status::Error, ErrorKind::Io, message);
    let (bytes, origin) = if let Some(file) = file {
        let bytes =
            std::fs::read(file).map_err(|error| io(format!("{}: {error}", file.display())))?;
        (bytes, format!("file:{}", file.display()))
    } else {
        let url = source.url();
        let argv: Vec<std::ffi::OsString> = [
            "curl",
            "--disable",
            "--silent",
            "--show-error",
            "--fail",
            "--location",
            "--proto",
            "=https",
            "--connect-timeout",
            "5",
            "--max-time",
            "60",
            url,
        ]
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
        let mut options = ExecOptions::new(&argv, home, Duration::from_secs(65));
        options.stdin = Some(b"");
        options.stdout = StreamPolicy::Capture { limit: LIMIT };
        options.stderr = StreamPolicy::Discard;
        options.stop_on_output_limit = true;
        let out = SystemExecutor::new(1)
            .and_then(|executor| executor.execute(options))
            .map_err(|error| io(format!("{url}: {error}")))?;
        if out.timed_out || out.stdout.truncated || out.termination != Termination::Exit(0) {
            return Err(io(format!("{url}: fetch failed")));
        }
        (out.stdout.bytes, url.to_owned())
    };
    let document = serde_json::from_slice(&bytes).map_err(|error| {
        Fail::new(
            Status::Invalid,
            ErrorKind::Invalid,
            format!("{origin}: {error}"),
        )
    })?;
    Ok((document, origin))
}

pub fn prices_refresh(command: PricesRefresh, edge: &Edge<'_>) -> Reply {
    let mut out = reply(
        "telemetry prices refresh",
        prices_refresh_inner(command, edge),
    );
    // A proposal awaiting review is not a failure, but is not "nothing to do".
    if out.result.status == Status::Ok && out.result.data["clean"] == false {
        out.result.status = Status::Pending;
    }
    out
}
/// True when both paths name one file, through symlinks, `..` or hard links.
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let resolve = |path: &Path| {
        let name = path.file_name()?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::canonicalize(parent).ok().map(|p| p.join(name))
    };
    let resolved = |path: &Path| std::fs::canonicalize(path).ok().or_else(|| resolve(path));
    if resolved(a).is_some_and(|a| Some(a) == resolved(b)) {
        return true;
    }
    matches!((std::fs::metadata(a), std::fs::metadata(b)), (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino())
}
fn prices_refresh_inner(command: PricesRefresh, edge: &Edge<'_>) -> Result<(Value, String), Fail> {
    use provenant_telemetry::refresh::{Source, propose};
    let (sheet, _) = load_price_sheet(edge)?;
    let out_path = edge.cwd.join(&command.out);
    if same_file(&out_path, &edge.assets.join("config/telemetry-prices.toml")) {
        return Err(Fail::new(
            Status::Invalid,
            ErrorKind::Invalid,
            "--out must not be the price sheet; the proposal never replaces it",
        ));
    }
    let (primary, cross) = match command.source {
        crate::PriceSource::Openrouter => (Source::Openrouter, Source::Litellm),
        crate::PriceSource::Litellm => (Source::Litellm, Source::Openrouter),
    };
    let file = |source| match source {
        Source::Openrouter => command.openrouter_file.as_deref(),
        Source::Litellm => command.litellm_file.as_deref(),
    };
    let home = edge.home;
    let (primary_doc, primary_origin) = price_document(primary, file(primary), home)?;
    let (cross_doc, cross_origin) = price_document(cross, file(cross), home)?;
    let clock = SystemClock::new();
    let fetched_at = jiff::Timestamp::from_microsecond(now(&clock)?.as_micros())
        .map_err(|error| Fail::new(Status::Error, ErrorKind::Time, error.to_string()))?;
    let parse = |source: Source, document: &Value, origin: &str| {
        source.parse(document).map_err(|error| {
            Fail::new(
                Status::Invalid,
                ErrorKind::Invalid,
                format!("{origin}: {error}"),
            )
        })
    };
    let primary_rates = parse(primary, &primary_doc, &primary_origin)?;
    let cross_rates = parse(cross, &cross_doc, &cross_origin)?;
    let proposal = propose(&sheet, (primary, &primary_rates), (cross, &cross_rates));
    let data = json!({
        "primary": {"source": primary, "url": primary_origin},
        "cross_check": {"source": cross, "url": cross_origin},
        "fetched_at": fetched_at.to_string(),
        "effective_from": fetched_at.to_zoned(jiff::tz::TimeZone::UTC).date().to_string(),
        "proposal": proposal,
        "applied": false,
        "proposal_file": command.out,
    });
    let text = serde_json::to_string_pretty(&data)
        .map_err(|error| Fail::new(Status::Error, ErrorKind::Io, error.to_string()))?;
    std::fs::write(&out_path, format!("{text}\n")).map_err(|error| {
        Fail::new(
            Status::Error,
            ErrorKind::Io,
            format!("{}: {error}", out_path.display()),
        )
    })?;
    let mut human = format!(
        "{} proposed rate changes, {} discrepancies above threshold, {} models missing from {}\nproposal written to {} (price sheet not edited)\n",
        proposal.changes.len(),
        proposal.discrepancies.len(),
        proposal.missing.len(),
        plain_text(&primary_origin, 256),
        command.out.display()
    );
    // Advisory prose, not a command suggestion: a proposal has no argv a
    // consumer could copy, so it stays in the human text without a `next:` line.
    if !proposal.is_clean() {
        human.push_str("review the proposal, then edit config/telemetry-prices.toml\n");
    }
    let mut data = data;
    data["clean"] = json!(proposal.is_clean());
    Ok((data, human))
}

pub fn trace(command: Trace, edge: &Edge<'_>) -> Reply {
    reply("telemetry trace", trace_inner(command, edge))
}
fn trace_inner(command: Trace, edge: &Edge<'_>) -> Result<(Value, String), Fail> {
    use run::AttemptReader;
    let since = command
        .since
        .map(|t| WallTime::from_micros(t.as_microsecond()))
        .transpose()
        .map_err(|error| Fail::new(Status::Invalid, ErrorKind::Invalid, error.to_string()))?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = request(&clock, &cancel)?;
    let selected = command
        .target
        .as_ref()
        .map(|target| key::resolve_target(edge, target, crate::Want::Work))
        .transpose()?;
    let keep = |context: Option<&provenant_records::run::WorkContext>| {
        selected
            .as_ref()
            .is_none_or(|resolved| key::context_matches(context, resolved))
    };
    let (_, store) = open_read_only(edge, &call)?;
    let mut facts = Vec::new();
    if let Some(store) = store {
        for fact in store.attempts(&call)? {
            let fact = fact?;
            if keep(fact.context.as_ref()) {
                facts.push(fact);
            }
        }
    }
    let mut hosts = provenant_telemetry::Hosts::default();
    let mut peers = Vec::new();
    if command.peers
        && let Some(found) = remote::peer_facts(edge, &keep)?
    {
        facts.extend(found.facts);
        hosts.local = Some(found.local);
        hosts.names = found.names;
        hosts.names.insert(found.local, "this host".to_owned());
        peers = found.hosts;
    }
    let trace = provenant_telemetry::trace(&facts, &hosts, since);
    let events = trace["traceEvents"].as_array().map_or(0, Vec::len);
    let bytes = serde_json::to_vec(&trace)
        .map_err(|error| Fail::new(Status::Error, ErrorKind::Io, error.to_string()))?;
    std::fs::write(&command.out, bytes).map_err(|error| {
        Fail::new(
            Status::Error,
            ErrorKind::Io,
            format!("{}: {error}", command.out.display()),
        )
    })?;
    let out = command.out.display().to_string();
    let mut human = format!("{events} events written to {out}; open in ui.perfetto.dev\n");
    for row in &peers {
        if let Some(error) = row["error"].as_str() {
            human.push_str(&format!(
                "peer {} not read: {}\n",
                row["host"].as_str().unwrap_or("?"),
                plain_text(error, usize::MAX)
            ));
        }
    }
    Ok((
        json!({ "out": out, "events": events, "peers": peers }),
        human,
    ))
}

/// A switch handoff is a snapshot of active lane IDs, never a parallel queue.
pub fn chair_snapshot(edge: &Edge<'_>) -> Result<(provenant_core::ProjectId, Vec<String>), Fail> {
    // Identity discovery has its own bounded Git and binding calls. Do not
    // charge that setup to the short store-read budget, especially on first use.
    let context = execution_context(edge)?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = run::Request {
        clock: &clock,
        cancel: &cancel,
    };
    // A handoff only reads lanes. A fresh store has none; avoid paying for
    // database creation, WAL setup and schema migrations just to discover that.
    let Some(store) = run::RunStore::open_read_only(&context, &call)? else {
        return Ok((context.project_id, Vec::new()));
    };
    let mut lanes = Vec::new();
    let mut after = 0;
    loop {
        let page = store.lanes(
            &run::LaneQuery {
                targets: vec![],
                all: false,
                limit: 100,
                after,
                newest_first: false,
                owner: None,
                unseen_after: None,
            },
            &call,
        )?;
        lanes.extend(
            page.lanes
                .iter()
                .map(|lane| format!("{} {}", lane.key, lane.attempt_id)),
        );
        if lanes.len() > 1024 {
            return Err(Fail::new(
                Status::Error,
                ErrorKind::Limit,
                "too many active lanes for a handoff",
            ));
        }
        match page.next {
            Some(next) => after = next,
            None => break,
        }
    }
    Ok((context.project_id, lanes))
}

/// One warning per distinct provider config-deprecation notice. The notice
/// can arrive as a decoded event and again on stderr with a different prefix
/// and source, so both are keyed by the notice text alone.
fn report_config_notices(events: &[ProviderEvent], stderr: &[u8], scan_stderr: bool) {
    use provenant_providers::codex::{
        config_deprecation_notice, config_notice_key, config_notice_source,
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut note = |message: &str, source: String| {
        let key = config_notice_key(message);
        if seen.insert(key.clone()) {
            warn(
                Warning::new(
                    provenant_records::warning::CONFIG_DEPRECATION,
                    format!(
                        "provider config deprecation ({source}): {}",
                        crate::bounded_text(&key, 512)
                    ),
                    provenant_records::provenance::Source {
                        layer: provenant_records::provenance::Layer::Host,
                        origin: Some(source.clone()),
                    },
                )
                .subject(source)
                .next_step(provenant_records::command_result::NextStep::condition(
                    "Fix the key or use providers.codex.clean_config.",
                )),
            );
        }
    };
    for event in events {
        if let ProviderEvent::Warning { message, source } = event {
            note(
                message,
                source.clone().unwrap_or_else(|| "config.toml".into()),
            );
        }
    }
    if scan_stderr {
        for line in stderr.split(|&byte| byte == b'\n') {
            let line = String::from_utf8_lossy(line);
            if config_deprecation_notice(&line) {
                note(&line, config_notice_source(&line));
            }
        }
    }
}

#[cfg(test)]
#[path = "run/tests/writer_disk.rs"]
mod writer_disk_tests;

#[cfg(test)]
#[path = "run/tests/lane_depth.rs"]
mod lane_depth_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod read_source_spelling_tests {
    use super::ReadSource;

    /// Every supported spelling round-trips, while retired names are refused.
    #[test]
    fn parses_the_read_source_vocabulary() {
        for value in ["auto", "live", "default_branch", "refs/heads/x"] {
            assert_eq!(ReadSource::parse(value).unwrap().to_string(), value);
        }
        for value in ["", "checkout", "local", "upstream"] {
            assert!(ReadSource::parse(value).is_err());
        }
    }

    /// The catalogue default and the spelling shared by every writer are the
    /// same live policy, and the reader accepts it.
    #[test]
    fn catalogue_default_and_writer_spelling_round_trip() {
        assert_eq!(
            ReadSource::Live.to_string(),
            provenant_config::READ_SOURCE_LIVE
        );
        let catalogue: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../config/harness-knobs.json"))
                .expect("knob catalogue");
        let default = catalogue["knobs"]["lanes.read_source"]["default"]
            .as_str()
            .expect("read_source default");
        assert_eq!(ReadSource::parse(default).unwrap(), ReadSource::Live);
    }
}
