//! Candidate-based batch landing orchestration.
#![cfg_attr(
    test,
    allow(
        dead_code,
        reason = "the custom worktree harness includes tests without running them"
    )
)]
#[cfg(test)]
pub mod fakes;
pub mod model;
pub mod owner;
pub mod policy;
pub mod ports;
#[cfg(test)]
pub(crate) mod test_support;

#[derive(Debug, thiserror::Error)]
pub enum LandingError {
    #[error("landing port is disabled (source: {port_source:?})")]
    PortUnavailable {
        port_source: provenant_records::Layer,
    },
    #[error("landing {id} unavailable: {reason}")]
    Unavailable {
        id: provenant_records::landing::LandingId,
        reason: Box<provenant_records::landing::Unavailable>,
    },
    #[error("landing operation is not implemented: {0}")]
    Unimplemented(&'static str),
    #[error("landing operation failed: {0}")]
    Failed(String),
    #[error("candidate conflicts at pull request {0}")]
    Conflict(u64),
    #[error("required gate did not pass: {0}")]
    UnmetGate(String),
    #[error("estimated cost {micros} micros exceeds the spending cap of {cap} micros")]
    SpendingCap { micros: u64, cap: u64 },
    #[error("local follow-up incomplete: {0}")]
    LocalFollowUp(String),
    #[error("GitHub rate limit: {0}")]
    RateLimited(String),
    #[error("CI evidence unavailable: {0}")]
    CiUnavailable(String),
    #[error("landing target moved too many times")]
    Contention,
    /// Another lander holds the publication lock; a resubmission resumes.
    #[error("another landing run holds the publication lock; resubmit to resume")]
    Busy,
    /// CI is still running past this call's patience; a resubmission resumes.
    #[error("{0}")]
    Pending(String),
    #[error("landing target moved during publication")]
    TargetMoved,
    #[error("pull request {0} changed before publication")]
    PullRequestChanged(u64),
    #[error("publication refused: {0}")]
    Refused(String),
    /// A refusal with a typed leaf cause (for example `HEAD_MOVED`) and the
    /// operator's next step. Displays exactly as `Refused` does.
    #[error("publication refused: {message}")]
    RefusedWith {
        cause: &'static str,
        message: String,
        repair: String,
    },
    #[error("publication outcome is unknown")]
    PublicationUnknown,
    #[error(
        "publication outcome is unknown; inspect pending marker {marker} and rerun land to reconcile it"
    )]
    PublicationUnknownAt { marker: std::path::PathBuf },
    #[error(
        "warning: publication remains unknown; inspect {marker} and run `provenant land {number}` to recover"
    )]
    PublicationStale {
        marker: std::path::PathBuf,
        number: u64,
    },
    #[error(
        "pending publication requires recovery; inspect {marker} and rerun land without --shadow"
    )]
    RecoveryRequired { marker: std::path::PathBuf },
    #[error("{cause}")]
    RunFailed {
        cause: Box<LandingError>,
        report: Box<driver::Report>,
    },
}

impl LandingError {
    /// A definite publication refusal: nothing was published, so the outcome is
    /// known and the attempt settles as refused rather than failed.
    pub(crate) fn is_refusal(&self) -> bool {
        matches!(self, Self::Refused(_) | Self::RefusedWith { .. })
    }
}

/// Refresh readiness at every boundary that can gate or publish a member.
fn ready_pull_request(
    forge: &mut dyn ports::Forge,
    number: u64,
) -> Result<ports::PullRequestInfo, LandingError> {
    let info = forge.pull_request(number)?;
    if info.draft {
        return Err(LandingError::RefusedWith {
            cause: "PR_DRAFT",
            message: format!("pull request #{number} is a draft"),
            repair: format!("gh pr ready {number}"),
        });
    }
    Ok(info)
}

use provenant_confinement::review_exempt::ReviewExempt;
pub mod adapters;
pub mod approval;
pub mod budget;
pub mod candidate;
pub mod collect;
pub mod driver;
pub mod gate;
pub mod postmerge;
pub mod publish;
pub mod receipt;
pub mod reconcile;
pub mod split;

/// `land N M ...` submits one landing request to the landing owner; `--head`
/// pins the single member's head and `--wait` bounds this call's CI wait.
/// `--shadow` runs it without publishing; `--explain --json` prints the
/// policy and sources without requiring pull request numbers.
pub struct Options {
    pub numbers: Vec<u64>,
    pub strategy: Option<provenant_records::landing::Strategy>,
    pub target: Option<String>,
    /// Pinned reviewed heads: a bare object name for one pull request, or
    /// `N=SHA` to pin member N of a batch. Resolved before landing.
    pub head: Vec<String>,
    pub wait: Option<u64>,
    pub poll: Option<u64>,
    pub explain: bool,
    pub shadow: bool,
    pub tier: Option<String>,
    /// Land a delta no review covers; the reason is recorded in the receipt.
    pub accept_delta: Option<String>,
}

/// The concrete next step for a landing refusal that did not carry its own.
fn landing_repair(code: &str) -> &'static str {
    match code {
        "LAND_BUSY" => {
            "wait for the other landing run to release the publication lock, then rerun `provenant land`"
        }
        "LAND_PENDING" | "LAND_PUBLICATION_UNKNOWN" => {
            "wait for CI to settle, then rerun `provenant land` to reconcile"
        }
        "LAND_CONTENTION" => "wait for the target to stop moving, then rerun `provenant land`",
        "LAND_GATE_UNMET" => "satisfy the required gate, then rerun `provenant land`",
        "LAND_SPENDING_CAP" => "raise the land spending cap in config, then rerun `provenant land`",
        "LAND_CONFLICT" => "resolve the candidate conflict, then rerun `provenant land`",
        "LAND_PORT_UNAVAILABLE" | "LAND_UNSUPPORTED" => {
            "enable the required landing port or backend in config, then rerun `provenant land`"
        }
        "CI_UNAVAILABLE" | "RATE_LIMITED" => {
            "wait for the forge to respond, then rerun `provenant land`"
        }
        _ => "resolve the reported landing refusal, then rerun `provenant land`",
    }
}

pub(crate) fn run(
    options: Options,
    globals: &provenant_cli::Globals,
    workers: &dyn provenant_confinement::worktrees::WorkerObserver,
) -> u8 {
    match run_inner(options, globals, workers) {
        Ok(code) => code,
        Err(error) => {
            let unavailable = matches!(
                error.downcast_ref::<LandingError>(),
                Some(LandingError::PortUnavailable { .. })
            );
            let code = error
                .downcast_ref::<super::wait::Failure>()
                .map_or("LAND_POLICY", |failure| failure.code);
            crate::fail(
                "land",
                if unavailable {
                    provenant_records::Outcome::Unavailable
                } else {
                    provenant_records::Outcome::Refused
                },
                if unavailable {
                    "LAND_PORT_UNAVAILABLE"
                } else {
                    code
                },
                &error.to_string(),
                provenant_records::command_result::NextStep::condition(landing_repair(
                    if unavailable {
                        "LAND_PORT_UNAVAILABLE"
                    } else {
                        code
                    },
                )),
                globals,
            )
        }
    }
}

fn batch_response(
    report: driver::Report,
    failure: Option<LandingError>,
) -> provenant_records::CommandResult<serde_json::Value> {
    use provenant_records::{CommandError, CommandResult, Outcome};
    let cleanup_error = match failure.as_ref() {
        Some(LandingError::LocalFollowUp(message))
            if report
                .outcomes
                .values()
                .any(|outcome| *outcome == model::Outcome::Landed) =>
        {
            Some(message.clone())
        }
        _ => None,
    };
    let failure = if cleanup_error.is_some() {
        None
    } else {
        failure
    };
    let failure = failure.or_else(|| {
        report
            .outcomes
            .values()
            .any(|outcome| *outcome == model::Outcome::Red)
            .then(|| {
                LandingError::UnmetGate(
                    report
                        .warnings
                        .iter()
                        .filter(|warning| warning.contains("failed gate checks:"))
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            })
    });
    let failure = failure.or_else(|| {
        report.outcomes.iter().find_map(|(number, outcome)| {
            (*outcome == model::Outcome::Conflicted).then_some(LandingError::Conflict(*number))
        })
    });
    let failure = failure.or_else(|| {
        report.outcomes.iter().find_map(|(number, outcome)| {
            (*outcome == model::Outcome::Excluded)
                .then(|| LandingError::Refused(format!("pull request #{number} was excluded: {}; inspect the pull request, correct the issue and rerun `provenant land {number}`", report.exclusion_reasons.get(number).map(String::as_str).unwrap_or("eligibility could not be established"))))
        })
    });
    let (status, code) = match failure.as_ref() {
        Some(
            LandingError::PublicationUnknown
            | LandingError::PublicationUnknownAt { .. }
            | LandingError::PublicationStale { .. }
            | LandingError::RecoveryRequired { .. },
        ) => (Outcome::Pending, "LAND_PUBLICATION_UNKNOWN"),
        Some(LandingError::Pending(_)) => (Outcome::Pending, "LAND_PENDING"),
        Some(LandingError::Busy) => (Outcome::Pending, "LAND_BUSY"),
        Some(LandingError::Contention | LandingError::TargetMoved) => {
            (Outcome::Refused, "LAND_CONTENTION")
        }
        Some(
            LandingError::Refused(_)
            | LandingError::RefusedWith { .. }
            | LandingError::PullRequestChanged(_),
        ) => (Outcome::Refused, "LAND_REFUSED"),
        Some(LandingError::UnmetGate(_)) => (Outcome::Failed, "LAND_GATE_UNMET"),
        Some(LandingError::CiUnavailable(_)) => (Outcome::Unavailable, "CI_UNAVAILABLE"),
        Some(LandingError::RateLimited(_)) => (Outcome::Unavailable, "RATE_LIMITED"),
        Some(LandingError::SpendingCap { .. }) => (Outcome::Refused, "LAND_SPENDING_CAP"),
        Some(LandingError::Conflict(_)) => (Outcome::Failed, "LAND_CONFLICT"),
        Some(
            LandingError::Unimplemented(_)
            | LandingError::Unavailable { .. }
            | LandingError::PortUnavailable { .. },
        ) => (Outcome::Unavailable, "LAND_UNSUPPORTED"),
        Some(_) => (Outcome::Failed, "LAND_FAILED"),
        None if report
            .outcomes
            .values()
            .all(|outcome| *outcome == model::Outcome::Landed) =>
        {
            (Outcome::Ok, "")
        }
        None => (Outcome::Failed, ""),
    };
    let (cause, repair) = match failure.as_ref() {
        Some(LandingError::RefusedWith { cause, repair, .. }) => (Some(*cause), repair.clone()),
        _ => (None, landing_repair(code).to_owned()),
    };
    let mut value = serde_json::json!({"receipts": report.receipts, "outcomes": report.outcomes, "warnings": report.warnings, "local_follow_up": report.local_steps, "steps": []});
    if let Some(LandingError::Unavailable { id, reason }) = &failure {
        value["landing_id"] = serde_json::json!(id);
        value["unavailable"] = serde_json::json!(reason);
    }
    if report.outcomes.len() == 1
        && let Some((&number, outcome)) = report.outcomes.iter().next()
    {
        let landed = *outcome == model::Outcome::Landed;
        value["number"] = number.into();
        value["merged"] = landed.into();
        if let Some(error) = &cleanup_error {
            value["cleanup_pending"] = true.into();
            value["reason"] = "cleanup_pending".into();
            value["cleanup_error"] = error.clone().into();
        }
        if let Some(local) = report.local_steps.get(&number) {
            if let Some(object) = value.as_object_mut() {
                object.remove("local_follow_up");
            }
            value["head"] = local["head"].clone();
            value["steps"] = local["steps"].clone();
            value["cleanup_pending"] = (cleanup_error.is_some()
                || local["steps"]
                    .as_array()
                    .is_some_and(|steps| steps.iter().any(|step| step["status"] == "refused")))
            .into();
            if value["cleanup_pending"] == true {
                value["reason"] = "cleanup_pending".into();
            }
        }
    }
    let mut response = CommandResult::new("land", status, value);
    if let Some(error) = failure {
        response.error = Some(CommandError::new(
            code,
            error.to_string(),
            cause,
            vec![provenant_records::command_result::NextStep::condition(
                &repair,
            )],
        ));
    }
    response
}

/// Parse `--head` values into per-member reviewed head pins. A bare object name
/// keeps the single-pull-request form; `N=SHA` pins member N of a batch.
/// Spec: docs/specs/cli.md#landing-adds-no-merge-authority
fn parse_head_pins(
    values: &[String],
    numbers: &[u64],
) -> Result<std::collections::BTreeMap<u64, String>, Box<dyn std::error::Error>> {
    let mut pins = std::collections::BTreeMap::new();
    for value in values {
        if let Some((number, name)) = value.split_once('=') {
            let number: u64 = number
                .parse()
                .map_err(|_| format!("--head {value}: member must be a pull request number"))?;
            if !numbers.contains(&number) {
                return Err(format!(
                    "--head {value}: pull request #{number} is not in this landing"
                )
                .into());
            }
            if name.is_empty() {
                return Err(format!("--head {value}: empty object name").into());
            }
            pins.insert(number, name.to_owned());
        } else {
            if numbers.len() != 1 {
                return Err(
                    "--head without N= pins one pull request; land a batch with --head N=SHA"
                        .into(),
                );
            }
            pins.insert(numbers[0], value.clone());
        }
    }
    Ok(pins)
}

/// Resolve a checkout's optional project binding for landing policy consumers.
pub(crate) fn project_id(
    roots: &provenant_core::Roots,
    runtime: &provenant_confinement::UtilityRuntime,
    executor: &provenant_os::exec::SystemExecutor,
    project: &std::path::Path,
    budget: provenant_confinement::UtilityBudget,
    cancel: &provenant_core::CancelToken,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let location = runtime
        .project_location(executor, project, budget, cancel)?
        .location;
    Ok(provenant_config::lookup_project(roots, &location)?
        .map(|binding| binding.project_id().to_string()))
}

fn gate_definition(
    gate: &provenant_cli::domains::GateSettings,
) -> Result<model::GateDefinition, serde_json::Error> {
    use sha2::{Digest, Sha256};
    Ok(model::GateDefinition {
        kind: gate.kind,
        digest: Sha256::digest(serde_json::to_vec(&gate)?)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        checks: gate.checks.clone(),
        commands: gate.commands.clone(),
        issuer: gate.issuer.clone(),
        executor: gate.executor.clone(),
        coverage: gate.coverage.clone(),
        timeout_seconds: gate.timeout_seconds,
        pool: gate.pool.clone(),
        env_passthrough: gate.env_passthrough.clone(),
    })
}

/// Freeze the project and exemption patterns used by every resumed approval read.
fn review_scope(
    run: &provenant_confinement::run_config::RunConfig,
    project: Option<&str>,
) -> Result<provenant_records::landing::ReviewScope, Box<dyn std::error::Error>> {
    let exempt = project.map_or_else(ReviewExempt::none, |project| run.review_exempt(project));
    Ok(provenant_records::landing::ReviewScope {
        project: project.map(provenant_core::ProjectId::parse).transpose()?,
        exempt_patterns: exempt.patterns().into_iter().map(str::to_owned).collect(),
    })
}

fn branch_name(value: &str) -> Result<String, Box<dyn std::error::Error>> {
    let branch = provenant_confinement::repo::GitRefName::branch(value)
        .map_err(|_| "landing target must be a valid branch name")?;
    Ok(branch.short_name().to_owned())
}

/// The landing policy one adapter call resolved for a checkout.
pub(crate) struct Prepared {
    resolved: crate::roots::Resolved,
    review_scope: provenant_records::landing::ReviewScope,
    policy: policy::LandPolicy,
    effective: provenant_cli::domains::LandSettings,
    tier_warning: Option<String>,
    target: String,
}

/// Resolve the checkout, its project and the effective landing policy.
pub(crate) fn prepare(
    globals: &provenant_cli::Globals,
    tier: Option<&str>,
    poll: Option<u64>,
    strategy: Option<provenant_records::landing::Strategy>,
    target: Option<&str>,
    members: &[u64],
) -> Result<Prepared, Box<dyn std::error::Error>> {
    let resolved = resolve_checkout(globals)?;
    prepare_resolved(resolved, tier, poll, strategy, target, members)
}

/// Derive the batch target from the members' base branches (#3191). The base
/// shared by the most members wins; members on another base remain in the
/// request and the candidate selector excludes them, naming both bases in the
/// exclusion reason. The target's source records that it was detected.
/// Spec: docs/specs/cli.md#landing-adds-no-merge-authority
fn derive_target_from_members(
    forge: &mut dyn ports::Forge,
    members: &[u64],
) -> Result<provenant_records::provenance::Sourced<String>, Box<dyn std::error::Error>> {
    use provenant_records::{Layer, Source, Sourced};
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut order = Vec::new();
    for number in members {
        let base = forge.pull_request(*number)?.base_branch;
        if !counts.contains_key(&base) {
            order.push(base.clone());
        }
        *counts.entry(base).or_default() += 1;
    }
    let chosen = order
        .into_iter()
        .max_by_key(|base| counts[base])
        .ok_or("no members to derive a landing target from")?;
    let detail = counts
        .iter()
        .map(|(base, count)| format!("{base} ({count})"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Sourced {
        value: branch_name(&chosen)?,
        source: Source {
            layer: Layer::Detected,
            origin: Some(format!("member bases: {detail}")),
        },
    })
}

fn resolve_checkout(
    globals: &provenant_cli::Globals,
) -> Result<crate::roots::Resolved, Box<dyn std::error::Error>> {
    Ok(crate::roots::resolve(
        globals,
        crate::roots::Workspace::Checkout,
        crate::roots::Product::Optional,
    )?)
}

/// Resolve publication authority before repository observations or publication effects.
pub(super) fn resolve_land_port(
    project: Option<&std::path::Path>,
    state: &std::path::Path,
) -> Result<provenant_config::LandPort, LandingError> {
    let port = provenant_config::PortTable::read_for(project, state)
        .map_err(|error| LandingError::Failed(format!("resolve landing port: {error}")))?
        .land;
    if matches!(port.backend, provenant_config::LandBackend::None) {
        return Err(LandingError::PortUnavailable {
            port_source: port.source,
        });
    }
    Ok(port)
}

fn prepare_resolved(
    resolved: crate::roots::Resolved,
    tier: Option<&str>,
    poll: Option<u64>,
    strategy: Option<provenant_records::landing::Strategy>,
    target: Option<&str>,
    members: &[u64],
) -> Result<Prepared, Box<dyn std::error::Error>> {
    use provenant_cli::domains::LandOverride;
    let publication_port =
        resolve_land_port(Some(&resolved.project), resolved.roots.state.as_path())?;
    let config = provenant_cli::config_reads::read_for(&resolved.roots, "land policy")?;
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let runtime =
        provenant_confinement::UtilityRuntime::read_only(git, resolved.roots.state.as_path())?;
    let project = project_id(
        &resolved.roots,
        &runtime,
        &provenant_os::exec::SystemExecutor::new(1)?,
        &resolved.project,
        provenant_confinement::UtilityBudget::bounded(std::time::Duration::from_secs(5))?,
        &provenant_core::CancelToken::new(),
    )?;
    let review_scope = review_scope(&config.domains.run, project.as_deref())?;
    let repository_path = resolved.project.join(provenant_config::REPOSITORY_CONFIG);
    let repository = provenant_config::read_land::<LandOverride>(&resolved.project)?;
    let invocation = LandOverride {
        strategy,
        poll_seconds: poll,
        ..LandOverride::default()
    };
    let resolve_policy = |target: Option<&str>| {
        policy::LandPolicy::resolve_for(
            &config.domains.pr.land,
            &config.origins,
            project.as_deref(),
            tier,
            &invocation,
            repository
                .as_ref()
                .map(|declaration| (declaration, repository_path.as_path())),
            target,
        )
        .map_err(|error| -> Box<dyn std::error::Error> { error.into() })
    };
    let validate_policy = |mut policy: policy::LandPolicy| -> Result<
        (policy::LandPolicy, provenant_cli::domains::LandSettings),
        Box<dyn std::error::Error>,
    > {
        policy.publication_port = publication_port.clone();
        let effective = policy.settings()?;
        let errors =
            provenant_config::DomainConfig::validate(&provenant_cli::domains::PrSettings {
                land: effective.clone(),
            });
        if !errors.is_empty() {
            return Err(format!(
                "invalid effective landing policy: {}; correct the land settings named above (see provenant land --explain for each source)",
                errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .into());
        }
        Ok((policy, effective))
    };
    let mut target = target.map(branch_name).transpose()?;
    let (mut policy, mut effective) = validate_policy(resolve_policy(target.as_deref())?)?;
    let mut target_source = target
        .as_ref()
        .map(|value| provenant_records::provenance::Sourced {
            value: value.clone(),
            source: provenant_records::provenance::Source {
                layer: provenant_records::Layer::Launch,
                origin: Some("--target".into()),
            },
        });
    if target.is_none() {
        use ports::Forge as _;
        let mut forge = adapters::GhForge::new(&resolved.project, resolved.roots.state.as_path());
        target_source = Some(if members.is_empty() {
            let default = forge.target_branch()?;
            provenant_records::provenance::Sourced {
                value: branch_name(&default)?,
                source: provenant_records::provenance::Source {
                    layer: provenant_records::Layer::Detected,
                    origin: Some("repository default branch".into()),
                },
            }
        } else {
            derive_target_from_members(&mut forge, members)?
        });
        target = Some(
            target_source
                .as_ref()
                .ok_or("landing target is unavailable")?
                .value
                .clone(),
        );
        (policy, effective) = validate_policy(resolve_policy(target.as_deref())?)?;
    }
    let target = target.ok_or("landing target is unavailable")?;
    policy.target_source = target_source;
    let tier_warning = tier
        .filter(|tier| !config.domains.pr.land.tiers.contains_key(*tier))
        .map(|tier| {
            format!("no landing override is configured for tier {tier}; inherited settings apply")
        });
    Ok(Prepared {
        resolved,
        review_scope,
        policy,
        effective,
        tier_warning,
        target,
    })
}

/// One submission through the landing owner, with what an adapter renders.
pub(crate) struct Submission {
    pub(crate) id: Option<provenant_records::landing::LandingId>,
    pub(crate) record: Option<provenant_records::landing::LandingRecord>,
    pub(crate) report: driver::Report,
    pub(crate) failure: Option<LandingError>,
    pub(crate) repository: Option<String>,
}

/// Submit `request` to the one landing owner over the live forge and Git.
pub(crate) fn submit(
    prepared: &Prepared,
    mut request: provenant_records::landing::LandRequest,
    shadow: bool,
    globals: &provenant_cli::Globals,
    workers: &dyn provenant_confinement::worktrees::WorkerObserver,
) -> Result<Submission, Box<dyn std::error::Error>> {
    use owner::LandingOwner as _;

    let Prepared {
        resolved,
        review_scope,
        policy,
        effective,
        ..
    } = prepared;
    request
        .target
        .get_or_insert_with(|| prepared.target.clone());
    let settings = effective.clone();
    let mut tracking = std::collections::BTreeMap::new();
    if !shadow && request.authority != provenant_records::landing::Authority::Observe {
        for member in &request.members {
            tracking.insert(
                member.pr,
                super::land::batch_track(
                    resolved.roots.state.as_path(),
                    &resolved.project,
                    member.pr,
                    globals,
                )?,
            );
        }
    }
    let repository = tracking
        .values()
        .find_map(|entry| entry.repository().map(str::to_owned));
    let mut definition = gate_definition(&settings.gate)?;
    if let Some(patience) = request.policy.patience_seconds {
        definition.timeout_seconds = patience;
    }
    let (mut forge, mut repo, mut runner, mut alarms) = adapters::connect(
        &resolved.project,
        resolved.roots.state.as_path(),
        globals,
        workers,
        tracking,
    )?;
    let reviews = adapters::ProvenantReviews::new(resolved.roots.state.clone());
    let mut owner = owner::Owner {
        forge: &mut *forge,
        repo: &mut *repo,
        runner: &mut *runner,
        alarms: &mut *alarms,
        state: resolved.roots.state.as_path(),
        policy,
        gate: &definition,
        reviews: &reviews,
        workers,
        review_scope: review_scope.clone(),
        shadow,
        last: None,
    };
    let numbers: Vec<u64> = request.members.iter().map(|member| member.pr).collect();
    let submitted = owner.submit(request);
    let (id, record) = match &submitted {
        Ok(id) => (Some(id.clone()), owner.record(id)?),
        Err(LandingError::Unavailable { id, .. }) => (Some(id.clone()), owner.record(id)?),
        Err(_) => (None, None),
    };
    let (mut report, failure) = owner.last.take().unwrap_or_default();
    let failure = failure.or(submitted.err());
    if report.outcomes.is_empty()
        && let Some(record) = &record
    {
        // A replayed landing reports its recorded outcomes.
        for (number, outcome) in &record.outcomes {
            report.outcomes.insert(
                *number,
                match outcome {
                    provenant_records::landing::MemberOutcome::Landed { .. } => {
                        model::Outcome::Landed
                    }
                    provenant_records::landing::MemberOutcome::Pending { .. } => {
                        model::Outcome::Pending
                    }
                    provenant_records::landing::MemberOutcome::Unknown { .. } => {
                        model::Outcome::PendingUnknown
                    }
                    provenant_records::landing::MemberOutcome::Refused { reason } => {
                        report.exclusion_reasons.insert(*number, reason.clone());
                        model::Outcome::Excluded
                    }
                },
            );
        }
    }
    for number in numbers {
        // A submission that failed before the driver ran reports each member.
        report
            .outcomes
            .entry(number)
            .or_insert(model::Outcome::Excluded);
    }
    Ok(Submission {
        id,
        record,
        report,
        failure,
        repository,
    })
}

fn run_inner(
    options: Options,
    globals: &provenant_cli::Globals,
    workers: &dyn provenant_confinement::worktrees::WorkerObserver,
) -> Result<u8, Box<dyn std::error::Error>> {
    use provenant_cli::domains::LandSettings;
    use provenant_records::{CommandResult, Outcome};
    if !options.explain && options.numbers.is_empty() {
        return Err("supply at least one pull request number".into());
    }
    let head_pins = if options.explain {
        std::collections::BTreeMap::new()
    } else {
        parse_head_pins(&options.head, &options.numbers)?
    };
    let resolved = resolve_checkout(globals)?;
    let mut resolved_heads = std::collections::BTreeMap::new();
    if !head_pins.is_empty() {
        let git = super::git::Git::new(resolved.roots.state.as_path())?;
        for (number, name) in &head_pins {
            resolved_heads.insert(
                *number,
                git.resolve_commit(&resolved.project, name)?.to_string(),
            );
        }
    }
    let prepared = prepare_resolved(
        resolved,
        options.tier.as_deref(),
        options.poll,
        options.strategy,
        options.target.as_deref(),
        &options.numbers,
    )?;
    let (policy, effective) = (&prepared.policy, &prepared.effective);
    if options.explain {
        let mut warnings = prepared
            .tier_warning
            .clone()
            .into_iter()
            .collect::<Vec<_>>();
        if effective.post_merge.revert_forward && !effective.post_merge.bisect {
            warnings.push(
                "post_merge.revert_forward requires post_merge.bisect to identify a culprit".into(),
            );
        }
        if effective.candidate_ref_prefix != LandSettings::default().candidate_ref_prefix {
            warnings.push("candidate_ref_prefix differs from the bundled default; update the CI trigger to match".to_owned());
        }
        if effective.publish_settle_seconds == 0 {
            warnings.push(
                "publish_settle_seconds = 0 disables the in-flight publication settle window"
                    .into(),
            );
        }
        let patience = options.wait.unwrap_or(effective.gate.timeout_seconds);
        use ports::Forge as _;
        let mut forge = adapters::GhForge::new(
            &prepared.resolved.project,
            prepared.resolved.roots.state.as_path(),
        );
        let repository = forge.repository_identity()?;
        let capabilities = match forge.capabilities(&prepared.target) {
            Ok(capabilities) => capabilities,
            Err(error) => {
                warnings.push(format!("optional forge capabilities unknown: {error}"));
                provenant_records::landing::Capabilities {
                    repository: Some(repository.clone()),
                    ..Default::default()
                }
            }
        };
        let plan = policy.plan(capabilities, &prepared.review_scope)?;
        let unavailable = plan.strategy.ensure_executable(&plan.plan).err();
        let value = serde_json::json!({"repository": repository, "target": prepared.target, "target_source": policy.target_source, "resolved_plan": plan, "unavailable": unavailable, "publication_port": policy.publication_port, "fields": policy.fields, "budget_rate_micros_per_minute": policy.budget_rate_micros_per_minute, "ci_patience_seconds": patience, "ci_patience_source": if options.wait.is_some() { "--wait" } else { "gate.timeout_seconds" }, "warnings": warnings});
        let text = format!("{}\n", serde_json::to_string_pretty(&value)?);
        return Ok(crate::emit(
            &CommandResult::new("land", Outcome::Ok, value),
            globals,
            &text,
            true,
        ));
    }
    let review_proof = options
        .accept_delta
        .clone()
        .map_or(provenant_records::landing::ReviewProof::Policy, |reason| {
            provenant_records::landing::ReviewProof::Accepted { reason }
        });
    let request = provenant_records::landing::LandRequest {
        members: options
            .numbers
            .iter()
            .map(|number| provenant_records::landing::LandMember {
                pr: *number,
                head: resolved_heads.get(number).cloned(),
                base: None,
                review_proof: review_proof.clone(),
            })
            .collect(),
        target: options.target.clone(),
        strategy: options.strategy,
        authority: provenant_records::landing::Authority::Chair,
        policy: provenant_records::landing::PolicyChoice {
            tier: options.tier.clone(),
            poll_seconds: options.poll,
            patience_seconds: options.wait,
        },
        ..Default::default()
    };
    let submission = submit(&prepared, request, options.shadow, globals, workers)?;
    let mut report = submission.report;
    if let Some(warning) = prepared.tier_warning.clone() {
        report.warnings.push(warning);
    }
    let mut response = batch_response(report, submission.failure);
    // A durable replay has no new local steps, but still names its pinned head.
    if response.data["head"].is_null()
        && let Some(number) = response.data["number"].as_u64()
        && let Some(member) = submission.record.as_ref().and_then(|record| {
            record
                .request
                .members
                .iter()
                .find(|member| member.pr == number)
        })
    {
        response.data["head"] = serde_json::json!(member.head);
    }
    response.data["landing_id"] = serde_json::json!(submission.id);
    response.data["members"] =
        serde_json::json!(submission.record.as_ref().map(|record| &record.outcomes));
    response.data["lanes"] =
        serde_json::json!(submission.repository.as_deref().and_then(|repository| {
            super::contributions::projected_lanes(globals, &options.numbers, repository)
        }));
    let text = match &response.error {
        Some(error) => format!(
            "{}: {}\n{}\n",
            error.code,
            error.message,
            serde_json::to_string_pretty(&response.data)?
        ),
        None if response.data["merged"] == true => {
            let mut text = format!(
                "merged #{} {}\n",
                response.data["number"],
                response.data["head"].as_str().unwrap_or("unknown")
            );
            if let Some(steps) = response.data["steps"].as_array() {
                for step in steps {
                    text.push_str(&format!(
                        "  {} {}: {}\n",
                        step["step"].as_str().unwrap_or(""),
                        step["status"].as_str().unwrap_or(""),
                        step["detail"].as_str().unwrap_or("")
                    ));
                }
            }
            text
        }
        None => format!("{}\n", serde_json::to_string_pretty(&response.data)?),
    };
    Ok(crate::emit(&response, globals, &text, false))
}

#[cfg(test)]
#[allow(
    unused_imports,
    reason = "custom worktree harness includes tests without the test runner"
)]
mod response_tests {
    use super::*;
    #[test]
    fn gate_definition_comes_from_resolved_policy() -> Result<(), Box<dyn std::error::Error>> {
        use provenant_cli::domains::{GateOverride, LandOverride, LandSettings};
        let mut settings = LandSettings::default();
        settings.tiers.insert(
            "crucial".into(),
            LandOverride {
                gate: Some(GateOverride {
                    checks: Some(vec!["tier-check".into()]),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let policy = policy::LandPolicy::resolve(
            &settings,
            &Default::default(),
            None,
            Some("crucial"),
            &Default::default(),
        )?;
        let effective = policy.settings()?;
        let definition = gate_definition(&effective.gate)?;
        assert_eq!(definition.checks, vec!["tier-check"]);
        assert_eq!(definition.kind, effective.gate.kind);
        assert_eq!(definition.timeout_seconds, effective.gate.timeout_seconds);
        assert_ne!(
            definition.digest,
            gate_definition(&LandSettings::default().gate)?.digest
        );
        Ok(())
    }

    #[test]
    fn excluded_pr_maps_to_refusal_code_and_preserves_its_outcome() {
        let report = driver::Report {
            outcomes: std::collections::BTreeMap::from([(7, model::Outcome::Excluded)]),
            exclusion_reasons: std::collections::BTreeMap::from([(
                7,
                "no independent approval for the current head".into(),
            )]),
            ..Default::default()
        };
        let response = batch_response(report, None);
        let error = response.error.unwrap();
        assert_eq!(error.code, "LAND_REFUSED");
        assert_eq!(response.status, provenant_records::Outcome::Refused);
        assert_eq!(response.data["outcomes"]["7"], "excluded");
    }

    #[test]
    fn unknown_publication_keeps_pending_outcome_and_code() {
        let report = driver::Report {
            outcomes: std::collections::BTreeMap::from([(7, model::Outcome::PendingUnknown)]),
            ..Default::default()
        };
        let response = batch_response(
            report,
            Some(LandingError::PublicationUnknownAt {
                marker: std::path::PathBuf::new(),
            }),
        );
        assert_eq!(response.status, provenant_records::Outcome::Pending);
        let error = response.error.expect("unknown publication has an error");
        assert_eq!(error.code, "LAND_PUBLICATION_UNKNOWN");
        assert_eq!(response.data["outcomes"]["7"], "pending_unknown");
    }

    #[test]
    fn gate_conflict_and_cap_errors_preserve_prior_outcomes() {
        for (failure, status, code) in [
            (
                LandingError::UnmetGate("build: missing".into()),
                provenant_records::Outcome::Failed,
                "LAND_GATE_UNMET",
            ),
            (
                LandingError::Conflict(9),
                provenant_records::Outcome::Failed,
                "LAND_CONFLICT",
            ),
            (
                LandingError::SpendingCap {
                    micros: 11,
                    cap: 10,
                },
                provenant_records::Outcome::Refused,
                "LAND_SPENDING_CAP",
            ),
        ] {
            let report = driver::Report {
                outcomes: std::collections::BTreeMap::from([(7, model::Outcome::Landed)]),
                ..Default::default()
            };
            let response = batch_response(report, Some(failure));
            let error = response.error.unwrap();
            assert_eq!(response.status, status);
            assert_eq!(error.code, code);
            assert_eq!(response.data["outcomes"]["7"], "landed");
        }
    }

    #[test]
    fn ci_read_and_rate_limit_keep_distinct_codes() {
        let unavailable = batch_response(
            driver::Report::default(),
            Some(LandingError::CiUnavailable("unreadable checks".into())),
        );
        assert_eq!(unavailable.error.unwrap().code, "CI_UNAVAILABLE");
        let limited = batch_response(
            driver::Report::default(),
            Some(LandingError::RateLimited("retry later".into())),
        );
        assert_eq!(limited.error.unwrap().code, "RATE_LIMITED");
    }

    #[test]
    fn contention_and_definite_refusal_have_distinct_codes() {
        let contention = batch_response(driver::Report::default(), Some(LandingError::Contention));
        assert_eq!(contention.status, provenant_records::Outcome::Refused);
        assert_eq!(contention.error.unwrap().code, "LAND_CONTENTION");
        let refused = batch_response(
            driver::Report::default(),
            Some(LandingError::Refused("no".into())),
        );
        assert_eq!(refused.status, provenant_records::Outcome::Refused);
        assert_eq!(refused.error.unwrap().code, "LAND_REFUSED");
    }

    // Spec: docs/specs/cli.md#landing-adds-no-merge-authority
    #[test]
    fn head_pins_accept_single_and_per_member_forms() -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::BTreeMap;
        assert_eq!(
            parse_head_pins(&["abc".into()], &[7])?,
            BTreeMap::from([(7, "abc".into())])
        );
        assert_eq!(
            parse_head_pins(&["1=abc".into(), "2=def".into()], &[1, 2])?,
            BTreeMap::from([(1, "abc".into()), (2, "def".into())])
        );
        assert!(parse_head_pins(&["abc".into()], &[1, 2]).is_err());
        assert!(parse_head_pins(&["3=abc".into()], &[1, 2]).is_err());
        assert!(parse_head_pins(&["1=".into()], &[1]).is_err());
        Ok(())
    }

    // Spec: docs/specs/cli.md#landing-adds-no-merge-authority
    #[test]
    fn batch_target_derives_from_the_consensus_member_base()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::pr::landing::fakes::FakeForge;
        use crate::pr::landing::ports::{
            Forge as _, Mergeability, PullRequestInfo, PullRequestState,
        };
        use provenant_records::Layer;
        let mut forge = FakeForge::default();
        for (number, base) in [(1, "release"), (2, "release"), (3, "main")] {
            forge.pull_requests.insert(
                number,
                PullRequestInfo {
                    number,
                    head: format!("h{number}"),
                    base_branch: base.into(),
                    author: "author".into(),
                    state: PullRequestState::Open,
                    mergeability: Mergeability::Unknown,
                    merged_commit: None,
                    stack: None,
                    draft: false,
                },
            );
        }
        let derived = derive_target_from_members(&mut forge, &[1, 2, 3])?;
        assert_eq!(derived.value, "release");
        assert_eq!(derived.source.layer, Layer::Detected);
        assert!(
            derived
                .source
                .origin
                .as_ref()
                .is_some_and(|origin| origin.contains("main") && origin.contains("release")),
            "{derived:?}"
        );
        Ok(())
    }
}
