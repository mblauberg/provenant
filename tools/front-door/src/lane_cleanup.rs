//! Removal of the refs finished lanes leave behind (#3039).
//!
//! The candidates are the refs the shared ledger records as created by
//! Provenant: local branches, and remote branches at the endpoint a delivery
//! bound. A ref is removed only once the shared landed check proves it landed.
//! Unlanded refs are reported and retained regardless of age. Everything else is
//! retained: adopted or unobserved refs, a branch any worktree has checked
//! out, the integration ref itself and a ref that moved since it was checked.
//! Every deletion is leased on the tip just checked. Each artefact reports one
//! outcome; a failure is reported and never fails the caller.
use crate::gc_support::host_git_with_stderr;
use provenant_confinement::repo::GitRefName;
use provenant_confinement::worktrees::{
    self, Artefact, ArtefactOutcome, ArtefactState, IntegrationEdge, LandingTarget, RefDeletion,
    RefLedger, RefRecord, RetirementIntent, RetirementPort, WorktreeContext,
};
use provenant_core::{CancelToken, GitOid};
use provenant_os::exec::Termination;
use provenant_records::custody::{
    LandedEvidence, LandingPredicate, LandingSource, RefEndpoint, RefOrigin, RemovalEvidence,
    RemovalOutcome, RemovalRecord, RemovalUncertainty, RetirementDecision, RetirementRecord,
    RetirementStep, RetirementStepState,
};
use provenant_records::warning::{self, GIT_OPERATION_RETAINED, Warning};
use std::time::Duration;

const REMOTE_READ: Duration = Duration::from_secs(30);
const REMOTE_WRITE: Duration = Duration::from_secs(60);
/// Reason reported when the local retirement scope excludes a branch from GC.
const EXCLUDED_REASON: &str = "excluded by gc retirement scope";

#[cfg(test)]
thread_local! {
    /// Runs between the custody observation and the branch custody gate, so a
    /// test can interleave a writer acquisition exactly where the race was.
    static BEFORE_BRANCH_RETIREMENT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn set_before_branch_retirement(hook: impl FnOnce() + 'static) {
    BEFORE_BRANCH_RETIREMENT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

fn run_before_branch_retirement() {
    #[cfg(test)]
    BEFORE_BRANCH_RETIREMENT.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

/// The policy one pass applies.
#[derive(Clone, Copy)]
pub(crate) struct Sweep<'a> {
    feeds: Option<&'a dyn worktrees::RetirementFeeds>,
    settings: Option<&'a provenant_config::ProjectGcSettings>,
    pub(crate) dry_run: bool,
}

impl<'a> Sweep<'a> {
    pub(crate) fn new(dry_run: bool) -> Self {
        Self {
            dry_run,
            feeds: None,
            settings: None,
        }
    }
    pub(crate) fn with_retention(
        mut self,
        feeds: &'a dyn worktrees::RetirementFeeds,
        settings: &'a provenant_config::ProjectGcSettings,
    ) -> Self {
        self.feeds = Some(feeds);
        self.settings = Some(settings);
        self
    }
}

fn ref_removal(
    project: provenant_core::ProjectId,
    reference: &provenant_records::custody::RefOwnership,
    tip: GitOid,
    outcome: RemovalOutcome,
) -> Result<RemovalRecord, worktrees::WorktreeError> {
    let subject = reference
        .custody_subject()
        .map_err(|_| worktrees::WorktreeError::InvalidRequest)?;
    Ok(RemovalRecord {
        project,
        subject,
        tip,
        outcome,
    })
}

fn removal_warning(outcome: &ArtefactOutcome) -> Warning {
    Warning::new(
        GIT_OPERATION_RETAINED,
        format!(
            "could not remove {}: {}; it is retained",
            outcome.name,
            outcome.reason.as_deref().unwrap_or("unknown error")
        ),
        provenant_records::warning::detected_source(GIT_OPERATION_RETAINED),
    )
    .subject(outcome.name.clone())
}

fn warn(outcome: &ArtefactOutcome) {
    if outcome.outcome == ArtefactState::Failed {
        provenant_records::warning::warn(
            provenant_records::warning::Warning::new(
                provenant_records::warning::CACHE_REMOVAL_FAILED,
                format!(
                    "could not remove {}: {}; it is retained",
                    outcome.name,
                    outcome.reason.as_deref().unwrap_or("unknown error")
                ),
                provenant_records::warning::detected_source(
                    provenant_records::warning::CACHE_REMOVAL_FAILED,
                ),
            )
            .subject(outcome.name.to_string()),
        );
    }
}

/// Reuse the durable owner for this exact RefLedger generation, or write its
/// pre-removal intent before the first mutation.
fn retirement_for_ref(
    port: &dyn RetirementPort,
    project: provenant_core::ProjectId,
    ownership: &provenant_records::custody::RefOwnership,
    tip: GitOid,
    related_subjects: Vec<provenant_records::custody::Subject>,
    authority: provenant_core::ActorId,
    evidence: LandedEvidence,
) -> Result<Option<RetirementRecord>, worktrees::WorktreeError> {
    let decision = RetirementDecision::Discard {
        authority,
        evidence: RemovalEvidence::Landing {
            evidence: evidence.clone(),
        },
    };
    let subject = ownership
        .custody_subject()
        .map_err(|_| worktrees::WorktreeError::InvalidRequest)?;
    // A worktree retirement and its reference step share one immutable record.
    // When the reference sweep resumes that record, carry its linked identity
    // forward after the durable worktree prerequisite has completed.
    let related_subjects = if related_subjects.is_empty() {
        match port.retirement_for_subject(project, &subject)? {
            Some(existing) if !existing.related_subjects.is_empty() => {
                let reference_step = existing
                    .outcomes
                    .iter()
                    .find(|outcome| outcome.step == RetirementStep::Reference)
                    .ok_or(worktrees::WorktreeError::RegistrationUnconfirmed)?;
                if !reference_step
                    .step
                    .prerequisites_complete(&existing.outcomes)
                {
                    return Err(worktrees::WorktreeError::RegistrationUnconfirmed);
                }
                existing.related_subjects
            }
            Some(_) | None => related_subjects,
        }
    } else {
        related_subjects
    };
    let Some(record) = port.begin_retirement(RetirementIntent {
        project,
        related_subjects: related_subjects.clone(),
        reference: ownership.clone(),
        expected_tip: tip,
        decision: decision.clone(),
    })?
    else {
        return Ok(None);
    };
    if record.project != project
        || record.subject != subject
        || record.expected_tip != tip
        || !record
            .reference
            .matches_ownership(ownership)
            .map_err(|_| worktrees::WorktreeError::InvalidRequest)?
        || !decision.valid_for(&related_subjects, tip)
        || !record.decision.permits_replay(&decision)
        || !record.valid_evidence()
    {
        return Err(worktrees::WorktreeError::IdentityChanged);
    }
    Ok(Some(record))
}

struct RefRetirementState {
    expected_tip: GitOid,
    record: Option<RetirementRecord>,
}

pub(crate) trait RetirementLookup {
    fn retirement_for_subject(
        &self,
        project: provenant_core::ProjectId,
        subject: &provenant_records::custody::Subject,
    ) -> Result<Option<RetirementRecord>, worktrees::WorktreeError>;
}

impl<T: RetirementPort + ?Sized> RetirementLookup for T {
    fn retirement_for_subject(
        &self,
        project: provenant_core::ProjectId,
        subject: &provenant_records::custody::Subject,
    ) -> Result<Option<RetirementRecord>, worktrees::WorktreeError> {
        RetirementPort::retirement_for_subject(self, project, subject)
    }
}

/// A writer port read through the lookup half, for sweeps that hold a
/// writer and no separate reader.
struct PortLookup<'a>(&'a dyn RetirementPort);

impl RetirementLookup for PortLookup<'_> {
    fn retirement_for_subject(
        &self,
        project: provenant_core::ProjectId,
        subject: &provenant_records::custody::Subject,
    ) -> Result<Option<RetirementRecord>, worktrees::WorktreeError> {
        self.0.retirement_for_subject(project, subject)
    }
}

impl RetirementLookup for crate::custody::RetirementReader<'_> {
    fn retirement_for_subject(
        &self,
        project: provenant_core::ProjectId,
        subject: &provenant_records::custody::Subject,
    ) -> Result<Option<RetirementRecord>, worktrees::WorktreeError> {
        crate::custody::RetirementReader::retirement_for_subject(self, project, subject)
    }
}

/// Use a durable retirement's pinned tip when resuming this exact ownership
/// generation; otherwise the ledger's creation observation remains the fence.
fn ref_retirement_state(
    lookup: &dyn RetirementLookup,
    project: provenant_core::ProjectId,
    ownership: &provenant_records::custody::RefOwnership,
    ledger_tip: GitOid,
) -> Result<RefRetirementState, worktrees::WorktreeError> {
    let subject = ownership
        .custody_subject()
        .map_err(|_| worktrees::WorktreeError::InvalidRequest)?;
    let record = lookup.retirement_for_subject(project, &subject)?;
    if let Some(record) = &record {
        let same_generation = record
            .reference
            .matches_ownership(ownership)
            .map_err(|_| worktrees::WorktreeError::InvalidRequest)?;
        if record.project != project
            || record.subject != subject
            || !same_generation
            || !record.decision.removes_reference()
            || !record.valid_evidence()
        {
            return Err(worktrees::WorktreeError::IdentityChanged);
        }
    }
    Ok(RefRetirementState {
        expected_tip: record
            .as_ref()
            .map_or(ledger_tip, |record| record.expected_tip),
        record,
    })
}

fn evidence_refs_for_branch(
    context: &WorktreeContext<'_>,
    reference: &GitRefName,
    targets: &[LandingTarget],
    patterns: &[String],
    feeds: &dyn worktrees::RetirementFeeds,
    cached_base_refs: Option<&[worktrees::EvidenceRef]>,
    cancel: &CancelToken,
) -> Result<Vec<worktrees::EvidenceRef>, worktrees::WorktreeError> {
    let mut refs = if let Some(base) = cached_base_refs {
        base.iter()
            .filter(|r| &r.reference != reference)
            .cloned()
            .collect()
    } else {
        let mut refs = worktrees::retained_refs(context, Some(reference), None, patterns, cancel)?;
        for (base, base_tip) in feeds.integration_bases() {
            for retained in &mut refs {
                let full = retained.reference.as_str();
                let names_base = full.strip_prefix("refs/heads/") == Some(base.as_str())
                    || (full.starts_with("refs/remotes/") && full.ends_with(&format!("/{base}")));
                if names_base
                    && (base_tip == retained.commit
                        || worktrees::is_ancestor(context, base_tip, retained.commit, cancel)?)
                {
                    retained.integration = true;
                }
            }
        }
        refs
    };
    for target in targets {
        if let Some(reference) = &target.reference {
            refs.push(worktrees::EvidenceRef {
                reference: reference.clone(),
                commit: target.tip,
                integration: true,
            });
        }
    }
    Ok(refs)
}

fn forge_landing(
    feeds: &dyn worktrees::RetirementFeeds,
    reference: &GitRefName,
    tip: GitOid,
) -> (worktrees::ForgeObservation, Option<LandedEvidence>) {
    let observation = feeds.forge(reference);
    let evidence = match &observation {
        worktrees::ForgeObservation::Merged {
            pr,
            head,
            merge_commit,
        } if *head == tip => Some(LandedEvidence {
            predicate: LandingPredicate::Landed,
            source: LandingSource::ForgeMerged {
                pr: pr.clone(),
                head: *head,
                merge_commit: *merge_commit,
            },
        }),
        _ => None,
    };
    (observation, evidence)
}

fn reference_step(
    record: &RetirementRecord,
) -> Result<&RetirementStepState, worktrees::WorktreeError> {
    record
        .outcomes
        .iter()
        .find(|outcome| outcome.step == RetirementStep::Reference)
        .map(|outcome| &outcome.state)
        .ok_or(worktrees::WorktreeError::RegistrationUnconfirmed)
}

fn update_reference_step(
    port: &dyn RetirementPort,
    record: &RetirementRecord,
    state: RetirementStepState,
) -> Result<RetirementRecord, worktrees::WorktreeError> {
    let current = reference_step(record)?.clone();
    if current == state || matches!(&current, RetirementStepState::Completed { .. }) {
        return Ok(record.clone());
    }
    let record = if matches!(
        &current,
        RetirementStepState::Refused { .. } | RetirementStepState::Unknown { .. }
    ) {
        port.advance_retirement(
            record,
            RetirementStep::Reference,
            RetirementStepState::Pending,
        )?
    } else {
        record.clone()
    };
    let current = reference_step(&record)?;
    if current == &state || matches!(current, RetirementStepState::Completed { .. }) {
        return Ok(record);
    }
    port.advance_retirement(&record, RetirementStep::Reference, state)
}

fn removal_is_complete(record: &RetirementRecord) -> Option<RemovalRecord> {
    let removal = record.removal();
    matches!(&removal.outcome, RemovalOutcome::Removed { .. }).then_some(removal)
}

#[allow(clippy::too_many_arguments)]
fn recovered_ref_outcome(
    writer: Option<&dyn RetirementPort>,
    state: RefRetirementState,
    tip: GitOid,
    kind: Artefact,
    name: &str,
    remote: Option<&str>,
    ledger: &RefLedger,
    record: Option<&RefRecord>,
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
) -> ArtefactOutcome {
    let out = |state| {
        let outcome = ArtefactOutcome::new(kind, name, state);
        if let Some(remote) = remote {
            outcome.with_remote(remote)
        } else {
            outcome
        }
    };
    if state.expected_tip != tip {
        return out(ArtefactState::Retained)
            .with_reason("retirement_identity_changed")
            .with_head(tip);
    }
    let retirement = match state.record {
        Some(retirement) => retirement,
        None => {
            if writer.is_some()
                && let Some(record) = record
                && let Err(error) = ledger.forget(record, context.clock, cancel)
            {
                return out(ArtefactState::Failed).with_reason(error.to_string());
            }
            return out(ArtefactState::Absent);
        }
    };
    if retirement.expected_tip != tip {
        return out(ArtefactState::Retained)
            .with_reason("retirement_identity_changed")
            .with_removal(retirement.removal());
    }
    if let Some(removal) = removal_is_complete(&retirement) {
        if writer.is_some()
            && let Some(record) = record
            && let Err(error) = ledger.forget(record, context.clock, cancel)
        {
            return out(ArtefactState::Failed)
                .with_reason(error.to_string())
                .with_head(tip)
                .with_removal(removal);
        }
        return out(ArtefactState::Removed)
            .with_reason("retirement_resumed")
            .with_head(tip)
            .with_removal(removal);
    }
    out(ArtefactState::Retained)
        .with_reason("retirement_incomplete")
        .with_head(tip)
        .with_removal(retirement.removal())
}

/// Remove one created local branch when its live tip matches the durable
/// retirement, or the ledger's creation observation when no intent exists.
#[cfg(test)]
#[allow(dead_code)] // Also compiled by the harness=false worktree driver.
pub(crate) fn sweep_local(
    context: &WorktreeContext<'_>,
    ledger: &RefLedger,
    record: &RefRecord,
    targets: &[LandingTarget],
    sweep: &Sweep<'_>,
    retirement: &dyn RetirementPort,
    cancel: &CancelToken,
) -> ArtefactOutcome {
    let outcome = local_outcome(
        context,
        ledger,
        record,
        targets,
        sweep,
        &PortLookup(retirement),
        Some(retirement),
        None,
        cancel,
    );
    if outcome.outcome == ArtefactState::Failed {
        warning::warn(removal_warning(&outcome));
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
fn local_outcome(
    context: &WorktreeContext<'_>,
    ledger: &RefLedger,
    record: &RefRecord,
    targets: &[LandingTarget],
    sweep: &Sweep<'_>,
    lookup: &dyn RetirementLookup,
    retirement: Option<&dyn RetirementPort>,
    cached_base_refs: Option<&[worktrees::EvidenceRef]>,
    cancel: &CancelToken,
) -> ArtefactOutcome {
    if record.endpoint != RefEndpoint::Local {
        return ArtefactOutcome::new(
            Artefact::LocalBranch,
            record.reference.clone(),
            ArtefactState::Retained,
        )
        .with_reason("not_created");
    }
    local_outcome_for_ref(
        context,
        ledger,
        &record.reference,
        record.origin,
        record.tip,
        Some(record.ownership()),
        Some(record),
        targets,
        sweep,
        lookup,
        retirement,
        cached_base_refs,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn local_candidate_outcome(
    context: &WorktreeContext<'_>,
    ledger: &RefLedger,
    reference: &GitRefName,
    tip: GitOid,
    targets: &[LandingTarget],
    sweep: &Sweep<'_>,
    lookup: &dyn RetirementLookup,
    retirement: Option<&dyn RetirementPort>,
    cached_base_refs: Option<&[worktrees::EvidenceRef]>,
    cancel: &CancelToken,
) -> ArtefactOutcome {
    local_outcome_for_ref(
        context,
        ledger,
        reference.as_str(),
        RefOrigin::Adopted,
        tip,
        None,
        None,
        targets,
        sweep,
        lookup,
        retirement,
        cached_base_refs,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn local_outcome_for_ref(
    context: &WorktreeContext<'_>,
    ledger: &RefLedger,
    reference_name: &str,
    origin: RefOrigin,
    observed_tip: GitOid,
    ownership: Option<provenant_records::custody::RefOwnership>,
    ledger_record: Option<&RefRecord>,
    targets: &[LandingTarget],
    sweep: &Sweep<'_>,
    lookup: &dyn RetirementLookup,
    retirement: Option<&dyn RetirementPort>,
    cached_base_refs: Option<&[worktrees::EvidenceRef]>,
    cancel: &CancelToken,
) -> ArtefactOutcome {
    let name = reference_name.to_owned();
    let out = |state| {
        ArtefactOutcome::new(Artefact::LocalBranch, name.clone(), state).with_class(
            if origin == RefOrigin::Created {
                worktrees::ArtefactClass::Managed
            } else {
                worktrees::ArtefactClass::Foreign
            },
        )
    };
    let Ok(reference) = GitRefName::new(reference_name) else {
        return out(ArtefactState::Retained).with_reason("invalid_ref");
    };
    if targets
        .iter()
        .any(|target| target.reference.as_ref() == Some(&reference))
    {
        return out(ArtefactState::Retained).with_reason("integration_ref");
    }
    let retirement_state = match ownership.as_ref() {
        Some(ownership) => match ref_retirement_state(
            lookup,
            context.binding.project_id(),
            ownership,
            observed_tip,
        ) {
            Ok(state) => state,
            Err(error) => return out(ArtefactState::Failed).with_reason(error.to_string()),
        },
        None => RefRetirementState {
            expected_tip: observed_tip,
            record: None,
        },
    };
    let tip = match worktrees::ref_tip(context, &reference, cancel) {
        Ok(Some(tip)) => tip,
        Ok(None) => {
            let expected_tip = retirement_state.expected_tip;
            return recovered_ref_outcome(
                retirement,
                retirement_state,
                expected_tip,
                Artefact::LocalBranch,
                &name,
                None,
                ledger,
                ledger_record,
                context,
                cancel,
            );
        }
        Err(error) => return out(ArtefactState::Failed).with_reason(error.to_string()),
    };
    if tip != retirement_state.expected_tip {
        let mut outcome = out(ArtefactState::Retained)
            .with_reason("changed")
            .with_head(tip);
        if let Some(retirement) = retirement_state.record {
            outcome = outcome.with_removal(retirement.removal());
        }
        return outcome;
    }
    if let Some(settings) = sweep.settings {
        if origin == RefOrigin::Adopted
            && settings.foreign_worktrees == provenant_config::ForeignWorktrees::Keep
        {
            return out(ArtefactState::Retained)
                .with_reason("foreign cleanup disabled by repository configuration");
        }
        if settings
            .keep_paths
            .iter()
            .any(|pattern| worktrees::matches_pattern(reference.as_str(), pattern))
        {
            return out(ArtefactState::Retained).with_reason("excluded by gc.projects.keep_paths");
        }
    }
    match worktrees::branch_checked_out(context, &reference, cancel) {
        Ok(false) => {}
        Ok(true) => return out(ArtefactState::Retained).with_reason("checked_out"),
        Err(error) => return out(ArtefactState::Failed).with_reason(error.to_string()),
    }
    let Some(feeds) = sweep.feeds else {
        return out(ArtefactState::Retained).with_reason("retirement evidence feeds unavailable");
    };
    if let Err(error) = feeds.custody(&worktrees::branch_candidate(context, &reference, tip)) {
        return out(ArtefactState::Retained).with_reason(error);
    }
    let patterns = sweep
        .settings
        .map(|settings| settings.integration_branches.as_slice())
        .unwrap_or(&[]);
    let evidence_refs = match evidence_refs_for_branch(
        context,
        &reference,
        targets,
        patterns,
        feeds,
        cached_base_refs,
        cancel,
    ) {
        Ok(refs) => refs,
        Err(error) => return out(ArtefactState::Retained).with_reason(error.to_string()),
    };
    let (forge, forge_evidence) = forge_landing(feeds, &reference, tip);
    if matches!(forge, worktrees::ForgeObservation::Open { .. }) {
        return out(ArtefactState::Retained)
            .with_reason("open pull request uses this branch")
            .with_head(tip);
    }
    let assessment = forge_evidence.map_or_else(
        || worktrees::removal_evidence(context, tip, &evidence_refs, cancel),
        |evidence| Ok(worktrees::LandingAssessment::Proven(evidence)),
    );
    let evidence = match assessment {
        Ok(worktrees::LandingAssessment::Proven(evidence))
            if evidence.predicate == LandingPredicate::Landed =>
        {
            evidence
        }
        Ok(worktrees::LandingAssessment::Proven(_)) => {
            return out(ArtefactState::Retained)
                .with_reason("reference is subsumed but not proven landed")
                .with_head(tip);
        }
        Ok(worktrees::LandingAssessment::Unknown(cause)) => {
            let Some(ownership) = ownership.as_ref() else {
                return out(ArtefactState::Retained)
                    .with_reason("uncertain")
                    .with_head(tip);
            };
            return match ref_removal(
                context.binding.project_id(),
                ownership,
                tip,
                RemovalOutcome::Kept { cause },
            ) {
                Ok(removal) => out(ArtefactState::Retained)
                    .with_reason("uncertain")
                    .with_head(tip)
                    .with_removal(removal),
                Err(error) => out(ArtefactState::Failed).with_reason(error.to_string()),
            };
        }
        Ok(worktrees::LandingAssessment::NotSubsumed) => {
            let cause = if matches!(forge, worktrees::ForgeObservation::Unknown(_)) {
                RemovalUncertainty::OfflineForge
            } else {
                RemovalUncertainty::UnprovenLanding
            };
            let Some(ownership) = ownership.as_ref() else {
                return out(ArtefactState::Retained)
                    .with_reason("not_subsumed")
                    .with_head(tip);
            };
            return match ref_removal(
                context.binding.project_id(),
                ownership,
                tip,
                RemovalOutcome::Kept { cause },
            ) {
                Ok(removal) => out(ArtefactState::Retained)
                    .with_reason("not_subsumed")
                    .with_head(tip)
                    .with_removal(removal),
                Err(error) => out(ArtefactState::Failed).with_reason(error.to_string()),
            };
        }
        Err(error) => return out(ArtefactState::Retained).with_reason(error.to_string()),
    };
    if sweep.dry_run {
        return out(ArtefactState::WouldRemove)
            .with_reason("landed")
            .with_head(tip);
    }
    let Some(retirement) = retirement else {
        return out(ArtefactState::Retained).with_reason("durable retirement owner unavailable");
    };
    let (Some(ownership), Some(ledger_record)) = (ownership.as_ref(), ledger_record) else {
        return out(ArtefactState::Retained)
            .with_reason("adopted reference identity unavailable")
            .with_head(tip);
    };
    let authority = match feeds.authority() {
        Ok(authority) => authority,
        Err(error) => return out(ArtefactState::Retained).with_reason(error),
    };
    let retirement_record = match retirement_for_ref(
        retirement,
        context.binding.project_id(),
        ownership,
        tip,
        Vec::new(),
        authority,
        evidence.clone(),
    ) {
        Ok(Some(record)) => record,
        Ok(None) => return out(ArtefactState::Retained).with_reason("custody_unowned"),
        Err(error) => return out(ArtefactState::Failed).with_reason(error.to_string()),
    };
    if !retirement_record.decision.removes_reference() {
        return out(ArtefactState::Retained)
            .with_reason("retirement preserves reference")
            .with_head(tip)
            .with_removal(retirement_record.removal());
    }
    if matches!(
        reference_step(&retirement_record),
        Ok(RetirementStepState::Completed { .. })
    ) {
        return out(ArtefactState::Retained)
            .with_reason("retirement completed while reference is present")
            .with_head(tip)
            .with_removal(retirement_record.removal());
    }
    let retirement_record =
        match update_reference_step(retirement, &retirement_record, RetirementStepState::Pending) {
            Ok(record) => record,
            Err(error) => return out(ArtefactState::Failed).with_reason(error.to_string()),
        };
    let eligible = || {
        feeds
            .custody(&worktrees::branch_candidate(context, &reference, tip))
            .map_err(|detail| worktrees::WorktreeError::UnknownOccupancy {
                path: context.repo.root_path().into(),
                detail,
            })?;
        worktrees::validate_removal_evidence(context, tip, &evidence, &evidence_refs, cancel)
    };
    match worktrees::delete_ref_leased_when(context, &reference, tip, cancel, &eligible) {
        Ok(RefDeletion::Removed | RefDeletion::Absent) => match update_reference_step(
            retirement,
            &retirement_record,
            RetirementStepState::Completed {
                evidence: RemovalEvidence::Landing {
                    evidence: evidence.clone(),
                },
            },
        ) {
            Ok(retirement_record) => {
                let removal = retirement_record.removal();
                if let Err(error) = ledger.forget(ledger_record, context.clock, cancel) {
                    return out(ArtefactState::Failed)
                        .with_reason(error.to_string())
                        .with_head(tip)
                        .with_removal(removal);
                }
                if matches!(&removal.outcome, RemovalOutcome::Removed { .. }) {
                    out(ArtefactState::Removed)
                        .with_reason("landed")
                        .with_head(tip)
                        .with_removal(removal)
                } else {
                    out(ArtefactState::Retained)
                        .with_reason("retirement_incomplete")
                        .with_head(tip)
                        .with_removal(removal)
                }
            }
            Err(error) => out(ArtefactState::Failed)
                .with_reason(error.to_string())
                .with_head(tip),
        },
        Ok(RefDeletion::Changed) => match update_reference_step(
            retirement,
            &retirement_record,
            RetirementStepState::Refused {
                reason: "reference_tip_changed".into(),
            },
        ) {
            Ok(record) => out(ArtefactState::Retained)
                .with_reason("changed")
                .with_head(tip)
                .with_removal(record.removal()),
            Err(error) => out(ArtefactState::Failed).with_reason(error.to_string()),
        },
        Ok(RefDeletion::CheckedOut) => match update_reference_step(
            retirement,
            &retirement_record,
            RetirementStepState::Refused {
                reason: "reference_checked_out".into(),
            },
        ) {
            Ok(record) => out(ArtefactState::Retained)
                .with_reason("checked_out")
                .with_head(tip)
                .with_removal(record.removal()),
            Err(error) => out(ArtefactState::Failed).with_reason(error.to_string()),
        },
        Err(error) => match update_reference_step(
            retirement,
            &retirement_record,
            RetirementStepState::Unknown {
                reason: error.to_string(),
            },
        ) {
            Ok(record) => out(ArtefactState::Failed)
                .with_reason(error.to_string())
                .with_head(tip)
                .with_removal(record.removal()),
            Err(update_error) => out(ArtefactState::Failed)
                .with_reason(format!("{error}; retirement update failed: {update_error}")),
        },
    }
}

/// Remove one remote branch Provenant created, and its tracking ref, when it
/// has landed on `target` (through ancestry or `chain`).
#[cfg(test)]
#[allow(dead_code, clippy::too_many_arguments)] // Also compiled by the harness=false worktree driver.
pub(crate) fn sweep_remote(
    context: &WorktreeContext<'_>,
    ledger: &RefLedger,
    record: &RefRecord,
    target: Option<&LandingTarget>,
    chain: &[IntegrationEdge],
    sweep: &Sweep<'_>,
    retirement: &dyn RetirementPort,
    cancel: &CancelToken,
) -> Vec<ArtefactOutcome> {
    // Supply the same scope the production sweep passes, so `None` keeps its
    // one meaning: the worktree inventory could not be read.
    let scope = worktrees::local_retirement_scope(context, target, cancel).ok();
    let outcomes = remote_outcomes(
        context,
        ledger,
        record,
        target,
        chain,
        sweep,
        &PortLookup(retirement),
        Some(retirement),
        scope.as_ref(),
        None,
        cancel,
    );
    outcomes.iter().for_each(warn);
    outcomes
}

#[allow(clippy::too_many_arguments)]
fn remote_outcomes(
    context: &WorktreeContext<'_>,
    ledger: &RefLedger,
    record: &RefRecord,
    target: Option<&LandingTarget>,
    chain: &[IntegrationEdge],
    sweep: &Sweep<'_>,
    lookup: &dyn RetirementLookup,
    retirement: Option<&dyn RetirementPort>,
    scope: Option<&worktrees::LocalRetirementScope>,
    cached_base_refs: Option<&[worktrees::EvidenceRef]>,
    cancel: &CancelToken,
) -> Vec<ArtefactOutcome> {
    let RefEndpoint::Remote { remote, push_url } = &record.endpoint else {
        return Vec::new();
    };
    let name = record.reference.clone();
    let out = |state| {
        ArtefactOutcome::new(Artefact::RemoteBranch, name.clone(), state)
            .with_remote(remote)
            .with_class(if record.origin == RefOrigin::Created {
                worktrees::ArtefactClass::Managed
            } else {
                worktrees::ArtefactClass::Foreign
            })
    };
    let policy = sweep
        .settings
        .map(|settings| settings.remote_branches)
        .unwrap_or_default();
    if policy == provenant_config::RemoteBranches::Never {
        return vec![out(ArtefactState::Retained).with_reason("remote deletion disabled")];
    }
    let Ok(reference) = GitRefName::new(&record.reference) else {
        return vec![out(ArtefactState::Retained).with_reason("invalid_ref")];
    };
    // `target` names the fetched default branch and covers the normal apply
    // path. The scope adds the default branch from the one resolved forge
    // context, so it is still protected in dry-run and when `remote_default`
    // failed. A missing scope means inventory could not be read, so fail
    // closed and exclude every remote record rather than retiring an
    // unprotected default. Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    if scope.is_none_or(|scope| !scope.permits(&reference)) {
        return vec![out(ArtefactState::Retained).with_reason(EXCLUDED_REASON)];
    }
    if target.is_some_and(|target| target.reference.as_ref() == Some(&reference)) {
        return vec![out(ArtefactState::Retained).with_reason("integration_ref")];
    }
    let tracking = GitRefName::remote_tracking(format!("{remote}/{}", reference.short_name())).ok();
    let ownership = record.ownership();
    let retirement_state =
        match ref_retirement_state(lookup, context.binding.project_id(), &ownership, record.tip) {
            Ok(state) => state,
            Err(error) => return vec![out(ArtefactState::Failed).with_reason(error.to_string())],
        };
    let tip = if sweep.dry_run {
        tracking.as_ref().and_then(|t| {
            context
                .facts
                .resolve_commit(context, t.clone(), cancel)
                .ok()
        })
    } else {
        match remote_tip(context, remote, push_url, &reference) {
            Ok(tip) => tip,
            Err(error) => return vec![out(ArtefactState::Failed).with_reason(error)],
        }
    };
    let Some(tip) = tip else {
        if sweep.dry_run {
            return vec![
                out(ArtefactState::Retained).with_reason("remote tip unavailable in dry run"),
            ];
        }
        let expected_tip = retirement_state.expected_tip;
        let mut recovered = recovered_ref_outcome(
            retirement,
            retirement_state,
            expected_tip,
            Artefact::RemoteBranch,
            &name,
            Some(remote),
            ledger,
            Some(record),
            context,
            cancel,
        );
        if let Some(tracking) = &tracking
            && let Some(outcome) = stale_tracking(context, remote, tracking, cancel)
        {
            let _ = &mut recovered;
            return vec![recovered, outcome];
        }
        return vec![recovered];
    };
    if tip != retirement_state.expected_tip {
        let mut outcome = out(ArtefactState::Retained)
            .with_reason("changed")
            .with_head(tip);
        if let Some(retirement) = retirement_state.record {
            outcome = outcome.with_removal(retirement.removal());
        }
        return vec![outcome];
    }
    let Some(feeds) = sweep.feeds else {
        return vec![
            out(ArtefactState::Retained).with_reason("retirement evidence feeds unavailable"),
        ];
    };
    if let Err(error) = feeds.custody(&worktrees::branch_candidate(context, &reference, tip)) {
        return vec![out(ArtefactState::Retained).with_reason(error)];
    }
    let patterns = sweep
        .settings
        .map(|settings| settings.integration_branches.as_slice())
        .unwrap_or(&[]);
    let mut targets = target.into_iter().cloned().collect::<Vec<_>>();
    targets.extend(chain.iter().map(|edge| LandingTarget {
        reference: Some(edge.target.clone()),
        tip: edge.integrated,
    }));
    let evidence_refs = match evidence_refs_for_branch(
        context,
        &reference,
        &targets,
        patterns,
        feeds,
        cached_base_refs,
        cancel,
    ) {
        Ok(refs) => refs,
        Err(error) => return vec![out(ArtefactState::Retained).with_reason(error.to_string())],
    };
    let (forge, forge_evidence) = forge_landing(feeds, &reference, tip);
    if matches!(forge, worktrees::ForgeObservation::Open { .. }) {
        return vec![
            out(ArtefactState::Retained)
                .with_reason("open pull request uses this branch")
                .with_head(tip),
        ];
    }
    let assessment = forge_evidence.map_or_else(
        || worktrees::removal_evidence(context, tip, &evidence_refs, cancel),
        |evidence| Ok(worktrees::LandingAssessment::Proven(evidence)),
    );
    let evidence = match assessment {
        Ok(worktrees::LandingAssessment::Proven(evidence))
            if evidence.predicate == LandingPredicate::Landed =>
        {
            evidence
        }
        Ok(worktrees::LandingAssessment::Proven(_)) => {
            return vec![
                out(ArtefactState::Retained)
                    .with_reason("remote reference is subsumed but not proven landed")
                    .with_head(tip),
            ];
        }
        Ok(worktrees::LandingAssessment::Unknown(cause)) => {
            let removal = ref_removal(
                context.binding.project_id(),
                &ownership,
                tip,
                RemovalOutcome::Kept { cause },
            );
            return match removal {
                Ok(removal) => vec![
                    out(ArtefactState::Retained)
                        .with_reason("uncertain")
                        .with_head(tip)
                        .with_removal(removal),
                ],
                Err(error) => vec![out(ArtefactState::Failed).with_reason(error.to_string())],
            };
        }
        Ok(worktrees::LandingAssessment::NotSubsumed) => {
            let cause = if matches!(forge, worktrees::ForgeObservation::Unknown(_)) {
                RemovalUncertainty::OfflineForge
            } else {
                RemovalUncertainty::UnprovenLanding
            };
            let removal = ref_removal(
                context.binding.project_id(),
                &ownership,
                tip,
                RemovalOutcome::Kept { cause },
            );
            return match removal {
                Ok(removal) => vec![
                    out(ArtefactState::Retained)
                        .with_reason("not_subsumed")
                        .with_head(tip)
                        .with_removal(removal),
                ],
                Err(error) => vec![out(ArtefactState::Failed).with_reason(error.to_string())],
            };
        }
        Err(error) => return vec![out(ArtefactState::Retained).with_reason(error.to_string())],
    };
    let days = sweep
        .settings
        .map_or(1, |settings| settings.remote_min_tip_age_days());
    let now = match context.clock.wall_now() {
        Ok(now) => now,
        Err(error) => return vec![out(ArtefactState::Retained).with_reason(error.to_string())],
    };
    if now
        .as_micros()
        .saturating_sub(record.recorded_at.as_micros())
        < i64::try_from(days.saturating_mul(86_400_000_000)).unwrap_or(i64::MAX)
    {
        return vec![
            out(ArtefactState::Retained)
                .with_reason("remote observation is younger than the minimum tip age"),
        ];
    }
    if let Err(error) = feeds.remote_guard(context, reference.short_name(), tip, days) {
        return vec![
            out(ArtefactState::Retained)
                .with_reason(format!(
                    "{error}; remote_min_tip_age_days={days} (source: {})",
                    if sweep
                        .settings
                        .is_some_and(|settings| settings.remote_min_tip_age_days.is_some())
                    {
                        "configuration"
                    } else {
                        "compiled default"
                    }
                ))
                .with_head(tip),
        ];
    }
    if sweep.dry_run {
        return vec![
            out(ArtefactState::WouldRemove)
                .with_reason("landed")
                .with_head(tip),
        ];
    }
    let Some(retirement) = retirement else {
        return vec![
            out(ArtefactState::Retained).with_reason("durable retirement owner unavailable"),
        ];
    };
    let authority = match feeds.authority() {
        Ok(authority) => authority,
        Err(error) => return vec![out(ArtefactState::Retained).with_reason(error)],
    };
    let retirement_record = match retirement_for_ref(
        retirement,
        context.binding.project_id(),
        &ownership,
        tip,
        Vec::new(),
        authority,
        evidence.clone(),
    ) {
        Ok(Some(record)) => record,
        Ok(None) => return vec![out(ArtefactState::Retained).with_reason("custody_unowned")],
        Err(error) => return vec![out(ArtefactState::Failed).with_reason(error.to_string())],
    };
    if !retirement_record.decision.removes_reference() {
        return vec![
            out(ArtefactState::Retained)
                .with_reason("retirement preserves reference")
                .with_head(tip)
                .with_removal(retirement_record.removal()),
        ];
    }
    if matches!(
        reference_step(&retirement_record),
        Ok(RetirementStepState::Completed { .. })
    ) {
        return vec![
            out(ArtefactState::Retained)
                .with_reason("retirement completed while reference is present")
                .with_head(tip)
                .with_removal(retirement_record.removal()),
        ];
    }
    let retirement_record =
        match update_reference_step(retirement, &retirement_record, RetirementStepState::Pending) {
            Ok(record) => record,
            Err(error) => return vec![out(ArtefactState::Failed).with_reason(error.to_string())],
        };
    let eligible = || {
        feeds
            .custody(&worktrees::branch_candidate(context, &reference, tip))
            .map_err(|detail| worktrees::WorktreeError::UnknownOccupancy {
                path: context.repo.root_path().into(),
                detail,
            })?;
        feeds
            .remote_guard(context, reference.short_name(), tip, days)
            .map_err(|detail| worktrees::WorktreeError::UnknownOccupancy {
                path: context.repo.root_path().into(),
                detail,
            })?;
        worktrees::guard_destructive_branch(
            context.project_state,
            &reference,
            "remote branch delete",
        )?;
        worktrees::validate_removal_evidence(context, tip, &evidence, &evidence_refs, cancel)
    };
    if let Err(error) = eligible() {
        return match update_reference_step(
            retirement,
            &retirement_record,
            RetirementStepState::Refused {
                reason: error.to_string(),
            },
        ) {
            Ok(record) => vec![
                out(ArtefactState::Retained)
                    .with_reason(error.to_string())
                    .with_head(tip)
                    .with_removal(record.removal()),
            ],
            Err(update_error) => {
                vec![out(ArtefactState::Failed).with_reason(update_error.to_string())]
            }
        };
    }
    // The custody check above and the remote deletion below are one step: hold
    // each branch slot's admission gate across both, and read the lease again
    // under it. A writer that acquired after the check is named and the branch
    // survives; one that arrives later waits for the deletion to finish.
    run_before_branch_retirement();
    let custody = match worktrees::lock_branch_custody(
        context.project_state,
        &reference,
        "remote branch delete",
    ) {
        Ok(custody) => custody,
        Err(error) => {
            return vec![
                out(ArtefactState::Retained)
                    .with_reason(format!("branch custody could not be held: {error}")),
            ];
        }
    };
    if let Some(holder) = custody.holder() {
        warning::warn(
            Warning::new(
                provenant_records::warning::CUSTODY_CHANGED,
                format!(
                    "remote branch delete for {reference} skipped: writer {holder} acquired the branch"
                ),
                provenant_records::warning::detected_source(
                    provenant_records::warning::CUSTODY_CHANGED,
                ),
            )
            .subject(reference.as_str()),
        );
        return vec![
            out(ArtefactState::Retained)
                .with_reason(format!("writer {holder} acquired the branch"))
                .with_head(tip),
        ];
    }
    if let Err(error) = eligible() {
        return match update_reference_step(
            retirement,
            &retirement_record,
            RetirementStepState::Refused {
                reason: error.to_string(),
            },
        ) {
            Ok(record) => vec![
                out(ArtefactState::Retained)
                    .with_reason(error.to_string())
                    .with_head(tip)
                    .with_removal(record.removal()),
            ],
            Err(update_error) => {
                vec![out(ArtefactState::Failed).with_reason(update_error.to_string())]
            }
        };
    }
    let mut outcomes = Vec::new();
    match delete_remote(context, remote, push_url, &reference, tip) {
        Ok(()) => match update_reference_step(
            retirement,
            &retirement_record,
            RetirementStepState::Completed {
                evidence: RemovalEvidence::Landing {
                    evidence: evidence.clone(),
                },
            },
        ) {
            Ok(retirement_record) => {
                let removal = retirement_record.removal();
                if matches!(&removal.outcome, RemovalOutcome::Removed { .. }) {
                    if let Err(error) = ledger.forget(record, context.clock, cancel) {
                        outcomes.push(
                            out(ArtefactState::Failed)
                                .with_reason(error.to_string())
                                .with_head(tip)
                                .with_removal(removal),
                        );
                    } else {
                        outcomes.push(
                            out(ArtefactState::Removed)
                                .with_reason("landed")
                                .with_head(tip)
                                .with_removal(removal),
                        );
                    }
                } else {
                    outcomes.push(
                        out(ArtefactState::Retained)
                            .with_reason("retirement_incomplete")
                            .with_head(tip)
                            .with_removal(removal),
                    );
                }
            }
            Err(error) => outcomes.push(
                out(ArtefactState::Failed)
                    .with_reason(error.to_string())
                    .with_head(tip),
            ),
        },
        Err(error) => match update_reference_step(
            retirement,
            &retirement_record,
            RetirementStepState::Unknown {
                reason: error.clone(),
            },
        ) {
            Ok(record) => outcomes.push(
                out(ArtefactState::Failed)
                    .with_reason(error)
                    .with_head(tip)
                    .with_removal(record.removal()),
            ),
            Err(update_error) => outcomes.push(
                out(ArtefactState::Failed)
                    .with_reason(format!("{error}; retirement update failed: {update_error}"))
                    .with_head(tip),
            ),
        },
    }
    if let Some(tracking) = &tracking
        && let Some(outcome) = stale_tracking(context, remote, tracking, cancel)
    {
        outcomes.push(outcome);
    }
    outcomes
}

/// Keep a tracking ref unless a future declared ownership generation exists.
fn stale_tracking(
    context: &WorktreeContext<'_>,
    remote: &str,
    tracking: &GitRefName,
    cancel: &CancelToken,
) -> Option<ArtefactOutcome> {
    let out = |state| {
        ArtefactOutcome::new(Artefact::TrackingRef, tracking.as_str(), state).with_remote(remote)
    };
    match worktrees::ref_tip(context, tracking, cancel) {
        Ok(Some(held)) => Some(
            out(ArtefactState::Retained)
                .with_reason("ownership_unobserved")
                .with_head(held),
        ),
        Ok(None) => None,
        Err(error) => Some(out(ArtefactState::Failed).with_reason(error.to_string())),
    }
}

// Resolve credentials from host Git configuration, but never let a changed
// remote redirect a recorded ref to another endpoint.
fn resolved_endpoint(
    context: &WorktreeContext<'_>,
    remote: &str,
    identity: &str,
) -> Result<String, String> {
    let result = host_git_with_stderr(
        context.repo.root_path(),
        context.executor,
        &["remote", "get-url", "--push", "--all", remote],
        REMOTE_READ,
        false,
    )
    .map_err(|_| "cannot resolve remote endpoint".to_owned())?;
    if result.termination != Termination::Exit(0) {
        return Err("cannot resolve remote endpoint".into());
    }
    let text = std::str::from_utf8(&result.stdout.bytes)
        .map_err(|_| "invalid remote endpoint".to_owned())?;
    let mut lines = text.lines();
    let url = lines
        .next()
        .filter(|url| !url.is_empty())
        .ok_or("missing remote endpoint")?;
    if lines.next().is_some() {
        return Err("multiple remote endpoints".into());
    }
    let resolved = if !url.contains(':') && !std::path::Path::new(url).is_absolute() {
        std::fs::canonicalize(context.repo.root_path().join(url))
            .map_err(|_| "cannot resolve remote endpoint".to_owned())?
            .to_str()
            .ok_or("invalid remote endpoint")?
            .to_owned()
    } else {
        url.to_owned()
    };
    if provenant_records::custody::endpoint_identity(&resolved) != identity {
        return Err("remote endpoint changed since delivery".into());
    }
    Ok(resolved)
}

/// The remote's advertised tip for one full ref, or `None` when absent.
fn remote_tip(
    context: &WorktreeContext<'_>,
    remote: &str,
    push_url: &str,
    reference: &GitRefName,
) -> Result<Option<GitOid>, String> {
    let endpoint = resolved_endpoint(context, remote, push_url)?;
    let listed = crate::gc_support::host_git_with_endpoint(
        context.repo.root_path(),
        context.executor,
        &["ls-remote", "--", "provenant-cleanup", reference.as_str()],
        REMOTE_READ,
        false,
        &endpoint,
    )
    .map_err(|error| format!("cannot read the remote branch: {error}"))?;
    if listed.termination != Termination::Exit(0) {
        return Err("cannot read the remote branch".into());
    }
    let text = std::str::from_utf8(&listed.stdout.bytes)
        .map_err(|_| "remote listing is not text".to_owned())?;
    let mut found = None;
    for line in text.lines() {
        let Some((oid, name)) = line.split_once('\t') else {
            return Err("remote listing is malformed".into());
        };
        if name != reference.as_str() {
            continue;
        }
        if found.is_some() {
            return Err("remote listing is ambiguous".into());
        }
        found = Some(GitOid::parse(oid).map_err(|_| "remote listing is malformed".to_owned())?);
    }
    Ok(found)
}

/// Delete a remote branch only while it is still at `expected`.
fn delete_remote(
    context: &WorktreeContext<'_>,
    remote: &str,
    push_url: &str,
    reference: &GitRefName,
    expected: GitOid,
) -> Result<(), String> {
    let lease = format!("--force-with-lease={}:{expected}", reference.as_str());
    let refspec = format!(":{}", reference.as_str());
    let endpoint = resolved_endpoint(context, remote, push_url)?;
    let pushed = crate::gc_support::host_git_with_endpoint(
        context.repo.root_path(),
        context.executor,
        &[
            "push",
            "--porcelain",
            "--no-verify",
            &lease,
            "--",
            "provenant-cleanup",
            &refspec,
        ],
        REMOTE_WRITE,
        true,
        &endpoint,
    )
    .map_err(|error| format!("leased remote deletion did not complete: {error}"))?;
    if pushed.termination == Termination::Exit(0) {
        return Ok(());
    }
    // A transport diagnostic can echo URL userinfo. Do not persist or report
    // that output when the resolved endpoint carries it.
    if provenant_records::custody::endpoint_identity(&endpoint) != endpoint {
        return Err("remote refused the leased deletion".into());
    }
    let stderr = String::from_utf8_lossy(&pushed.stderr.bytes);
    let detail = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("rejected")
        .trim()
        .chars()
        .take(200)
        .collect::<String>();
    Err(format!("remote refused the leased deletion: {detail}"))
}

/// Find and fetch the default branch the remote advertises, into the
/// tracking ref named for the bound remote.
fn remote_default(
    context: &WorktreeContext<'_>,
    remote: &str,
    push_url: &str,
    cancel: &CancelToken,
) -> Result<LandingTarget, String> {
    let endpoint = resolved_endpoint(context, remote, push_url)?;
    let run = |args: &[&str], timeout: Duration| {
        crate::gc_support::host_git_with_endpoint(
            context.repo.root_path(),
            context.executor,
            args,
            timeout,
            false,
            &endpoint,
        )
        .map_err(|error| error.to_string())
    };
    let advertised = run(
        &["ls-remote", "--symref", "--", "provenant-cleanup", "HEAD"],
        REMOTE_READ,
    )?;
    if advertised.termination != Termination::Exit(0) {
        return Err("cannot observe the remote's default branch".into());
    }
    let text = std::str::from_utf8(&advertised.stdout.bytes)
        .map_err(|_| "invalid remote default branch".to_owned())?;
    let branch = text
        .lines()
        .find_map(|line| {
            line.strip_prefix("ref: refs/heads/")?
                .strip_suffix("\tHEAD")
        })
        .ok_or_else(|| "the remote has no default branch".to_owned())?;
    let reference =
        GitRefName::branch(branch).map_err(|_| "invalid remote default branch".to_owned())?;
    let tracking = GitRefName::remote_tracking(format!("{remote}/{branch}"))
        .map_err(|_| "invalid remote name".to_owned())?;
    let refspec = format!("+{}:{}", reference.as_str(), tracking.as_str());
    let fetched = run(
        &[
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--refmap=",
            "--",
            "provenant-cleanup",
            &refspec,
        ],
        REMOTE_WRITE,
    )?;
    if fetched.termination != Termination::Exit(0) {
        return Err("cannot fetch the remote's default branch".into());
    }
    let tip = worktrees::ref_tip(context, &tracking, cancel)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "fetched default branch is missing".to_owned())?;
    Ok(LandingTarget {
        reference: Some(reference),
        tip,
    })
}

/// The landing target GC fetched from the repository's own remote, as
/// `refs/remotes/<remote>/<branch>` and its tip.
pub(crate) fn fetched_target(fetched: &(String, GitOid)) -> Option<LandingTarget> {
    let tracking = fetched.0.strip_prefix("refs/remotes/")?;
    Some(LandingTarget {
        reference: Some(GitRefName::remote_tracking(tracking).ok()?),
        tip: fetched.1,
    })
}

/// A cancelled sweep reports no failures: every store call after the deadline
/// only repeats the cancellation, and the next pass revisits the project.
fn without_cancelled(outcomes: Vec<ArtefactOutcome>, cancel: &CancelToken) -> Vec<ArtefactOutcome> {
    if cancel.is_cancelled() {
        outcomes
            .into_iter()
            .filter(|outcome| outcome.outcome != ArtefactState::Failed)
            .collect()
    } else {
        outcomes
    }
}

/// One GC pass over the ledger: only proven landed, unchanged created refs go.
/// `upstream` is the default branch GC already fetched, when it did.
pub(crate) fn collect(
    context: &WorktreeContext<'_>,
    upstream: Option<LandingTarget>,
    sweep: &Sweep<'_>,
    lookup: &dyn RetirementLookup,
    retirement: Option<&dyn RetirementPort>,
    cancel: &CancelToken,
) -> Vec<ArtefactOutcome> {
    let ledger = match RefLedger::for_context(context) {
        Ok(ledger) => ledger,
        Err(error) => {
            return vec![
                ArtefactOutcome::new(Artefact::LocalBranch, "ref ledger", ArtefactState::Failed)
                    .with_reason(format!(
                        "could not open the ref ledger; refs are retained: {error}"
                    )),
            ];
        }
    };
    let records = match ledger.list() {
        Ok(records) => records,
        Err(error) => {
            return vec![
                ArtefactOutcome::new(Artefact::LocalBranch, "ref ledger", ArtefactState::Failed)
                    .with_reason(format!(
                        "could not read the ref ledger; refs are retained: {error}"
                    )),
            ];
        }
    };
    let mut created = records;
    let mut untracked_local = Vec::new();
    let mut observation_failures = Vec::new();
    match worktrees::retained_refs(context, None, None, &[], cancel) {
        Ok(refs) => {
            for retained in refs
                .into_iter()
                .filter(|r| r.reference.as_str().starts_with("refs/heads/"))
            {
                if !created.iter().any(|r| {
                    r.endpoint == RefEndpoint::Local && r.reference == retained.reference.as_str()
                }) {
                    untracked_local.push((retained.reference, retained.commit));
                }
            }
        }
        Err(error) => observation_failures.push(
            ArtefactOutcome::new(
                Artefact::LocalBranch,
                "local ref observation",
                ArtefactState::Failed,
            )
            .with_reason(format!(
                "local refs are retained because observation failed: {error}"
            )),
        ),
    }
    let local_scope = match worktrees::local_retirement_scope(context, upstream.as_ref(), cancel) {
        Ok(scope) => Some(scope),
        Err(error) => {
            observation_failures.push(
                ArtefactOutcome::new(
                    Artefact::LocalBranch,
                    "local ref candidates",
                    ArtefactState::Failed,
                )
                .with_reason(format!(
                    "local branches are retained because worktree inventory could not be read: {error}"
                )),
            );
            None
        }
    };
    let local_candidate = |reference: &GitRefName| {
        local_scope
            .as_ref()
            .is_some_and(|scope| scope.permits(reference))
    };
    // Excluded branches stay visible as Retained outcomes rather than dropping
    // out of the preview silently.
    let mut excluded_outcomes = Vec::new();
    untracked_local.retain(|(reference, _)| {
        if local_candidate(reference) {
            true
        } else {
            excluded_outcomes.push(
                ArtefactOutcome::new(
                    Artefact::LocalBranch,
                    reference.as_str(),
                    ArtefactState::Retained,
                )
                .with_class(worktrees::ArtefactClass::Foreign)
                .with_reason(EXCLUDED_REASON),
            );
            false
        }
    });
    created.retain(|record| {
        if record.endpoint != RefEndpoint::Local
            || GitRefName::new(&record.reference).is_ok_and(|reference| local_candidate(&reference))
        {
            true
        } else {
            excluded_outcomes.push(
                ArtefactOutcome::new(
                    Artefact::LocalBranch,
                    record.reference.clone(),
                    ArtefactState::Retained,
                )
                .with_class(if record.origin == RefOrigin::Created {
                    worktrees::ArtefactClass::Managed
                } else {
                    worktrees::ArtefactClass::Foreign
                })
                .with_reason(EXCLUDED_REASON),
            );
            false
        }
    });
    let has_foreign = created.iter().any(|record| {
        record.origin != RefOrigin::Created
            && match &record.endpoint {
                RefEndpoint::Local => true,
                RefEndpoint::Remote { .. } => sweep.settings.is_some_and(|settings| {
                    settings.remote_branches != provenant_config::RemoteBranches::Never
                }),
                RefEndpoint::Worktree { .. } => false,
            }
    }) || !untracked_local.is_empty();
    let first_foreign = worktrees::first_foreign_pass(context).unwrap_or(true) && has_foreign;
    let requested_apply = !sweep.dry_run;
    let mut adoption_failures = Vec::new();
    if requested_apply && !first_foreign {
        for (reference, tip) in &untracked_local {
            match ledger.observe_local_branch(reference, *tip, context.clock, cancel) {
                Ok(record) => created.push(record),
                Err(error) => adoption_failures.push(
                    ArtefactOutcome::new(
                        Artefact::LocalBranch,
                        reference.as_str(),
                        ArtefactState::Failed,
                    )
                    .with_class(worktrees::ArtefactClass::Foreign)
                    .with_reason(error.to_string())
                    .with_head(*tip),
                ),
            }
        }
    }
    let effective = Sweep {
        dry_run: sweep.dry_run || first_foreign,
        ..*sweep
    };
    let sweep = &effective;
    // One default-branch fetch per bound endpoint.
    let mut endpoints: Vec<(RefEndpoint, Option<LandingTarget>)> = Vec::new();
    for record in &created {
        if let RefEndpoint::Remote { remote, push_url } = &record.endpoint
            && !endpoints
                .iter()
                .any(|(endpoint, _)| endpoint == &record.endpoint)
        {
            let target = if sweep.dry_run {
                None
            } else {
                remote_default(context, remote, push_url, cancel).ok()
            };
            endpoints.push((record.endpoint.clone(), target));
        }
    }
    let mut outcomes = observation_failures;
    outcomes.extend(excluded_outcomes);
    outcomes.extend(adoption_failures);
    let patterns = sweep
        .settings
        .map(|settings| settings.integration_branches.as_slice())
        .unwrap_or(&[]);
    let cached_base_refs = sweep.feeds.filter(|_| sweep.dry_run).and_then(|feeds| {
        let mut refs = worktrees::retained_refs(context, None, None, patterns, cancel).ok()?;
        for (base, base_tip) in feeds.integration_bases() {
            for retained in &mut refs {
                let full = retained.reference.as_str();
                let names_base = full.strip_prefix("refs/heads/") == Some(base.as_str())
                    || (full.starts_with("refs/remotes/") && full.ends_with(&format!("/{base}")));
                if names_base
                    && (base_tip == retained.commit
                        || worktrees::is_ancestor(context, base_tip, retained.commit, cancel)
                            .unwrap_or(false))
                {
                    retained.integration = true;
                }
            }
        }
        Some(refs)
    });
    // Remote refs first, so a branch whose remote copy just went is judged
    // against the same fetched targets.
    // A cancelled sweep stops here quietly: every later store call would only
    // report the cancellation again, once per ref.
    for record in &created {
        if cancel.is_cancelled() {
            return without_cancelled(outcomes, cancel);
        }
        if !matches!(&record.endpoint, RefEndpoint::Remote { .. }) {
            continue;
        }
        let target = endpoints
            .iter()
            .find(|(endpoint, _)| endpoint == &record.endpoint)
            .and_then(|(_, target)| target.as_ref());
        let remote = remote_outcomes(
            context,
            &ledger,
            record,
            target,
            &[],
            sweep,
            lookup,
            retirement,
            local_scope.as_ref(),
            cached_base_refs.as_deref(),
            cancel,
        );
        outcomes.extend(remote);
        if cancel.is_cancelled() {
            return without_cancelled(outcomes, cancel);
        }
    }
    let mut targets = upstream.into_iter().collect::<Vec<_>>();
    for (_, target) in &endpoints {
        if let Some(target) = target
            && !targets.contains(target)
        {
            targets.push(target.clone());
        }
    }
    if !requested_apply || first_foreign {
        for (reference, tip) in &untracked_local {
            if cancel.is_cancelled() {
                return without_cancelled(outcomes, cancel);
            }
            let outcome = local_candidate_outcome(
                context,
                &ledger,
                reference,
                *tip,
                &targets,
                sweep,
                lookup,
                retirement,
                cached_base_refs.as_deref(),
                cancel,
            );
            if outcome.outcome == ArtefactState::Failed && !cancel.is_cancelled() {
                warning::warn(removal_warning(&outcome));
            }
            outcomes.push(outcome);
            if cancel.is_cancelled() {
                return without_cancelled(outcomes, cancel);
            }
        }
    }
    for record in &created {
        if cancel.is_cancelled() {
            return without_cancelled(outcomes, cancel);
        }
        if record.endpoint == RefEndpoint::Local {
            let outcome = local_outcome(
                context,
                &ledger,
                record,
                &targets,
                sweep,
                lookup,
                retirement,
                cached_base_refs.as_deref(),
                cancel,
            );
            if outcome.outcome == ArtefactState::Failed && !cancel.is_cancelled() {
                warning::warn(removal_warning(&outcome));
            }
            outcomes.push(outcome);
            if cancel.is_cancelled() {
                return without_cancelled(outcomes, cancel);
            }
        }
    }
    if first_foreign && requested_apply {
        let _ = worktrees::acknowledge_foreign_preview(context);
    }
    without_cancelled(outcomes, cancel)
}

/// Settlement of an integrated lane: its own remote branch, when a delivery
/// created one at the bound endpoint, goes once the integration receipt
/// proves it landed. The local branch and worktree were settled by
/// `prune_owned`.
pub(crate) fn settle_integrated(
    context: &WorktreeContext<'_>,
    branch: &GitRefName,
    receipt: &provenant_run::WriterDeliveryReceipt,
    sweep: &Sweep<'_>,
    retirement: &dyn RetirementPort,
    cancel: &CancelToken,
) -> Vec<ArtefactOutcome> {
    let (Some(integration), Some(head)) = (receipt.integration.as_ref(), receipt.head) else {
        return Vec::new();
    };
    let Some(push_url) = integration.push_url.as_ref() else {
        return Vec::new();
    };
    let Some(remote) = integration.remote.remote_name() else {
        return Vec::new();
    };
    let Ok(target) = GitRefName::new(&integration.target) else {
        return Vec::new();
    };
    let endpoint = RefEndpoint::Remote {
        remote: remote.as_str().to_owned(),
        push_url: push_url.clone(),
    };
    let Ok(ledger) = RefLedger::for_context(context) else {
        return Vec::new();
    };
    let Ok(Some(record)) = ledger.load(&endpoint, branch) else {
        return Vec::new();
    };
    let root = LandingTarget {
        reference: Some(target.clone()),
        tip: integration.integrated,
    };
    let chain = [IntegrationEdge {
        source: branch.clone(),
        head,
        target,
        previous: integration.previous,
        integrated: integration.integrated,
    }];
    // A `None` scope now means the worktree inventory could not be read, so
    // `remote_outcomes` retains every record. Settle with the same declared
    // local retirement scope the production sweep uses, or this lane's own
    // remote branch is never retired after its integration receipt proves it
    // landed. Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    let scope = worktrees::local_retirement_scope(context, Some(&root), cancel).ok();
    let outcomes = remote_outcomes(
        context,
        &ledger,
        &record,
        Some(&root),
        &chain,
        sweep,
        &PortLookup(retirement),
        Some(retirement),
        scope.as_ref(),
        None,
        cancel,
    );
    outcomes.iter().for_each(warn);
    outcomes
}

#[cfg(test)]
// Custom harness=false drivers include this module without running its unit tests.
#[allow(dead_code, unused_imports)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    struct FreeWorkers;

    impl worktrees::WorkerObserver for FreeWorkers {
        fn observe_roots(
            &self,
            roots: &[std::path::PathBuf],
        ) -> std::collections::BTreeMap<std::path::PathBuf, worktrees::Occupancy> {
            roots
                .iter()
                .cloned()
                .map(|root| (root, worktrees::Occupancy::Available))
                .collect()
        }
    }

    struct CleanupFixture {
        _temp: tempfile::TempDir,
        home: std::path::PathBuf,
        project: std::path::PathBuf,
        remote: std::path::PathBuf,
        roots: provenant_core::Roots,
        base: GitOid,
        unlanded: GitOid,
        landed: GitOid,
    }

    impl CleanupFixture {
        fn new() -> Result<Self, Box<dyn std::error::Error>> {
            use provenant_os::fixture::run_git;
            let temp = provenant_os::fixture::tempdir(|root| tempfile::tempdir_in(root))?;
            let home = temp.path().join("home");
            let project = temp.path().join("project");
            let remote = temp.path().join("remote.git");
            let state = temp.path().join("state");
            for path in [&home, &project, &remote] {
                std::fs::create_dir(path)?;
            }
            provenant_os::fixture::private_state_dir(&state)?;
            run_git(&remote, &["init", "--bare", "-q"])?;
            run_git(&project, &["init", "-q", "-b", "main"])?;
            run_git(&project, &["commit", "--allow-empty", "-qm", "base"])?;
            let head = || -> Result<GitOid, Box<dyn std::error::Error>> {
                Ok(GitOid::parse(
                    String::from_utf8(run_git(&project, &["rev-parse", "HEAD"])?)?.trim(),
                )?)
            };
            let base = head()?;
            run_git(&project, &["checkout", "-qb", "lane/old"])?;
            std::fs::write(project.join("unlanded-work.txt"), "unique unlanded work\n")?;
            run_git(&project, &["add", "unlanded-work.txt"])?;
            run_git(&project, &["commit", "-qm", "unlanded work"])?;
            let unlanded = head()?;
            run_git(&project, &["checkout", "-q", "main"])?;
            run_git(
                &project,
                &["commit", "--allow-empty", "-qm", "human work landed"],
            )?;
            let landed = head()?;
            run_git(&project, &["branch", "lane/changed"])?;
            run_git(
                &project,
                &[
                    "remote",
                    "add",
                    "bound",
                    remote.to_str().ok_or("remote path")?,
                ],
            )?;
            run_git(
                &project,
                &["push", "bound", "main", "lane/old", "lane/changed"],
            )?;
            // One resolved forge context needs a default branch; name it through
            // the remote's HEAD symref so retirement is not fail-closed in tests.
            run_git(
                &project,
                &["symbolic-ref", "refs/remotes/bound/HEAD", "refs/heads/main"],
            )?;
            let mut inputs = provenant_core::RootInputs::new(home.clone(), project.clone());
            inputs.state_dir = Some(state);
            let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
            Ok(Self {
                _temp: temp,
                home,
                project,
                remote,
                roots,
                base,
                unlanded,
                landed,
            })
        }

        fn with_context<T>(
            &self,
            action: impl FnOnce(
                &WorktreeContext<'_>,
                &CancelToken,
            ) -> Result<T, crate::worktrees::Error>,
        ) -> Result<T, crate::worktrees::Error> {
            crate::worktrees::with_context(
                &self.roots,
                &self.home,
                &self.project,
                Duration::from_secs(30),
                &FreeWorkers,
                action,
            )
        }

        fn with_retirement<T>(
            &self,
            context: &WorktreeContext<'_>,
            cancel: &CancelToken,
            record: &RefRecord,
            action: impl FnOnce(&dyn RetirementPort) -> Result<T, worktrees::WorktreeError>,
        ) -> Result<T, worktrees::WorktreeError> {
            use provenant_records::custody::{Chair, Holder, Origin};

            let project = context.binding.project_id();
            let ownership = record.ownership();
            let subject = ownership
                .custody_subject()
                .map_err(|error| worktrees::WorktreeError::Retirement(Box::new(error)))?;
            let actor = provenant_core::ActorId::from_bytes([7; 16]);
            let clock = provenant_os::clock::SystemClock::new();
            let request = provenant_fabric_store::Request {
                clock: &clock,
                cancel,
            };
            let store = provenant_fabric_store::HostStore::open(&self.roots.state, &request)
                .map_err(|error| worktrees::WorktreeError::Retirement(Box::new(error)))?;
            let chair = Chair {
                extra: Default::default(),
                host: provenant_core::HostId::from_bytes([8; 16]),
                actor,
                session: Some("lane-cleanup-test".into()),
                process: None,
            };
            let holder = Holder::Chair {
                chair: chair.clone(),
            };
            store
                .acquire_custody(project, &subject, &holder, Origin::Provenant, &request)
                .map_err(|error| worktrees::WorktreeError::Retirement(Box::new(error)))?;
            drop(store);
            let retirement = crate::custody::RetirementWriter::open(
                &self.roots,
                project,
                chair,
                &clock,
                cancel,
            )?;
            action(&retirement)
        }

        fn endpoint(&self) -> RefEndpoint {
            RefEndpoint::Remote {
                remote: "bound".into(),
                push_url: self.remote.to_string_lossy().into_owned(),
            }
        }
    }

    fn record_old_ref(
        context: &WorktreeContext<'_>,
        ledger: &RefLedger,
        endpoint: RefEndpoint,
        branch: &str,
        tip: GitOid,
        cancel: &CancelToken,
    ) -> Result<RefRecord, worktrees::WorktreeError> {
        ledger.record(
            worktrees::RefObservation {
                endpoint,
                reference: GitRefName::branch(branch)
                    .map_err(|_| worktrees::WorktreeError::InvalidRequest)?,
                origin: RefOrigin::Created,
                tip,
                // Far beyond the former 14-day expiry threshold.
                recorded_at: provenant_core::WallTime::from_unix_seconds(1).unwrap(),
                attempt_id: None,
                operation_id: None,
            },
            context.clock,
            cancel,
        )
    }

    struct FixtureRetention;
    impl worktrees::RetirementFeeds for FixtureRetention {
        fn authority(&self) -> Result<provenant_core::ActorId, String> {
            Ok(provenant_core::ActorId::from_bytes([7; 16]))
        }
        fn custody(&self, _: &worktrees::WorktreeInfo) -> Result<(), String> {
            Ok(())
        }
        fn forge(&self, _: &GitRefName) -> worktrees::ForgeObservation {
            worktrees::ForgeObservation::Absent
        }
        fn fresh_forge(&self, branch: &GitRefName) -> worktrees::ForgeObservation {
            self.forge(branch)
        }
        fn integration_bases(&self) -> Vec<(String, GitOid)> {
            Vec::new()
        }
        fn remote_guard(
            &self,
            _: &WorktreeContext<'_>,
            _: &str,
            _: GitOid,
            _: u64,
        ) -> Result<(), String> {
            Ok(())
        }
    }
    fn remote_fixture_sweep() -> Sweep<'static> {
        static OWNER: FixtureRetention = FixtureRetention;
        static SETTINGS: std::sync::OnceLock<provenant_config::ProjectGcSettings> =
            std::sync::OnceLock::new();
        Sweep::new(false).with_retention(
            &OWNER,
            SETTINGS.get_or_init(|| provenant_config::ProjectGcSettings {
                remote_min_tip_age_days: Some(0),
                ..Default::default()
            }),
        )
    }

    struct EmptyRetirementLookup;
    impl RetirementLookup for EmptyRetirementLookup {
        fn retirement_for_subject(
            &self,
            _: provenant_core::ProjectId,
            _: &provenant_records::custody::Subject,
        ) -> Result<Option<RetirementRecord>, worktrees::WorktreeError> {
            Ok(None)
        }
    }

    #[test]
    fn untracked_local_ref_preview_is_read_only_then_apply_uses_shared_adoption()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = CleanupFixture::new()?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            assert!(ledger.list()?.is_empty());
            let sweep = Sweep {
                dry_run: true,
                ..remote_fixture_sweep()
            };
            let lookup = EmptyRetirementLookup;
            let outcomes = collect(context, None, &sweep, &lookup, None, cancel);
            assert!(!outcomes.is_empty());
            assert!(ledger.list()?.is_empty());

            worktrees::acknowledge_foreign_preview(context)?;
            let apply = remote_fixture_sweep();
            let _ = collect(context, None, &apply, &lookup, None, cancel);
            let observed = ledger.list()?;
            assert!(!observed.is_empty());
            assert!(observed.iter().all(|record| {
                record.endpoint == RefEndpoint::Local
                    && record.origin == RefOrigin::Adopted
                    && record.generation > 0
            }));
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn gc_candidates_exclude_default_and_checked_out_branches()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_os::fixture::run_git;

        let fixture = CleanupFixture::new()?;
        // The advertised default is `trunk`, which is not checked out; `main`
        // stays the primary checkout and `lane/checked-out` has a linked
        // worktree. Only `lane/changed` is a retirable candidate.
        run_git(
            &fixture.project,
            &["branch", "trunk", &fixture.landed.to_string()],
        )?;
        run_git(
            &fixture.project,
            &[
                "update-ref",
                "refs/remotes/bound/trunk",
                &fixture.landed.to_string(),
            ],
        )?;
        run_git(
            &fixture.project,
            &[
                "symbolic-ref",
                "refs/remotes/bound/HEAD",
                "refs/remotes/bound/trunk",
            ],
        )?;
        run_git(
            &fixture.project,
            &["branch", "lane/checked-out", &fixture.base.to_string()],
        )?;
        let checked_out = fixture._temp.path().join("checked-out");
        run_git(
            &fixture.project,
            &[
                "worktree",
                "add",
                "-q",
                checked_out.to_str().ok_or("worktree path")?,
                "lane/checked-out",
            ],
        )?;

        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            for branch in ["main", "trunk", "lane/checked-out", "lane/changed"] {
                record_old_ref(
                    context,
                    &ledger,
                    RefEndpoint::Local,
                    branch,
                    fixture.landed,
                    cancel,
                )?;
            }
            let target = LandingTarget {
                reference: Some(
                    GitRefName::branch("main")
                        .map_err(|_| worktrees::WorktreeError::InvalidRequest)?,
                ),
                tip: fixture.landed,
            };
            let sweep = Sweep {
                dry_run: true,
                ..remote_fixture_sweep()
            };
            let outcomes = collect(
                context,
                Some(target),
                &sweep,
                &EmptyRetirementLookup,
                None,
                cancel,
            );
            // Excluded branches are still reported, as Retained with a reason,
            // so a preview never hides why they were kept.
            for branch in ["main", "trunk", "lane/checked-out"] {
                let name = format!("refs/heads/{branch}");
                let retained = outcomes
                    .iter()
                    .find(|outcome| outcome.name == name)
                    .ok_or(worktrees::WorktreeError::InvalidRequest)?;
                assert_eq!(
                    retained.outcome,
                    ArtefactState::Retained,
                    "{branch}: {outcomes:?}"
                );
                assert_eq!(retained.reason.as_deref(), Some(EXCLUDED_REASON));
            }
            let would_remove = outcomes
                .iter()
                .find(|outcome| outcome.name == "refs/heads/lane/changed")
                .ok_or(worktrees::WorktreeError::InvalidRequest)?;
            assert_eq!(would_remove.outcome, ArtefactState::WouldRemove);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    // Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
    fn dry_run_keeps_a_remote_ledger_record_naming_the_default_branch()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_os::fixture::run_git;

        let fixture = CleanupFixture::new()?;
        // The bound remote's HEAD names `trunk` as the default; no target is resolved in
        // dry-run, so the scope is the only protection for the remote record.
        run_git(
            &fixture.project,
            &[
                "update-ref",
                "refs/remotes/bound/trunk",
                &fixture.landed.to_string(),
            ],
        )?;
        run_git(
            &fixture.project,
            &[
                "symbolic-ref",
                "refs/remotes/bound/HEAD",
                "refs/remotes/bound/trunk",
            ],
        )?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            record_old_ref(
                context,
                &ledger,
                fixture.endpoint(),
                "trunk",
                fixture.landed,
                cancel,
            )?;
            let sweep = Sweep {
                dry_run: true,
                ..remote_fixture_sweep()
            };
            let outcomes = collect(context, None, &sweep, &EmptyRetirementLookup, None, cancel);
            let retained = outcomes
                .iter()
                .find(|outcome| {
                    outcome.artefact == Artefact::RemoteBranch && outcome.name == "refs/heads/trunk"
                })
                .ok_or(worktrees::WorktreeError::InvalidRequest)?;
            assert_eq!(retained.outcome, ArtefactState::Retained, "{outcomes:?}");
            assert_eq!(retained.reason.as_deref(), Some(EXCLUDED_REASON));
            assert_eq!(retained.remote.as_deref(), Some("bound"));
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    // Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
    fn default_branch_remote_record_is_retained_when_remote_default_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_os::fixture::run_git;

        let fixture = CleanupFixture::new()?;
        run_git(
            &fixture.project,
            &[
                "update-ref",
                "refs/remotes/bound/trunk",
                &fixture.landed.to_string(),
            ],
        )?;
        run_git(
            &fixture.project,
            &[
                "symbolic-ref",
                "refs/remotes/bound/HEAD",
                "refs/remotes/bound/trunk",
            ],
        )?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            let record = record_old_ref(
                context,
                &ledger,
                fixture.endpoint(),
                "trunk",
                fixture.landed,
                cancel,
            )?;
            let scope = worktrees::local_retirement_scope(context, None, cancel)?;
            // No target models a failed `remote_default`; the scope still has
            // to protect the remote record naming the default branch.
            let outcomes = remote_outcomes(
                context,
                &ledger,
                &record,
                None,
                &[],
                &remote_fixture_sweep(),
                &EmptyRetirementLookup,
                None,
                Some(&scope),
                None,
                cancel,
            );
            let retained = outcomes
                .iter()
                .find(|outcome| outcome.artefact == Artefact::RemoteBranch)
                .ok_or(worktrees::WorktreeError::InvalidRequest)?;
            assert_eq!(retained.outcome, ArtefactState::Retained, "{outcomes:?}");
            assert_eq!(retained.reason.as_deref(), Some(EXCLUDED_REASON));
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    fn a_missing_scope_retains_every_remote_record() -> Result<(), Box<dyn std::error::Error>> {
        use provenant_os::fixture::run_git;

        let fixture = CleanupFixture::new()?;
        run_git(
            &fixture.project,
            &[
                "update-ref",
                "refs/remotes/bound/main",
                &fixture.landed.to_string(),
            ],
        )?;
        run_git(
            &fixture.project,
            &[
                "symbolic-ref",
                "refs/remotes/bound/HEAD",
                "refs/remotes/bound/main",
            ],
        )?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            let record = record_old_ref(
                context,
                &ledger,
                fixture.endpoint(),
                "main",
                fixture.landed,
                cancel,
            )?;
            // Inventory could not be read, so no scope reached this record.
            // A remote record naming the default branch must still be kept.
            let outcomes = remote_outcomes(
                context,
                &ledger,
                &record,
                None,
                &[],
                &remote_fixture_sweep(),
                &EmptyRetirementLookup,
                None,
                None,
                None,
                cancel,
            );
            let retained = outcomes
                .iter()
                .find(|outcome| outcome.artefact == Artefact::RemoteBranch)
                .ok_or(worktrees::WorktreeError::InvalidRequest)?;
            assert_eq!(retained.outcome, ArtefactState::Retained, "{outcomes:?}");
            assert_eq!(retained.reason.as_deref(), Some(EXCLUDED_REASON));
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    // Spec: docs/specs/disk.md#bounded-sweeps
    fn a_cancelled_sweep_reports_no_ref_failures() {
        let outcomes = || {
            vec![
                ArtefactOutcome::new(Artefact::LocalBranch, "a", ArtefactState::Failed),
                ArtefactOutcome::new(Artefact::LocalBranch, "b", ArtefactState::Retained),
            ]
        };
        let cancel = CancelToken::new();
        assert_eq!(without_cancelled(outcomes(), &cancel).len(), 2);
        cancel.cancel();
        let kept = without_cancelled(outcomes(), &cancel);
        assert!(
            kept.iter()
                .all(|outcome| outcome.outcome != ArtefactState::Failed)
        );
        assert_eq!(kept.len(), 1);
    }

    #[test]
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    fn a_declared_protected_branch_is_excluded_from_retirement()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_os::fixture::run_git;

        let fixture = CleanupFixture::new()?;
        run_git(
            &fixture.project,
            &[
                "symbolic-ref",
                "refs/remotes/bound/HEAD",
                "refs/remotes/bound/main",
            ],
        )?;
        let mut ports = provenant_config::PortTable::builtin();
        ports.git.protected = vec!["refs/heads/protected".to_owned()];
        ports.git.source = provenant_records::Layer::Project;
        std::fs::create_dir_all(fixture.project.join(".provenant"))?;
        std::fs::write(
            fixture.project.join(provenant_config::PORTS_CONFIG),
            serde_json::to_vec(&ports)?,
        )?;
        fixture.with_context(|context, cancel| {
            let scope = worktrees::local_retirement_scope(context, None, cancel)?;
            assert!(!scope.unresolved());
            let protected = GitRefName::branch("protected").expect("branch");
            let default = GitRefName::branch("main").expect("branch");
            assert!(!scope.permits(&protected), "declared protected branch");
            assert!(!scope.permits(&default), "default branch");
            assert!(
                scope.permits(&GitRefName::branch("lane/old").expect("branch")),
                "ordinary branch"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    fn an_unresolvable_forge_context_permits_no_retirement()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_os::fixture::run_git;

        let fixture = CleanupFixture::new()?;
        // No remote declaration and no remote-tracking refs: the one forge
        // context cannot name a remote, so GC must fail closed.
        run_git(&fixture.project, &["remote", "remove", "bound"])?;
        std::fs::remove_dir_all(fixture.project.join(".git/refs/remotes"))?;
        fixture.with_context(|context, cancel| {
            let (scope, warnings) = provenant_records::capture(|| {
                worktrees::local_retirement_scope(context, None, cancel)
            });
            let scope = scope?;
            assert!(scope.unresolved(), "{warnings:?}");
            let refusal = warnings
                .iter()
                .find(|warning| warning.code.as_ref() == "FORGE_CONTEXT_UNRESOLVED")
                .expect("a fail-closed forge refusal");
            let next = refusal.next.first().expect("next").display_text();
            assert!(next.contains("git.remote"), "{next}");
            assert!(next.contains("provenant gc"), "{next}");
            for branch in ["main", "lane/old", "lane/changed"] {
                let reference = GitRefName::branch(branch).expect("branch");
                assert!(!scope.permits(&reference), "{branch} must not be retired");
            }
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    fn a_missing_remote_head_warns_with_a_followable_repair()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = CleanupFixture::new()?;
        // The checkout has a remote but no `refs/remotes/<remote>/HEAD` and no
        // declared default branch: the context is unresolved and GC fails closed.
        std::fs::remove_file(fixture.project.join(".git/refs/remotes/bound/HEAD"))?;
        fixture.with_context(|context, cancel| {
            let (scope, warnings) = provenant_records::capture(|| {
                worktrees::local_retirement_scope(context, None, cancel)
            });
            let scope = scope?;
            assert!(scope.unresolved(), "{warnings:?}");
            let refusal = warnings
                .iter()
                .find(|warning| warning.code.as_ref() == "FORGE_CONTEXT_UNRESOLVED")
                .expect("a fail-closed forge refusal");
            let next = refusal.next.first().expect("next").display_text();
            assert!(next.contains("git remote set-head bound --auto"), "{next}");
            assert!(next.contains("git.default_branch"), "{next}");
            assert!(next.contains("provenant gc"), "{next}");
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn cleanup_resolves_credentials_and_rejects_changed_endpoint()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = CleanupFixture::new()?;
        let url = format!("file://user:secret@localhost{}", fixture.remote.display());
        provenant_os::fixture::run_git(&fixture.project, &["remote", "set-url", "bound", &url])?;
        let identity = provenant_records::custody::endpoint_identity(&url);
        fixture.with_context(|context, _cancel| {
            let reference = GitRefName::branch("lane/old").unwrap();
            assert_eq!(
                remote_tip(context, "bound", &identity, &reference).unwrap(),
                Some(fixture.unlanded)
            );
            assert!(resolved_endpoint(context, "bound", "file://localhost/other.git").is_err());
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn cleanup_keeps_a_distinct_ssh_destination_principal() -> Result<(), Box<dyn std::error::Error>>
    {
        use provenant_os::fixture::run_git;
        let fixture = CleanupFixture::new()?;
        let path = fixture.remote.to_string_lossy();
        // Two SSH principals at one host and path that can select different
        // repositories, both advertising the same branch and tip.
        let alice = format!("ssh://alice@example.invalid{path}");
        let bob = format!("ssh://bob@example.invalid{path}");
        let alice_identity = provenant_records::custody::endpoint_identity(&alice);
        let bob_identity = provenant_records::custody::endpoint_identity(&bob);
        assert_ne!(alice_identity, bob_identity);
        // Delivery bound the lane to alice; the named remote is later changed
        // to bob, where a branch of the same name and tip is available.
        run_git(&fixture.project, &["remote", "set-url", "bound", &alice])?;
        fixture.with_context(|context, _cancel| {
            assert_eq!(
                resolved_endpoint(context, "bound", &alice_identity).unwrap(),
                alice
            );
            Ok(())
        })?;
        run_git(&fixture.project, &["remote", "set-url", "bound", &bob])?;
        fixture.with_context(|context, cancel| {
            // The recorded identity no longer matches the resolved principal.
            assert!(resolved_endpoint(context, "bound", &alice_identity).is_err());
            assert_eq!(
                resolved_endpoint(context, "bound", &bob_identity).unwrap(),
                bob
            );
            let ledger = RefLedger::for_context(context)?;
            let record = record_old_ref(
                context,
                &ledger,
                RefEndpoint::Remote {
                    remote: "bound".into(),
                    push_url: alice_identity,
                },
                "lane/old",
                fixture.unlanded,
                cancel,
            )?;
            let target = LandingTarget {
                reference: Some(GitRefName::branch("main").unwrap()),
                tip: fixture.landed,
            };
            let outcomes = fixture.with_retirement(context, cancel, &record, |retirement| {
                Ok(sweep_remote(
                    context,
                    &ledger,
                    &record,
                    Some(&target),
                    &[],
                    &remote_fixture_sweep(),
                    retirement,
                    cancel,
                ))
            })?;
            let primary = outcomes
                .iter()
                .find(|outcome| outcome.artefact == Artefact::RemoteBranch)
                .unwrap();
            assert_eq!(primary.outcome, ArtefactState::Failed);
            assert!(
                primary
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("remote endpoint changed since delivery")),
                "{primary:?}"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn ancient_unlanded_local_and_remote_refs_survive_automatic_cleanup()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_os::fixture::run_git;

        let fixture = CleanupFixture::new()?;
        // Keep the endpoint candidates distinct so one cannot serve as
        // subsumption evidence for the other.
        run_git(
            &fixture.project,
            &[
                "checkout",
                "-qb",
                "lane/remote-old",
                &fixture.base.to_string(),
            ],
        )?;
        std::fs::write(
            fixture.project.join("remote-unlanded-work.txt"),
            "distinct remote-only unlanded work\n",
        )?;
        run_git(&fixture.project, &["add", "remote-unlanded-work.txt"])?;
        run_git(
            &fixture.project,
            &["commit", "-qm", "distinct remote unlanded work"],
        )?;
        let remote_unlanded = GitOid::parse(
            String::from_utf8(run_git(&fixture.project, &["rev-parse", "HEAD"])?)?.trim(),
        )?;
        run_git(&fixture.project, &["checkout", "-q", "main"])?;
        run_git(&fixture.project, &["push", "bound", "lane/remote-old"])?;
        run_git(&fixture.project, &["branch", "-D", "lane/remote-old"])?;
        run_git(&fixture.project, &["push", "bound", ":refs/heads/lane/old"])?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            assert_eq!(
                worktrees::ref_tip(
                    context,
                    &GitRefName::branch("lane/remote-old").unwrap(),
                    cancel,
                )?,
                None,
                "remote-only branch must not have a local counterpart"
            );
            let target = LandingTarget {
                reference: Some(GitRefName::branch("main").unwrap()),
                tip: fixture.landed,
            };
            for (endpoint, branch, tip) in [
                (RefEndpoint::Local, "lane/old", fixture.unlanded),
                (fixture.endpoint(), "lane/remote-old", remote_unlanded),
            ] {
                let record =
                    record_old_ref(context, &ledger, endpoint.clone(), branch, tip, cancel)?;
                let outcomes = if endpoint == RefEndpoint::Local {
                    vec![
                        fixture.with_retirement(context, cancel, &record, |retirement| {
                            Ok(sweep_local(
                                context,
                                &ledger,
                                &record,
                                std::slice::from_ref(&target),
                                &remote_fixture_sweep(),
                                retirement,
                                cancel,
                            ))
                        })?,
                    ]
                } else {
                    fixture.with_retirement(context, cancel, &record, |retirement| {
                        Ok(sweep_remote(
                            context,
                            &ledger,
                            &record,
                            Some(&target),
                            &[],
                            &remote_fixture_sweep(),
                            retirement,
                            cancel,
                        ))
                    })?
                };
                let primary = outcomes
                    .iter()
                    .find(|outcome| {
                        outcome.artefact
                            == if endpoint == RefEndpoint::Local {
                                Artefact::LocalBranch
                            } else {
                                Artefact::RemoteBranch
                            }
                    })
                    .unwrap();
                assert_eq!(primary.outcome, ArtefactState::Retained);
                assert_eq!(primary.head, Some(tip));
                assert_eq!(
                    ledger.load(&endpoint, &GitRefName::branch(branch).unwrap())?,
                    Some(record)
                );
            }
            assert_eq!(
                worktrees::ref_tip(context, &GitRefName::branch("lane/old").unwrap(), cancel)?,
                Some(fixture.unlanded)
            );
            assert_eq!(
                remote_tip(
                    context,
                    "bound",
                    fixture.remote.to_str().unwrap(),
                    &GitRefName::branch("lane/remote-old").unwrap()
                )
                .unwrap(),
                Some(remote_unlanded)
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn human_changed_local_and_remote_tips_survive_even_when_landed()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = CleanupFixture::new()?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            let target = LandingTarget {
                reference: Some(GitRefName::branch("main").unwrap()),
                tip: fixture.landed,
            };
            for endpoint in [RefEndpoint::Local, fixture.endpoint()] {
                let record = record_old_ref(
                    context,
                    &ledger,
                    endpoint.clone(),
                    "lane/changed",
                    fixture.base,
                    cancel,
                )?;
                let outcomes = if endpoint == RefEndpoint::Local {
                    vec![
                        fixture.with_retirement(context, cancel, &record, |retirement| {
                            Ok(sweep_local(
                                context,
                                &ledger,
                                &record,
                                std::slice::from_ref(&target),
                                &remote_fixture_sweep(),
                                retirement,
                                cancel,
                            ))
                        })?,
                    ]
                } else {
                    fixture.with_retirement(context, cancel, &record, |retirement| {
                        Ok(sweep_remote(
                            context,
                            &ledger,
                            &record,
                            Some(&target),
                            &[],
                            &remote_fixture_sweep(),
                            retirement,
                            cancel,
                        ))
                    })?
                };
                let primary = outcomes
                    .iter()
                    .find(|outcome| {
                        outcome.artefact
                            == if endpoint == RefEndpoint::Local {
                                Artefact::LocalBranch
                            } else {
                                Artefact::RemoteBranch
                            }
                    })
                    .unwrap();
                assert_eq!(primary.outcome, ArtefactState::Retained);
                assert_eq!(primary.head, Some(fixture.landed));
                assert_eq!(
                    ledger.load(&endpoint, &GitRefName::branch("lane/changed").unwrap())?,
                    Some(record)
                );
            }
            assert_eq!(
                worktrees::ref_tip(
                    context,
                    &GitRefName::branch("lane/changed").unwrap(),
                    cancel
                )?,
                Some(fixture.landed)
            );
            assert_eq!(
                remote_tip(
                    context,
                    "bound",
                    fixture.remote.to_str().unwrap(),
                    &GitRefName::branch("lane/changed").unwrap()
                )
                .unwrap(),
                Some(fixture.landed)
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn removed_ref_projects_its_completed_durable_retirement()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = CleanupFixture::new()?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            let record = record_old_ref(
                context,
                &ledger,
                RefEndpoint::Local,
                "lane/changed",
                fixture.base,
                cancel,
            )?;
            assert_ne!(record.tip, fixture.landed);
            let target = LandingTarget {
                reference: Some(GitRefName::branch("main").unwrap()),
                tip: fixture.landed,
            };
            fixture.with_retirement(context, cancel, &record, |retirement| {
                let intent = RetirementIntent {
                    project: context.binding.project_id(),
                    related_subjects: Vec::new(),
                    reference: record.ownership(),
                    expected_tip: fixture.landed,
                    decision: RetirementDecision::Discard {
                        authority: provenant_core::ActorId::from_bytes([7; 16]),
                        evidence: RemovalEvidence::Landing {
                            evidence: LandedEvidence {
                                predicate: LandingPredicate::Landed,
                                source: LandingSource::IntegrationTarget {
                                    reference: "refs/heads/main".into(),
                                    commit: fixture.landed,
                                },
                            },
                        },
                    },
                };
                let pending = retirement
                    .begin_retirement(intent)?
                    .ok_or(worktrees::WorktreeError::RegistrationUnconfirmed)?;
                assert_eq!(pending.expected_tip, fixture.landed);
                assert!(matches!(
                    reference_step(&pending)?,
                    RetirementStepState::Pending
                ));
                let outcome = sweep_local(
                    context,
                    &ledger,
                    &record,
                    std::slice::from_ref(&target),
                    &remote_fixture_sweep(),
                    retirement,
                    cancel,
                );
                assert_eq!(outcome.outcome, ArtefactState::Removed);
                let removal = outcome
                    .removal
                    .ok_or(worktrees::WorktreeError::RegistrationUnconfirmed)?;
                let retirement_id = match &removal.outcome {
                    RemovalOutcome::Removed { retirement_id, .. } => retirement_id,
                    RemovalOutcome::Kept { .. } => {
                        return Err(worktrees::WorktreeError::RegistrationUnconfirmed);
                    }
                };
                let subject = record
                    .ownership()
                    .custody_subject()
                    .map_err(|error| worktrees::WorktreeError::Retirement(Box::new(error)))?;
                let durable = retirement
                    .retirement_for_subject(context.binding.project_id(), &subject)?
                    .ok_or(worktrees::WorktreeError::RegistrationUnconfirmed)?;
                assert_eq!(&durable.id, retirement_id);
                assert_eq!(durable.id, pending.id);
                assert_eq!(durable.removal(), removal);
                assert!(durable.outcomes.iter().any(|outcome| {
                    outcome.step == RetirementStep::Reference
                        && matches!(&outcome.state, RetirementStepState::Completed { .. })
                }));
                if let RemovalOutcome::Removed {
                    evidence: RemovalEvidence::Landing { evidence },
                    ..
                } = &removal.outcome
                {
                    assert_eq!(evidence.predicate, LandingPredicate::Landed);
                    assert_eq!(
                        evidence.source,
                        LandingSource::IntegrationTarget {
                            reference: "refs/heads/main".into(),
                            commit: fixture.landed,
                        }
                    );
                }
                assert_eq!(
                    worktrees::ref_tip(
                        context,
                        &GitRefName::branch("lane/changed").unwrap(),
                        cancel
                    )?,
                    None
                );
                assert_eq!(
                    ledger.load(
                        &RefEndpoint::Local,
                        &GitRefName::branch("lane/changed").unwrap()
                    )?,
                    None
                );
                Ok(())
            })?;
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn refused_reference_step_reopens_before_retry() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = CleanupFixture::new()?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            let record = record_old_ref(
                context,
                &ledger,
                RefEndpoint::Local,
                "lane/changed",
                fixture.landed,
                cancel,
            )?;
            fixture.with_retirement(context, cancel, &record, |retirement| {
                let port = retirement;
                let evidence = LandedEvidence {
                    predicate: LandingPredicate::Landed,
                    source: LandingSource::IntegrationTarget {
                        reference: "refs/heads/main".into(),
                        commit: fixture.landed,
                    },
                };
                let intent = RetirementIntent {
                    project: context.binding.project_id(),
                    related_subjects: Vec::new(),
                    reference: record.ownership(),
                    expected_tip: record.tip,
                    decision: RetirementDecision::Discard {
                        authority: provenant_core::ActorId::from_bytes([7; 16]),
                        evidence: RemovalEvidence::Landing {
                            evidence: evidence.clone(),
                        },
                    },
                };
                let retirement = port
                    .begin_retirement(intent)?
                    .ok_or(worktrees::WorktreeError::RegistrationUnconfirmed)?;
                let refused = port.advance_retirement(
                    &retirement,
                    RetirementStep::Reference,
                    RetirementStepState::Refused {
                        reason: "checkout changed".into(),
                    },
                )?;
                let completed = update_reference_step(
                    port,
                    &refused,
                    RetirementStepState::Completed {
                        evidence: RemovalEvidence::Landing { evidence },
                    },
                )?;
                assert!(matches!(
                    reference_step(&completed)?,
                    RetirementStepState::Completed { .. }
                ));
                Ok(())
            })?;
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    // Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
    fn a_writer_that_acquires_between_the_check_and_the_remote_delete_keeps_the_branch()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_records::custody::Scope;

        let fixture = CleanupFixture::new()?;
        // Land the old branch so retirement reaches the deletion step: merge it
        // into the integration branch before recording the remote ref.
        provenant_os::fixture::run_git(
            &fixture.project,
            &["merge", "--no-edit", "-q", "lane/old"],
        )?;
        let landed = GitOid::parse(
            String::from_utf8(provenant_os::fixture::run_git(
                &fixture.project,
                &["rev-parse", "HEAD"],
            )?)?
            .trim(),
        )?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            let record = record_old_ref(
                context,
                &ledger,
                fixture.endpoint(),
                "lane/old",
                fixture.unlanded,
                cancel,
            )?;
            let target = LandingTarget {
                reference: Some(GitRefName::branch("main").unwrap()),
                tip: landed,
            };
            // Interleave a writer acquisition after the caller's custody check
            // and before the branch custody gate: the gate must see it.
            context
                .project_state
                .mkdir(std::ffi::OsStr::new("interleaved-writer"), 0o700)?;
            let slot_path = context
                .project_state
                .current_path()?
                .join("interleaved-writer");
            let holder: std::rc::Rc<
                std::cell::RefCell<Option<provenant_supervisor::custody::CustodyLease>>,
            > = Default::default();
            let hook_holder = holder.clone();
            set_before_branch_retirement(move || {
                use provenant_core::Clock;
                let slot = provenant_os::fs::Directory::open_anchor(&slot_path).unwrap();
                let clock = provenant_os::clock::SystemClock::new();
                let scope = Scope {
                    attempt: provenant_core::AttemptId::from_bytes([9; 16]),
                    generation: 1,
                };
                let binding = provenant_supervisor::custody::WriterBinding::from_verified(
                    &slot,
                    &slot,
                    "refs/heads/lane/old",
                    GitOid::Sha1([0; 20]),
                )
                .unwrap();
                let lease = provenant_supervisor::fixture::acquire_writer_with_binding(
                    slot,
                    scope,
                    binding,
                    provenant_core::WaitBudget::nonblocking(clock.mono_now()),
                    &CancelToken::new(),
                    &clock,
                )
                .unwrap();
                *hook_holder.borrow_mut() = Some(lease);
            });
            let (outcomes, warnings) = provenant_records::warning::capture(|| {
                fixture.with_retirement(context, cancel, &record, |retirement| {
                    Ok(sweep_remote(
                        context,
                        &ledger,
                        &record,
                        Some(&target),
                        &[],
                        &remote_fixture_sweep(),
                        retirement,
                        cancel,
                    ))
                })
            });
            let outcomes = outcomes?;
            let remote = outcomes
                .iter()
                .find(|outcome| outcome.artefact == Artefact::RemoteBranch)
                .ok_or(worktrees::WorktreeError::InvalidRequest)?;
            assert_eq!(remote.outcome, ArtefactState::Retained, "{remote:?}");
            assert!(
                remote.reason.as_deref().is_some_and(|reason| reason
                    .contains(&provenant_core::AttemptId::from_bytes([9; 16]).to_string())),
                "{remote:?}"
            );
            assert!(
                warnings.iter().any(|warning| warning
                    .message
                    .contains(&provenant_core::AttemptId::from_bytes([9; 16]).to_string())),
                "{warnings:?}"
            );
            assert_eq!(
                remote_tip(
                    context,
                    "bound",
                    fixture.remote.to_str().unwrap(),
                    &GitRefName::branch("lane/old").unwrap()
                )
                .unwrap(),
                Some(fixture.unlanded),
                "the acquired branch survives"
            );
            drop(holder);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn unowned_stale_tracking_ref_is_kept_after_the_remote_tip_disappears()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = CleanupFixture::new()?;
        provenant_os::fixture::run_git(&fixture.project, &["fetch", "bound"])?;
        provenant_os::fixture::run_git(
            &fixture.remote,
            &["update-ref", "-d", "refs/heads/lane/old"],
        )?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            let record = record_old_ref(
                context,
                &ledger,
                fixture.endpoint(),
                "lane/old",
                fixture.unlanded,
                cancel,
            )?;
            let target = LandingTarget {
                reference: Some(GitRefName::branch("main").unwrap()),
                tip: fixture.landed,
            };
            let tracking = GitRefName::remote_tracking("bound/lane/old").unwrap();
            let outcomes = fixture.with_retirement(context, cancel, &record, |retirement| {
                Ok(sweep_remote(
                    context,
                    &ledger,
                    &record,
                    Some(&target),
                    &[],
                    &remote_fixture_sweep(),
                    retirement,
                    cancel,
                ))
            })?;
            let remote = outcomes
                .iter()
                .find(|outcome| outcome.artefact == Artefact::RemoteBranch)
                .unwrap();
            assert_eq!(remote.outcome, ArtefactState::Absent);
            let tracking_outcome = outcomes
                .iter()
                .find(|outcome| outcome.artefact == Artefact::TrackingRef)
                .unwrap();
            assert_eq!(tracking_outcome.outcome, ArtefactState::Retained);
            assert_eq!(tracking_outcome.head, Some(fixture.unlanded));
            assert!(tracking_outcome.removal.is_none());
            assert_eq!(
                worktrees::ref_tip(context, &tracking, cancel)?,
                Some(fixture.unlanded)
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn unknown_landing_target_and_unreachable_remote_preserve_ancient_work()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = CleanupFixture::new()?;
        fixture.with_context(|context, cancel| {
            // The branch tip must be provably landed so retirement reaches the
            // remote delete; the custody race is what this test exercises.
            provenant_os::fixture::run_git(
                &fixture.project,
                &["push", "-f", "bound", "main:lane/old"],
            )
            .map_err(|_| worktrees::WorktreeError::InvalidOutput)?;
            let ledger = RefLedger::for_context(context)?;
            let record = record_old_ref(
                context,
                &ledger,
                fixture.endpoint(),
                "lane/old",
                fixture.landed,
                cancel,
            )?;
            let outcomes = fixture.with_retirement(context, cancel, &record, |retirement| {
                Ok(sweep_remote(
                    context,
                    &ledger,
                    &record,
                    None,
                    &[],
                    &remote_fixture_sweep(),
                    retirement,
                    cancel,
                ))
            })?;
            let outcome = outcomes
                .iter()
                .find(|outcome| outcome.artefact == Artefact::RemoteBranch)
                .unwrap();
            assert_eq!(outcome.outcome, ArtefactState::Retained);
            assert_eq!(outcome.head, Some(fixture.unlanded));
            assert_eq!(
                remote_tip(
                    context,
                    "bound",
                    fixture.remote.to_str().unwrap(),
                    &GitRefName::branch("lane/old").unwrap()
                )
                .unwrap(),
                Some(fixture.unlanded)
            );
            Ok(())
        })?;
        let offline = fixture.remote.with_extension("offline");
        std::fs::rename(&fixture.remote, &offline)?;
        fixture.with_context(|context, cancel| {
            let ledger = RefLedger::for_context(context)?;
            let record = ledger
                .load(
                    &fixture.endpoint(),
                    &GitRefName::branch("lane/old").unwrap(),
                )?
                .unwrap();
            let outcomes = fixture.with_retirement(context, cancel, &record, |retirement| {
                Ok(sweep_remote(
                    context,
                    &ledger,
                    &record,
                    None,
                    &[],
                    &remote_fixture_sweep(),
                    retirement,
                    cancel,
                ))
            })?;
            let outcome = outcomes
                .iter()
                .find(|outcome| outcome.artefact == Artefact::RemoteBranch)
                .unwrap();
            assert_eq!(outcome.outcome, ArtefactState::Failed);
            assert_eq!(
                ledger.load(
                    &fixture.endpoint(),
                    &GitRefName::branch("lane/old").unwrap()
                )?,
                Some(record)
            );
            assert_eq!(
                worktrees::ref_tip(context, &GitRefName::branch("lane/old").unwrap(), cancel)?,
                Some(fixture.unlanded)
            );
            Ok(())
        })?;
        std::fs::rename(&offline, &fixture.remote)?;
        let head =
            provenant_os::fixture::run_git(&fixture.remote, &["rev-parse", "refs/heads/lane/old"])?;
        assert_eq!(
            String::from_utf8(head)?.trim(),
            fixture.unlanded.to_string()
        );
        Ok(())
    }

    #[test]
    // Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
    fn fetched_target_names_the_remote_default_branch() {
        let tip = GitOid::parse(&"cd".repeat(20)).unwrap();
        for reference in [
            "refs/remotes/upstream/main",
            "refs/remotes/origin/release/2",
        ] {
            let target = fetched_target(&(reference.into(), tip)).unwrap();
            assert_eq!(
                target.reference.as_ref().map(|r| r.as_str()),
                Some(reference)
            );
            assert_eq!(target.tip, tip);
        }
        for reference in [
            "refs/heads/main",
            "refs/remotes/origin",
            "refs/remotes/origin/../main",
        ] {
            assert!(fetched_target(&(reference.into(), tip)).is_none());
        }
    }
}
