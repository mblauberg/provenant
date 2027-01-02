//! The GC worktree selection, shared by merged removal and declared output.
use super::*;
use provenant_config::{RemoteName, RetentionIssue};
use provenant_os::fs::{FileKind, PayloadTree, entry_names, temporary_name};
use provenant_records::custody::{
    LandedEvidence, LandingPredicate, LandingSource, RefEndpointIdentity, RemovalEvidence,
    RemovalOutcome, RemovalRecord, RemovalUncertainty, RetirementDecision, RetirementRecord,
    RetirementStep, RetirementStepState, Subject, SubjectKind,
};
use provenant_records::warning::{self, FORGE_CONTEXT_UNRESOLVED, Warning};
use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::path::Component;

use super::custody::{guard_destructive_worktree, live_writer_holder};

/// One budget covers every output candidate in a preview. Applied collection
/// continues to use the full proof before mutation.
pub(super) struct PreviewWalk {
    started: std::time::Instant,
    remaining: std::cell::Cell<usize>,
    enabled: bool,
}

impl PreviewWalk {
    #[allow(clippy::disallowed_methods)]
    fn new(enabled: bool) -> Self {
        Self {
            started: std::time::Instant::now(),
            remaining: std::cell::Cell::new(20_000),
            enabled,
        }
    }

    fn step(&self) -> Result<(), FsError> {
        if self.enabled {
            let remaining = self.remaining.get();
            if remaining == 0 || self.started.elapsed() >= std::time::Duration::from_millis(500) {
                return Err(FsError::EntryLimit { limit: 20_000 });
            }
            self.remaining.set(remaining - 1);
        }
        Ok(())
    }

    pub(super) fn newest(
        &self,
        directory: &Directory,
        depth: usize,
        repositories: bool,
    ) -> Result<i128, FsError> {
        self.step()?;
        if depth >= 64 {
            return Err(FsError::EntryLimit { limit: 64 });
        }
        if repositories && contains_repository(directory)? {
            return Err(FsError::RaceRefused {
                name: ".git".into(),
            });
        }
        let mut newest = directory.metadata()?.modified_ns;
        for name in entry_names(directory, if self.enabled { 20_000 } else { 100_000 })? {
            self.step()?;
            if name == ".git" {
                continue;
            }
            let metadata = directory.metadata_at(&name, false)?;
            newest = newest.max(metadata.modified_ns);
            if metadata.kind == FileKind::Directory {
                newest = newest.max(self.newest(
                    &directory.open_verified_directory(&name)?,
                    depth + 1,
                    repositories,
                )?);
            }
        }
        Ok(newest)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollectionMode {
    Outputs,
    Worktrees,
    /// Landing cleanup removes declared output and retires under one writer lease.
    LandingCleanup,
}

#[derive(Clone, Copy)]
pub struct WorktreeGcPolicy<'a> {
    pub upstream: Option<GitOid>,
    pub mode: CollectionMode,
    pub proof: Option<&'a provenant_records::custody::LandedEvidence>,
    pub upstream_reference: Option<&'a str>,
    pub terminal: &'a dyn Fn(&Path) -> bool,
    pub no_live_lanes: &'a dyn Fn(&Path) -> bool,
    pub regenerable: &'a [String],
    pub keep: &'a [String],
    pub written_before_ns: i128,
    pub dry_run: bool,
    pub include_foreign: bool,
    /// The sole durable retirement writer.
    pub retirement_port: Option<&'a dyn RetirementPort>,
    /// Current custody, forge, and integration observations used to decide.
    pub retirement_feeds: Option<&'a dyn RetirementFeeds>,
    pub integration_patterns: &'a [String],
    pub excluded_paths: &'a [String],
}

impl WorktreeGcPolicy<'_> {
    /// The output policy that removal applies again under its final lease.
    pub(super) fn settings(&self) -> provenant_config::ProjectGcSettings {
        provenant_config::ProjectGcSettings {
            regenerable: self.regenerable.to_vec(),
            keep: self.keep.to_vec(),
            keep_paths: self.excluded_paths.to_vec(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForgeObservation {
    Absent,
    Open {
        base: String,
    },
    Closed {
        head: GitOid,
    },
    Merged {
        pr: String,
        head: GitOid,
        merge_commit: Option<GitOid>,
    },
    Unknown(String),
}
/// Live application feeds used to decide whether a worktree may be retired.
/// Durable state and step outcomes are exclusively owned by `RetirementPort`.
pub trait RetirementFeeds {
    fn authority(&self) -> Result<provenant_core::ActorId, String>;
    fn custody(&self, lane: &WorktreeInfo) -> Result<(), String>;
    fn forge(&self, branch: &GitRefName) -> ForgeObservation;
    fn fresh_forge(&self, branch: &GitRefName) -> ForgeObservation;
    fn integration_bases(&self) -> Vec<(String, GitOid)>;
    fn remote_guard(
        &self,
        context: &WorktreeContext<'_>,
        branch: &str,
        tip: GitOid,
        min_days: u64,
    ) -> Result<(), String>;
}

#[derive(Debug, Serialize)]
pub struct CandidateReport {
    pub path: PathBuf,
    pub class: &'static str,
    pub action: &'static str,
    pub tip: GitOid,
    /// Allocated size when the bounded walk finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    pub detail: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct WorktreeGcReport {
    pub dry_run: bool,
    pub worktrees: RemoveOutcome,
    pub output: Vec<OutputEntry>,
    /// Declared ignored output in worktrees without a terminal lane.
    pub idle_output: Vec<OutputEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_error: Option<String>,
    /// One outcome per ref the ledger records as created: removed once
    /// landed with an unchanged recorded tip, otherwise retained with its reason.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<super::ArtefactOutcome>,
    /// Records are lifted to the enclosing GC output alongside ref outcomes.
    #[serde(skip)]
    pub removals: Vec<RemovalRecord>,
    pub candidates: Vec<CandidateReport>,
    pub first_foreign_preview: bool,
    pub bytes: u64,
    pub caches: Vec<crate::cache::CacheGcEntry>,
    pub byte_errors: Vec<RetentionIssue>,
    pub cache_errors: Vec<RetentionIssue>,
    /// In-memory restart point when the caller's sweep deadline expires.
    #[serde(skip)]
    pub interrupted_at: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct OutputEntry {
    pub bytes: u64,
    pub path: PathBuf,
    pub removed: bool,
    pub reason: String,
}

/// Where GC keeps a lapsed holder's uncommitted files before removing its
/// worktree. Keyed by attempt so a later handoff can find them again.
pub fn retained_uncommitted_dir(state_root: &Path, attempt: provenant_core::AttemptId) -> PathBuf {
    state_root.join("retained").join(attempt.to_string())
}

/// A holder whose attempt is terminal (or unreachable past its grace) is
/// lapsed: no destruction guard fires, and its uncommitted files are retained.
/// A live holder resolves to `None` here so the guard can refuse instead.
pub(crate) fn retention_holder(
    context: &WorktreeContext<'_>,
    path: &Path,
) -> Option<provenant_core::AttemptId> {
    lapsed_holder(
        live_writer_holder(context, path),
        writer_holder(context.project_state, path),
    )
}

/// Pure core of [`retention_holder`]: only a recorded holder that is not a
/// live lease keeps its uncommitted files.
fn lapsed_holder(
    live: Option<(Option<provenant_core::AttemptId>, bool)>,
    recorded: Option<provenant_core::AttemptId>,
) -> Option<provenant_core::AttemptId> {
    live.is_none().then_some(recorded).flatten()
}

/// Copy a lapsed holder's uncommitted working files into the retained store,
/// then clear them from the tree so removal sees a clean worktree. Nothing is
/// followed outside the worktree: a non-regular path is left in place, which
/// keeps the tree dirty and therefore keeps it from being removed.
pub(crate) fn retain_lapsed_uncommitted(
    context: &WorktreeContext<'_>,
    verified: &VerifiedWorktree,
    holder: provenant_core::AttemptId,
    cancel: &CancelToken,
) -> Result<usize, WorktreeError> {
    let outcome = run_git(
        context,
        verified.repo(),
        GitRead::StatusIncludingIgnored,
        cancel,
    )?;
    if exit_code(&outcome)? != 0 {
        return Err(WorktreeError::InvalidOutput);
    }
    let records =
        parse_porcelain_v2_z(&outcome.stdout.bytes).map_err(|_| WorktreeError::InvalidOutput)?;
    let mut relative_paths: Vec<PathBuf> = Vec::new();
    for record in records
        .iter()
        .filter(|record| record.kind != StatusKind::Ignored)
    {
        for bytes in std::iter::once(&record.path).chain(record.original_path.iter()) {
            let relative = Path::new(OsStr::from_bytes(bytes));
            if relative.as_os_str().is_empty()
                || relative
                    .components()
                    .any(|component| !matches!(component, Component::Normal(_)))
            {
                return Err(WorktreeError::InvalidRequest);
            }
            relative_paths.push(relative.to_path_buf());
        }
    }
    if relative_paths.is_empty() {
        return Ok(0);
    }
    let root = retained_uncommitted_dir(&context.host_state()?, holder);
    std::fs::create_dir_all(&root).map_err(|_| WorktreeError::InvalidOutput)?;
    let worktree = verified.path();
    let mut retained = Vec::new();
    for relative in relative_paths {
        let source = worktree.join(&relative);
        // Never retain a link target: only a regular file's own bytes move.
        let Ok(metadata) = std::fs::symlink_metadata(&source) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let destination = root.join(&relative);
        if let Some(parent) = destination.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            continue;
        }
        if std::fs::copy(&source, &destination).is_err() {
            continue;
        }
        if std::fs::remove_file(&source).is_err() {
            // A copied file that cannot be cleared leaves the tree dirty, and
            // the ordinary cleanliness verdict then retains the worktree.
            continue;
        }
        retained.push(relative);
    }
    if retained.is_empty() {
        return Ok(0);
    }
    let manifest = serde_json::json!({
        "holder": holder.to_string(),
        "paths": retained
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
    });
    if let Ok(bytes) = serde_json::to_vec(&manifest) {
        let _ = std::fs::write(root.join("retained.json"), bytes);
    }
    Ok(retained.len())
}

/// The explicit gc-side destruction fence. The lifecycle removal path holds
/// the final guard under the worktree lease; this one makes the gc decision
/// visible before retirement begins, in both worktree and landing cleanup.
pub(crate) fn guard_gc_removal(
    context: &WorktreeContext<'_>,
    path: &Path,
) -> Result<(), WorktreeError> {
    if let Some((holder, live)) = live_writer_holder(context, path) {
        let subject = Subject {
            kind: SubjectKind::Worktree,
            id: path.to_string_lossy().into_owned(),
        };
        guard_destructive_worktree("worktree remove", &subject, live, holder)?;
    }
    Ok(())
}

pub fn branch_candidate(
    context: &WorktreeContext<'_>,
    reference: &GitRefName,
    tip: GitOid,
) -> WorktreeInfo {
    WorktreeInfo {
        warnings: Vec::new(),
        path: context
            .layout
            .project()
            .unwrap_or(context.layout.root())
            .into(),
        branch: Some(reference.as_str().into()),
        head: tip,
        dirty: WorktreeCondition::Clean,
        owner: Ok(None),
        primary: true,
        reused: false,
        occupancy: Occupancy::Available,
        lane: None,
        attempt: None,
        base: None,
    }
}

/// The typed cause of a fail-closed forge-context resolution. A refusal keeps
/// the remotes or branches it saw so the warning can name a concrete repair;
/// unreadable metadata is kept as its own cause rather than collapsed into a
/// refusal.
///
/// Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
#[derive(Debug)]
pub enum ForgeContextFailure {
    /// Context resolution refused: lists the remotes or branches seen.
    Refusal(provenant_config::ForgeContextError),
    /// The layout, host state or port table needed to resolve was unreadable.
    Unavailable(String),
}

impl fmt::Display for ForgeContextFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refusal(error) => write!(f, "{error}"),
            Self::Unavailable(message) => f.write_str(message),
        }
    }
}

impl ForgeContextFailure {
    /// One command or edit that clears this cause. A missing default branch can
    /// be repaired either by declaring `git.default_branch` or by naming the
    /// resolved remote's HEAD; a missing remote must be declared with
    /// `git.remote` before either applies.
    ///
    /// Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    pub fn repair(&self) -> String {
        let declaration = "in .provenant/ports.json (or the host ports)";
        match self {
            Self::Refusal(provenant_config::ForgeContextError::NoDefaultBranch {
                remote, ..
            }) => format!(
                "run `git remote set-head {remote} --auto` for the reported remote, \
                 or declare `git.default_branch` {declaration}; then rerun `provenant gc`"
            ),
            Self::Refusal(
                provenant_config::ForgeContextError::NoRemote { .. }
                | provenant_config::ForgeContextError::InvalidRemote { .. },
            ) => format!("declare a valid `git.remote` {declaration}, then rerun `provenant gc`"),
            Self::Refusal(provenant_config::ForgeContextError::Io { .. })
            | Self::Unavailable(_) => format!(
                "make the checkout's Git metadata and port table readable {declaration}, \
                 then rerun `provenant gc`"
            ),
        }
    }
}

/// The local branches one GC pass must never select for retirement: every
/// protected branch (the default branch among them) from the one resolved forge
/// context, the branch named by the fetched upstream, and every branch a
/// worktree has checked out. One filter serves both the ref ledger's records
/// and the untracked-local observation.
///
/// Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
#[derive(Clone, Debug, Default)]
pub struct LocalRetirementScope {
    /// Protected branch names. No GC path may retire these, whether they are
    /// local branches, remote ledger records or linked-worktree checkouts.
    defaults: BTreeSet<String>,
    /// Branches a worktree has checked out. Ledger candidates for these are
    /// retained; a linked worktree's own branch lives here too, so worktree
    /// retirement consults `is_default` instead of `permits`.
    checked_out: BTreeSet<String>,
    /// The forge context could not be resolved. Without the one authoritative
    /// remote/default/protected set no branch may be retired: an unresolved
    /// default would otherwise let a landed main become a retirement candidate.
    unresolved: bool,
}

impl LocalRetirementScope {
    /// Build the exclusions from an inventory the caller already read. A
    /// preview consults the same snapshot it reports instead of re-reading.
    fn from_inventory(
        context: &WorktreeContext<'_>,
        upstream: Option<&LandingTarget>,
        inventory: &[GitWorktree],
        _cancel: &CancelToken,
    ) -> Result<Self, WorktreeError> {
        let mut defaults = BTreeSet::new();
        if let Some(reference) = upstream.and_then(|target| target.reference.as_ref())
            && let Some(local) = local_branch_name(reference.as_str())
        {
            defaults.insert(local);
        }
        let mut checked_out = BTreeSet::new();
        for entry in inventory {
            if entry.prunable {
                continue;
            }
            if let Some(branch) = entry.branch.as_ref() {
                checked_out.insert(Self::head_ref(branch.as_str()));
            }
        }
        let forge = match forge_context(context) {
            Ok(forge) => forge,
            Err(cause) => {
                let repair = cause.repair();
                warning::warn(
                    Warning::new(
                        FORGE_CONTEXT_UNRESOLVED,
                        format!("forge context unavailable ({cause}); no branch will be retired"),
                        provenant_records::warning::detected_source(FORGE_CONTEXT_UNRESOLVED),
                    )
                    .next_step(provenant_records::command_result::NextStep::condition(
                        repair,
                    ))
                    .once_per_change(),
                );
                return Ok(Self {
                    defaults,
                    checked_out,
                    unresolved: true,
                });
            }
        };
        // The one context supplies the remote, default branch and protected
        // set. `is_protected` includes the default branch, so every branch it
        // names is excluded on every retirement path.
        defaults.insert(Self::head_ref(&forge.default_branch.value));
        for branch in &forge.protected.value {
            if forge.is_protected(branch) {
                defaults.insert(Self::head_ref(branch));
            }
        }
        Ok(Self {
            defaults,
            checked_out,
            unresolved: false,
        })
    }

    /// Normalise a short, local or remote-tracking branch name to the local
    /// `refs/heads/` form the ledger and worktree inventory both use.
    fn head_ref(name: &str) -> String {
        const HEADS: &str = "refs/heads/";
        if let Some(rest) = name.strip_prefix(HEADS) {
            format!("{HEADS}{rest}")
        } else if let Some(rest) = name.strip_prefix("refs/remotes/") {
            let branch = rest.split_once('/').map_or(rest, |(_, branch)| branch);
            format!("{HEADS}{branch}")
        } else {
            format!("{HEADS}{name}")
        }
    }

    /// Whether this ref may be selected as a ledger retirement candidate. An
    /// unresolved context permits nothing.
    pub fn permits(&self, reference: &GitRefName) -> bool {
        if self.unresolved {
            return false;
        }
        let name = Self::head_ref(reference.as_str());
        !self.defaults.contains(&name) && !self.checked_out.contains(&name)
    }

    /// Whether this ref names a protected branch. A linked worktree checked out
    /// on such a branch is never retired, even though its branch is also in
    /// `checked_out`.
    pub fn is_default(&self, reference: &GitRefName) -> bool {
        self.defaults.contains(&Self::head_ref(reference.as_str()))
    }

    /// Whether resolution failed, in which case no branch may be retired.
    pub fn unresolved(&self) -> bool {
        self.unresolved
    }
}

/// The one forge context for a worktree command, resolved from the full port
/// table (host declarations and project declarations together). A failure is
/// returned with its cause so callers can warn and fail closed instead of
/// guessing a remote or a default branch.
pub fn forge_context(
    context: &WorktreeContext<'_>,
) -> Result<provenant_config::ForgeContext, ForgeContextFailure> {
    let state = context
        .host_state()
        .map_err(|error| ForgeContextFailure::Unavailable(error.to_string()))?;
    let ports = provenant_config::PortTable::read_for(context.layout.project(), &state)
        .map_err(|error| ForgeContextFailure::Unavailable(error.to_string()))?;
    // A bound bare repository has no checkout; its layout root is the common
    // Git directory, which holds the remote and its HEAD.
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    let git = match context.layout.project() {
        Some(project) => provenant_config::ForgeGit::new(project),
        None => provenant_config::ForgeGit::bare(context.layout.root()),
    }
    .map_err(ForgeContextFailure::Refusal)?;
    provenant_config::resolve_in(&git, &ports).map_err(ForgeContextFailure::Refusal)
}

/// The one remote for a worktree command. No checkout is assumed to call its
/// remote `origin`: an absent remote is an absence, not a guessed identity, and
/// an ambiguous remote stays a refusal that names what was seen.
/// Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
pub fn forge_remote(context: &WorktreeContext<'_>) -> Result<Option<RemoteName>, WorktreeError> {
    // A bound bare repository has no primary checkout by design. Its layout is
    // host-only, so there is no checkout whose remote could supply a default
    // creation base; absence is not a failed layout. Local HEAD remains the
    // default base for such a project.
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    let Some(project) = context.layout.project() else {
        return Ok(None);
    };
    let state = context.host_state()?;
    let ports = provenant_config::PortTable::read_for(Some(project), &state)
        .map_err(WorktreeError::PortConfiguration)?;
    let policy = provenant_config::operation_policy(&state, project, &ports);
    let config = provenant_config::ForgeConfig::new(&ports, (*policy).clone());
    let git = provenant_config::ForgeGit::new(project)
        .map_err(|error| WorktreeError::PortConfiguration(std::io::Error::other(error)))?;
    match provenant_config::ForgeContext::remote_if_any(&config, &git) {
        Ok(remote) => Ok(remote),
        Err(error) => Err(WorktreeError::PortConfiguration(std::io::Error::other(
            error,
        ))),
    }
}

/// Read the exclusions a retirement candidate set must respect.
pub fn local_retirement_scope(
    context: &WorktreeContext<'_>,
    upstream: Option<&LandingTarget>,
    cancel: &CancelToken,
) -> Result<LocalRetirementScope, WorktreeError> {
    let inventory = context.facts.fresh_inventory(context, cancel)?;
    LocalRetirementScope::from_inventory(context, upstream, &inventory, cancel)
}

/// Map a full branch or remote-tracking ref name to its local branch ref.
/// Takes the raw name because remote-tracking refs are not valid branch refs.
fn local_branch_name(name: &str) -> Option<String> {
    if let Some(branch) = name.strip_prefix("refs/heads/") {
        return Some(format!("refs/heads/{branch}"));
    }
    let tracking = name.strip_prefix("refs/remotes/")?;
    let (_, branch) = tracking.split_once('/')?;
    Some(format!("refs/heads/{branch}"))
}

fn kept_landing_record(
    project: provenant_core::ProjectId,
    lane: &WorktreeInfo,
    cause: RemovalUncertainty,
) -> RemovalRecord {
    RemovalRecord {
        project,
        subject: Subject::new(SubjectKind::Path, lane.path.to_string_lossy()),
        tip: lane.head,
        outcome: RemovalOutcome::Kept { cause },
    }
}

fn canonical_worktree_subject(verified: &VerifiedWorktree) -> Result<Subject, WorktreeError> {
    super::acquire_worktree_subject(verified.repo())
}

fn pending_retirement_for_candidate(
    port: &dyn RetirementPort,
    project: provenant_core::ProjectId,
    worktree: &Subject,
    reference: &provenant_records::custody::RefOwnership,
    expected_tip: GitOid,
    decision: &RetirementDecision,
) -> Result<Option<RetirementRecord>, WorktreeError> {
    let reference_subject = reference
        .custody_subject()
        .map_err(|_| WorktreeError::InvalidRequest)?;
    let mut found: Option<RetirementRecord> = None;
    for subject in [worktree, &reference_subject] {
        let Some(record) = port.retirement_for_subject(project, subject)? else {
            continue;
        };
        if record.project != project
            || record.expected_tip != expected_tip
            || !record.related_subjects.contains(worktree)
            || !record.owns_subject(worktree)
            || !record
                .reference
                .matches_ownership(reference)
                .map_err(|_| WorktreeError::InvalidRequest)?
            || !record.decision.permits_replay(decision)
            || !decision.valid_for(&record.related_subjects, expected_tip)
            || !record
                .decision
                .valid_for(&record.related_subjects, expected_tip)
            || !record.valid_evidence()
        {
            return Err(WorktreeError::IdentityChanged);
        }
        if found
            .as_ref()
            .is_some_and(|previous| previous.id != record.id)
        {
            return Err(WorktreeError::IdentityChanged);
        }
        found = Some(record);
    }
    Ok(found)
}

fn refuse_unqualified_pending_retirement(
    port: &dyn RetirementPort,
    project: provenant_core::ProjectId,
    worktree: &Subject,
) -> Result<(), WorktreeError> {
    if port.retirement_for_subject(project, worktree)?.is_some() {
        return Err(WorktreeError::IdentityChanged);
    }
    Ok(())
}

fn validate_forge_head(
    feeds: Option<&dyn RetirementFeeds>,
    branch: &GitRefName,
    evidence: &LandedEvidence,
) -> Result<(), WorktreeError> {
    // Git-backed proof is revalidated against retained refs and does not
    // depend on a forge feed. Only a merge without a commit needs that feed.
    if !matches!(
        &evidence.source,
        LandingSource::ForgeMerged {
            merge_commit: None,
            ..
        }
    ) {
        return Ok(());
    }
    let feeds = feeds.ok_or(WorktreeError::RegistrationUnconfirmed)?;
    validate_forge_observation(feeds.forge(branch), evidence)
}

fn validate_forge_observation(
    observation: ForgeObservation,
    evidence: &LandedEvidence,
) -> Result<(), WorktreeError> {
    let LandingSource::ForgeMerged {
        pr,
        head,
        merge_commit: None,
    } = &evidence.source
    else {
        return Ok(());
    };
    match observation {
        ForgeObservation::Merged {
            pr: current_pr,
            head: current_head,
            ..
        } if current_pr.as_str() == pr.as_str() && current_head == *head => Ok(()),
        _ => Err(WorktreeError::IdentityChanged),
    }
}

fn refresh_owned_reference(
    context: &WorktreeContext<'_>,
    verified: &VerifiedWorktree,
    lane: &WorktreeInfo,
    branch: &GitRefName,
    reference: &provenant_records::custody::RefOwnership,
) -> Result<(), WorktreeError> {
    let expected = lane
        .owner
        .as_ref()
        .map_err(|_| WorktreeError::UnknownWriter)?;
    let current = load_owner(verified)?;
    if &current != expected {
        return Err(WorktreeError::IdentityChanged);
    }
    let Some(owner) = current else {
        return Ok(());
    };
    if owner.branch != branch.short_name() {
        return Err(WorktreeError::IdentityChanged);
    }
    if owner.reference.as_ref() != Some(reference) {
        super::refresh_owner_reference_while_held(context, verified, &owner, reference.clone())?;
    }
    Ok(())
}

fn retirement_reference(
    context: &WorktreeContext<'_>,
    port: &dyn RetirementPort,
    lane: &WorktreeInfo,
    verified: &VerifiedWorktree,
    decision: &RetirementDecision,
    cancel: &CancelToken,
) -> Result<provenant_records::custody::RefOwnership, WorktreeError> {
    let project = context.binding.project_id();
    let ledger = RefLedger::for_context(context)?;
    let worktree = canonical_worktree_subject(verified)?;
    let branch = lane
        .branch
        .as_deref()
        .map(GitRefName::new)
        .transpose()
        .map_err(|_| WorktreeError::InvalidOutput)?;
    if let Some(branch) = branch {
        if context
            .facts
            .resolve_commit(context, branch.clone(), cancel)?
            != lane.head
        {
            return Err(WorktreeError::IdentityChanged);
        }
        let owner = lane
            .owner
            .as_ref()
            .map_err(|_| WorktreeError::UnknownWriter)?
            .as_ref();
        if owner.is_some_and(|owner| owner.branch != branch.short_name()) {
            return Err(WorktreeError::IdentityChanged);
        }
        let existing = ledger.load(&RefEndpoint::Local, &branch)?;
        let owner_reference =
            owner
                .and_then(|owner| owner.reference.as_ref())
                .filter(|reference| {
                    reference.repository == project
                        && reference.endpoint == RefEndpoint::Local
                        && reference.reference == branch.as_str()
                });
        let prior = existing
            .as_ref()
            .map(|record| record.ownership())
            .or_else(|| owner_reference.cloned());
        if prior.is_none() {
            refuse_unqualified_pending_retirement(port, project, &worktree)?;
        }
        if let Some(prior) = &prior
            && let Some(pending) = pending_retirement_for_candidate(
                port, project, &worktree, prior, lane.head, decision,
            )?
        {
            let record = existing
                .as_ref()
                .filter(|record| record.tip == lane.head)
                .ok_or(WorktreeError::IdentityChanged)?;
            if !pending
                .reference
                .matches_ownership(&record.ownership())
                .map_err(|_| WorktreeError::InvalidRequest)?
                || pending.expected_tip != record.tip
            {
                return Err(WorktreeError::IdentityChanged);
            }
            refresh_owned_reference(context, verified, lane, &branch, &record.ownership())?;
            return Ok(record.ownership());
        }

        let record = match existing {
            Some(record) if record.tip == lane.head => record,
            _ => ledger.observe_local_branch(&branch, lane.head, context.clock, cancel)?,
        };
        let reference = record.ownership();
        if pending_retirement_for_candidate(
            port, project, &worktree, &reference, lane.head, decision,
        )?
        .is_some()
        {
            return Err(WorktreeError::IdentityChanged);
        }
        refresh_owned_reference(context, verified, lane, &branch, &reference)?;
        Ok(reference)
    } else {
        let canonical = canonicalize(verified.path())?;
        let existing = ledger.load_worktree_head(&canonical)?;
        if existing.is_none() {
            refuse_unqualified_pending_retirement(port, project, &worktree)?;
        }
        if let Some(record) = &existing
            && let Some(pending) = pending_retirement_for_candidate(
                port,
                project,
                &worktree,
                &record.ownership(),
                lane.head,
                decision,
            )?
        {
            if record.tip != lane.head
                || !pending
                    .reference
                    .matches_ownership(&record.ownership())
                    .map_err(|_| WorktreeError::InvalidRequest)?
            {
                return Err(WorktreeError::IdentityChanged);
            }
            return Ok(record.ownership());
        }
        let record = match existing {
            Some(record) if record.tip == lane.head => record,
            _ => ledger.record_worktree_head(&canonical, lane.head, context.clock, cancel)?,
        };
        if pending_retirement_for_candidate(
            port,
            project,
            &worktree,
            &record.ownership(),
            lane.head,
            decision,
        )?
        .is_some()
        {
            return Err(WorktreeError::IdentityChanged);
        }
        Ok(record.ownership())
    }
}

/// Begin the one stored retirement lifecycle for a worktree and prepare its
/// destructive step. The caller holds repository and writer custody while this
/// observes the current ref generation and refreshes any owner link.
pub(super) fn begin_worktree_retirement(
    context: &WorktreeContext<'_>,
    port: &dyn RetirementPort,
    lane: &WorktreeInfo,
    verified: &VerifiedWorktree,
    decision: RetirementDecision,
    cancel: &CancelToken,
) -> Result<RetirementRecord, WorktreeError> {
    let worktree = canonical_worktree_subject(verified)?;
    if !decision.valid_for(std::slice::from_ref(&worktree), lane.head) {
        return Err(WorktreeError::InvalidRequest);
    }
    let reference = retirement_reference(context, port, lane, verified, &decision, cancel)?;
    begin_retirement_step(
        context,
        port,
        reference,
        lane.head,
        vec![worktree.clone()],
        decision,
        RetirementStep::Worktree { subject: worktree },
    )
}

pub(super) fn begin_reference_retirement(
    context: &WorktreeContext<'_>,
    port: &dyn RetirementPort,
    branch: &GitRefName,
    tip: GitOid,
    decision: RetirementDecision,
    cancel: &CancelToken,
) -> Result<RetirementRecord, WorktreeError> {
    if context
        .facts
        .resolve_commit(context, branch.clone(), cancel)?
        != tip
    {
        return Err(WorktreeError::IdentityChanged);
    }
    if !decision.valid_for(&[], tip) {
        return Err(WorktreeError::InvalidRequest);
    }
    let project = context.binding.project_id();
    let ledger = RefLedger::for_context(context)?;
    let existing = ledger.load(&RefEndpoint::Local, branch)?;
    if existing.is_none()
        && port.pending_retirements(project)?.iter().any(|record| {
            record.project == project
                && record.reference.identity.endpoint == RefEndpointIdentity::Local
                && record.reference.identity.reference == branch.as_str()
        })
    {
        return Err(WorktreeError::IdentityChanged);
    }
    if let Some(previous) = &existing {
        let ownership = previous.ownership();
        let subject = ownership
            .custody_subject()
            .map_err(|_| WorktreeError::InvalidRequest)?;
        if let Some(record) = port.retirement_for_subject(project, &subject)? {
            if record.project != project
                || record.expected_tip != tip
                || !record.related_subjects.is_empty()
                || !record.owns_subject(&subject)
                || !record
                    .reference
                    .matches_ownership(&ownership)
                    .map_err(|_| WorktreeError::InvalidRequest)?
                || !record.decision.permits_replay(&decision)
                || !record.decision.valid_for(&record.related_subjects, tip)
                || !record.valid_evidence()
                || previous.tip != tip
            {
                return Err(WorktreeError::IdentityChanged);
            }
            return begin_retirement_step(
                context,
                port,
                ownership,
                tip,
                Vec::new(),
                decision,
                RetirementStep::Reference,
            );
        }
    }
    let record = match existing {
        Some(record) if record.tip == tip => record,
        _ => ledger.observe_local_branch(branch, tip, context.clock, cancel)?,
    };
    let reference = record.ownership();
    let subject = reference
        .custody_subject()
        .map_err(|_| WorktreeError::InvalidRequest)?;
    if port.retirement_for_subject(project, &subject)?.is_some() {
        return Err(WorktreeError::IdentityChanged);
    }
    begin_retirement_step(
        context,
        port,
        reference,
        tip,
        Vec::new(),
        decision,
        RetirementStep::Reference,
    )
}

fn begin_retirement_step(
    context: &WorktreeContext<'_>,
    port: &dyn RetirementPort,
    reference: provenant_records::custody::RefOwnership,
    expected_tip: GitOid,
    related_subjects: Vec<Subject>,
    decision: RetirementDecision,
    step: RetirementStep,
) -> Result<RetirementRecord, WorktreeError> {
    let record = port
        .begin_retirement(RetirementIntent {
            project: context.binding.project_id(),
            related_subjects: related_subjects.clone(),
            reference: reference.clone(),
            expected_tip,
            decision: decision.clone(),
        })?
        .ok_or(WorktreeError::RegistrationUnconfirmed)?;
    if record.project != context.binding.project_id()
        || record.expected_tip != expected_tip
        || record.related_subjects != related_subjects
        || !record.decision.permits_replay(&decision)
        || !decision.valid_for(&record.related_subjects, expected_tip)
        || !record
            .reference
            .matches_ownership(&reference)
            .map_err(|_| WorktreeError::InvalidRequest)?
        || !record.valid_evidence()
    {
        return Err(WorktreeError::IdentityChanged);
    }
    if record.outcomes.iter().any(|outcome| {
        outcome.step == step && matches!(&outcome.state, RetirementStepState::Completed { .. })
    }) {
        return Err(WorktreeError::RegistrationUnconfirmed);
    }
    prepare_retirement_step(port, &record, step)
}

pub(super) fn finish_worktree_retirement(
    port: &dyn RetirementPort,
    record: &RetirementRecord,
    path: &Path,
    completion: RemovalEvidence,
) -> Result<RetirementRecord, WorktreeError> {
    let subject = record
        .related_subjects
        .iter()
        .find(|subject| subject.kind == SubjectKind::Worktree)
        .filter(|subject| subject.worktree_path().as_deref() == Some(path))
        .cloned()
        .ok_or(WorktreeError::IdentityChanged)?;
    let step = RetirementStep::Worktree { subject };
    if !record.accepts_completion_evidence(&step, &completion) {
        return Err(WorktreeError::InvalidRequest);
    }
    update_retirement_step(
        port,
        record,
        step,
        RetirementStepState::Completed {
            evidence: completion,
        },
    )
}

pub(super) fn fail_worktree_retirement(
    port: &dyn RetirementPort,
    record: &RetirementRecord,
    path: &Path,
    reason: String,
) -> Result<RetirementRecord, WorktreeError> {
    let subject = record
        .related_subjects
        .iter()
        .find(|subject| subject.kind == SubjectKind::Worktree)
        .filter(|subject| subject.worktree_path().as_deref() == Some(path))
        .cloned()
        .ok_or(WorktreeError::IdentityChanged)?;
    update_retirement_step(
        port,
        record,
        RetirementStep::Worktree { subject },
        RetirementStepState::Unknown { reason },
    )
}

pub(super) fn finish_reference_retirement(
    port: &dyn RetirementPort,
    record: &RetirementRecord,
    removed: bool,
    completion: RemovalEvidence,
) -> Result<RetirementRecord, WorktreeError> {
    if !record.decision.removes_reference() {
        return Ok(record.clone());
    }
    let step = RetirementStep::Reference;
    if !record.accepts_completion_evidence(&step, &completion) {
        return Err(WorktreeError::InvalidRequest);
    }
    let state = if removed {
        RetirementStepState::Completed {
            evidence: completion,
        }
    } else {
        RetirementStepState::Unknown {
            reason: "reference removal was not confirmed".into(),
        }
    };
    update_retirement_step(port, record, step, state)
}

fn path_is_absent(path: &Path) -> Result<bool, WorktreeError> {
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    let Some(name) = path.file_name() else {
        return Ok(false);
    };
    let directory = match Directory::open_anchor(parent) {
        Ok(directory) => directory,
        Err(error) if error.is_not_found() => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    match directory.metadata_at(name, false) {
        Ok(_) => Ok(false),
        Err(error) if error.is_not_found() => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Recover outcomes only after fresh filesystem and repository evidence proves
/// the linked worktree is gone and its reference can safely be retired.
pub fn resume_pending_retirements(
    context: &WorktreeContext<'_>,
    port: &dyn RetirementPort,
    feeds: &dyn RetirementFeeds,
    cancel: &CancelToken,
) -> Result<Vec<RetirementRecord>, WorktreeError> {
    validate_binding(context)?;
    let project = context.binding.project_id();
    let inventory = context.facts.fresh_inventory(context, cancel)?;
    let pending = port.pending_retirements(project)?;
    let mut updated = Vec::with_capacity(pending.len());
    for mut record in pending {
        if record.project != project || !record.valid_evidence() {
            return Err(WorktreeError::InvalidOutput);
        }
        for outcome in record.outcomes.clone() {
            match outcome.step {
                RetirementStep::Worktree { ref subject } => {
                    if matches!(outcome.state, RetirementStepState::Completed { .. })
                        || subject.kind != SubjectKind::Worktree
                    {
                        continue;
                    }
                    let Some(path) = subject.worktree_path() else {
                        return Err(WorktreeError::InvalidOutput);
                    };
                    let registered = inventory.iter().any(|entry| entry.path == path);
                    let old_incarnation_gone = if registered {
                        verify_worktree(context.repo, &path)
                            .map_err(WorktreeError::from)
                            .and_then(|verified| super::worktree_subject(verified.repo()))
                            .is_ok_and(|current| current != *subject)
                    } else {
                        path_is_absent(&path)?
                    };
                    if !old_incarnation_gone {
                        continue;
                    }
                    let evidence = record.decision.evidence().clone();
                    if record.accepts_completion_evidence(&outcome.step, &evidence) {
                        record = update_retirement_step(
                            port,
                            &record,
                            outcome.step,
                            RetirementStepState::Completed { evidence },
                        )?;
                    }
                }
                RetirementStep::Reference => {
                    if matches!(outcome.state, RetirementStepState::Completed { .. })
                        || !outcome.step.prerequisites_complete(&record.outcomes)
                    {
                        continue;
                    }
                    let RefEndpointIdentity::Local = &record.reference.identity.endpoint else {
                        continue;
                    };
                    let reference = GitRefName::new(&record.reference.identity.reference)
                        .map_err(|_| WorktreeError::InvalidOutput)?;
                    let ledger = RefLedger::for_context(context)?;
                    let Some(current_owner) = ledger.load(&RefEndpoint::Local, &reference)? else {
                        continue;
                    };
                    if !record
                        .reference
                        .matches_ownership(&current_owner.ownership())
                        .map_err(|_| WorktreeError::InvalidOutput)?
                    {
                        continue;
                    }
                    let Some(evidence) = fresh_reference_retirement_evidence(
                        context, &record, &reference, feeds, cancel,
                    )?
                    else {
                        continue;
                    };
                    if !record.accepts_completion_evidence(&outcome.step, &evidence) {
                        continue;
                    }
                    let current =
                        match context
                            .facts
                            .resolve_commit(context, reference.clone(), cancel)
                        {
                            Ok(current) => Some(current),
                            Err(WorktreeError::NotFound) => None,
                            // An incomplete observation leaves this durable step
                            // available to the next owner pass.
                            Err(_) => continue,
                        };
                    if current.is_none() {
                        record = update_retirement_step(
                            port,
                            &record,
                            RetirementStep::Reference,
                            RetirementStepState::Completed { evidence },
                        )?;
                        continue;
                    }
                    if current != Some(record.expected_tip) {
                        continue;
                    }
                    let eligible = || {
                        let ledger = RefLedger::for_context(context)?;
                        let Some(current_owner) = ledger.load(&RefEndpoint::Local, &reference)?
                        else {
                            return Err(WorktreeError::IdentityChanged);
                        };
                        if !record
                            .reference
                            .matches_ownership(&current_owner.ownership())
                            .map_err(|_| WorktreeError::InvalidOutput)?
                        {
                            return Err(WorktreeError::IdentityChanged);
                        }
                        let fresh = fresh_durable_retirement_evidence(
                            context, &record, &reference, cancel,
                        )?
                        .ok_or(WorktreeError::RegistrationUnconfirmed)?;
                        if record.accepts_completion_evidence(&outcome.step, &fresh) {
                            Ok(())
                        } else {
                            Err(WorktreeError::IdentityChanged)
                        }
                    };
                    match delete_ref_leased_when(
                        context,
                        &reference,
                        record.expected_tip,
                        cancel,
                        &eligible,
                    ) {
                        Ok(RefDeletion::Removed | RefDeletion::Absent) => {
                            record = update_retirement_step(
                                port,
                                &record,
                                RetirementStep::Reference,
                                RetirementStepState::Completed { evidence },
                            )?;
                        }
                        // Changed and checked-out refs are not this retirement's
                        // completion. A later evidence pass can decide again.
                        Ok(RefDeletion::Changed | RefDeletion::CheckedOut) | Err(_) => {}
                    }
                }
            }
        }
        updated.push(record);
    }
    Ok(updated)
}

/// Revalidate the immutable retirement proof against current repository state.
/// A missing or incomplete proof is retryable and never authorises a deletion.
fn fresh_reference_retirement_evidence(
    context: &WorktreeContext<'_>,
    record: &RetirementRecord,
    reference: &GitRefName,
    feeds: &dyn RetirementFeeds,
    cancel: &CancelToken,
) -> Result<Option<RemovalEvidence>, WorktreeError> {
    if feeds
        .custody(&branch_candidate(context, reference, record.expected_tip))
        .is_err()
    {
        return Ok(None);
    }
    let forge = feeds.fresh_forge(reference);
    if matches!(
        &forge,
        ForgeObservation::Open { .. } | ForgeObservation::Unknown(_)
    ) {
        return Ok(None);
    }
    if let RemovalEvidence::Landing { evidence } = record.decision.evidence()
        && validate_forge_observation(forge, evidence).is_err()
    {
        return Ok(None);
    }
    fresh_durable_retirement_evidence(context, record, reference, cancel)
}

fn fresh_durable_retirement_evidence(
    context: &WorktreeContext<'_>,
    record: &RetirementRecord,
    reference: &GitRefName,
    cancel: &CancelToken,
) -> Result<Option<RemovalEvidence>, WorktreeError> {
    let evidence = record.decision.evidence();
    match evidence {
        RemovalEvidence::Landing { evidence } => {
            let references = match retained_refs(context, Some(reference), None, &[], cancel) {
                Ok(references) => references,
                Err(_) => return Ok(None),
            };
            if validate_removal_evidence(
                context,
                record.expected_tip,
                evidence,
                &references,
                cancel,
            )
            .is_err()
            {
                return Ok(None);
            }
            Ok(Some(RemovalEvidence::Landing {
                evidence: evidence.clone(),
            }))
        }
        RemovalEvidence::ExplicitDiscard {
            archive: Some(proof),
        } => {
            if !proof.valid_for(record.expected_tip) {
                return Ok(None);
            }
            let root = match context
                .project_state
                .open_verified_directory(OsStr::new("discard-archives"))
            {
                Ok(root) => root,
                Err(_) => return Ok(None),
            };
            let archive = match root.open_verified_directory(OsStr::new(&proof.id)) {
                Ok(archive) => archive,
                Err(_) => return Ok(None),
            };
            let manifest = match archive.read_bounded(OsStr::new("archive-ref.json"), 4096) {
                Ok(manifest) => manifest,
                Err(_) => return Ok(None),
            };
            let manifest: serde_json::Value = match serde_json::from_slice(&manifest) {
                Ok(manifest) => manifest,
                Err(_) => return Ok(None),
            };
            let Some(id) = proof.id.strip_prefix("archive-") else {
                return Ok(None);
            };
            let Ok(archive_ref) = GitRefName::discard_archive(id) else {
                return Ok(None);
            };
            let expected_tip = record.expected_tip.to_string();
            if manifest["reference"] != archive_ref.as_str()
                || manifest["tip"].as_str() != Some(expected_tip.as_str())
            {
                return Ok(None);
            }
            match archive.metadata_at(OsStr::new("tip.bundle"), false) {
                Ok(bundle) if bundle.kind == FileKind::Regular && bundle.size > 0 => {}
                _ => return Ok(None),
            }
            Ok(Some(evidence.clone()))
        }
        RemovalEvidence::ExplicitDiscard { archive: None }
            if record.related_subjects.is_empty() =>
        {
            Ok(Some(evidence.clone()))
        }
        RemovalEvidence::ExplicitDiscard { archive: None }
        | RemovalEvidence::IdleRetirement { .. } => Ok(None),
    }
}

/// Recheck each candidate under repository and writer custody. Failures keep
/// that entry, rather than aborting cleanup of unrelated worktrees.
pub fn collect(
    context: &WorktreeContext<'_>,
    lanes: &[WorktreeInfo],
    policy: &WorktreeGcPolicy<'_>,
    cancel: &CancelToken,
) -> Result<WorktreeGcReport, WorktreeError> {
    let mut should_stop = || cancel.is_cancelled();
    collect_impl(context, lanes, policy, true, cancel, 0, &mut should_stop)
}

/// Resume a collection from the lane index saved by its host-wide sweep.
pub fn collect_from(
    context: &WorktreeContext<'_>,
    lanes: &[WorktreeInfo],
    policy: &WorktreeGcPolicy<'_>,
    cancel: &CancelToken,
    start_index: usize,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<WorktreeGcReport, WorktreeError> {
    collect_impl(
        context,
        lanes,
        policy,
        true,
        cancel,
        start_index,
        should_stop,
    )
}

/// Collect lanes the caller named for removal, such as the branch a landing
/// just merged. The first-pass preview of foreign worktrees exists to show an
/// unattended sweep before it acts; an explicit request needs no preview.
pub fn collect_selected(
    context: &WorktreeContext<'_>,
    lanes: &[WorktreeInfo],
    policy: &WorktreeGcPolicy<'_>,
    cancel: &CancelToken,
) -> Result<WorktreeGcReport, WorktreeError> {
    let mut should_stop = || cancel.is_cancelled();
    collect_impl(context, lanes, policy, false, cancel, 0, &mut should_stop)
}

/// Revalidate a caller-supplied landing proof against the exact live worktree
/// head and pinned target immediately before retirement begins.
pub(super) fn verify_retirement_landing_evidence(
    context: &WorktreeContext<'_>,
    head: GitOid,
    expected_target: GitOid,
    evidence: &LandedEvidence,
    cancel: &CancelToken,
) -> Result<bool, WorktreeError> {
    use LandingSource::{ForgeMerged, IntegrationTarget, RetainedRef, TreeEquivalent};

    let target = LandingTarget {
        reference: None,
        tip: expected_target,
    };
    match &evidence.source {
        IntegrationTarget { reference, commit } | RetainedRef { reference, commit } => {
            if *commit != expected_target {
                return Ok(false);
            }
            let Some(name) = evidence_ref_name(reference) else {
                return Ok(false);
            };
            if context
                .facts
                .resolve_commit(context, name.clone(), cancel)?
                != *commit
            {
                return Ok(false);
            }
            Ok(matches!(
                landed::landing_on(
                    context,
                    head,
                    &LandingTarget {
                        reference: Some(name),
                        tip: *commit,
                    },
                    cancel,
                )?,
                Landing::Landed(_)
            ))
        }
        TreeEquivalent {
            reference,
            head: proof_head,
            target: proof_target,
            tree,
        } => {
            if *proof_head != head || *proof_target != expected_target {
                return Ok(false);
            }
            let Some(name) = evidence_ref_name(reference) else {
                return Ok(false);
            };
            if context.facts.resolve_commit(context, name, cancel)? != *proof_target {
                return Ok(false);
            }
            let head_tree = resolve_commit_tree(context, head, cancel)?;
            let target_tree = resolve_commit_tree(context, expected_target, cancel)?;
            Ok(head_tree == *tree && target_tree == *tree)
        }
        ForgeMerged {
            head: proof_head,
            merge_commit,
            ..
        } => {
            if *proof_head != head {
                return Ok(false);
            }
            if let Some(merge_commit) = merge_commit {
                let merge = LandingTarget {
                    reference: None,
                    tip: *merge_commit,
                };
                Ok(matches!(
                    landed::landing_on(context, head, &merge, cancel)?,
                    Landing::Landed(_)
                ) && matches!(
                    landed::landing_on(context, *merge_commit, &target, cancel)?,
                    Landing::Landed(_)
                ))
            } else {
                Ok(matches!(
                    landed::landing_on(context, head, &target, cancel)?,
                    Landing::Landed(_)
                ))
            }
        }
    }
}

fn evidence_ref_name(reference: &str) -> Option<GitRefName> {
    if let Some(branch) = reference.strip_prefix("refs/heads/") {
        return GitRefName::branch(branch).ok();
    }
    reference
        .strip_prefix("refs/remotes/")
        .and_then(|remote| GitRefName::remote_ref(remote).ok())
}

fn resolve_commit_tree(
    context: &WorktreeContext<'_>,
    commit: GitOid,
    cancel: &CancelToken,
) -> Result<GitOid, WorktreeError> {
    let outcome = run_git(
        context,
        context.repo,
        GitRead::ResolveCommitTree { oid: commit },
        cancel,
    )?;
    if exit_code(&outcome)? != 0 {
        return Err(WorktreeError::NotFound);
    }
    parse_oid(trim_ascii(&outcome.stdout.bytes))
}

pub(super) fn update_retirement_step(
    port: &dyn RetirementPort,
    record: &provenant_records::custody::RetirementRecord,
    step: RetirementStep,
    state: RetirementStepState,
) -> Result<provenant_records::custody::RetirementRecord, WorktreeError> {
    let current = record
        .outcomes
        .iter()
        .find(|outcome| outcome.step == step)
        .ok_or(WorktreeError::RegistrationUnconfirmed)?;
    if current.state == state || matches!(&current.state, RetirementStepState::Completed { .. }) {
        return Ok(record.clone());
    }
    let mut current_record = record.clone();
    if matches!(
        &current.state,
        RetirementStepState::Refused { .. } | RetirementStepState::Unknown { .. }
    ) && !matches!(&state, RetirementStepState::Pending)
    {
        current_record =
            port.advance_retirement(&current_record, step.clone(), RetirementStepState::Pending)?;
    }
    port.advance_retirement(&current_record, step, state)
}

/// Reopen an uncertain step before retrying its destructive action. The
/// returned revision must be used for the subsequent completion outcome.
pub(super) fn prepare_retirement_step(
    port: &dyn RetirementPort,
    record: &provenant_records::custody::RetirementRecord,
    step: RetirementStep,
) -> Result<provenant_records::custody::RetirementRecord, WorktreeError> {
    let current = record
        .outcomes
        .iter()
        .find(|outcome| outcome.step == step)
        .ok_or(WorktreeError::RegistrationUnconfirmed)?;
    match &current.state {
        RetirementStepState::Pending => Ok(record.clone()),
        RetirementStepState::Refused { .. } | RetirementStepState::Unknown { .. } => {
            port.advance_retirement(record, step, RetirementStepState::Pending)
        }
        RetirementStepState::Completed { .. } => Err(WorktreeError::RegistrationUnconfirmed),
    }
}

fn allocated_tree(
    directory: &Directory,
    depth: usize,
    preview_walk: &PreviewWalk,
) -> Result<u64, FsError> {
    preview_walk.step()?;
    if depth >= 64 {
        return Err(FsError::EntryLimit { limit: 64 });
    }
    let mut bytes = directory.metadata()?.allocated;
    for name in entry_names(directory, 100_000)? {
        let metadata = directory.metadata_at(&name, false)?;
        bytes = bytes.saturating_add(if metadata.kind == FileKind::Directory {
            allocated_tree(
                &directory.open_verified_directory(&name)?,
                depth + 1,
                preview_walk,
            )?
        } else {
            metadata.allocated
        });
    }
    Ok(bytes)
}

fn observed_entry_time(root: &Directory, path: &Path) -> Result<Option<i128>, FsError> {
    let mut directory = root.try_clone()?;
    let components: Vec<_> = path.components().collect();
    let Some((last, parents)) = components.split_last() else {
        return Ok(None);
    };
    for component in parents {
        match directory.open_verified_directory(component.as_os_str()) {
            Ok(child) => directory = child,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    match directory.metadata_at(last.as_os_str(), false) {
        Ok(metadata) => Ok(Some(metadata.modified_ns)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn latest_git_activity(
    repo: &VerifiedRepo,
    branch: Option<&GitRefName>,
    committed: i128,
) -> Result<i128, FsError> {
    let mut newest = committed;
    for name in ["HEAD", "index"] {
        if let Some(time) = observed_entry_time(repo.private_dir(), Path::new(name))? {
            newest = newest.max(time);
        }
    }
    let Some(branch) = branch else {
        return Ok(newest);
    };
    let mut seen = false;
    for path in [
        PathBuf::from(branch.as_str()),
        Path::new("logs").join(branch.as_str()),
    ] {
        if let Some(time) = observed_entry_time(repo.common_dir(), &path)? {
            newest = newest.max(time);
            seen = true;
        }
    }
    // Every branch shares this file, so it speaks for one only as a last resort.
    if !seen && let Some(time) = observed_entry_time(repo.common_dir(), Path::new("packed-refs"))? {
        newest = newest.max(time);
    }
    Ok(newest)
}

fn foreign_preview_marker(context: &WorktreeContext<'_>) -> String {
    format!(
        "foreign-preview-{}-{}",
        context.repo.common_identity().device,
        context.repo.common_identity().inode
    )
}
pub fn first_foreign_pass(context: &WorktreeContext<'_>) -> Result<bool, WorktreeError> {
    match context
        .project_state
        .metadata_at(OsStr::new(&foreign_preview_marker(context)), false)
    {
        Ok(_) => Ok(false),
        Err(error) if error.is_not_found() => Ok(true),
        Err(error) => Err(error.into()),
    }
}
pub fn acknowledge_foreign_preview(context: &WorktreeContext<'_>) -> Result<(), WorktreeError> {
    context
        .project_state
        .atomic_write(
            OsStr::new(&foreign_preview_marker(context)),
            ".foreign-preview-",
            b"{\"schema_version\":2}\n",
            provenant_os::fs::PublishMode::Replace,
        )?
        .require_durable()
        .map_err(|_| WorktreeError::InvalidOutput)
}

pub(super) enum SelectedRetirement {
    Subsumed(LandedEvidence),
    Idle,
}

impl SelectedRetirement {
    fn completion_evidence(&self, tip: GitOid) -> RemovalEvidence {
        match self {
            Self::Subsumed(evidence) => RemovalEvidence::Landing {
                evidence: evidence.clone(),
            },
            Self::Idle => RemovalEvidence::IdleRetirement { tip },
        }
    }

    fn decision(
        &self,
        authority: provenant_core::ActorId,
        branch: Option<&GitRefName>,
        tip: GitOid,
    ) -> RetirementDecision {
        match self {
            Self::Subsumed(evidence)
                if branch.is_some()
                    && evidence.predicate == LandingPredicate::Landed
                    && matches!(
                        &evidence.source,
                        LandingSource::IntegrationTarget { .. } | LandingSource::ForgeMerged { .. }
                    ) =>
            {
                RetirementDecision::Discard {
                    authority,
                    evidence: self.completion_evidence(tip),
                }
            }
            Self::Subsumed(_) => RetirementDecision::RetireWorktree {
                authority,
                evidence: self.completion_evidence(tip),
            },
            Self::Idle => RetirementDecision::RetireWorktree {
                authority,
                evidence: self.completion_evidence(tip),
            },
        }
    }

    fn removes_reference(&self, branch: Option<&GitRefName>) -> bool {
        branch.is_some()
            && matches!(
                self,
                Self::Subsumed(evidence)
                    if evidence.predicate == LandingPredicate::Landed
                        && matches!(
                            &evidence.source,
                            LandingSource::IntegrationTarget { .. }
                                | LandingSource::ForgeMerged { .. }
                        )
            )
    }
}

fn collect_impl(
    context: &WorktreeContext<'_>,
    lanes: &[WorktreeInfo],
    policy: &WorktreeGcPolicy<'_>,
    preview_foreign: bool,
    cancel: &CancelToken,
    start_index: usize,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<WorktreeGcReport, WorktreeError> {
    validate_binding(context)?;
    // A preview describes the command's inventory snapshot; applied cleanup
    // reads afresh and re-reads again under custody before each mutation.
    let entries = match policy
        .dry_run
        .then(|| context.facts.take_inventory(context))
        .flatten()
    {
        Some(entries) => entries,
        None => context.facts.fresh_inventory(context, cancel)?,
    };
    let primary = context.layout.project().map(canonicalize).transpose()?;
    let ports = provenant_config::PortTable::read_for(primary.as_deref(), &context.host_state()?)
        .map_err(WorktreeError::PortConfiguration)?;
    let layout_roots = ports.worktree_layout.roots.clone();
    let known_refs = RefLedger::observe_context(context)?
        .map(|ledger| ledger.list())
        .transpose()?
        .unwrap_or_default();
    let foreign_branch = retained_refs(context, None, None, &[], cancel)?
        .iter()
        .any(|target| {
            target.reference.as_str().starts_with("refs/heads/")
                && !entries
                    .iter()
                    .any(|entry| entry.branch.as_ref() == Some(&target.reference))
                && !known_refs.iter().any(|known| {
                    known.reference == target.reference.as_str()
                        && known.endpoint == RefEndpoint::Local
                        && known.origin == RefOrigin::Created
                })
        });
    let managed = |lane: &WorktreeInfo| -> Result<bool, WorktreeError> {
        kept::made_by_provenant(&verify_worktree(context.repo, &lane.path)?)
    };
    let foreign_seen = foreign_branch
        || lanes
            .iter()
            .any(|lane| !lane.primary && !managed(lane).unwrap_or(false));
    let first_foreign = matches!(
        policy.mode,
        CollectionMode::Worktrees | CollectionMode::LandingCleanup
    ) && foreign_seen
        && policy.include_foreign
        && preview_foreign
        && first_foreign_pass(context)?;
    let dry = policy.dry_run || first_foreign;
    if dry {
        // Preview every candidate against one census snapshot.
        let roots: Vec<_> = lanes.iter().map(|lane| lane.path.clone()).collect();
        context.workers.observe_roots(&roots);
    }
    let mut report = WorktreeGcReport {
        dry_run: dry,
        first_foreign_preview: first_foreign,
        ..Default::default()
    };
    let settings = policy.settings();
    // Preview shares one bounded walk. Apply bounds each walk separately so
    // time spent on earlier candidates cannot exhaust a later candidate's
    // proof; the enclosing sweep still has its own deadline.
    let preview_walk = PreviewWalk::new(true);
    let integration =
        policy
            .upstream
            .zip(policy.upstream_reference)
            .and_then(|(tip, reference)| {
                evidence_ref_name(reference).map(|reference| LandingTarget {
                    reference: Some(reference),
                    tip,
                })
            });
    // One scope covers the protected set (default branch included) from the
    // one resolved forge context, plus the fetched upstream and every
    // checked-out branch, on every retirement path below. It derives from the
    // inventory snapshot above, so a preview reports the same checked-out
    // branches it read; an unresolved context retires nothing.
    let retirement_scope =
        LocalRetirementScope::from_inventory(context, integration.as_ref(), &entries, cancel)?;
    let patterns = policy.integration_patterns;
    let bases = policy
        .retirement_feeds
        .map(|feeds| feeds.integration_bases())
        .unwrap_or_default();
    let cached_retained_refs = if dry {
        let mut refs = retained_refs(context, None, integration.as_ref(), patterns, cancel)?;
        for target in &mut refs {
            let full = target.reference.as_str();
            if bases.iter().any(|(name, base)| {
                let names_base = full.strip_prefix("refs/heads/") == Some(name.as_str())
                    || (full.starts_with("refs/remotes/") && full.ends_with(&format!("/{name}")));
                names_base
                    && (*base == target.commit
                        || is_ancestor(context, *base, target.commit, cancel).unwrap_or(false))
            }) {
                target.integration = true;
            }
        }
        Some(refs)
    } else {
        None
    };
    for (lane_index, lane) in lanes.iter().enumerate().skip(start_index) {
        if should_stop() || cancel.is_cancelled() {
            cancel.cancel();
            report.interrupted_at = Some(lane_index);
            break;
        }
        if lane.primary
            || primary
                .as_ref()
                .is_some_and(|primary| lane.path == *primary)
        {
            if policy.mode != CollectionMode::LandingCleanup {
                let mut row = CandidateReport {
                    path: lane.path.clone(),
                    class: "primary",
                    action: "kept",
                    tip: lane.head,
                    bytes: None,
                    detail: None,
                };
                let result = (|| -> Result<(), WorktreeError> {
                    if primary.as_deref() != Some(lane.path.as_path())
                        || context.repo.root_path() != lane.path
                        || !(policy.no_live_lanes)(&lane.path)
                    {
                        return Err(WorktreeError::UnknownWriter);
                    }
                    if kept::names(policy.excluded_paths, &lane.path, Path::new("")) {
                        row.detail = Some(kept::KEPT.into());
                        return Ok(());
                    }
                    let _writer = if dry {
                        cache_writer_probe(context.project_state, &lane.path)
                            .map_err(custody_refusal)?
                    } else {
                        Some(claim_writer_guard(context, &lane.path, cancel)?)
                    };
                    context.repo.revalidate()?;
                    if !(policy.no_live_lanes)(&lane.path) {
                        return Err(WorktreeError::UnknownWriter);
                    }
                    census_free(context, &lane.path, !dry)?;
                    let protected = output_protection(context, context.repo, policy.keep, cancel)?;
                    let effective = WorktreeGcPolicy {
                        dry_run: dry,
                        ..*policy
                    };
                    let apply_walk = PreviewWalk::new(true);
                    collect_lane_output(
                        &lane.path,
                        context.repo,
                        &effective,
                        &layout_roots,
                        &protected,
                        &mut report,
                        if dry { &preview_walk } else { &apply_walk },
                        should_stop,
                    )?;
                    row.detail = Some("primary output retention only".into());
                    Ok(())
                })();
                if let Err(error) = result {
                    row.detail = Some(error.to_string());
                }
                report.candidates.push(row);
            }
            if should_stop() || cancel.is_cancelled() {
                cancel.cancel();
                report.interrupted_at = Some(lane_index);
                break;
            }
            continue;
        }
        let class = if managed(lane).unwrap_or(false) {
            "managed"
        } else {
            "foreign"
        };
        let mut row = CandidateReport {
            path: lane.path.clone(),
            class,
            action: "kept",
            tip: lane.head,
            bytes: None,
            detail: None,
        };
        let mut active_retirement: Option<RetirementRecord> = None;
        let result = (|| -> Result<(), WorktreeError> {
            if class == "foreign" && !policy.include_foreign {
                let walk = PreviewWalk::new(true);
                row.bytes = Directory::open_anchor(&lane.path)
                    .and_then(|root| {
                        allocated_tree(&root, 0, if dry { &preview_walk } else { &walk })
                    })
                    .ok();
                row.detail = Some(kept::OUTSIDE_PROVENANT.into());
                return Ok(());
            }
            if kept::names(policy.excluded_paths, &lane.path, Path::new("")) {
                row.detail = Some(kept::KEPT.into());
                return Ok(());
            }
            // A linked worktree checked out on a protected branch is never
            // retired, even when the primary checkout sits elsewhere.
            if let Some(branch) = lane
                .branch
                .as_deref()
                .and_then(|name| GitRefName::new(name).ok())
                && retirement_scope.is_default(&branch)
            {
                row.detail = Some("protected branch is never retired".into());
                return Ok(());
            }
            let entry = entries
                .iter()
                .find(|entry| {
                    entry.path == lane.path
                        || canonicalize(&entry.path).ok().as_deref() == Some(lane.path.as_path())
                })
                .ok_or(WorktreeError::NotFound)?;
            if entry.locked || entry.prunable {
                if let Some(advice) = kept::stale_git_lock(context, entry, lane, policy, dry) {
                    report.removals.push(kept_landing_record(
                        context.binding.project_id(),
                        lane,
                        RemovalUncertainty::LockedOrUnavailable,
                    ));
                    if let Some(branch) = lane
                        .branch
                        .as_deref()
                        .and_then(|name| GitRefName::new(name).ok())
                    {
                        retain(&mut report.worktrees, &branch, RetainReason::UnknownWriter);
                    }
                    row.detail = Some(advice);
                    return Ok(());
                }
                return Err(WorktreeError::GitEntryHeld {
                    locked: entry.locked,
                });
            }
            if lane.owner.is_err() {
                return Err(WorktreeError::UnknownWriter);
            }
            // Never remove a symlink alias or a parent containing another checkout.
            let parent = lane.path.parent().ok_or(WorktreeError::InvalidRequest)?;
            let parent = Directory::open_anchor(parent)?;
            let name = lane.path.file_name().ok_or(WorktreeError::InvalidRequest)?;
            if parent.metadata_at(name, false)?.kind != FileKind::Directory {
                return Err(WorktreeError::InvalidRequest);
            }
            if entries
                .iter()
                .any(|other| other.path != lane.path && other.path.starts_with(&lane.path))
            {
                row.detail = Some("nested worktree retained".into());
                return Ok(());
            }
            if !(policy.no_live_lanes)(&lane.path) {
                report.removals.push(kept_landing_record(
                    context.binding.project_id(),
                    lane,
                    RemovalUncertainty::RunRecordsUnknown,
                ));
                return Err(WorktreeError::UnknownWriter);
            }
            // Only retiring a worktree needs the durable owner; output-only
            // collection records no retirement.
            if !dry
                && policy.mode != CollectionMode::Outputs
                && (policy.retirement_port.is_none() || policy.retirement_feeds.is_none())
            {
                row.detail = Some("durable retirement owner unavailable".into());
                return Ok(());
            }
            if let Some(feeds) = policy.retirement_feeds {
                feeds
                    .custody(lane)
                    .map_err(|detail| WorktreeError::UnknownOccupancy {
                        path: lane.path.clone(),
                        detail,
                    })?;
            }
            let locked = lock_worktree(context, entry, cancel, dry)?;
            if !policy.include_foreign && !kept::made_by_provenant(&locked.verified)? {
                row.detail = Some(kept::OUTSIDE_PROVENANT.into());
                return Ok(());
            }
            // A preview shares one census across candidates; applying re-reads.
            census_free(context, &lane.path, !dry)?;
            // Reporting must remain bounded even when apply uses a full proof
            // for the mutation itself.
            let measurement_walk = PreviewWalk::new(true);
            let measurement = if dry {
                &preview_walk
            } else {
                &measurement_walk
            };
            let tree_bytes = {
                match allocated_tree(locked.verified.repo().root_dir(), 0, measurement) {
                    Ok(bytes) => Some(bytes),
                    Err(error) => {
                        report.byte_errors.push(RetentionIssue {
                            path: lane.path.clone(),
                            operation: "measure worktree allocated bytes".into(),
                            cause: error.to_string(),
                        });
                        None
                    }
                }
            };
            row.bytes = tree_bytes;
            let effective = WorktreeGcPolicy {
                dry_run: dry,
                ..*policy
            };
            let protected =
                output_protection(context, locked.verified.repo(), policy.keep, cancel)?;
            let mut output_bytes = 0;
            if policy.mode != CollectionMode::LandingCleanup {
                let apply_walk = PreviewWalk::new(true);
                output_bytes = collect_lane_output(
                    &lane.path,
                    locked.verified.repo(),
                    &effective,
                    &layout_roots,
                    &protected,
                    &mut report,
                    if dry { &preview_walk } else { &apply_walk },
                    should_stop,
                )?;
            }
            if policy.mode == CollectionMode::Outputs {
                row.detail = Some("output retention only".into());
                return Ok(());
            }
            // Fail closed only where retirement starts: an unresolved context
            // must not retire a branch on a guessed default set. Output-only
            // collection returned above, and self-describing landing evidence
            // names its own reference, so neither needs the forge context.
            if retirement_scope.unresolved()
                && !matches!(
                    policy.proof.map(|proof| &proof.source),
                    Some(
                        LandingSource::IntegrationTarget { .. }
                            | LandingSource::TreeEquivalent { .. }
                    )
                )
            {
                row.detail = Some("forge context unavailable".into());
                return Ok(());
            }
            if let Some(reason) =
                kept::checkout(context, &locked.verified, policy.excluded_paths, cancel)?
            {
                row.detail = Some(reason.into());
                return Ok(());
            }
            let branch = lane
                .branch
                .as_deref()
                .map(GitRefName::new)
                .transpose()
                .map_err(|_| WorktreeError::InvalidOutput)?;
            let refs: Vec<_> = if let Some(cached) = &cached_retained_refs {
                cached
                    .iter()
                    .filter(|r| branch.as_ref() != Some(&r.reference))
                    .cloned()
                    .collect()
            } else {
                let mut refs = retained_refs(
                    context,
                    branch.as_ref(),
                    integration.as_ref(),
                    patterns,
                    cancel,
                )?;
                for target in &mut refs {
                    let full = target.reference.as_str();
                    if bases.iter().any(|(name, base)| {
                        let names_base = full.strip_prefix("refs/heads/") == Some(name.as_str())
                            || (full.starts_with("refs/remotes/")
                                && full.ends_with(&format!("/{name}")));
                        names_base
                            && (*base == target.commit
                                || is_ancestor(context, *base, target.commit, cancel)
                                    .unwrap_or(false))
                    }) {
                        target.integration = true;
                    }
                }
                refs
            };
            let mut proof = removal_evidence(context, lane.head, &refs, cancel)?;
            if let (Some(evidence), Some(expected_target)) = (policy.proof, policy.upstream)
                && verify_retirement_landing_evidence(
                    context,
                    lane.head,
                    expected_target,
                    evidence,
                    cancel,
                )?
            {
                proof = LandingAssessment::Proven(evidence.clone());
            }
            let forge = match (policy.retirement_feeds, branch.as_ref()) {
                (Some(feeds), Some(branch)) => feeds.forge(branch),
                (_, None) => ForgeObservation::Absent,
                _ => ForgeObservation::Unknown("forge feed unavailable".into()),
            };
            if let ForgeObservation::Merged {
                pr,
                head,
                merge_commit,
            } = &forge
                && *head == lane.head
            {
                proof = LandingAssessment::Proven(LandedEvidence {
                    predicate: provenant_records::custody::LandingPredicate::Landed,
                    source: provenant_records::custody::LandingSource::ForgeMerged {
                        pr: pr.clone(),
                        head: *head,
                        merge_commit: *merge_commit,
                    },
                });
            }
            // Source output is disposable only by a declared class. Undeclared
            // ignored files (.env, databases) keep the tree, as do submodules.
            let action = match proof {
                LandingAssessment::Proven(evidence) => SelectedRetirement::Subsumed(evidence),
                LandingAssessment::NotSubsumed => SelectedRetirement::Idle,
                LandingAssessment::Unknown(cause) => {
                    report.removals.push(kept_landing_record(
                        context.binding.project_id(),
                        lane,
                        cause,
                    ));
                    row.detail = Some(match cause {
                        RemovalUncertainty::ObservationFailed => {
                            "looking for this work on other refs failed or ran out of time".into()
                        }
                        cause => format!("uncertain Git evidence: {cause:?}"),
                    });
                    return Ok(());
                }
            };
            let apply_walk = PreviewWalk::new(true);
            let walk = if dry { &preview_walk } else { &apply_walk };
            if let Some((cause, reason)) = kept::in_use(
                context,
                lane,
                &locked.verified,
                &action,
                &forge,
                policy,
                walk,
                cancel,
            )? {
                report.removals.extend(
                    cause.map(|cause| {
                        kept_landing_record(context.binding.project_id(), lane, cause)
                    }),
                );
                row.detail = Some(reason);
                return Ok(());
            }
            let decision = if dry {
                None
            } else {
                let feeds = policy
                    .retirement_feeds
                    .ok_or(WorktreeError::RegistrationUnconfirmed)?;
                Some(
                    action.decision(
                        feeds
                            .authority()
                            .map_err(|detail| WorktreeError::UnknownOccupancy {
                                path: lane.path.clone(),
                                detail,
                            })?,
                        branch.as_ref(),
                        lane.head,
                    ),
                )
            };
            let planned_cache = if dry && policy.mode != CollectionMode::LandingCleanup {
                match crate::cache::preview_worktree_cargo_cache(context.home, &locked.verified) {
                    Ok(entry) => entry,
                    Err(error) => {
                        report.cache_errors.push(RetentionIssue {
                            path: lane.path.clone(),
                            operation: "measure private cache".into(),
                            cause: error.to_string(),
                        });
                        None
                    }
                }
            } else {
                None
            };
            let eligible = |census: bool| -> Result<(), WorktreeError> {
                if let SelectedRetirement::Subsumed(evidence) = &action {
                    validate_removal_evidence(context, lane.head, evidence, &refs, cancel)?;
                    if let Some(branch) = branch.as_ref() {
                        validate_forge_head(policy.retirement_feeds, branch, evidence)?;
                    }
                }

                if !(policy.no_live_lanes)(&lane.path) {
                    return Err(WorktreeError::UnknownWriter);
                }
                if let Some(feeds) = policy.retirement_feeds {
                    feeds
                        .custody(lane)
                        .map_err(|detail| WorktreeError::UnknownOccupancy {
                            path: lane.path.clone(),
                            detail,
                        })?;
                }
                // A census is slow; only this lane's writer custody is held here.
                if census {
                    census_free(context, &lane.path, !dry)
                } else {
                    Ok(())
                }
            };
            let precheck = |verified: &VerifiedWorktree| {
                let cleanliness =
                    worktree_cleanliness_with_attempt_indexes_at(context, verified.repo(), cancel)?;
                super::lifecycle::removal_verdict(&cleanliness, false, true)?;
                precheck_removal(context, verified.repo(), &settings, cancel)
            };
            if dry {
                eligible(true)?;
                precheck(&locked.verified)?;
                if policy.mode == CollectionMode::LandingCleanup {
                    output_bytes = collect_lane_output(
                        &lane.path,
                        locked.verified.repo(),
                        &effective,
                        &layout_roots,
                        &protected,
                        &mut report,
                        &preview_walk,
                        should_stop,
                    )?;
                }
                drop(locked);
                if let Some(cache) = planned_cache {
                    report.caches.push(cache);
                }
                report.worktrees.removed.push(lane.clone());
                if action.removes_reference(branch.as_ref())
                    && let Some(branch) = &branch
                {
                    report
                        .worktrees
                        .pruned_refs
                        .push(branch.short_name().into());
                }
            } else {
                // Move a lapsed holder's uncommitted files aside while the
                // writer lease is still held, before lifecycle's cleanliness
                // verdict. Landing cleanup re-runs this inside `precheck`;
                // the second pass is a no-op once the files are retained.
                if let Some(holder) = retention_holder(context, &lane.path) {
                    retain_lapsed_uncommitted(context, &locked.verified, holder, cancel)?;
                }
                let port = policy
                    .retirement_port
                    .ok_or(WorktreeError::RegistrationUnconfirmed)?;
                let decision = decision
                    .clone()
                    .ok_or(WorktreeError::RegistrationUnconfirmed)?;
                let mut before_output = |verified: &VerifiedWorktree| {
                    precheck(verified)?;
                    let apply_walk = PreviewWalk::new(true);
                    output_bytes = collect_lane_output(
                        &lane.path,
                        verified.repo(),
                        &effective,
                        &layout_roots,
                        &protected,
                        &mut report,
                        &apply_walk,
                        should_stop,
                    )?;
                    Ok(())
                };
                let before_delete =
                    |verified: &VerifiedWorktree, path: &Path, _archive: Option<&ArchiveInfo>| {
                        if canonicalize(path)? != canonicalize(&lane.path)? {
                            return Err(WorktreeError::IdentityChanged);
                        }
                        guard_gc_removal(context, path)?;
                        if let SelectedRetirement::Subsumed(evidence) = &action {
                            validate_removal_evidence(context, lane.head, evidence, &refs, cancel)?;
                            if let Some(branch) = branch.as_ref() {
                                validate_forge_head(policy.retirement_feeds, branch, evidence)?;
                            }
                        }
                        let retirement = begin_worktree_retirement(
                            context, port, lane, verified, decision, cancel,
                        )?;
                        active_retirement = Some(retirement);
                        Ok(())
                    };
                let removed = if policy.mode == CollectionMode::LandingCleanup {
                    remove_tree_when_before_delete_locked(
                        context,
                        entry,
                        lane.head,
                        locked,
                        cancel,
                        &eligible,
                        Some(&settings),
                        false,
                        Some(&mut before_output),
                        before_delete,
                    )?
                } else {
                    drop(locked);
                    eligible(true)?;
                    remove_tree_when_before_delete(
                        context,
                        entry,
                        lane.head,
                        cancel,
                        &eligible,
                        Some(&settings),
                        false,
                        before_delete,
                    )?
                };
                report.worktrees.removed.push(removed.info.clone());
                let mut retirement = active_retirement
                    .clone()
                    .ok_or(WorktreeError::RegistrationUnconfirmed)?;
                let completion = action.completion_evidence(lane.head);
                retirement =
                    finish_worktree_retirement(port, &retirement, &lane.path, completion.clone())?;
                active_retirement = Some(retirement.clone());
                let reference_completion = if action.removes_reference(branch.as_ref()) {
                    let branch = branch.as_ref().ok_or(WorktreeError::InvalidRequest)?;
                    let SelectedRetirement::Subsumed(evidence) = &action else {
                        return Err(WorktreeError::InvalidRequest);
                    };
                    let forge = if matches!(
                        &evidence.source,
                        LandingSource::ForgeMerged {
                            merge_commit: None,
                            ..
                        }
                    ) {
                        let feeds = policy
                            .retirement_feeds
                            .ok_or(WorktreeError::RegistrationUnconfirmed)?;
                        Some(|| feeds.forge(branch))
                    } else {
                        None
                    };
                    settle_branch(
                        context,
                        branch,
                        lane.head,
                        Disposition::Merged,
                        Some(evidence),
                        forge
                            .as_ref()
                            .map(|observe| observe as &dyn Fn() -> ForgeObservation),
                        cancel,
                        &mut report.worktrees,
                    )?
                    .map(|evidence| RemovalEvidence::Landing { evidence })
                } else {
                    None
                };
                if retirement.decision.removes_reference() {
                    retirement = finish_reference_retirement(
                        port,
                        &retirement,
                        reference_completion.is_some(),
                        reference_completion
                            .unwrap_or_else(|| retirement.decision.evidence().clone()),
                    )?;
                    active_retirement = Some(retirement.clone());
                }
                if policy.mode != CollectionMode::LandingCleanup
                    && let Some(cache) = removed.lane_cache.as_deref()
                {
                    match crate::cache::prune_worktree_cargo_cache(context.home, cache) {
                        Ok(bytes) => {
                            if bytes > 0 {
                                report.caches.push(crate::cache::CacheGcEntry {
                                    path: cache.to_owned(),
                                    bytes,
                                    reason: crate::cache::CacheGcReason::Orphaned,
                                });
                            }
                        }
                        Err(error) => report.cache_errors.push(RetentionIssue {
                            path: cache.to_owned(),
                            operation: "remove worktree private cache".into(),
                            cause: error.to_string(),
                        }),
                    }
                }
                report.removals.extend(retirement.removals());
            }
            if let Some(bytes) = tree_bytes {
                report.bytes = report
                    .bytes
                    .saturating_add(bytes.saturating_sub(output_bytes));
            }

            row.action = match (&action, dry) {
                (SelectedRetirement::Idle, true) => "would_retire",
                (SelectedRetirement::Idle, false) => "retired",
                (_, true) => "would_remove",
                (_, false) => "removed",
            };
            match action {
                SelectedRetirement::Subsumed(evidence) => {
                    row.detail = Some(format!(
                        "{:?}; last fetched refs are used when forge is offline",
                        evidence.predicate
                    ));
                }
                SelectedRetirement::Idle => {
                    row.detail = Some("idle clean worktree retired; local branch retained".into());
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            if let (Some(port), Some(record)) = (policy.retirement_port, active_retirement.take()) {
                let failed = fail_worktree_retirement(port, &record, &lane.path, error.to_string());
                let mut failed = failed.unwrap_or(record);
                if failed.decision.removes_reference() {
                    let completion = failed.decision.evidence().clone();
                    failed = finish_reference_retirement(port, &failed, false, completion)
                        .unwrap_or(failed);
                }
                report.removals.extend(failed.removals());
            }
            if !report.removals.iter().any(|r| {
                (r.subject.worktree_path().as_deref() == Some(lane.path.as_path())
                    || (r.subject.kind == SubjectKind::Path
                        && Path::new(&r.subject.id) == lane.path))
                    && r.tip == lane.head
            }) {
                let cause = match &error {
                    WorktreeError::IncompleteCensus { .. }
                    | WorktreeError::CensusUnknown { .. } => RemovalUncertainty::CensusUnknown,
                    WorktreeError::UnknownOccupancy { .. }
                    | WorktreeError::UnknownWriter
                    | WorktreeError::UnknownWriterAt { .. } => RemovalUncertainty::CustodyUnknown,
                    WorktreeError::LockBusy | WorktreeError::RegistryLockTimeout { .. } => {
                        RemovalUncertainty::Busy
                    }
                    WorktreeError::Dirty(_) | WorktreeError::IgnoredPaths(_) => {
                        RemovalUncertainty::DirtyWorktree
                    }
                    WorktreeError::GitEntryHeld { .. } => RemovalUncertainty::LockedOrUnavailable,
                    _ => RemovalUncertainty::ObservationFailed,
                };
                report.removals.push(kept_landing_record(
                    context.binding.project_id(),
                    lane,
                    cause,
                ));
            }
            row.detail = Some(error.to_string());
            if let Some(branch) = lane
                .branch
                .as_deref()
                .and_then(|name| GitRefName::new(name).ok())
            {
                retain_error(&mut report.worktrees, &branch, error);
            }
        }
        report.candidates.push(row);
        if should_stop() || cancel.is_cancelled() {
            cancel.cancel();
            // A cancelled candidate may have stopped before its durable
            // retirement completed; retry it from its start on the next pass.
            report.interrupted_at = Some(lane_index);
            break;
        }
    }
    if first_foreign && !policy.dry_run && report.interrupted_at.is_none() {
        acknowledge_foreign_preview(context)?;
    }
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn collect_lane_output(
    lane: &Path,
    repo: &VerifiedRepo,
    policy: &WorktreeGcPolicy<'_>,
    layout_roots: &[PathBuf],
    protected: &ProtectedPaths,
    report: &mut WorktreeGcReport,
    preview_walk: &PreviewWalk,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<u64, WorktreeError> {
    let (output_bytes, output_errors) = {
        let output = if (policy.terminal)(lane) {
            &mut report.output
        } else {
            &mut report.idle_output
        };
        let output_start = output.len();
        walk_output(
            repo.root_dir(),
            lane,
            Path::new(""),
            policy,
            layout_roots,
            protected,
            output,
            0,
            preview_walk,
            should_stop,
        )?;

        let output_bytes = output[output_start..]
            .iter()
            .filter(|entry| entry.removed || entry.reason == "would_remove")
            .map(|entry| entry.bytes)
            .fold(0_u64, u64::saturating_add);
        let output_errors = output[output_start..]
            .iter()
            .filter(|entry| !entry.removed && entry.reason != "would_remove")
            .map(|entry| RetentionIssue {
                path: entry.path.clone(),
                operation: "remove declared output".into(),
                cause: entry.reason.clone(),
            })
            .collect::<Vec<_>>();
        (output_bytes, output_errors)
    };
    report.byte_errors.extend(output_errors);
    report.bytes = report.bytes.saturating_add(output_bytes);
    Ok(output_bytes)
}

/// Removal needs a fresh positive census. Custody accepts an unobservable
/// process for ordinary removal; deleting a tree automatically does not.
pub(super) fn census_free(
    context: &WorktreeContext<'_>,
    path: &Path,
    refresh: bool,
) -> Result<(), WorktreeError> {
    if refresh {
        context.workers.invalidate();
    }
    match census_refusal_detail(context, path) {
        Some(detail) => Err(WorktreeError::IncompleteCensus { detail }),
        None => Ok(()),
    }
}

fn census_refusal_detail(context: &WorktreeContext<'_>, path: &Path) -> Option<String> {
    let (states, details) = context
        .workers
        .observe_roots_with_details(std::slice::from_ref(&path.to_path_buf()));
    match states.get(path) {
        Some(Occupancy::Available) => None,
        Some(Occupancy::Unknown { evidence, .. }) => Some(
            details
                .get(path)
                .cloned()
                .unwrap_or_else(|| evidence.clone()),
        ),
        Some(_) => Some(
            details
                .get(path)
                .cloned()
                .unwrap_or_else(|| "worker census did not prove the tree free".into()),
        ),
        None => Some("worker census did not return the requested tree".into()),
    }
}

fn retain_error(outcome: &mut RemoveOutcome, branch: &GitRefName, error: WorktreeError) {
    let detail = match &error {
        WorktreeError::IncompleteCensus { detail } => Some(detail.clone()),
        _ => None,
    };
    if let Some(detail) = detail {
        retain_with_detail(outcome, branch, retain_reason(&error), detail);
    } else {
        retain(outcome, branch, retain_reason(&error));
    }
}

fn retain_with_detail(
    outcome: &mut RemoveOutcome,
    branch: &GitRefName,
    reason: RetainReason,
    detail: String,
) {
    retain(outcome, branch, reason);
    if let Some(retained) = outcome.retained.last_mut() {
        retained.detail = Some(detail);
    }
}

/// Membership checks cost path depth, rather than a scan of the whole index
/// for every filesystem entry. Ancestors protect directories containing files.
struct ProtectedPaths {
    paths: HashSet<PathBuf>,
    ancestors: HashSet<PathBuf>,
    ignored: HashSet<PathBuf>,
}

impl ProtectedPaths {
    fn new(keep: &[String]) -> Self {
        let mut protected = Self {
            paths: HashSet::new(),
            ancestors: HashSet::new(),
            ignored: HashSet::new(),
        };
        for path in keep {
            protected.insert(Path::new(path));
        }
        protected
    }

    fn insert(&mut self, path: &Path) {
        self.paths.insert(path.to_owned());
        self.ancestors.extend(path.ancestors().map(Path::to_owned));
    }

    fn covers(&self, path: &Path) -> bool {
        path.ancestors()
            .any(|ancestor| self.paths.contains(ancestor))
    }
}

fn clean_after_preview(
    context: &WorktreeContext<'_>,
    repo: &VerifiedRepo,
    root: &Path,
    output: &[OutputEntry],
    cancel: &CancelToken,
    preview_walk: &PreviewWalk,
) -> Result<bool, WorktreeError> {
    preview_walk.step()?;
    let status = run_git(context, repo, GitRead::StatusIncludingIgnored, cancel)?;
    if exit_code(&status)? != 0 {
        return Err(WorktreeError::UnknownWriter);
    }
    let records =
        parse_porcelain_v2_z(&status.stdout.bytes).map_err(|_| WorktreeError::InvalidOutput)?;
    let planned: HashSet<_> = output
        .iter()
        .filter(|entry| entry.reason == "would_remove")
        .map(|entry| entry.path.clone())
        .collect();
    for record in records {
        if record.kind != StatusKind::Ignored {
            return Ok(false);
        }
        let path =
            Path::new(std::str::from_utf8(&record.path).map_err(|_| WorktreeError::InvalidOutput)?);
        if !path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            return Err(WorktreeError::InvalidOutput);
        }
        let absolute = root.join(path);
        if absolute
            .ancestors()
            .any(|ancestor| planned.contains(ancestor))
        {
            continue;
        }
        // Git may collapse an ignored parent containing several outputs.
        // Every remaining leaf must belong to an eligible output directory.
        let mut components = path.components();
        let first = components.next().ok_or(WorktreeError::InvalidOutput)?;
        if repo.root_dir().metadata_at(first.as_os_str(), false)?.kind != FileKind::Directory {
            return Ok(false);
        }
        let mut directory = repo.root_dir().open_verified_directory(first.as_os_str())?;
        for component in components {
            if directory.metadata_at(component.as_os_str(), false)?.kind != FileKind::Directory {
                return Ok(false);
            }
            directory = directory.open_verified_directory(component.as_os_str())?;
        }
        if !preview_directory_removed(&directory, &absolute, &planned, 0, &PreviewWalk::new(false))?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn preview_directory_removed(
    directory: &Directory,
    path: &Path,
    planned: &HashSet<PathBuf>,
    depth: usize,
    preview_walk: &PreviewWalk,
) -> Result<bool, FsError> {
    preview_walk.step()?;
    if depth >= 64 {
        return Err(FsError::EntryLimit { limit: 64 });
    }
    if contains_repository(directory)? {
        return Ok(false);
    }
    for name in entry_names(
        directory,
        if preview_walk.enabled {
            20_000
        } else {
            100_000
        },
    )? {
        preview_walk.step()?;
        let child = path.join(&name);
        if planned.contains(&child) {
            continue;
        }
        if directory.metadata_at(&name, false)?.kind != FileKind::Directory {
            return Ok(false);
        }
        if !preview_directory_removed(
            &directory.open_verified_directory(&name)?,
            &child,
            planned,
            depth + 1,
            preview_walk,
        )? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn walk_output(
    directory: &Directory,
    root: &Path,
    relative: &Path,
    policy: &WorktreeGcPolicy<'_>,
    layout_roots: &[PathBuf],
    protected: &ProtectedPaths,
    report: &mut Vec<OutputEntry>,
    depth: usize,
    preview_walk: &PreviewWalk,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<(), FsError> {
    if should_stop() {
        return Err(FsError::Cancelled {
            path: root.join(relative),
        });
    }
    preview_walk.step()?;
    if depth >= 64 {
        return Err(FsError::EntryLimit { limit: 64 });
    }
    for name in entry_names_until(
        directory,
        if preview_walk.enabled {
            20_000
        } else {
            100_000
        },
        should_stop,
    )? {
        if should_stop() {
            return Err(FsError::Cancelled {
                path: root.join(relative),
            });
        }
        preview_walk.step()?;
        if name == ".git" {
            continue;
        }
        let path = relative.join(&name);
        if layout_roots
            .iter()
            .any(|root| path.as_path() == root.as_path())
            || protected.covers(&path)
            || kept::names(policy.excluded_paths, root, &path)
        {
            continue;
        }
        let mut prune = || -> Result<Option<u64>, FsError> {
            let meta = directory.metadata_at(&name, false)?;
            if meta.kind != FileKind::Directory {
                return Ok(None);
            }
            let child = directory.open_verified_directory(&name)?;
            if contains_repository(&child)? {
                return Ok(None);
            }
            let contains_layout_root = layout_roots.iter().any(|root| root.starts_with(&path));
            if !contains_layout_root
                && (policy
                    .regenerable
                    .iter()
                    .any(|configured| name == OsStr::new(configured))
                    || is_default_regenerable(&path))
                && !protected.ancestors.contains(&path)
                && path
                    .ancestors()
                    .any(|ancestor| protected.ignored.contains(ancestor))
                && !kept::keeps(policy.excluded_paths, &child, root, &path, should_stop)?
            {
                let bytes = prune_output(directory, &name, policy, should_stop)?;
                Ok(Some(bytes))
            } else {
                // Ignored output is not reviewable work: walking it must not
                // exhaust the preview budget and turn a refusal that names it
                // into an entry-limit error. Removal still bounds every
                // directory and proves the tree disposable before deleting it.
                let ignored = path
                    .ancestors()
                    .any(|ancestor| protected.ignored.contains(ancestor));
                let unbounded;
                let walk = if ignored {
                    unbounded = PreviewWalk::new(false);
                    &unbounded
                } else {
                    preview_walk
                };
                walk_output(
                    &child,
                    root,
                    &path,
                    policy,
                    layout_roots,
                    protected,
                    report,
                    depth + 1,
                    walk,
                    should_stop,
                )?;
                Ok(None)
            }
        };
        match prune() {
            Ok(Some(bytes)) => report.push(OutputEntry {
                bytes,
                path: root.join(path),
                removed: !policy.dry_run,
                reason: if policy.dry_run {
                    "would_remove"
                } else {
                    "removed"
                }
                .into(),
            }),
            Ok(None) => {}
            Err(error @ FsError::Cancelled { .. }) => return Err(error),
            Err(error) => report.push(OutputEntry {
                bytes: 0,
                path: root.join(path),
                removed: false,
                reason: error.to_string(),
            }),
        }
    }
    Ok(())
}

/// Provenant's own lane scratch is regenerable without a project declaration.
/// The walker still prunes it only when Git reports it ignored, and only with
/// the same writer custody and census proof as declared output.
fn is_default_regenerable(path: &Path) -> bool {
    path == Path::new(provenant_config::repository_files::SCRATCH)
}

/// A .git file or directory marks a protected repository boundary, and so do
/// the parts of a bare repository. Two are enough, so a damaged one counts too.
fn contains_repository(directory: &Directory) -> Result<bool, FsError> {
    let holds = |name: &str| match directory.metadata_at(OsStr::new(name), false) {
        Ok(_) => Ok(true),
        Err(error) if error.is_not_found() => Ok(false),
        Err(error) => Err(error),
    };
    let mut parts = 0;
    for name in ["HEAD", "objects", "refs"] {
        parts += usize::from(holds(name)?);
    }
    Ok(parts >= 2 || holds(".git")?)
}

// Real time bounds the idle proof; explicit removal needs only repository protection.
#[allow(clippy::disallowed_methods)]
fn check_output_before(
    directory: &Directory,
    before: i128,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<(), FsError> {
    check_output_bounded(
        directory,
        before,
        &mut 1_000_000,
        std::time::Instant::now(),
        should_stop,
    )
}

fn check_output_bounded(
    directory: &Directory,
    before: i128,
    remaining: &mut usize,
    started: std::time::Instant,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<(), FsError> {
    if before == i128::MAX {
        return protect_repositories(directory, 0, should_stop);
    }
    if newest_bounded(directory, 0, remaining, started, should_stop)? >= before {
        return Err(FsError::RaceRefused {
            name: "recent output".into(),
        });
    }
    Ok(())
}

fn protect_repositories(
    directory: &Directory,
    depth: usize,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<(), FsError> {
    if should_stop() {
        return Err(FsError::Cancelled {
            path: directory.current_path()?,
        });
    }
    if depth >= 64 {
        return Err(FsError::EntryLimit { limit: 64 });
    }
    if contains_repository(directory)? {
        return Err(FsError::RaceRefused {
            name: ".git".into(),
        });
    }
    for name in entry_names_until(directory, 100_000, should_stop)? {
        if should_stop() {
            return Err(FsError::Cancelled {
                path: directory.current_path()?,
            });
        }
        if directory.metadata_at(&name, false)?.kind == FileKind::Directory {
            protect_repositories(
                &directory.open_verified_directory(&name)?,
                depth + 1,
                should_stop,
            )?;
        }
    }
    Ok(())
}

fn newest_bounded(
    directory: &Directory,
    depth: usize,
    remaining: &mut usize,
    started: std::time::Instant,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<i128, FsError> {
    if should_stop() {
        return Err(FsError::Cancelled {
            path: directory.current_path()?,
        });
    }
    if depth >= 64 {
        return Err(FsError::EntryLimit { limit: 64 });
    }
    if contains_repository(directory)? {
        return Err(FsError::RaceRefused {
            name: ".git".into(),
        });
    }
    let mut time = directory.metadata()?.modified_ns;
    for name in entry_names_until(directory, 100_000, should_stop)? {
        if should_stop() {
            return Err(FsError::Cancelled {
                path: directory.current_path()?,
            });
        }
        if *remaining == 0 || started.elapsed() >= std::time::Duration::from_secs(5) {
            return Err(FsError::EntryLimit { limit: 1_000_000 });
        }
        *remaining -= 1;
        let meta = directory.metadata_at(&name, false)?;
        time = time.max(meta.modified_ns);
        if meta.kind == FileKind::Directory {
            time = time.max(newest_bounded(
                &directory.open_verified_directory(&name)?,
                depth + 1,
                remaining,
                started,
                should_stop,
            )?);
        }
    }
    Ok(time)
}

fn prune_output(
    parent: &Directory,
    name: &OsStr,
    policy: &WorktreeGcPolicy<'_>,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<u64, FsError> {
    let directory = parent.open_verified_directory(name)?;
    let identity = directory.metadata()?;
    if policy.dry_run {
        // A declared output tree is already proven disposable. Measure it with
        // the same limits removal uses rather than the outer preview budget:
        // ignored output (target/, node_modules/) must not exhaust a scan of
        // the worktree that declared it.
        let walk = PreviewWalk::new(false);
        let newest = walk.newest(&directory, 0, true)?;
        if newest >= policy.written_before_ns {
            return Err(FsError::RaceRefused {
                name: "recent output".into(),
            });
        }
        return allocated_tree(&directory, 0, &walk);
    }
    check_output_before(&directory, policy.written_before_ns, should_stop)?;
    if should_stop() {
        return Err(FsError::Cancelled {
            path: directory.current_path()?,
        });
    }
    let staging_name = temporary_name()?;
    parent.mkdir(&staging_name, 0o700)?;
    let staging = parent.open_verified_directory(&staging_name)?;
    let payload = PayloadTree::claim(parent, &staging_name, &staging.metadata()?)?;
    // A private parent grants payload disposal without changing the original
    // directory's permissions or following links in the output tree.
    if let Err(error) = parent.rename_noreplace(name, &staging, OsStr::new("output")) {
        parent.rmdir(&staging_name)?;
        return Err(error);
    }
    let mut removed = || -> Result<u64, FsError> {
        let detached = payload.child(OsStr::new("output"))?;
        if !identity.same_identity(&detached.metadata()?) {
            return Err(FsError::RaceRefused { name: name.into() });
        }
        check_output_before(detached.directory(), policy.written_before_ns, should_stop)?;
        let bytes = identity
            .allocated
            .saturating_add(remove_output(&detached, 0, should_stop)?);
        if should_stop() {
            return Err(FsError::Cancelled {
                path: detached.directory().current_path()?,
            });
        }
        payload.rmdir(OsStr::new("output"))?;
        Ok(bytes)
    };
    let bytes = match removed() {
        Ok(bytes) => bytes,
        Err(error) => {
            staging.rename_noreplace(OsStr::new("output"), parent, name)?;
            parent.rmdir(&staging_name)?;
            return Err(error);
        }
    };
    parent.rmdir(&staging_name)?;
    parent.sync()?;
    Ok(bytes)
}

pub(super) fn dispose_archive_tree(tree: &PayloadTree) -> Result<(), FsError> {
    tree.make_writable()?;
    for name in tree.entries()? {
        let name = name?;
        if tree.metadata_at(&name)?.kind == FileKind::Directory {
            tree.directory().make_owner_accessible_at(&name)?;
            dispose_archive_tree(&tree.child(&name)?)?;
            tree.rmdir(&name)?;
        } else {
            tree.unlink(&name)?;
        }
    }
    Ok(())
}

pub(super) fn entry_names_until(
    directory: &Directory,
    limit: usize,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<OsString>, FsError> {
    let mut names = Vec::new();
    for entry in directory.entries()? {
        if should_stop() {
            return Err(FsError::Cancelled {
                path: directory.current_path()?,
            });
        }
        let name = entry?;
        if names.len() == limit {
            return Err(FsError::EntryLimit { limit });
        }
        names.push(name);
    }
    Ok(names)
}

fn remove_output(
    tree: &PayloadTree,
    depth: usize,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<u64, FsError> {
    if should_stop() {
        return Err(FsError::Cancelled {
            path: tree.directory().current_path()?,
        });
    }
    if depth >= 64 {
        return Err(FsError::EntryLimit { limit: 64 });
    }
    if contains_repository(tree.directory())? {
        return Err(FsError::RaceRefused {
            name: ".git".into(),
        });
    }
    let mut bytes = 0_u64;
    tree.make_writable()?;
    for name in entry_names_until(tree.directory(), 100_000, should_stop)? {
        if should_stop() {
            return Err(FsError::Cancelled {
                path: tree.directory().current_path()?,
            });
        }
        let metadata = tree.metadata_at(&name)?;
        bytes = bytes.saturating_add(metadata.allocated);
        if metadata.kind == FileKind::Directory {
            bytes =
                bytes.saturating_add(remove_output(&tree.child(&name)?, depth + 1, should_stop)?);
            if should_stop() {
                return Err(FsError::Cancelled {
                    path: tree.directory().current_path()?,
                });
            }
            tree.rmdir(&name)?;
        } else {
            tree.unlink(&name)?;
        }
    }
    Ok(bytes)
}

/// Prove all ignored paths are disposable before removing any output.
/// The caller holds writer custody.
pub(super) fn prepare_removal(
    context: &WorktreeContext<'_>,
    repo: &VerifiedRepo,
    settings: &provenant_config::ProjectGcSettings,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    prepare_removal_before(context, repo, settings, false, cancel)
}

/// Preview exactly the same ignored-output eligibility as actual removal.
pub(super) fn precheck_removal(
    context: &WorktreeContext<'_>,
    repo: &VerifiedRepo,
    settings: &provenant_config::ProjectGcSettings,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    prepare_removal_before(context, repo, settings, true, cancel)
}

fn prepare_removal_before(
    context: &WorktreeContext<'_>,
    repo: &VerifiedRepo,
    settings: &provenant_config::ProjectGcSettings,
    preview_only: bool,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    let ports =
        provenant_config::PortTable::read_for(context.layout.project(), &context.host_state()?)
            .map_err(WorktreeError::PortConfiguration)?;
    let layout_roots = ports.worktree_layout.roots;
    let protected = output_protection(context, repo, &settings.keep, cancel)?;
    let mut policy = WorktreeGcPolicy {
        upstream: None,
        terminal: &|_| true,
        no_live_lanes: &|_| true,
        regenerable: &settings.regenerable,
        keep: &settings.keep,
        written_before_ns: i128::MAX,
        dry_run: true,
        include_foreign: false,
        retirement_port: None,
        retirement_feeds: None,
        mode: CollectionMode::Outputs,
        proof: None,
        upstream_reference: None,
        integration_patterns: &[],
        excluded_paths: &settings.keep_paths,
    };
    let mut output = Vec::new();
    let preview_walk = PreviewWalk::new(true);
    let mut should_stop = || cancel.is_cancelled();
    walk_output(
        repo.root_dir(),
        repo.root_path(),
        Path::new(""),
        &policy,
        &layout_roots,
        &protected,
        &mut output,
        0,
        &preview_walk,
        &mut should_stop,
    )?;
    if !clean_after_preview(
        context,
        repo,
        repo.root_path(),
        &output,
        cancel,
        &preview_walk,
    )? {
        let status = run_git(context, repo, GitRead::StatusIncludingIgnored, cancel)?;
        let planned: Vec<_> = output
            .iter()
            .filter(|entry| entry.reason == "would_remove")
            .collect();
        let paths = parse_porcelain_v2_z(&status.stdout.bytes)
            .map_err(|_| WorktreeError::InvalidOutput)?
            .into_iter()
            .filter(|record| {
                !planned.iter().any(|entry| {
                    repo.root_path()
                        .join(OsStr::from_bytes(&record.path))
                        .starts_with(&entry.path)
                })
            })
            .take(5)
            .map(|record| String::from_utf8_lossy(&record.path).into_owned())
            .collect::<Vec<_>>();
        return Err(WorktreeError::IgnoredPaths(paths.join(", ")));
    }
    if preview_only {
        return Ok(());
    }
    policy.dry_run = false;
    output.clear();
    walk_output(
        repo.root_dir(),
        repo.root_path(),
        Path::new(""),
        &policy,
        &layout_roots,
        &protected,
        &mut output,
        0,
        &preview_walk,
        &mut should_stop,
    )?;
    Ok(())
}

fn output_protection(
    context: &WorktreeContext<'_>,
    repo: &VerifiedRepo,
    keep: &[String],
    cancel: &CancelToken,
) -> Result<ProtectedPaths, WorktreeError> {
    let mut protected = ProtectedPaths::new(keep);
    let index = run_git(
        context,
        repo,
        GitRead::IndexEntries { paths: Vec::new() },
        cancel,
    )?;
    if exit_code(&index)? != 0 {
        return Err(WorktreeError::UnknownWriter);
    }
    for entry in
        parse_index_entries(&index.stdout.bytes).map_err(|_| WorktreeError::InvalidOutput)?
    {
        let entry = entry.map_err(|_| WorktreeError::InvalidOutput)?;
        protected.insert(Path::new(
            std::str::from_utf8(entry.path).map_err(|_| WorktreeError::InvalidOutput)?,
        ));
    }
    protect_nonignored(context, repo, &mut protected, cancel)?;
    Ok(protected)
}

/// An untracked directory named target is not a declaration of disposability.
fn protect_nonignored(
    context: &WorktreeContext<'_>,
    repo: &VerifiedRepo,
    protected: &mut ProtectedPaths,
    cancel: &CancelToken,
) -> Result<(), WorktreeError> {
    let status = run_git(context, repo, GitRead::StatusIncludingIgnored, cancel)?;
    if exit_code(&status)? != 0 {
        return Err(WorktreeError::UnknownWriter);
    }
    for record in
        parse_porcelain_v2_z(&status.stdout.bytes).map_err(|_| WorktreeError::InvalidOutput)?
    {
        let path =
            Path::new(std::str::from_utf8(&record.path).map_err(|_| WorktreeError::InvalidOutput)?);
        if !path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            return Err(WorktreeError::InvalidOutput);
        }
        if record.kind == StatusKind::Ignored {
            protected.ignored.insert(path.to_owned());
        } else {
            protected.insert(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod lapsed_retention_tests {
    use super::*;

    fn holder(byte: u8) -> provenant_core::AttemptId {
        provenant_core::AttemptId::from_bytes([byte; 16])
    }

    #[test]
    fn gc_retains_lapsed_uncommitted_files_not_live_work() {
        let lapsed = holder(1);
        // A terminal holder has a recorded reservation but no live observation.
        assert_eq!(lapsed_holder(None, Some(lapsed)), Some(lapsed));
        // An unreachable holder also lapses once its grace has expired.
        assert_eq!(lapsed_holder(None, Some(holder(2))), Some(holder(2)));
        // A live lease is guarded instead; nothing is retained behind its back.
        assert_eq!(
            lapsed_holder(Some((Some(lapsed), true)), Some(lapsed)),
            None
        );
        // No reservation means no prior holder to retain for.
        assert_eq!(lapsed_holder(None, None), None);
    }

    #[test]
    fn retained_files_are_keyed_by_attempt_under_state() {
        let root = Path::new("/host/state");
        let attempt = holder(3);
        let expected = format!("/host/state/retained/{attempt}");
        assert_eq!(
            retained_uncommitted_dir(root, attempt),
            PathBuf::from(&expected)
        );
        // A different holder has a disjoint retained directory, so a handover
        // never overwrites the files kept from a prior attempt.
        assert_ne!(
            retained_uncommitted_dir(root, holder(4)),
            retained_uncommitted_dir(root, attempt)
        );
    }

    #[test]
    fn declared_output_is_measured_past_the_preview_budget() {
        // One directory of ignored output with more entries than an outer
        // preview scan allows. Declared output must still be measurable, or a
        // merged worktree full of node_modules can never be removed.
        let temp = tempfile::tempdir().unwrap();
        let root = Directory::open_anchor(temp.path()).unwrap();
        root.mkdir(OsStr::new("node_modules"), 0o700).unwrap();
        let output = root
            .open_verified_directory(OsStr::new("node_modules"))
            .unwrap();
        let path = output.current_path().unwrap();
        for index in 0..20_001 {
            std::fs::write(path.join(format!("entry-{index}")), b"x").unwrap();
        }
        let policy = WorktreeGcPolicy {
            upstream: None,
            mode: CollectionMode::Outputs,
            proof: None,
            upstream_reference: None,
            terminal: &|_| true,
            no_live_lanes: &|_| true,
            regenerable: &[],
            keep: &[],
            written_before_ns: i128::MAX,
            dry_run: true,
            include_foreign: false,
            retirement_port: None,
            retirement_feeds: None,
            integration_patterns: &[],
            excluded_paths: &[],
        };
        let bytes = prune_output(&root, OsStr::new("node_modules"), &policy, &mut || false)
            .expect("declared output is measurable");
        assert!(bytes > 0);
    }
}
