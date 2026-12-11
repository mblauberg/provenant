//! Fabric process composition: fixed peer ingress and host observations.
mod graph_human;
mod graph_inputs;
mod graph_status;
pub(crate) mod host_events;
pub(crate) mod host_read;
pub(crate) mod invocation_deadline;
pub(crate) use graph_status::node_digests;
mod interface;
#[cfg(test)]
mod lane_read_tests;
mod refusal_detail;
mod source_policy;
mod subject;
pub(crate) mod unified;
pub(crate) use unified::{
    GraphCommand, check_targets, command_fail, final_status_rows, graph_listing, read_lane_graph,
    read_status_rows_with_recovery, status_line, superseded_notice, superseding_handle,
    unified_graph_command, unified_graph_output, unified_graph_result, unified_graph_steer,
    unified_graph_trace, unsettled_graphs,
};
pub(crate) mod gc_cleanup;
pub(crate) mod git_facts;
mod graph_auto_settle;
mod graph_document;
pub(crate) mod owner;
pub(crate) mod peer;
mod peer_source_binding;
pub(crate) mod progress;
mod queue_adoption;
mod queue_controls;
mod queue_delivery;
mod queue_dispatch;
pub(crate) mod queue_registry;
mod queue_scheduler;
mod queue_snapshot;
pub(crate) mod run_owner;
pub(crate) mod settlement;
mod steer;

pub(crate) use git_facts::*;
pub(crate) use owner::*;
pub(crate) use provenant_fabric_runtime::graph::GraphBaseBinding;
pub(crate) use run_owner::*;
pub(crate) use settlement::*;

pub(crate) use graph_document::publish_graph_document;
#[cfg(test)]
#[allow(unused_imports)]
use graph_human::graph_ci_waiting;
#[cfg(test)]
pub(crate) use graph_human::graph_human;
#[cfg(test)]
#[allow(unused_imports)]
use graph_human::graph_summary;
use graph_status::{graph_snapshot, graph_status_elapsed};
pub use peer::{hosts, peer};
pub(crate) use settlement::advance_live_graph;

#[cfg(any(test, feature = "fixture"))]
include!("fabric/facade_tests.rs");
#[cfg(any(test, feature = "fixture"))]
include!("fabric/graph_tests.rs");

use provenant_cli::fabric::Context;

use provenant_confinement::worktrees::WorkerObserver;
use provenant_core::{CancelToken, Clock, WaitBudget};
use provenant_fabric_runtime::relay::ServiceError;
use provenant_fabric_runtime::runs::{AttemptPage, RunCapabilities, RunEventsPage, RunResult};
use provenant_fabric_runtime::{
    coordination::{facade::*, *},
    hosts::*,
    identity::Identity,
};
use provenant_os::{clock::SystemClock, exec::SystemExecutor};
use std::{
    io,
    path::{Path, PathBuf},
    time::Instant,
};

pub(crate) fn scratch_prepare_error(
    error: provenant_confinement::worktrees::WorktreeError,
) -> FacadeError {
    use provenant_confinement::worktrees::WorktreeError;
    use provenant_os::fs::FsError;
    // Fixed text only: the lower error names paths. A lock that stayed held is
    // the contention signal, so say so instead of leaving a bare `io`.
    let cause = match &error {
        WorktreeError::Filesystem(FsError::LockTimeout { .. }) => {
            Some("the repository exclude lock stayed held past its wait budget")
        }
        WorktreeError::Filesystem(FsError::Cancelled { .. }) => {
            Some("waiting for the repository exclude lock was cancelled")
        }
        _ => None,
    };
    FacadeError::Io {
        delivery_limit: None,
        delivery_stage: None,
        resource: None,
        input_failure: None,
        cause: cause.map(Box::from),
        operation: format!("prepare project scratch: {error}"),
        path: Some(".provenant/scratch".into()),
    }
}

fn graph_writer_initialisation_error(
    commit: &str,
    error: provenant_confinement::worktrees::WorktreeError,
) -> FacadeError {
    use provenant_confinement::worktrees::WorktreeError;
    if let Some((operation, lock_failure)) = error.mutation_failure() {
        return FacadeError::GitMutationFailed {
            operation,
            lock_failure,
        };
    }
    match error {
        WorktreeError::RegistryLockTimeout { holder } => FacadeError::WriterLockBusy { holder },
        WorktreeError::LockBusy => FacadeError::WriterBusy { holder: None },
        WorktreeError::WriterBusy { holder } => FacadeError::WriterBusy { holder },
        WorktreeError::UnknownWriter => FacadeError::WriterUnknown,
        error @ WorktreeError::Dirty(_) => run_error(error.into()),
        error => FacadeError::DispatchRefused {
            fact: None,
            disk: None,
            reason: format!(
                "initialise graph writer at {commit}: {}",
                crate::worktrees::local_worktree_message(&error)
            ),
        },
    }
}

fn lane_timeout(deadline_seconds: Option<u64>, graph_timeout_seconds: u64) -> u64 {
    deadline_seconds
        .unwrap_or(graph_timeout_seconds)
        .min(graph_timeout_seconds)
}

#[derive(Debug, thiserror::Error)]
pub enum EdgeError {
    #[error(transparent)]
    Exec(#[from] provenant_os::exec::ExecError),
    #[error(transparent)]
    Config(#[from] provenant_config::ConfigError),
    #[error(transparent)]
    Fs(#[from] provenant_os::fs::FsError),
    #[error(transparent)]
    Identity(#[from] provenant_fabric_runtime::identity::IdentityError),
    #[error(transparent)]
    Utility(#[from] provenant_confinement::utility::UtilityError),
    #[error(transparent)]
    Coordination(#[from] CoordinationError),
    #[error(transparent)]
    Peer(#[from] PeerError),
    #[error(transparent)]
    Time(#[from] provenant_core::TimeError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("invalid Fabric setup")]
    Invalid,
}

pub(crate) struct Factory {
    pub(crate) context: Context,
    pub(crate) project_attribution: bool,
    pub(crate) clock: SystemClock,
    pub(crate) backoff: ThreadPause,
    pub(crate) executor: SystemExecutor,
    pub(crate) home: std::path::PathBuf,
    pub(crate) cwd: std::path::PathBuf,
    pub(crate) assets: PathBuf,
    pub(crate) host_launch: Option<provenant_run::HostLaunchContext>,
    pub(crate) workers: &'static dyn WorkerObserver,
}
impl Factory {
    /// Resolve against the selected checkout with this command's caps. The
    /// read-only resolver preserves separate Git directories, bare-linked
    /// checkouts and native alternates without granting mutation authority.
    fn resolve_base(
        &self,
        directory: &Path,
        reference: &str,
        facts: &provenant_confinement::worktrees::RepoFacts,
        cancel: &CancelToken,
    ) -> Result<provenant_core::GitOid, FacadeError> {
        let git =
            provenant_os::git::git_executable().ok_or_else(|| FacadeError::io("locate git"))?;
        let resolve = || -> Result<provenant_core::GitOid, FacadeError> {
            provenant_run::resolve_git_base_with_facts(&git, directory, reference, facts, cancel)
                .map_err(|error| match error {
                    provenant_run::RunError::Writer(error) => {
                        git_facts::repository_fact_error(error)
                    }
                    error => run_error(error),
                })?
                .parse()
                .map_err(|_| FacadeError::StateCorrupt)
        };
        self.resolve_base_with(directory, resolve, cancel)
    }

    /// The injected resolver is the seam the fetch-and-retry invariants pin.
    /// A base missing locally is fetched once; only a retry that still reports
    /// the base unresolvable becomes a host-state refusal. Cancellation and any
    /// other retry failure are preserved unchanged.
    fn resolve_base_with(
        &self,
        directory: &Path,
        resolve: impl Fn() -> Result<provenant_core::GitOid, FacadeError>,
        cancel: &CancelToken,
    ) -> Result<provenant_core::GitOid, FacadeError> {
        match resolve() {
            Ok(oid) => Ok(oid),
            Err(FacadeError::InvalidInput {
                detail: Some(InvalidInputDetail::UnresolvableBase(_)),
            }) => {
                // A launch base can be pinned to a commit that exists on the
                // clone's origin but is not local yet. Fetch before giving up
                // so a stale peer clone does not refuse a valid launch.
                let fetch = git_facts::fetch_base_from_origin(directory, cancel);
                match resolve() {
                    Ok(oid) => Ok(oid),
                    Err(FacadeError::InvalidInput {
                        detail: Some(InvalidInputDetail::UnresolvableBase(_)),
                    }) => Err(FacadeError::BaseFetchFailed {
                        clone: directory.to_string_lossy().into_owned(),
                        fetch,
                    }),
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Derive a review's comparison range from its bound inputs at launch.
    fn review_comparison_base(
        &self,
        directory: &Path,
        base: Option<&str>,
        subject: &str,
    ) -> Result<String, FacadeError> {
        let empty = || {
            FacadeError::invalid(InvalidInputDetail::Field(
            "review_empty_range: base and subject resolve to the same commit; select a subject with changes".into(),
        ))
        };
        // An absent base is not an empty range: there was nothing to compare.
        // Keep `review_empty_range` for two commits that really are equal.
        let base = base.ok_or_else(|| {
            FacadeError::invalid(InvalidInputDetail::Field(
                "review_base_unresolved: no base was resolved for the review subject; declare a base on the writer or supply review_base".into(),
            ))
        })?;
        if base == subject {
            return Err(empty());
        }
        let git =
            provenant_os::git::git_executable().ok_or_else(|| FacadeError::io("locate git"))?;
        let base = provenant_run::review_merge_base_between(&git, directory, subject, base)
            .map_err(run_error)?;
        if base == subject {
            return Err(empty());
        }
        Ok(base)
    }

    /// Reopen a retained graph directory without borrowing the caller's checkout.
    pub(crate) fn for_graph_directory(&self, directory: &Path) -> Result<Self, FacadeError> {
        let context = Context::open(self.context.roots.clone(), &self.home, directory)
            .map_err(|_| FacadeError::StateCorrupt)?;
        if context.identity.project != self.context.identity.project
            || context.in_lane != self.context.in_lane
        {
            return Err(FacadeError::StateCorrupt);
        }
        let mut host_launch = self.host_launch.clone();
        if let Some(host) = &mut host_launch {
            host.cwd = directory.to_path_buf();
        }
        Ok(Self {
            context,
            project_attribution: self.project_attribution,
            clock: SystemClock::new(),
            backoff: ThreadPause,
            executor: SystemExecutor::new(4).map_err(|_| FacadeError::StateCorrupt)?,
            home: self.home.clone(),
            cwd: directory.to_path_buf(),
            assets: self.assets.clone(),
            host_launch,
            workers: self.workers,
        })
    }

    #[allow(clippy::disallowed_methods)] // Native read-only store open deadline.
    pub(crate) fn coordination(&self) -> Result<CoordinationService<'_>, CoordinationError> {
        let ctx = &self.context;
        let cancel = CancelToken::new();
        if ctx.in_lane {
            let store = provenant_fabric_store::Store::open_read_only(
                &ctx.roots.state,
                Instant::now() + std::time::Duration::from_secs(5),
            )?
            .ok_or(provenant_fabric_store::Error::NotFound)?
            .live_read_only()?;
            return Ok(CoordinationService::new(
                store,
                ctx.identity.project,
                ctx.identity.inbox.actor,
                ctx.local_observation.clone(),
                &self.clock,
                &self.backoff,
            ));
        }
        CoordinationService::for_identity(
            &ctx.roots.state,
            &ctx.identity,
            &ctx.config,
            ctx.local_observation.clone(),
            &self.home,
            &self.cwd,
            &self.executor,
            &self.clock,
            &self.backoff,
            &cancel,
        )
    }
}
fn fair_probe_micros(remaining_micros: u64, probes_remaining: usize) -> Option<u64> {
    let probes_remaining = u64::try_from(probes_remaining).ok()?;
    let share = remaining_micros.checked_div(probes_remaining)?;
    (share > 0).then_some(share)
}
pub struct BoundFacade<'a> {
    factory: &'a Factory,
}
impl BoundFacade<'_> {
    /// Route a human inbox operation to its owner host: this host answers
    /// locally, a configured peer answers through the peer wire.
    pub(crate) fn inbox_owner(
        &mut self,
        input: provenant_fabric_runtime::inbox::InboxInput,
        host: Option<String>,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<provenant_fabric_runtime::inbox::InboxResult, ServiceError> {
        use provenant_fabric_runtime::inbox::{InboxInput, InboxReply};

        if let Some(result) = queue_controls::handle_inbox_control(
            self.factory,
            input.clone(),
            host.clone(),
            budget,
            cancel,
        )
        .map_err(ServiceError::from)?
        {
            return Ok(result);
        }

        let ctx = &self.factory.context;
        let Some(host) =
            host.filter(|host| host != "local" && host != &ctx.identity.host.to_string())
        else {
            return self.inbox_local(input, cancel).map_err(Into::into);
        };
        let error = |code: &str, message: String| ServiceError::InboxOwner {
            code: code.into(),
            message,
        };
        let remote =
            Context::open_read_only(ctx.roots.clone(), &self.factory.home, &self.factory.cwd)
                .map_err(|failure| error("inbox_unavailable", failure.to_string()))?;
        if matches!(
            input,
            InboxInput::Close { .. } | InboxInput::Acknowledge { .. }
        ) {
            return Err(error(
                "OWNER_LOCAL_ONLY",
                format!(
                    "inbox owner {host}: run this operation on the owner host or from the owning chair session"
                ),
            ));
        }
        let target = remote.peer_host(&host).ok_or_else(|| {
            error(
                "owner_unavailable",
                format!("inbox owner {host} is not configured"),
            )
        })?;
        match remote.peer(
            &self.factory.clock,
            target,
            PeerAction::Inbox {
                extra: Default::default(),
                input,
            },
            budget,
            cancel,
        ) {
            Ok(PeerResult::Inbox {
                data: InboxReply::Ok { result, .. },
                ..
            }) => Ok(*result),
            Ok(PeerResult::Inbox {
                data: InboxReply::Error { code, message, .. },
                ..
            }) => Err(error(&code, message)),
            Ok(_) => Err(error(
                "UNSUPPORTED_OWNER",
                "peer does not support inbox operations".into(),
            )),
            Err(failure) => {
                let code = match *failure.error {
                    FacadeError::LaunchUnknown { .. } => "ambiguous_outcome",
                    FacadeError::PeerVersion | FacadeError::PeerProtocolMismatch { .. } => {
                        "UNSUPPORTED_OWNER"
                    }
                    _ => "owner_unavailable",
                };
                Err(error(
                    code,
                    failure.detail.unwrap_or_else(|| failure.error.to_string()),
                ))
            }
        }
    }

    /// Route a lane control to the host that owns its target: this host
    /// delivers locally, a configured peer through the peer wire.
    pub(crate) fn control_owner(
        &mut self,
        input: provenant_fabric_runtime::control::ControlInput,
        host: Option<String>,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<provenant_fabric_runtime::control::ControlResult, ServiceError> {
        use provenant_fabric_runtime::control::{ControlInput, ControlReply};

        let ctx = &self.factory.context;
        let Some(host) =
            host.filter(|host| host != "local" && host != &ctx.identity.host.to_string())
        else {
            return self.control(input, budget, cancel).map_err(Into::into);
        };
        let error = |code: &str, message: String| ServiceError::ControlOwner {
            code: code.into(),
            message,
        };
        let remote =
            Context::open_read_only(ctx.roots.clone(), &self.factory.home, &self.factory.cwd)
                .map_err(|failure| error("control_unavailable", failure.to_string()))?;
        let target = remote.peer_host(&host).ok_or_else(|| {
            error(
                "owner_unavailable",
                format!("control owner {host} is not configured"),
            )
        })?;
        if let ControlInput::Steer {
            operation_id,
            graph_context: Some(_),
            ..
        } = &input
            && operation_id.is_none()
        {
            return Err(error(
                "steer_target_refused",
                "graph steer owner could not verify the accepted live attempt".into(),
            ));
        }
        match remote.peer(
            &self.factory.clock,
            target,
            PeerAction::Control {
                extra: Default::default(),
                input,
            },
            budget,
            cancel,
        ) {
            Ok(PeerResult::Control {
                data: ControlReply::Ok { result, .. },
                ..
            }) => Ok(*result),
            Ok(PeerResult::Control {
                data: ControlReply::Error { code, message, .. },
                ..
            }) => Err(error(&code, message)),
            Ok(_) => Err(error(
                "UNSUPPORTED_OWNER",
                "peer does not support control operations".into(),
            )),
            Err(failure) => {
                let code = match *failure.error {
                    FacadeError::LaunchUnknown { .. } => "ambiguous_outcome",
                    FacadeError::PeerVersion | FacadeError::PeerProtocolMismatch { .. } => {
                        "UNSUPPORTED_OWNER"
                    }
                    _ => "owner_unavailable",
                };
                Err(error(
                    code,
                    failure.detail.unwrap_or_else(|| failure.error.to_string()),
                ))
            }
        }
    }

    /// Run a human inbox operation on this host.
    fn inbox_local(
        &self,
        input: provenant_fabric_runtime::inbox::InboxInput,
        cancel: &CancelToken,
    ) -> Result<
        provenant_fabric_runtime::inbox::InboxResult,
        provenant_fabric_runtime::inbox::InboxError,
    > {
        let ctx = &self.factory.context;
        provenant_fabric_runtime::inbox::execute(
            &ctx.roots.state,
            &ctx.identity,
            &ctx.config,
            ctx.in_lane,
            &self.factory.clock,
            input,
            cancel,
            &|work, call| {
                provenant_cli::inbox::resolve_work(
                    &ctx.roots.state,
                    ctx.identity.project,
                    work,
                    call.clock,
                    call.cancel,
                )
            },
        )
    }
}

impl F3Facade for BoundFacade<'_> {
    fn control(
        &mut self,
        input: provenant_fabric_runtime::control::ControlInput,
        _budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<
        provenant_fabric_runtime::control::ControlResult,
        provenant_fabric_runtime::control::ControlError,
    > {
        let ctx = &self.factory.context;
        let edge = provenant_cli::run::Edge {
            roots: &ctx.roots,
            home: &self.factory.home,
            assets: &self.factory.assets,
            cwd: &self.factory.cwd,
        };
        let steer = |attempt: provenant_core::AttemptId,
                     operation: &provenant_core::OperationId,
                     text: &str,
                     now: bool,
                     call: &provenant_fabric_store::Request<'_>| {
            provenant_cli::steer::deliver_steer(
                &edge,
                &ctx.identity,
                attempt,
                operation,
                text,
                now,
                call,
            )
        };
        provenant_fabric_runtime::control::execute(
            &ctx.roots.state,
            &ctx.identity,
            &ctx.config,
            ctx.in_lane,
            &self.factory.clock,
            input,
            cancel,
            &|input, _| provenant_cli::steer::resolve_control(&edge, &ctx.identity, input),
            Some(&steer),
        )
    }
    fn refresh_events(
        &mut self,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<EventCoverage, FacadeError> {
        self.factory.pull_events(budget, cancel)
    }
    type Identity = Identity;
    type Run = RunResult;
    type Hosts = Vec<HostHealth>;
    fn identity(
        &mut self,
        _: IdentityInput,
        _: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<Identity, FacadeError> {
        if cancel.is_cancelled() {
            return Err(FacadeError::Cancelled);
        }
        Ok(self.factory.context.identity.clone())
    }
    fn run(
        &mut self,
        input: RunInput,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<RunResult, FacadeError> {
        BinaryRunOwner {
            factory: self.factory,
            allow_remote: true,
            actor: None,
            chair: None,
        }
        .run(input, budget, cancel)
    }
    fn graph(
        &mut self,
        input: GraphInput,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<provenant_fabric_runtime::graph::GraphRun, FacadeError> {
        self.factory.graph(input, budget, cancel)
    }
    fn output(
        &mut self,
        input: OutputInput,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<OutputResult, FacadeError> {
        BinaryRunOwner {
            factory: self.factory,
            allow_remote: true,
            actor: None,
            chair: None,
        }
        .output(input, budget, cancel)
    }
    fn hosts(
        &mut self,
        input: HostsInput,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<Vec<HostHealth>, FacadeError> {
        let HostsInput::Hosts { after, limit, .. } = input;
        let ctx = &self.factory.context;
        let mut candidates: std::collections::BTreeMap<
            provenant_core::HostId,
            Option<&provenant_fabric_runtime::config::Peer>,
        > = std::collections::BTreeMap::new();
        candidates.insert(ctx.identity.host, None);
        for peer in ctx.config.peers.values() {
            candidates.entry(peer.host).or_insert(Some(peer));
        }
        let selected = candidates
            .into_iter()
            .filter(|(host, _)| after.is_none_or(|cursor| *host > cursor))
            .take(limit as usize)
            .collect::<Vec<_>>();
        let mut probes_remaining = selected.iter().filter(|(_, peer)| peer.is_some()).count();
        let locator = (probes_remaining > 0)
            .then(|| ProjectLocator::new(&ctx.identity, &self.factory.home).ok())
            .flatten();
        let executable = (probes_remaining > 0)
            .then(|| {
                provenant_fabric_runtime::hosts::discover_ssh_executable(
                    ctx.config.ssh_executable.as_deref(),
                )
                .ok()
            })
            .flatten();
        let mut page = Vec::with_capacity(selected.len());
        for (host, peer) in selected {
            if cancel.is_cancelled() {
                return Err(FacadeError::Cancelled);
            }
            let Some(peer) = peer else {
                page.push(HostHealth {
                    protocol: Some(PROTOCOL),
                    features: Some(newest_feature_protocol()),
                    reason: None,
                    host,
                    available: true,
                    execution: Some(
                        BinaryRunOwner {
                            factory: self.factory,
                            allow_remote: true,
                            actor: None,
                            chair: None,
                        }
                        .capabilities()
                        .submit,
                    ),
                    readiness: None,
                });
                continue;
            };
            let mut health = HostHealth {
                protocol: None,
                features: None,
                reason: None,
                host,
                available: false,
                execution: None,
                readiness: Some(provenant_fabric_runtime::hosts::PeerReadiness::not_probed()),
            };
            let cap = fair_probe_micros(
                budget.remaining(self.factory.clock.mono_now()).as_micros(),
                probes_remaining,
            );
            probes_remaining = probes_remaining.saturating_sub(1);
            if let (Some(project), Some(executable), Some(cap)) =
                (locator.clone(), executable.clone(), cap)
            {
                let request = PeerRequest::new(
                    host,
                    ctx.identity.host,
                    ctx.identity.inbox.agent.clone(),
                    project,
                    PeerAction::Health {
                        extra: Default::default(),
                    },
                );
                let transport = SshTransport {
                    executor: &self.factory.executor,
                    clock: &self.factory.clock,
                    home: &self.factory.home,
                    cwd: &self.factory.cwd,
                    executable,
                    seconds: ctx.config.limits.peer_seconds,
                    probes: None,
                };
                let probe = transport.exchange_with_cap(
                    peer,
                    &request,
                    budget,
                    cancel,
                    std::time::Duration::from_micros(cap),
                );
                health.readiness = Some(
                    provenant_fabric_runtime::hosts::PeerReadiness::from_probe(&probe),
                );
                match probe {
                    Ok(PeerResponse {
                        result: PeerResult::Health { data: value, .. },
                        ..
                    }) => {
                        health.protocol = Some(PROTOCOL);
                        // The wire carries the peer's base fence, not its
                        // feature ceiling, so leave `features` absent rather
                        // than report this release's level for the peer.
                        health.reason = None;
                        health.host = value.host;
                        health.available = value.available;
                        health.execution = Some(value.execution);
                    }
                    Err(PeerError::ProtocolMismatch { remote, .. }) => {
                        health.protocol = Some(remote);
                        health.reason = Some("peer_version".into());
                    }
                    _ => {}
                }
            }
            page.push(health);
        }
        if cancel.is_cancelled() {
            return Err(FacadeError::Cancelled);
        }
        Ok(page)
    }
}

/// Retain lower-level diagnostics while naming the request that failed.
fn scope_io(error: FacadeError, scope: &str) -> FacadeError {
    match error {
        FacadeError::Io {
            operation,
            path,
            delivery_limit,
            delivery_stage,
            resource,
            input_failure,
            cause,
        } => {
            let prefix = format!("{scope}: ");
            let operation = if operation.starts_with(&prefix) {
                operation
            } else {
                format!("{scope}: {operation}")
            };
            FacadeError::Io {
                operation,
                path,
                delivery_limit,
                delivery_stage,
                resource,
                input_failure,
                cause,
            }
        }
        other => other,
    }
}

pub(crate) fn factory(
    globals: &provenant_cli::Globals,
    workers: &'static dyn WorkerObserver,
) -> Result<Factory, Box<dyn std::error::Error>> {
    factory_mode(globals, workers, false)
}

pub(crate) fn read_factory(
    globals: &provenant_cli::Globals,
    workers: &'static dyn WorkerObserver,
) -> Result<Factory, Box<dyn std::error::Error>> {
    factory_mode(globals, workers, true)
}

fn factory_mode(
    globals: &provenant_cli::Globals,
    workers: &'static dyn WorkerObserver,
    read_only: bool,
) -> Result<Factory, Box<dyn std::error::Error>> {
    let resolved = crate::roots::resolve(
        globals,
        crate::roots::Workspace::Project,
        crate::roots::Product::Required,
    )?;
    let context = if read_only {
        Context::open_inspection(resolved.roots, &resolved.home, &resolved.project)?
    } else if provenant_cli::fabric::in_lane() {
        Context::open_read_only(resolved.roots, &resolved.home, &resolved.project)?
    } else {
        Context::open(resolved.roots, &resolved.home, &resolved.project)?
    };
    Ok(Factory {
        project_attribution: crate::usage::attribution_enabled(&context.roots),
        context,
        clock: SystemClock::new(),
        backoff: ThreadPause,
        executor: SystemExecutor::new(4)?,
        home: resolved.home,
        cwd: resolved.project.clone(),
        assets: resolved.assets,
        host_launch: None,
        workers,
    })
}

mod graph_execution;
mod wake_queue;
use graph_execution::*;
pub(crate) use graph_execution::{Announce, tick_graphs};

#[cfg(test)]
#[allow(
    unused_imports,
    reason = "the custom worktree driver omits libtest functions"
)]
use test_presentation::*;

impl Factory {
    pub(crate) fn pull_events(
        &self,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<EventCoverage, FacadeError> {
        self.pull_events_from(true, budget, cancel)
    }
    pub(crate) fn pull_events_from(
        &self,
        allow_peers: bool,
        budget: WaitBudget,
        cancel: &CancelToken,
    ) -> Result<EventCoverage, FacadeError> {
        let ctx = &self.context;
        if ctx.in_lane {
            return Ok(EventCoverage {
                unknown_hosts: std::iter::once(ctx.identity.host)
                    .chain(ctx.config.peers.values().map(|peer| peer.host))
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                more_events: false,
            });
        }
        if ctx.identity.federation.as_ref().is_some_and(|p| {
            ctx.config
                .home_hosts
                .get(p.key.as_str())
                .is_some_and(|h| *h != ctx.identity.host)
        }) {
            return Ok(EventCoverage::default());
        }
        let request = provenant_fabric_store::Request {
            clock: &self.clock,
            cancel,
        };
        let store = provenant_fabric_store::Store::open(&ctx.roots.state, &request)
            .map_err(|error| FacadeError::from(&error))?;
        let mut owner = BinaryRunOwner {
            factory: self,
            allow_remote: true,
            actor: None,
            chair: None,
        };
        let mut hosts = std::collections::BTreeSet::new();
        hosts.insert(ctx.identity.host);
        hosts.extend(ctx.config.peers.values().map(|p| p.host));
        let mut coverage = EventCoverage::default();
        for host in hosts {
            if !allow_peers && host != ctx.identity.host {
                coverage.unknown_hosts.push(host);
                continue;
            }
            if cancel.is_cancelled() {
                return Err(FacadeError::Cancelled);
            }
            let after = store
                .run_event_cursor(ctx.identity.project, host, &request)
                .map_err(|_| FacadeError::io("read run event cursor"))?;
            let result = if host == ctx.identity.host {
                owner.events(after, 64, cancel)
            } else {
                owner
                    .peer(
                        host,
                        PeerAction::RunEvents {
                            extra: Default::default(),
                            after,
                            limit: 64,
                        },
                        budget,
                        cancel,
                    )
                    .and_then(|result| match result {
                        PeerResult::RunEvents { data: page, .. } => Ok(page),
                        _ => Err(FacadeError::StateCorrupt),
                    })
            };
            match result {
                Ok(page) => {
                    if page.cursor != page.items.last().map_or(after, |event| event.sequence) {
                        return Err(FacadeError::StateCorrupt);
                    }
                    store
                        .ingest_run_events(ctx.identity.project, host, &page.items, &request)
                        .map_err(|_| FacadeError::StateCorrupt)?;
                    coverage.more_events |= page.truncated;
                }
                Err(error) if host == ctx.identity.host => return Err(error),
                Err(_) => coverage.unknown_hosts.push(host),
            }
        }
        Ok(coverage)
    }
}

/// Pull bounded execution pages before each short coordination observation.
/// No database transaction spans a peer call or a wait.
pub fn events(
    page: provenant_cli::fabric::SequencePage,
    wait: Option<u64>,
    globals: &provenant_cli::Globals,
    workers: &'static dyn WorkerObserver,
) -> u8 {
    let result = (|| -> Result<(EventsResult, bool), Box<dyn std::error::Error>> {
        let factory = factory(globals, workers)?;
        if page.limit > factory.context.config.limits.page_rows {
            return Err(FacadeError::field("limit").into());
        }
        let cancel = CancelToken::new();
        let budget = WaitBudget::cli(factory.clock.mono_now(), wait.unwrap_or(30))?;
        let service = factory.coordination()?;
        let mut unavailable = std::collections::BTreeSet::new();
        loop {
            let expired = budget.remaining(factory.clock.mono_now()).as_micros() == 0;
            let coverage = if expired {
                EventCoverage::default()
            } else {
                match factory.pull_events(budget, &cancel) {
                    Ok(value) => value,
                    Err(_)
                        if wait.is_some()
                            && budget.remaining(factory.clock.mono_now()).as_micros() == 0 =>
                    {
                        EventCoverage::default()
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            unavailable.extend(coverage.unknown_hosts);
            let remaining = budget.remaining(factory.clock.mono_now());
            let no_budget = remaining.as_micros() == 0;
            let remote = factory.context.in_lane && factory.context.remote_home();
            let result = if no_budget && remote {
                EventsResult::empty_timeout(page.after)
            } else {
                let input = EventsInput::Read {
                    extra: Default::default(),
                    after: page.after,
                    limit: page.limit,
                    wait_seconds: no_budget.then_some(0),
                };
                let observation: Result<EventsResult, Box<dyn std::error::Error>> = if remote {
                    provenant_fabric_runtime::relay::ToolCall::Events(input, None)
                        .relay_within(
                            &factory.context.lane_relay_socket()?,
                            &cancel,
                            std::time::Duration::from_micros(remaining.as_micros()),
                        )
                        .map_err(Into::into)
                        .and_then(|value| serde_json::from_value(value).map_err(Into::into))
                } else {
                    service.events(input, budget, &cancel).map_err(Into::into)
                };
                match observation {
                    Ok(value) => value,
                    Err(_)
                        if wait.is_some()
                            && budget.remaining(factory.clock.mono_now()).as_micros() == 0 =>
                    {
                        EventsResult::empty_timeout(page.after)
                    }
                    Err(error) => return Err(error),
                }
            };
            let EventsResult::Read {
                observation,
                page: records,
                cursor,
                unknown_hosts,
                run_events_pending,
                timed_out: owner_timeout,
                ..
            } = result
            else {
                return Err(FacadeError::StateCorrupt.into());
            };
            unavailable.extend(unknown_hosts);
            let timed_out = owner_timeout
                || (wait.is_some() && budget.remaining(factory.clock.mono_now()).as_micros() == 0);
            if !records.items.is_empty() || wait.is_none() || timed_out {
                return Ok((
                    EventsResult::Read {
                        extra: Default::default(),
                        observation,
                        page: records,
                        cursor,
                        timed_out,
                        unknown_hosts: unavailable.into_iter().collect(),
                        run_events_pending: coverage.more_events || run_events_pending,
                    },
                    timed_out,
                ));
            }
            provenant_core::Pause::wait(
                &factory.backoff,
                provenant_core::DurationMicros::from_micros(
                    500_000.min(budget.remaining(factory.clock.mono_now()).as_micros()),
                ),
                &cancel,
            );
        }
    })();
    match result {
        Ok((data, timed_out)) => {
            let human = provenant_cli::terse(&serde_json::to_value(&data).unwrap_or_default());
            crate::emit(
                &provenant_records::CommandResult::new(
                    "fabric events read",
                    if timed_out {
                        provenant_records::Outcome::Timeout
                    } else {
                        provenant_records::Outcome::Ok
                    },
                    data,
                ),
                globals,
                &human,
                true,
            )
        }
        Err(error) => {
            let typed = error
                .downcast_ref::<CoordinationError>()
                .map(FacadeError::from)
                .or_else(|| error.downcast_ref::<FacadeError>().cloned());
            crate::fail(
                "fabric events read",
                typed
                    .as_ref()
                    .map(provenant_cli::fabric::coordination_outcome)
                    .unwrap_or(provenant_records::Outcome::Error),
                typed.as_ref().map_or("events_read", FacadeError::code),
                &error.to_string(),
                "resolve the reported coordination error and retry the events read",
                globals,
            )
        }
    }
}

#[cfg(test)]
#[allow(
    dead_code,
    reason = "the custom worktree driver omits libtest functions"
)]
mod test_presentation {
    use super::*;
    fn shell_path(path: &std::path::Path) -> String {
        provenant_os::shell::quote_if_needed(&path.to_string_lossy())
    }
    pub(super) fn graph_display(
        run: &provenant_fabric_runtime::graph::GraphRun,
        command: &str,
        globals: &provenant_cli::Globals,
    ) -> String {
        if command == "status" && globals.full && !globals.json {
            graph_human::graph_human_full(run)
        } else {
            graph_human(run)
        }
    }

    pub(super) fn graph_waiting_human(
        run: &provenant_fabric_runtime::graph::GraphRun,
        globals: &provenant_cli::Globals,
    ) -> String {
        use provenant_fabric_runtime::graph::NodeState;
        let in_flight = run
            .checkpoint
            .nodes
            .iter()
            .filter(|node| matches!(node.state, NodeState::Running | NodeState::Pending))
            .count();
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let status = crate::output::command_prefix(globals, &cwd)
            .runnable(&format!("status {}", run.checkpoint.graph_id))
            .unwrap_or_else(|| format!("provenant status {}", run.checkpoint.graph_id));
        format!(
            "Graph {}: waiting ({in_flight} nodes in flight); status: {status}\n{}",
            run.checkpoint.graph_id,
            graph_human(run)
        )
    }

    pub(super) fn graph_command_result(
        command: &str,
        run: provenant_fabric_runtime::graph::GraphRun,
    ) -> provenant_records::CommandResult<provenant_fabric_runtime::graph::GraphRun> {
        let outcome = if command == "status wait"
            && run.status == provenant_fabric_runtime::graph::GraphStatus::Pending
        {
            provenant_records::Outcome::Waiting
        } else {
            provenant_records::Outcome::Ok
        };
        provenant_records::CommandResult::new(command, outcome, run)
    }

    pub(super) fn wait_graph(
        clock: &dyn Clock,
        pause: &dyn provenant_core::Pause,
        seconds: u64,
        cancel: &CancelToken,
        mut observe: impl FnMut() -> Result<provenant_fabric_runtime::graph::GraphRun, FacadeError>,
    ) -> Result<provenant_fabric_runtime::graph::GraphRun, Box<dyn std::error::Error>> {
        let budget = WaitBudget::cli(clock.mono_now(), seconds)?;
        loop {
            let run = observe()?;
            let remaining = budget.remaining(clock.mono_now());
            if run.status != provenant_fabric_runtime::graph::GraphStatus::Pending
                || remaining.as_micros() == 0
            {
                return Ok(run);
            }
            pause.wait(
                provenant_core::DurationMicros::from_micros(250_000.min(remaining.as_micros())),
                cancel,
            );
        }
    }
}
