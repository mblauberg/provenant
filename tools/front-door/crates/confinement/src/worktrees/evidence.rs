//! Distinct deletion (subsumed) and completion (landed) predicates.
use super::*;
use provenant_records::custody::{
    LandedEvidence, LandingPredicate, LandingSource, RemovalUncertainty,
};

#[derive(Clone, Debug)]
pub struct EvidenceRef {
    pub reference: GitRefName,
    pub commit: GitOid,
    pub integration: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LandingAssessment {
    Proven(LandedEvidence),
    NotSubsumed,
    Unknown(RemovalUncertainty),
}

/// Last fetched refs are valid retention evidence; no network availability is
/// inferred from their presence. The candidate's own ref must be excluded.
pub fn removal_evidence(
    context: &WorktreeContext<'_>,
    head: GitOid,
    references: &[EvidenceRef],
    cancel: &CancelToken,
) -> Result<LandingAssessment, WorktreeError> {
    removal_evidence_in(context, context.repo, head, references, cancel)
}

pub(super) fn removal_evidence_in(
    context: &WorktreeContext<'_>,
    repo: &VerifiedRepo,
    head: GitOid,
    references: &[EvidenceRef],
    cancel: &CancelToken,
) -> Result<LandingAssessment, WorktreeError> {
    removal_evidence_within(context, repo, head, references, CONTENT_SEARCH, cancel)
}

pub(super) fn removal_evidence_within(
    context: &WorktreeContext<'_>,
    repo: &VerifiedRepo,
    head: GitOid,
    references: &[EvidenceRef],
    content_search: std::time::Duration,
    cancel: &CancelToken,
) -> Result<LandingAssessment, WorktreeError> {
    let graph = RepoGraph {
        context,
        repo,
        cancel,
    };
    if graph.parents(head)?.is_none() {
        return Ok(LandingAssessment::Unknown(
            RemovalUncertainty::MissingCommit,
        ));
    }
    let mut unknown = None;
    // Prefer completion evidence to mere preservation on an arbitrary ref.
    for integration in [true, false] {
        let targets: Vec<&EvidenceRef> = references
            .iter()
            .filter(|target| target.integration == integration)
            .collect();
        if let Some(target) = containing_ref(context, repo, head, &targets, cancel)? {
            return Ok(LandingAssessment::Proven(LandedEvidence {
                predicate: predicate(target),
                source: if integration {
                    LandingSource::IntegrationTarget {
                        reference: target.reference.as_str().into(),
                        commit: target.commit,
                    }
                } else {
                    LandingSource::RetainedRef {
                        reference: target.reference.as_str().into(),
                        commit: target.commit,
                    }
                },
            }));
        }
        // No ref contains the head, so look for one that holds its content. Each
        // ref costs several Git processes, so the search past the integration
        // refs is bounded. Stopping early proves nothing, so the answer is
        // unknown, which keeps the checkout.
        #[allow(clippy::disallowed_methods)] // Bound the search in real time.
        let started = std::time::Instant::now();
        for target in targets {
            if !integration && started.elapsed() >= content_search {
                unknown = Some(RemovalUncertainty::ObservationFailed);
                break;
            }
            match holds_content(&graph, head, target)? {
                LandingAssessment::NotSubsumed => {}
                LandingAssessment::Unknown(cause) => unknown = Some(cause),
                proven @ LandingAssessment::Proven(_) => return Ok(proven),
            }
        }
    }
    Ok(unknown.map_or(LandingAssessment::NotSubsumed, LandingAssessment::Unknown))
}

/// Most time spent looking for a head's content on refs that do not contain it.
const CONTENT_SEARCH: std::time::Duration = std::time::Duration::from_secs(20);

fn predicate(target: &EvidenceRef) -> LandingPredicate {
    if target.integration {
        LandingPredicate::Landed
    } else {
        LandingPredicate::Subsumed
    }
}

/// The first of `targets` whose history contains `head`. One Git process asks
/// about all of them, and only a contained head pays to find which one, by
/// halves, so a repository with thousands of refs costs a few processes.
pub(super) fn containing_ref<'a>(
    context: &WorktreeContext<'_>,
    repo: &VerifiedRepo,
    head: GitOid,
    targets: &[&'a EvidenceRef],
    cancel: &CancelToken,
) -> Result<Option<&'a EvidenceRef>, WorktreeError> {
    if let Some(exact) = targets.iter().find(|target| target.commit == head) {
        return Ok(Some(exact));
    }
    let contained = |targets: &[&EvidenceRef]| -> Result<bool, WorktreeError> {
        let read = GitRead::Uncontained {
            head,
            tips: targets.iter().map(|target| target.commit).collect(),
        };
        let command = read.command_label();
        let outcome = run_git(context, repo, read, cancel)?;
        require_exit(&command, &outcome, &[0])?;
        Ok(trim_ascii(&outcome.stdout.bytes).is_empty())
    };
    if targets.is_empty() || !contained(targets)? {
        return Ok(None);
    }
    let mut targets = targets;
    while targets.len() > 1 {
        let (left, right) = targets.split_at(targets.len() / 2);
        targets = if contained(left)? { left } else { right };
    }
    // The halves skip a ref Git cannot read; this last answer may not.
    match targets.first() {
        Some(target) => {
            let read = GitRead::MergeBaseIsAncestor {
                ancestor: head,
                tip: target.commit,
            };
            let command = read.command_label();
            let outcome = run_git(context, repo, read, cancel)?;
            Ok((require_exit(&command, &outcome, &[0, 1])? == 0).then_some(*target))
        }
        None => Ok(None),
    }
}

/// Whether merging `head` into `target` would change nothing, as after a squash.
fn holds_content(
    graph: &RepoGraph<'_, '_>,
    head: GitOid,
    target: &EvidenceRef,
) -> Result<LandingAssessment, WorktreeError> {
    let RepoGraph {
        context,
        repo,
        cancel,
    } = *graph;
    let unknown = |cause| Ok(LandingAssessment::Unknown(cause));
    if graph.parents(target.commit)?.is_none() {
        return unknown(RemovalUncertainty::MissingCommit);
    }
    let base = run_git(
        context,
        repo,
        GitRead::MergeBase {
            left: target.commit,
            right: head,
        },
        cancel,
    )?;
    if exit_code(&base)? != 0 {
        let shallow = run_git(context, repo, GitRead::IsShallow, cancel)?;
        if exit_code(&shallow)? != 0 {
            return Err(WorktreeError::InvalidOutput);
        }
        return match trim_ascii(&shallow.stdout.bytes) {
            b"true" => unknown(RemovalUncertainty::ShallowClone),
            b"false" if exit_code(&base)? == 1 => Ok(LandingAssessment::NotSubsumed),
            _ => Err(WorktreeError::InvalidOutput),
        };
    }
    let tree = run_git(
        context,
        repo,
        GitRead::ResolveCommitTree { oid: target.commit },
        cancel,
    )?;
    if exit_code(&tree)? != 0 {
        return unknown(RemovalUncertainty::MissingCommit);
    }
    let merged = run_git(
        context,
        repo,
        GitRead::MergeTree {
            target: target.commit,
            head,
        },
        cancel,
    )?;
    match exit_code(&merged)? {
        0 => {
            let merged_tree = merged
                .stdout
                .bytes
                .split(|b| *b == b'\n')
                .next()
                .ok_or(WorktreeError::InvalidOutput)?;
            let merged_tree = parse_oid(merged_tree)?;
            if merged_tree != parse_oid(trim_ascii(&tree.stdout.bytes))? {
                return Ok(LandingAssessment::NotSubsumed);
            }
            Ok(LandingAssessment::Proven(LandedEvidence {
                predicate: predicate(target),
                source: LandingSource::TreeEquivalent {
                    reference: target.reference.as_str().to_owned(),
                    head,
                    target: target.commit,
                    tree: merged_tree,
                },
            }))
        }
        1 => unknown(RemovalUncertainty::ConflictedMergeTree),
        _ => Err(WorktreeError::InvalidOutput),
    }
}

pub fn retained_refs(
    context: &WorktreeContext<'_>,
    candidate: Option<&GitRefName>,
    integration: Option<&LandingTarget>,
    patterns: &[String],
    cancel: &CancelToken,
) -> Result<Vec<EvidenceRef>, WorktreeError> {
    let mut refs = read_branch_tips(context, cancel)?;
    refs.extend(read_ref_tips(
        context,
        context.repo,
        GitRead::RemoteBranchTips,
        cancel,
    )?);
    Ok(refs
        .into_iter()
        .filter(|(reference, _)| {
            Some(reference) != candidate && !reference.as_str().starts_with("refs/provenant/")
        })
        .map(|(reference, commit)| {
            let selected = integration.is_some_and(|target| {
                target.reference.as_ref() == Some(&reference) && target.tip == commit
            }) || patterns
                .iter()
                .any(|pattern| matches_pattern(reference.as_str(), pattern));
            EvidenceRef {
                reference,
                commit,
                integration: selected,
            }
        })
        .collect())
}

pub fn matches_pattern(path: &str, pattern: &str) -> bool {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => path.starts_with(prefix) && path.ends_with(suffix),
        None => path == pattern,
    }
}

/// Recheck the source while the caller holds repository mutation exclusion.
/// An observed rewrite keeps the candidate; a forge merge attestation survives
/// a default-branch rewrite and remains independent of local ref movement.
pub fn validate_removal_evidence(
    context: &WorktreeContext<'_>,
    head: GitOid,
    evidence: &LandedEvidence,
    references: &[EvidenceRef],
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    if let LandingSource::ForgeMerged {
        head: merged_head, ..
    } = &evidence.source
    {
        return if *merged_head == head {
            Ok(())
        } else {
            Err(WorktreeError::IdentityChanged)
        };
    }
    for target in references {
        let is_source = match &evidence.source {
            LandingSource::RetainedRef { reference, commit }
            | LandingSource::IntegrationTarget { reference, commit } => {
                target.reference.as_str() == reference && target.commit == *commit
            }
            LandingSource::TreeEquivalent {
                reference,
                target: commit,
                ..
            } => target.reference.as_str() == reference && target.commit == *commit,
            LandingSource::ForgeMerged { .. } => false,
        };
        if !is_source {
            continue;
        }
        let current = run_git(
            context,
            context.repo,
            GitRead::ResolveRef {
                name: target.reference.clone(),
            },
            cancel,
        )?;
        if exit_code(&current)? != 0
            || parse_oid(trim_ascii(&current.stdout.bytes))? != target.commit
        {
            continue;
        }
        if matches!(
            removal_evidence(context, head, std::slice::from_ref(target), cancel)?,
            LandingAssessment::Proven(_)
        ) {
            return Ok(());
        }
    }
    Err(WorktreeError::IdentityChanged)
}
