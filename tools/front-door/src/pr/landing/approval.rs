//! What stands as a pull request's landing approval, decided once for single
//! and batch landing: configured independent review sources on the exact head.
use super::{
    LandingError,
    model::{Accepted, ApprovalEvidence},
    ports::{Forge, MergeTree, Repo, ReviewRecords},
};
use provenant_cli::domains::{ApprovalSource, ApprovalTier};
use provenant_confinement::review_exempt::ReviewExempt;
use provenant_core::review_cover::{self, ReviewGit, Reviewed};
use std::collections::BTreeMap;

/// The approval source and tier of one landing run.
#[derive(Clone, Copy)]
pub struct Approvals<'a> {
    warnings: Option<&'a std::cell::RefCell<Vec<String>>>,
    sources: &'a [ApprovalSource],
    records: &'a dyn ReviewRecords,
    tier: ApprovalTier,
    exempt: Option<&'a ReviewExempt>,
    /// The reason the chair accepts a delta no review covers.
    accept_delta: Option<&'a str>,
    /// Explicit per-member owner acceptances carried by a landing request.
    acceptances: Option<&'a BTreeMap<u64, String>>,
    carry_state: Option<&'a std::path::Path>,
    carry_kinds: &'a [provenant_cli::domains::ApprovalCarry],
}

/// What lets a pull request land at its head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Approved(Approved),
    Refused(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approved {
    pub reference: String,
    pub evidence: Vec<ApprovalEvidence>,
    pub accepted: Option<Accepted>,
}

impl Approved {
    fn by(reference: impl Into<String>) -> Self {
        Self {
            reference: reference.into(),
            evidence: Vec::new(),
            accepted: None,
        }
    }
}

#[cfg(test)]
struct NoRecords;
#[cfg(test)]
impl ReviewRecords for NoRecords {
    fn reviews(
        &self,
        _number: u64,
        _head: &str,
        _since_micros: i64,
    ) -> Result<super::ports::Reviews, LandingError> {
        Ok(super::ports::Reviews::default())
    }
}

impl<'a> Approvals<'a> {
    pub fn new(sources: &'a [ApprovalSource], records: &'a dyn ReviewRecords) -> Self {
        Self {
            warnings: None,
            sources,
            records,
            tier: ApprovalTier::Auto,
            exempt: None,
            accept_delta: None,
            acceptances: None,
            carry_state: None,
            carry_kinds: &[],
        }
    }

    /// Keep source diagnostics in the caller's structured landing report,
    /// including successful approval by another usable source.
    pub fn with_warnings<'b>(self, warnings: &'b std::cell::RefCell<Vec<String>>) -> Approvals<'b>
    where
        'a: 'b,
    {
        Approvals {
            warnings: Some(warnings),
            ..self
        }
    }

    /// Carry each member's explicit owner acceptance.
    pub fn with_acceptances<'b>(self, acceptances: &'b BTreeMap<u64, String>) -> Approvals<'b>
    where
        'a: 'b,
    {
        Approvals {
            warnings: self.warnings,
            sources: self.sources,
            records: self.records,
            tier: self.tier,
            exempt: self.exempt,
            accept_delta: self.accept_delta,
            acceptances: Some(acceptances),
            carry_state: self.carry_state,
            carry_kinds: self.carry_kinds,
        }
    }

    pub fn with_carry(
        self,
        state: &'a std::path::Path,
        kinds: &'a [provenant_cli::domains::ApprovalCarry],
    ) -> Self {
        Approvals {
            carry_state: Some(state),
            carry_kinds: kinds,
            ..self
        }
    }

    /// Apply the landing tier, the review-exempt paths and the chair's override.
    pub fn governed(
        self,
        tier: ApprovalTier,
        exempt: &'a ReviewExempt,
        accept_delta: Option<&'a str>,
    ) -> Self {
        Self {
            tier,
            exempt: Some(exempt),
            accept_delta,
            ..self
        }
    }

    /// Approving forge reviews only.
    #[cfg(test)]
    pub fn forge() -> Approvals<'static> {
        Approvals {
            warnings: None,
            sources: &[ApprovalSource::Forge],
            records: &NoRecords,
            tier: ApprovalTier::Carry,
            exempt: None,
            accept_delta: None,
            acceptances: None,
            carry_state: None,
            carry_kinds: &[],
        }
    }

    /// Whether the run must read the target to decide an approval.
    pub fn needs_target(&self) -> bool {
        self.tier == ApprovalTier::Auto
            || (self.tier != ApprovalTier::None && !self.carry_kinds.is_empty())
    }

    fn production(&self, path: &str) -> bool {
        !(self
            .exempt
            .is_some_and(|exempt| exempt.covers(path.as_bytes()))
            || test_or_doc(path))
    }

    /// Whether `paths` is a change to no production code.
    fn non_production(&self, paths: &[String]) -> bool {
        !paths.is_empty() && paths.iter().all(|path| !self.production(path))
    }
}

impl<'a> Approvals<'a> {
    /// Bind to the repository and fetched target the proof reads.
    pub fn at<'r>(self, repo: &'r mut dyn Repo, target: &'r str) -> Approver<'a, 'r> {
        Approver {
            approvals: self,
            repo,
            target,
        }
    }
}

/// [`Approvals`] bound to a repository and the fetched target commit.
pub struct Approver<'a, 'r> {
    approvals: Approvals<'a>,
    repo: &'r mut dyn Repo,
    target: &'r str,
}

impl Approver<'_, '_> {
    /// Decide whether `head` of pull request `number`, by `author`, may land.
    pub fn decide(
        &mut self,
        forge: &mut dyn Forge,
        number: u64,
        head: &str,
        author: &str,
    ) -> Result<Decision, LandingError> {
        let approvals = self.approvals;
        let tier = match approvals.tier {
            ApprovalTier::Auto => {
                let paths = match self.repo.merge_base(head, self.target)? {
                    Some(base) => self.repo.changed_paths(&base, head)?,
                    None => Vec::new(),
                };
                if approvals.non_production(&paths) {
                    ApprovalTier::None
                } else {
                    ApprovalTier::Carry
                }
            }
            tier => tier,
        };
        if tier == ApprovalTier::None {
            return Ok(Decision::Approved(Approved::by("ci-only")));
        }
        // A graph cannot review a head before that commit existed. Graphs last
        // written earlier are unrelated, so never read them (or report their
        // unreadable records) while collecting approvals.
        let since_micros = self
            .repo
            .commit_time(head)
            .map(|seconds| seconds.saturating_mul(1_000_000))
            .unwrap_or(0);
        let mut unusable = Vec::new();
        let mut evidence_set = Vec::new();
        for source in approvals.sources {
            let candidates = match source {
                ApprovalSource::ProvenantReview => {
                    match approvals.records.reviews(number, head, since_micros) {
                        Ok(reviews) => {
                            unusable.extend(reviews.unusable);
                            reviews
                                .records
                                .into_iter()
                                .filter(|record| {
                                    record.head == head
                                        && record.independent
                                        && matches!(record.verdict,
                                    provenant_records::workflow::ReviewVerdict::Approve
                                    | provenant_records::workflow::ReviewVerdict::ApproveWithNits)
                                })
                                .map(|record| ApprovalEvidence {
                                    source: *source,
                                    reference: record.reference,
                                    reviewer: record.reviewer,
                                    head: record.head,
                                    extra: Default::default(),
                                })
                                .collect::<Vec<_>>()
                        }
                        Err(error) => {
                            unusable.push(format!("{source:?}: {error}"));
                            Vec::new()
                        }
                    }
                }
                ApprovalSource::Forge => match forge.approvals(number, head) {
                    Ok(records) => records
                        .into_iter()
                        .filter(|record| {
                            !record.reviewer.is_empty()
                                && !record.reviewer.eq_ignore_ascii_case(author)
                        })
                        .map(|record| ApprovalEvidence {
                            source: *source,
                            reference: record.reference,
                            reviewer: record.reviewer,
                            head: head.to_owned(),
                            extra: Default::default(),
                        })
                        .collect(),
                    Err(error) => {
                        unusable.push(format!("{source:?}: {error}"));
                        Vec::new()
                    }
                },
            };
            for evidence in candidates
                .into_iter()
                .filter(|record| !record.reference.is_empty() && !record.reviewer.is_empty())
            {
                if !evidence_set.contains(&evidence) {
                    evidence_set.push(evidence);
                }
            }
        }
        if let Some(warnings) = approvals.warnings {
            let mut warnings = warnings.borrow_mut();
            for source in &unusable {
                let warning = format!("pull request {number}: review source skipped: {source}");
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
        }
        if let Some(first) = evidence_set.first() {
            return Ok(Decision::Approved(Approved {
                reference: first.reference.clone(),
                evidence: evidence_set,
                accepted: None,
            }));
        }
        let accepted = approvals
            .acceptances
            .and_then(|accepted| accepted.get(&number))
            .map(String::as_str)
            .or(approvals.accept_delta);
        if let Some(reason) = accepted {
            return Ok(Decision::Approved(Approved {
                accepted: Some(Accepted {
                    reason: reason.to_owned(),
                    actor: forge.actor()?,
                    extra: Default::default(),
                }),
                ..Approved::by("accepted-delta")
            }));
        }
        let repository = if approvals.carry_state.is_some() {
            match forge.repository_identity() {
                Ok(repository) => Some(repository),
                Err(error) => {
                    unusable.push(format!("repository identity unavailable: {error}"));
                    None
                }
            }
        } else {
            None
        };
        let mut carry_context = None;
        let mut refusal_approved_head = None;
        if let (Some(state), Some(repository)) = (approvals.carry_state, repository.as_deref()) {
            let receipt =
                match super::receipt::read_approval_carry(state, repository, number, head)? {
                    Some(receipt) => Some(receipt),
                    None => super::receipt::read_latest_approval_carry(state, repository, number)?,
                };
            if let Some(receipt) = receipt {
                carry_context = Some(receipt.clone());
                let enabled = approvals.carry_kinds.contains(&receipt.kind);
                let clean_merge = receipt.kind == provenant_cli::domains::ApprovalCarry::CleanMerge
                    && receipt.current_head == head
                    && clean_merge_preserves_diff(
                        self.repo,
                        &receipt.approved_head,
                        &receipt.base_head,
                        head,
                        self.target,
                    )?;
                let format = (receipt.kind == provenant_cli::domains::ApprovalCarry::Format
                    && receipt.current_head == head)
                    .then(|| {
                        format_delta_only(
                            state,
                            self.repo.project_path(),
                            &receipt.approved_head,
                            head,
                        )
                    });
                let format_only = format.as_ref().is_some_and(|result| result.matched);
                if let Some(result) = format.as_ref()
                    && !result.matched
                    && let Some(warnings) = approvals.warnings
                {
                    let reason = if result.disabled {
                        "format approval carry is off: verify.format is none"
                    } else {
                        "format approval carry unavailable because the configured formatter is missing, failed, or does not reproduce the current tree; treating the delta as content"
                    };
                    warnings
                        .borrow_mut()
                        .push(format!("pull request {number}: {reason}"));
                }
                let mut carried = Vec::new();
                if enabled && (clean_merge || format_only) {
                    let mut unavailable_sources = Vec::new();
                    let since_micros = self
                        .repo
                        .commit_time(&receipt.approved_head)
                        .map(|seconds| seconds.saturating_mul(1_000_000))
                        .unwrap_or(0);
                    carried = approval_evidence_at(
                        approvals.sources,
                        approvals.records,
                        forge,
                        number,
                        &receipt.approved_head,
                        author,
                        since_micros,
                        &mut unusable,
                        &mut unavailable_sources,
                    );
                }
                if let Some(first) = carried.first() {
                    if let Some(warnings) = approvals.warnings {
                        warnings.borrow_mut().push(format!("pull request {number}: carried independent approval across {} delta ({})", receipt.kind, receipt.approved_head));
                    }
                    return Ok(Decision::Approved(Approved {
                        reference: first.reference.clone(),
                        evidence: carried,
                        accepted: None,
                    }));
                }
            }
        }
        let parents = self.repo.parents(head)?;
        if let Some(parent) = parents.first().cloned() {
            let prior_receipt = match (approvals.carry_state, repository.as_deref()) {
                (Some(state), Some(repository)) => {
                    super::receipt::read_latest_approval_carry(state, repository, number)?
                }
                _ => None,
            };
            let prior_approved_head = prior_receipt
                .as_ref()
                .map(|receipt| receipt.approved_head.clone());
            let merge_base = self.repo.merge_base(head, self.target).ok().flatten();
            let mut ancestry = Vec::new();
            let mut candidate = Some(parent.clone());
            let mut seen = std::collections::BTreeSet::new();
            while let Some(commit) = candidate {
                if !seen.insert(commit.clone()) {
                    break;
                }
                if Some(&commit) == merge_base.as_ref() {
                    break;
                }
                ancestry.push(commit.clone());
                candidate = self.repo.parents(&commit)?.first().cloned();
            }
            let approved_commits = forge.approved_commits(number)?;
            let mut candidates = Vec::new();
            if let Some(approved) = prior_approved_head.as_ref() {
                candidates.push(approved.clone());
            }
            for commit in ancestry {
                if approved_commits.contains(&commit) && !candidates.contains(&commit) {
                    candidates.push(commit);
                }
            }
            let mut approved_head = None;
            let mut carried = Vec::new();
            let mut unavailable_sources = Vec::new();
            for commit in candidates {
                let since_micros = self
                    .repo
                    .commit_time(&commit)
                    .map(|seconds| seconds.saturating_mul(1_000_000))
                    .unwrap_or(0);
                let evidence = approval_evidence_at(
                    approvals.sources,
                    approvals.records,
                    forge,
                    number,
                    &commit,
                    author,
                    since_micros,
                    &mut unusable,
                    &mut unavailable_sources,
                );
                if !evidence.is_empty() {
                    approved_head = Some(commit);
                    carried = evidence;
                    break;
                }
            }
            let classification_head = approved_head
                .clone()
                .or_else(|| prior_approved_head.clone())
                .unwrap_or_else(|| parent.clone());
            let mut base_head = String::new();
            let mut carry_kind: Option<provenant_cli::domains::ApprovalCarry> = None;
            let mut format_source: Option<provenant_records::Source> = None;
            if !carried.is_empty() && parents.len() > 1 {
                base_head = parents[1].clone();
                if approvals
                    .carry_kinds
                    .contains(&provenant_cli::domains::ApprovalCarry::CleanMerge)
                    && clean_merge_preserves_diff(
                        self.repo,
                        &classification_head,
                        &base_head,
                        head,
                        self.target,
                    )?
                {
                    carry_kind = Some(provenant_cli::domains::ApprovalCarry::CleanMerge);
                }
            } else if !carried.is_empty()
                && approvals
                    .carry_kinds
                    .contains(&provenant_cli::domains::ApprovalCarry::Format)
            {
                let format = approvals.carry_state.map(|state| {
                    format_delta_only(state, self.repo.project_path(), &classification_head, head)
                });
                let matched = format.as_ref().is_some_and(|result| result.matched);
                let disabled = format.as_ref().is_some_and(|result| result.disabled);
                if matched {
                    carry_kind = Some(provenant_cli::domains::ApprovalCarry::Format);
                    format_source = format.as_ref().and_then(|result| result.source.clone());
                } else if let Some(warnings) = approvals.warnings {
                    let reason = if disabled {
                        "format approval carry is off: verify.format is none"
                    } else {
                        "format approval carry unavailable because the configured formatter is missing, failed, or does not reproduce the current tree; treating the delta as content"
                    };
                    warnings
                        .borrow_mut()
                        .push(format!("pull request {number}: {reason}"));
                }
            }
            if let Some(kind) = carry_kind
                && !carried.is_empty()
                && repository.is_some()
            {
                if let (Some(state), Some(repository)) =
                    (approvals.carry_state, repository.as_deref())
                {
                    super::receipt::write_approval_carry(
                        state,
                        &super::receipt::ApprovalCarryReceipt {
                            repository: repository.to_owned(),
                            number,
                            approved_head: classification_head.clone(),
                            current_head: head.into(),
                            base_head: base_head.clone(),
                            kind,
                            format_source: format_source.clone(),
                            extra: Default::default(),
                        },
                    )?;
                }
                if let Some(warnings) = approvals.warnings {
                    let detail = if kind == provenant_cli::domains::ApprovalCarry::Format {
                        format_source
                            .as_ref()
                            .map(|source| {
                                format!(
                                    " using format command from {}",
                                    source
                                        .origin
                                        .as_deref()
                                        .unwrap_or_else(|| source.layer.as_str())
                                )
                            })
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    warnings.borrow_mut().push(format!("pull request {number}: carried independent approval across {kind} delta ({classification_head}){detail}"));
                }
                let first = &carried[0];
                return Ok(Decision::Approved(Approved {
                    reference: first.reference.clone(),
                    evidence: carried,
                    accepted: None,
                }));
            }
            if let Some(kind) = carry_kind {
                carry_context = Some(super::receipt::ApprovalCarryReceipt {
                    number,
                    repository: repository.clone().unwrap_or_default(),
                    approved_head: approved_head.or(prior_approved_head).unwrap_or_default(),
                    current_head: head.to_owned(),
                    base_head,
                    kind,
                    format_source,
                    extra: Default::default(),
                });
            } else {
                refusal_approved_head = approved_head.or(prior_approved_head);
            }
        }
        let approved = carry_context
            .as_ref()
            .map(|receipt| receipt.approved_head.as_str())
            .filter(|head| !head.is_empty())
            .or(refusal_approved_head.as_deref())
            .unwrap_or("unknown");
        let paths = if approved != "unknown" {
            self.repo.changed_paths(approved, head)?.join(", ")
        } else if !parents.is_empty() {
            self.repo.changed_paths(&parents[0], head)?.join(", ")
        } else {
            "unavailable".to_owned()
        };
        let reason = format!(
            "no independent approval for approved head {approved} and current head {head}; changed paths: {}{}",
            if paths.is_empty() { "none" } else { &paths },
            if unusable.is_empty() {
                String::new()
            } else {
                format!("; approval sources unavailable: {}", unusable.join("; "))
            },
        );
        Ok(Decision::Refused(reason))
    }
}

fn clean_merge_preserves_diff(
    repo: &mut dyn Repo,
    approved: &str,
    base: &str,
    current: &str,
    target: &str,
) -> Result<bool, LandingError> {
    if !repo.is_ancestor(approved, current)?
        || !repo.is_ancestor(base, current)?
        || !repo.is_ancestor(base, target)?
    {
        return Ok(false);
    }
    let expected_tree = match repo.merge_tree(approved, base)? {
        MergeTree::Tree(tree) => tree,
        MergeTree::Conflict => return Ok(false),
    };
    if repo.tree_of(current)? != expected_tree {
        return Ok(false);
    }
    let Some(pr_base) = repo.merge_base(approved, base)? else {
        return Ok(false);
    };
    let approved_diff = repo.diff_content(&pr_base, approved)?;
    let merged_diff = repo.diff_content(base, current)?;
    Ok(approved_diff == merged_diff)
}

#[allow(clippy::too_many_arguments)] // Evidence inputs and diagnostics belong to this boundary.
fn approval_evidence_at(
    sources: &[ApprovalSource],
    records: &dyn ReviewRecords,
    forge: &mut dyn Forge,
    number: u64,
    head: &str,
    author: &str,
    since_micros: i64,
    unusable: &mut Vec<String>,
    unavailable_sources: &mut Vec<ApprovalSource>,
) -> Vec<ApprovalEvidence> {
    let mut evidence = Vec::new();
    for source in sources {
        if unavailable_sources.contains(source) {
            continue;
        }
        match source {
            ApprovalSource::Forge => match forge.approvals(number, head) {
                Ok(approvals) => evidence.extend(
                    approvals
                        .into_iter()
                        .filter(|approval| {
                            !approval.reviewer.is_empty()
                                && !approval.reviewer.eq_ignore_ascii_case(author)
                        })
                        .map(|approval| ApprovalEvidence {
                            source: *source,
                            reference: approval.reference,
                            reviewer: approval.reviewer,
                            head: head.to_owned(),
                            extra: Default::default(),
                        }),
                ),
                Err(error) => {
                    unusable.push(format!("{source:?}: {error}"));
                    unavailable_sources.push(*source);
                }
            },
            ApprovalSource::ProvenantReview => match records.reviews(number, head, since_micros) {
                Ok(reviews) => {
                    unusable.extend(reviews.unusable);
                    evidence.extend(
                        reviews
                            .records
                            .into_iter()
                            .filter(|record| {
                                record.independent
                                    && record.head == head
                                    && matches!(
                                        record.verdict,
                                        provenant_records::workflow::ReviewVerdict::Approve
                                            | provenant_records::workflow::ReviewVerdict::ApproveWithNits
                                    )
                            })
                            .map(|record| ApprovalEvidence {
                                source: *source,
                                reference: record.reference,
                                reviewer: record.reviewer,
                                head: record.head,
                                extra: Default::default(),
                            }),
                    );
                }
                Err(error) => {
                    unusable.push(format!("{source:?}: {error}"));
                    unavailable_sources.push(*source);
                }
            },
        }
    }
    evidence
}

/// What the port table declared for a format carry, and whether the declared
/// command reproduced the approved tree. The source travels with a successful
/// carry so the receipt names the layer that chose the command.
struct FormatCarry {
    matched: bool,
    source: Option<provenant_records::Source>,
    disabled: bool,
}

fn format_delta_only(
    state: &std::path::Path,
    project: Option<&std::path::Path>,
    approved: &str,
    current: &str,
) -> FormatCarry {
    let unavailable = || FormatCarry {
        matched: false,
        source: None,
        disabled: false,
    };
    let Some(project) = project else {
        return unavailable();
    };
    let Ok(ports) = provenant_config::PortTable::read_for(Some(project), state) else {
        return unavailable();
    };
    let declared = ports.verify_format();
    let provenant_config::VerifyFormat::Command(command) = &declared.value else {
        return FormatCarry {
            matched: false,
            source: Some(declared.source),
            disabled: true,
        };
    };
    if command
        .argv
        .first()
        .is_none_or(|program| program.is_empty())
    {
        return FormatCarry {
            matched: false,
            source: Some(declared.source),
            disabled: true,
        };
    }
    let source = Some(declared.source);
    let argv: Vec<&str> = command.argv.iter().map(String::as_str).collect();
    let workspace = |root: &std::path::Path| root.join(&ports.verify.workspace).join(&command.cwd);
    let root = match crate::scratch_dir::ScratchDir::new_in(
        &std::env::temp_dir(),
        "provenant-approval-format-",
    ) {
        Ok(dir) => dir,
        Err(_) => return unavailable(),
    };
    let left = root.path().join("approved");
    let right = root.path().join("current");
    let git = provenant_os::git::git_executable().and_then(|path| path.to_str().map(str::to_owned));
    let Some(git) = git else {
        return unavailable();
    };
    let add = |path: &std::path::Path, commit: &str| {
        let args = [
            git.as_str(),
            "worktree",
            "add",
            "--detach",
            path.to_str().unwrap_or_default(),
            commit,
        ];
        crate::pr::execute_for(project, &args, std::time::Duration::from_secs(300), false)
            .is_ok_and(|result| result.termination == provenant_os::exec::Termination::Exit(0))
    };
    let mut success = add(&left, approved) && add(&right, current);
    for path in [&left, &right] {
        if success {
            let workdir = workspace(path);
            if !workdir.is_dir() {
                success = false;
                continue;
            }
            success =
                crate::pr::execute_for(&workdir, &argv, std::time::Duration::from_secs(300), false)
                    .is_ok_and(|result| {
                        result.termination == provenant_os::exec::Termination::Exit(0)
                    });
        }
    }
    let tree = |path: &std::path::Path| -> Option<String> {
        let path = path.to_str()?;
        let args = [git.as_str(), "-C", path, "add", "-A"];
        let staged =
            crate::pr::execute_for(project, &args, std::time::Duration::from_secs(60), false)
                .ok()?;
        if staged.termination != provenant_os::exec::Termination::Exit(0) {
            return None;
        }
        let args = [git.as_str(), "-C", path, "write-tree"];
        let result =
            crate::pr::execute_for(project, &args, std::time::Duration::from_secs(60), false)
                .ok()?;
        (result.termination == provenant_os::exec::Termination::Exit(0)).then(|| {
            String::from_utf8_lossy(&result.stdout.bytes)
                .trim()
                .to_owned()
        })
    };
    let same = success && tree(&left).zip(tree(&right)).is_some_and(|(a, b)| a == b);
    for path in [&left, &right] {
        if path.exists() {
            let _ = crate::pr::execute_for(
                project,
                &[
                    git.as_str(),
                    "worktree",
                    "remove",
                    "--force",
                    path.to_str().unwrap_or_default(),
                ],
                std::time::Duration::from_secs(60),
                false,
            );
        }
    }
    FormatCarry {
        matched: same,
        source,
        disabled: false,
    }
}

/// A path that is a test or a doc. Hidden paths, such as CI and agent
/// configuration, are never either.
fn test_or_doc(path: &str) -> bool {
    let Some((name, directories)) = path
        .split('/')
        .collect::<Vec<_>>()
        .split_last()
        .map(|(n, d)| (*n, d.to_vec()))
    else {
        return false;
    };
    if path
        .split('/')
        .any(|part| part.starts_with('.') || part == "..")
    {
        return false;
    }
    directories
        .iter()
        .any(|part| matches!(*part, "tests" | "test" | "docs" | "__tests__"))
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.rs")
        || name == "tests.rs"
        || name.ends_with(".md")
}

struct RepoGit<'a>(&'a mut dyn Repo);

impl ReviewGit for RepoGit<'_> {
    type Error = LandingError;
    fn merge_base(&mut self, left: &str, right: &str) -> Result<Option<String>, LandingError> {
        self.0.merge_base(left, right)
    }
    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, LandingError> {
        self.0.is_ancestor(ancestor, descendant)
    }
    fn tree_of(&mut self, commit: &str) -> Result<String, LandingError> {
        self.0.tree_of(commit)
    }
    fn merge_tree(&mut self, left: &str, right: &str) -> Result<Option<String>, LandingError> {
        Ok(match self.0.merge_tree(left, right)? {
            MergeTree::Tree(tree) => Some(tree),
            MergeTree::Conflict => None,
        })
    }
}

/// Prove a graph land head against a fresh fetch of the branch its pull
/// request merges into, as the forge reports it, without moving any reference.
pub(crate) fn graph_coverage(
    project: &std::path::Path,
    host_state: &std::path::Path,
    branch: &str,
    reviewed: Reviewed<'_>,
    head: &str,
) -> Result<review_cover::Coverage, LandingError> {
    let oid = head
        .parse::<provenant_core::GitOid>()
        .map_err(|error| LandingError::Failed(error.to_string()))?;
    let base_branch = crate::pr::pull_for_branch(host_state, project, branch, oid)
        .map_err(|error| LandingError::Failed(error.to_string()))?
        .base_branch;
    let mut repo = super::adapters::GitRepo::new(project, host_state)?;
    let target = repo.fetch_target_untracked(&base_branch)?;
    review_cover::coverage(&mut RepoGit(&mut repo), reviewed, head, &target)
}

#[cfg(test)]
#[allow(
    unused_imports,
    reason = "custom worktree harness includes tests without the test runner"
)]
mod tests {
    use super::*;
    use crate::pr::landing::fakes::{FakeForge, FakeRepo, FakeReviews};

    #[test]
    fn configured_source_order_selects_the_approving_evidence() -> Result<(), LandingError> {
        use crate::pr::landing::ports::{Approval, ReviewRecord};
        use provenant_records::workflow::ReviewVerdict;
        let mut forge = FakeForge::default();
        forge.approvals_at_head.insert(
            (1, "head".into()),
            vec![Approval {
                reference: "forge-review".into(),
                reviewer: "reviewer".into(),
            }],
        );
        let reviews = FakeReviews::of(BTreeMap::from([(
            1,
            vec![ReviewRecord {
                reference: "review-attempt".into(),
                reviewer: "review-execution".into(),
                head: "head".into(),
                verdict: ReviewVerdict::Approve,
                independent: true,
            }],
        )]));
        let mut repo = FakeRepo::default();
        for sources in [
            vec![ApprovalSource::ProvenantReview, ApprovalSource::Forge],
            vec![ApprovalSource::Forge, ApprovalSource::ProvenantReview],
            vec![ApprovalSource::Forge],
        ] {
            let Decision::Approved(approved) = Approvals::new(&sources, &reviews)
                .at(&mut repo, "base")
                .decide(&mut forge, 1, "head", "writer")?
            else {
                return Err(LandingError::Failed(
                    "configured source did not approve".into(),
                ));
            };
            assert!(
                sources
                    .iter()
                    .all(|source| approved.evidence.iter().any(|e| e.source == *source))
            );
        }
        let disabled = Approvals::new(&[], &reviews)
            .at(&mut repo, "base")
            .decide(&mut forge, 1, "head", "writer")?;
        assert!(matches!(disabled, Decision::Refused(_)));
        Ok(())
    }

    #[test]
    fn carry_receipts_preserve_approval_only_for_reproduced_clean_trees() -> Result<(), LandingError>
    {
        use crate::pr::landing::ports::Approval;
        use tempfile::tempdir;
        let sources = [ApprovalSource::Forge];
        let reviews = FakeReviews::default();
        for (
            kind,
            current_tree,
            expected,
            expected_path,
            receipt_exists,
            merge_base,
            diffs_match,
        ) in [
            (
                "clean_merge",
                "tree-approved-base",
                true,
                "",
                true,
                "base",
                true,
            ),
            (
                "clean_merge",
                "tree-approved-base",
                true,
                "",
                false,
                "base",
                true,
            ),
            (
                "clean_merge",
                "resolution-changed",
                false,
                "src/logic.rs",
                true,
                "base",
                true,
            ),
            (
                "format",
                "logic-changed",
                false,
                "src/logic.rs",
                true,
                "base",
                true,
            ),
            (
                "clean_merge",
                "tree-approved-unrelated",
                false,
                "src/logic.rs",
                true,
                "unrelated",
                true,
            ),
            (
                "clean_merge",
                "tree-approved-base",
                false,
                "src/logic.rs",
                true,
                "base",
                false,
            ),
        ] {
            let state = tempdir().map_err(|error| LandingError::Failed(error.to_string()))?;
            let current = format!("current-{kind}-{current_tree}");
            let receipt = super::super::receipt::ApprovalCarryReceipt {
                repository: "fake-repository".into(),
                number: 12,
                approved_head: "approved".into(),
                current_head: current.clone(),
                base_head: merge_base.into(),
                kind: if kind == "clean_merge" {
                    provenant_cli::domains::ApprovalCarry::CleanMerge
                } else {
                    provenant_cli::domains::ApprovalCarry::Format
                },
                format_source: (kind == "format").then(|| provenant_records::Source {
                    layer: provenant_records::Layer::Detected,
                    origin: Some("detected#verify.format".into()),
                }),
                extra: Default::default(),
            };
            if receipt_exists {
                super::super::receipt::write_approval_carry(state.path(), &receipt)?;
            }
            let mut forge = FakeForge::default();
            forge.approvals_at_head.insert(
                (12, "approved".into()),
                vec![Approval {
                    reference: "review-7".into(),
                    reviewer: "reviewer".into(),
                }],
            );
            let mut repo = FakeRepo::default();
            repo.parents
                .insert("approved".into(), vec!["fork-base".into()]);
            repo.parents.insert("base".into(), vec!["fork-base".into()]);
            repo.parents
                .insert(current.clone(), vec!["approved".into(), merge_base.into()]);
            repo.diffs.insert(
                ("fork-base".into(), "approved".into()),
                "approved patch".into(),
            );
            repo.diffs.insert(
                (merge_base.into(), current.clone()),
                if diffs_match {
                    "approved patch".into()
                } else {
                    "changed patch".into()
                },
            );
            repo.trees.insert(current.clone(), current_tree.into());
            repo.paths.insert(
                ("approved".into(), current.clone()),
                vec!["src/logic.rs".into()],
            );
            let warnings = std::cell::RefCell::new(Vec::new());
            let decision = Approvals::new(&sources, &reviews)
                .with_warnings(&warnings)
                .with_carry(
                    state.path(),
                    &[
                        provenant_cli::domains::ApprovalCarry::CleanMerge,
                        provenant_cli::domains::ApprovalCarry::Format,
                    ],
                )
                .at(&mut repo, "base")
                .decide(&mut forge, 12, &current, "writer")?;
            if expected {
                assert!(matches!(decision, Decision::Approved(_)));
                assert!(
                    super::super::receipt::read_approval_carry(
                        state.path(),
                        "fake-repository",
                        12,
                        &current,
                    )?
                    .is_some()
                );
                assert!(
                    warnings
                        .borrow()
                        .iter()
                        .any(|warning| warning.contains("carried independent approval"))
                );
            } else {
                let Decision::Refused(reason) = decision else {
                    return Err(LandingError::Failed(
                        "changed tree retained approval".into(),
                    ));
                };
                assert!(
                    reason.contains("approved head approved")
                        && reason.contains(&current)
                        && reason.contains(expected_path)
                );
                if kind == "format" {
                    assert!(
                        warnings
                            .borrow()
                            .iter()
                            .any(|warning| warning.contains("formatter"))
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn configured_formatter_carries_only_formatting_changes() -> Result<(), LandingError> {
        let root = tempfile::tempdir().map_err(|error| LandingError::Failed(error.to_string()))?;
        let project = root.path().join("project");
        let state = root.path().join("state");
        std::fs::create_dir_all(&project)
            .and_then(|()| std::fs::create_dir_all(&state))
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        let run_git = |args: &[&str]| -> Result<String, LandingError> {
            let git = provenant_os::git::git_executable()
                .and_then(|path| path.to_str().map(str::to_owned))
                .ok_or_else(|| LandingError::Failed("Git executable is unavailable".into()))?;
            let argv = std::iter::once(git.as_str())
                .chain(args.iter().copied())
                .collect::<Vec<_>>();
            let output =
                crate::pr::execute_for(&project, &argv, std::time::Duration::from_secs(60), false)
                    .map_err(|error| LandingError::Failed(error.to_string()))?;
            if output.termination != provenant_os::exec::Termination::Exit(0) {
                return Err(LandingError::Failed(
                    String::from_utf8_lossy(&output.stderr.bytes).into_owned(),
                ));
            }
            Ok(String::from_utf8_lossy(&output.stdout.bytes)
                .trim()
                .to_owned())
        };
        run_git(&["init", "-q", "--initial-branch=main"])?;
        run_git(&["config", "user.name", "Fixture"])?;
        run_git(&["config", "user.email", "fixture@example.invalid"])?;
        let workspace = project.join("workspace");
        std::fs::create_dir_all(&workspace)
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        std::fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname='format-fixture'\nversion='0.1.0'\nedition='2021'\n",
        )
        .map_err(|error| LandingError::Failed(error.to_string()))?;
        std::fs::create_dir_all(workspace.join("src"))
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        std::fs::write(workspace.join("src/lib.rs"), "pub fn value( ){let n=1;n}\n")
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        let mut ports = provenant_config::PortTable::builtin();
        ports.verify.workspace = std::path::PathBuf::from("workspace");
        ports.verify.format = Some(provenant_config::VerifyFormat::Command(
            provenant_config::TierCommand {
                stack: "rust".into(),
                cwd: ".".into(),
                argv: vec!["cargo".into(), "fmt".into(), "--all".into()],
            },
        ));
        ports
            .verify
            .tiers
            .get_mut("0")
            .ok_or_else(|| LandingError::Failed("built-in verify tier is missing".into()))?
            .commands = vec![provenant_config::TierCommand {
            stack: "rust".into(),
            cwd: ".".into(),
            argv: vec![
                "cargo".into(),
                "fmt".into(),
                "{packages}".into(),
                "--".into(),
                "--check".into(),
            ],
        }];
        let ports_dir = project.join(".provenant");
        std::fs::create_dir_all(&ports_dir)
            .and_then(|()| {
                std::fs::write(
                    ports_dir.join("ports.json"),
                    serde_json::to_vec(&ports).map_err(std::io::Error::other)?,
                )
            })
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        run_git(&[
            "add",
            "workspace/Cargo.toml",
            "workspace/src/lib.rs",
            ".provenant/ports.json",
        ])?;
        run_git(&["commit", "-qm", "approved"])?;
        let approved = run_git(&["rev-parse", "HEAD"])?;
        let cargo = std::env::var_os("CARGO")
            .and_then(|path| path.into_string().ok())
            .unwrap_or_else(|| "cargo".into());
        let formatted = crate::pr::execute_for(
            &workspace,
            &[&cargo, "fmt", "--all"],
            std::time::Duration::from_secs(300),
            false,
        )
        .map_err(|error| LandingError::Failed(error.to_string()))?;
        if formatted.termination != provenant_os::exec::Termination::Exit(0) {
            return Err(LandingError::Failed("fixture cargo fmt failed".into()));
        }
        run_git(&["add", "workspace/src/lib.rs"])?;
        run_git(&["commit", "-qm", "format"])?;
        let current = run_git(&["rev-parse", "HEAD"])?;
        let sources = [ApprovalSource::Forge];
        let reviews = FakeReviews::default();
        let mut forge = FakeForge::default();
        forge.approvals_at_head.insert(
            (77, approved.clone()),
            vec![crate::pr::landing::ports::Approval {
                reference: "format-review".into(),
                reviewer: "reviewer".into(),
            }],
        );
        let mut repo = FakeRepo {
            project_path: Some(project.clone()),
            ..Default::default()
        };
        repo.parents.insert(current.clone(), vec![approved.clone()]);
        let warnings = std::cell::RefCell::new(Vec::new());
        let decision = Approvals::new(&sources, &reviews)
            .with_warnings(&warnings)
            .with_carry(
                state.as_path(),
                &[provenant_cli::domains::ApprovalCarry::Format],
            )
            .at(&mut repo, "base")
            .decide(&mut forge, 77, &current, "author")?;
        assert!(matches!(decision, Decision::Approved(_)));
        assert!(
            warnings
                .borrow()
                .iter()
                .any(|warning| warning.contains("carried independent approval across format"))
        );
        let receipt = super::super::receipt::read_approval_carry(
            state.as_path(),
            "fake-repository",
            77,
            &current,
        )?
        .ok_or_else(|| LandingError::Failed("format carry wrote no receipt".into()))?;
        assert_eq!(
            receipt.format_source.as_ref().map(|source| source.layer),
            Some(provenant_records::Layer::Project)
        );
        assert_eq!(
            receipt
                .format_source
                .as_ref()
                .and_then(|source| source.origin.as_deref()),
            Some(".provenant/ports.json#verify.format")
        );

        std::fs::write(
            workspace.join("src/lib.rs"),
            "pub fn value() { let n = 1; n }\npub fn logic() -> bool { true }\n",
        )
        .map_err(|error| LandingError::Failed(error.to_string()))?;
        run_git(&["add", "workspace/src/lib.rs"])?;
        run_git(&["commit", "-qm", "logic"])?;
        let logic = run_git(&["rev-parse", "HEAD"])?;
        repo.parents.insert(logic.clone(), vec![current.clone()]);
        repo.paths.insert(
            (approved.clone(), logic.clone()),
            vec!["src/logic.rs".into()],
        );
        let warnings = std::cell::RefCell::new(Vec::new());
        let decision = Approvals::new(&sources, &reviews)
            .with_warnings(&warnings)
            .with_carry(
                state.as_path(),
                &[provenant_cli::domains::ApprovalCarry::Format],
            )
            .at(&mut repo, "base")
            .decide(&mut forge, 77, &logic, "author")?;
        let Decision::Refused(reason) = decision else {
            return Err(LandingError::Failed(
                "formatter carry retained a logic change".into(),
            ));
        };
        assert!(reason.contains(&approved) && reason.contains(&logic));
        assert!(
            warnings
                .borrow()
                .iter()
                .any(|warning| warning.contains("format approval carry unavailable"))
        );
        // An explicit `"none"` declaration turns the carry off, whatever the
        // detected default would have picked. Spec: docs/specs/state.md#every-setting-reports-its-layer
        ports.verify.format = Some(provenant_config::VerifyFormat::None);
        std::fs::write(
            ports_dir.join("ports.json"),
            serde_json::to_vec(&ports).map_err(|error| LandingError::Failed(error.to_string()))?,
        )
        .map_err(|error| LandingError::Failed(error.to_string()))?;
        let no_formatter_state =
            tempfile::tempdir().map_err(|error| LandingError::Failed(error.to_string()))?;
        let mut no_formatter_repo = FakeRepo {
            project_path: Some(project.clone()),
            ..Default::default()
        };
        no_formatter_repo
            .parents
            .insert(current.clone(), vec![approved.clone()]);
        let warnings = std::cell::RefCell::new(Vec::new());
        let decision = Approvals::new(&sources, &reviews)
            .with_warnings(&warnings)
            .with_carry(
                no_formatter_state.path(),
                &[provenant_cli::domains::ApprovalCarry::Format],
            )
            .at(&mut no_formatter_repo, "base")
            .decide(&mut forge, 77, &current, "author")?;
        assert!(matches!(decision, Decision::Refused(_)));
        assert!(
            warnings
                .borrow()
                .iter()
                .any(|warning| warning.contains("format approval carry is off"))
        );
        Ok(())
    }

    #[test]
    fn unrecognised_format_command_runs_exactly_as_declared() -> Result<(), LandingError> {
        // Spec: docs/specs/state.md#every-setting-reports-its-layer
        let root = tempfile::tempdir().map_err(|error| LandingError::Failed(error.to_string()))?;
        let project = root.path().join("project");
        let state = root.path().join("state");
        std::fs::create_dir_all(&project)
            .and_then(|()| std::fs::create_dir_all(&state))
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        let git = provenant_os::git::git_executable()
            .and_then(|path| path.to_str().map(str::to_owned))
            .ok_or_else(|| LandingError::Failed("Git executable is unavailable".into()))?;
        let run_git = |args: &[&str]| -> Result<String, LandingError> {
            let argv = std::iter::once(git.as_str())
                .chain(args.iter().copied())
                .collect::<Vec<_>>();
            let output =
                crate::pr::execute_for(&project, &argv, std::time::Duration::from_secs(60), false)
                    .map_err(|error| LandingError::Failed(error.to_string()))?;
            if output.termination != provenant_os::exec::Termination::Exit(0) {
                return Err(LandingError::Failed(
                    String::from_utf8_lossy(&output.stderr.bytes).into_owned(),
                ));
            }
            Ok(String::from_utf8_lossy(&output.stdout.bytes)
                .trim()
                .to_owned())
        };
        run_git(&["init", "-q", "--initial-branch=main"])?;
        run_git(&["config", "user.name", "Fixture"])?;
        run_git(&["config", "user.email", "fixture@example.invalid"])?;
        let workspace = project.join("workspace");
        std::fs::create_dir_all(workspace.join("src"))
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        std::fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname='custom-format-fixture'\nversion='0.1.0'\nedition='2021'\n",
        )
        .map_err(|error| LandingError::Failed(error.to_string()))?;
        std::fs::write(workspace.join("src/lib.rs"), "pub fn value( ){let n=1;n}\n")
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        // The declared command is `sh format.sh`, not a formatter name the old
        // guesser knew, yet it is the command the carry must run verbatim.
        std::fs::write(
            workspace.join("format.sh"),
            "#!/bin/sh\nexec \"${CARGO:-cargo}\" fmt --all\n",
        )
        .map_err(|error| LandingError::Failed(error.to_string()))?;
        let mut ports = provenant_config::PortTable::builtin();
        ports.verify.workspace = std::path::PathBuf::from("workspace");
        ports.verify.format = Some(provenant_config::VerifyFormat::Command(
            provenant_config::TierCommand {
                stack: "custom".into(),
                cwd: ".".into(),
                argv: vec!["sh".into(), "format.sh".into()],
            },
        ));
        let ports_dir = project.join(".provenant");
        std::fs::create_dir_all(&ports_dir)
            .and_then(|()| {
                std::fs::write(
                    ports_dir.join("ports.json"),
                    serde_json::to_vec(&ports).map_err(std::io::Error::other)?,
                )
            })
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        run_git(&[
            "add",
            "workspace/Cargo.toml",
            "workspace/src/lib.rs",
            "workspace/format.sh",
            ".provenant/ports.json",
        ])?;
        run_git(&["commit", "-qm", "approved"])?;
        let approved = run_git(&["rev-parse", "HEAD"])?;
        let formatted = crate::pr::execute_for(
            &workspace,
            &["sh", "format.sh"],
            std::time::Duration::from_secs(300),
            false,
        )
        .map_err(|error| LandingError::Failed(error.to_string()))?;
        if formatted.termination != provenant_os::exec::Termination::Exit(0) {
            return Err(LandingError::Failed(
                "fixture custom formatter failed".into(),
            ));
        }
        run_git(&["add", "workspace/src/lib.rs"])?;
        run_git(&["commit", "-qm", "format"])?;
        let current = run_git(&["rev-parse", "HEAD"])?;
        let sources = [ApprovalSource::Forge];
        let reviews = FakeReviews::default();
        let mut forge = FakeForge::default();
        forge.approvals_at_head.insert(
            (77, approved.clone()),
            vec![crate::pr::landing::ports::Approval {
                reference: "format-review".into(),
                reviewer: "reviewer".into(),
            }],
        );
        let mut repo = FakeRepo {
            project_path: Some(project.clone()),
            ..Default::default()
        };
        repo.parents.insert(current.clone(), vec![approved.clone()]);
        let warnings = std::cell::RefCell::new(Vec::new());
        let decision = Approvals::new(&sources, &reviews)
            .with_warnings(&warnings)
            .with_carry(
                state.as_path(),
                &[provenant_cli::domains::ApprovalCarry::Format],
            )
            .at(&mut repo, "base")
            .decide(&mut forge, 77, &current, "author")?;
        assert!(matches!(decision, Decision::Approved(_)));
        let receipt = super::super::receipt::read_approval_carry(
            state.as_path(),
            "fake-repository",
            77,
            &current,
        )?
        .ok_or_else(|| LandingError::Failed("custom formatter carry wrote no receipt".into()))?;
        let source = receipt.format_source.as_ref().ok_or_else(|| {
            LandingError::Failed("carry receipt did not name its format source".into())
        })?;
        assert_eq!(source.layer, provenant_records::Layer::Project);
        assert_eq!(
            source.origin.as_deref(),
            Some(".provenant/ports.json#verify.format")
        );
        assert!(
            warnings
                .borrow()
                .iter()
                .any(|warning| warning.contains("using format command from"))
        );
        Ok(())
    }

    #[test]
    fn detected_format_carry_names_detected_source_on_the_receipt() -> Result<(), LandingError> {
        // Spec: docs/specs/state.md#every-setting-reports-its-layer
        let root = tempfile::tempdir().map_err(|error| LandingError::Failed(error.to_string()))?;
        let project = root.path().join("project");
        let state = root.path().join("state");
        std::fs::create_dir_all(&project)
            .and_then(|()| std::fs::create_dir_all(&state))
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        let git = provenant_os::git::git_executable()
            .and_then(|path| path.to_str().map(str::to_owned))
            .ok_or_else(|| LandingError::Failed("Git executable is unavailable".into()))?;
        let run_git = |args: &[&str]| -> Result<String, LandingError> {
            let argv = std::iter::once(git.as_str())
                .chain(args.iter().copied())
                .collect::<Vec<_>>();
            let output =
                crate::pr::execute_for(&project, &argv, std::time::Duration::from_secs(60), false)
                    .map_err(|error| LandingError::Failed(error.to_string()))?;
            if output.termination != provenant_os::exec::Termination::Exit(0) {
                return Err(LandingError::Failed(
                    String::from_utf8_lossy(&output.stderr.bytes).into_owned(),
                ));
            }
            Ok(String::from_utf8_lossy(&output.stdout.bytes)
                .trim()
                .to_owned())
        };
        run_git(&["init", "-q", "--initial-branch=main"])?;
        run_git(&["config", "user.name", "Fixture"])?;
        run_git(&["config", "user.email", "fixture@example.invalid"])?;
        std::fs::create_dir_all(project.join("src"))
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname='detected-format-fixture'\nversion='0.1.0'\nedition='2021'\n",
        )
        .map_err(|error| LandingError::Failed(error.to_string()))?;
        std::fs::write(project.join("src/lib.rs"), "pub fn value( ){let n=1;n}\n")
            .map_err(|error| LandingError::Failed(error.to_string()))?;
        run_git(&["add", "Cargo.toml", "src/lib.rs"])?;
        run_git(&["commit", "-qm", "approved"])?;
        let approved = run_git(&["rev-parse", "HEAD"])?;
        let cargo = std::env::var_os("CARGO")
            .and_then(|path| path.into_string().ok())
            .unwrap_or_else(|| "cargo".into());
        let formatted = crate::pr::execute_for(
            &project,
            &[&cargo, "fmt", "--all"],
            std::time::Duration::from_secs(300),
            false,
        )
        .map_err(|error| LandingError::Failed(error.to_string()))?;
        if formatted.termination != provenant_os::exec::Termination::Exit(0) {
            return Err(LandingError::Failed("fixture cargo fmt failed".into()));
        }
        run_git(&["add", "src/lib.rs"])?;
        run_git(&["commit", "-qm", "format"])?;
        let current = run_git(&["rev-parse", "HEAD"])?;
        let sources = [ApprovalSource::Forge];
        let reviews = FakeReviews::default();
        let mut forge = FakeForge::default();
        forge.approvals_at_head.insert(
            (77, approved.clone()),
            vec![crate::pr::landing::ports::Approval {
                reference: "format-review".into(),
                reviewer: "reviewer".into(),
            }],
        );
        let mut repo = FakeRepo {
            project_path: Some(project.clone()),
            ..Default::default()
        };
        repo.parents.insert(current.clone(), vec![approved.clone()]);
        let decision = Approvals::new(&sources, &reviews)
            .with_carry(
                state.as_path(),
                &[provenant_cli::domains::ApprovalCarry::Format],
            )
            .at(&mut repo, "base")
            .decide(&mut forge, 77, &current, "author")?;
        assert!(matches!(decision, Decision::Approved(_)));
        let receipt = super::super::receipt::read_approval_carry(
            state.as_path(),
            "fake-repository",
            77,
            &current,
        )?
        .ok_or_else(|| LandingError::Failed("detected format carry wrote no receipt".into()))?;
        let source = receipt.format_source.as_ref().ok_or_else(|| {
            LandingError::Failed("carry receipt did not name its format source".into())
        })?;
        assert_eq!(source.layer, provenant_records::Layer::Detected);
        assert_eq!(source.origin.as_deref(), Some("detected#verify.format"));
        Ok(())
    }

    #[test]
    fn content_delta_refusal_names_approved_head_current_head_and_path() -> Result<(), LandingError>
    {
        use crate::pr::landing::ports::Approval;
        let sources = [ApprovalSource::Forge];
        let reviews = FakeReviews::default();
        let mut forge = FakeForge::default();
        forge.approvals_at_head.insert(
            (4, "approved-head".into()),
            vec![Approval {
                reference: "review-4".into(),
                reviewer: "independent".into(),
            }],
        );
        let mut repo = FakeRepo::default();
        repo.parents
            .insert("current-head".into(), vec!["approved-head".into()]);
        repo.paths.insert(
            ("approved-head".into(), "current-head".into()),
            vec!["src/logic.rs".into()],
        );
        let decision = Approvals::new(&sources, &reviews)
            .at(&mut repo, "base")
            .decide(&mut forge, 4, "current-head", "writer")?;
        let Decision::Refused(message) = decision else {
            return Err(LandingError::Failed(
                "content delta carried approval".into(),
            ));
        };
        assert!(
            message.contains("approved-head")
                && message.contains("current-head")
                && message.contains("src/logic.rs")
        );
        Ok(())
    }

    // Spec: docs/specs/cli.md#landing-adds-no-merge-authority
    #[test]
    fn unusable_graph_diagnostic_keeps_decision_correct() -> Result<(), LandingError> {
        use crate::pr::landing::ports::ReviewRecord;
        use provenant_records::workflow::ReviewVerdict;

        let graph = "graph-broken-review";
        let sources = [ApprovalSource::ProvenantReview];
        let mut forge = FakeForge::default();
        let mut repo = FakeRepo::default();
        let reviews = FakeReviews {
            records: BTreeMap::from([(
                1,
                vec![ReviewRecord {
                    reference: "review-attempt".into(),
                    reviewer: "independent-reviewer".into(),
                    head: "head".into(),
                    verdict: ReviewVerdict::Approve,
                    independent: true,
                }],
            )]),
            unusable: BTreeMap::from([(1, vec![format!("graph {graph}: bad checkpoint digest")])]),
            ..FakeReviews::default()
        };

        let warnings = std::cell::RefCell::new(Vec::new());
        let decision = Approvals::new(&sources, &reviews)
            .with_warnings(&warnings)
            .at(&mut repo, "base")
            .decide(&mut forge, 1, "head", "writer")?;
        assert!(
            warnings
                .borrow()
                .iter()
                .any(|warning| warning.contains(graph))
        );
        let Decision::Approved(approved) = decision else {
            return Err(LandingError::Failed(
                "valid approval was hidden by an unusable graph".into(),
            ));
        };
        assert_eq!(approved.reference, "review-attempt");
        assert_eq!(approved.evidence.len(), 1);

        let no_approval = FakeReviews {
            unusable: BTreeMap::from([(1, vec![format!("graph {graph}: bad checkpoint digest")])]),
            ..FakeReviews::default()
        };
        let decision = Approvals::new(&sources, &no_approval)
            .at(&mut repo, "base")
            .decide(&mut forge, 1, "head", "writer")?;
        let Decision::Refused(reason) = decision else {
            return Err(LandingError::Failed(
                "unusable graph was treated as an approval".into(),
            ));
        };
        assert!(reason.contains(graph), "{reason}");

        let unreadable = FakeReviews {
            failure: Some("graph enumeration denied".into()),
            ..FakeReviews::default()
        };
        let sources = [ApprovalSource::ProvenantReview, ApprovalSource::Forge];
        for has_approval in [true, false] {
            let mut forge = FakeForge::default();
            if has_approval {
                forge.approvals_at_head.insert(
                    (1, "head".into()),
                    vec![super::super::ports::Approval {
                        reference: "forge-review".into(),
                        reviewer: "independent-reviewer".into(),
                    }],
                );
            }
            let warnings = std::cell::RefCell::new(Vec::new());
            let decision = Approvals::new(&sources, &unreadable)
                .with_warnings(&warnings)
                .at(&mut repo, "base")
                .decide(&mut forge, 1, "head", "writer")?;
            assert_eq!(matches!(decision, Decision::Approved(_)), has_approval);
            assert!(
                warnings
                    .borrow()
                    .iter()
                    .any(|warning| warning.contains("graph enumeration denied"))
            );
            if let Decision::Refused(reason) = decision {
                assert!(reason.contains("graph enumeration denied"));
            }
        }
        Ok(())
    }

    #[test]
    fn owner_override_is_explicit_and_records_actor_and_reason() -> Result<(), LandingError> {
        let mut forge = FakeForge::default();
        let mut repo = FakeRepo::default();
        let reviews = FakeReviews::default();
        let exempt = ReviewExempt::none();
        let sources = [ApprovalSource::ProvenantReview, ApprovalSource::Forge];
        let approvals = Approvals::new(&sources, &reviews);
        assert!(matches!(
            approvals
                .at(&mut repo, "base")
                .decide(&mut forge, 1, "head", "writer")?,
            Decision::Refused(_)
        ));
        let decision = approvals
            .governed(ApprovalTier::Carry, &exempt, Some("owner accepts delta"))
            .at(&mut repo, "base")
            .decide(&mut forge, 1, "head", "writer")?;
        let Decision::Approved(approved) = decision else {
            return Err(LandingError::Failed(
                "explicit override did not approve".into(),
            ));
        };
        let accepted = approved
            .accepted
            .ok_or_else(|| LandingError::Failed("missing owner evidence".into()))?;
        assert_eq!(accepted.actor, "chair");
        assert_eq!(accepted.reason, "owner accepts delta");
        assert!(approved.evidence.is_empty());
        Ok(())
    }
}
