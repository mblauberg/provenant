//! Closed, bounded Git reads and separately typed Git custody mutations.
use crate::repo::{
    GitRefName, GitRevision, ReadOnlyRepo, RepoError, RepoObjectFormat, RepoPath, RepoPathError,
    RepoProbeData, VerifiedRepo, VerifiedWorktree,
};
use crate::transport::{
    self, ConfigContext, ConfigEntry, GitConfigCause, LaneRoots, TransportError, unreadable,
};
use provenant_core::{CancelToken, DurationMicros, GitOid, Pause, ThreadPause};
use provenant_os::{
    exec::{ExecError, ExecOptions, ExecOutcome, Executor, StreamPolicy, Termination},
    fs::{Directory, FileKind, FsError, Metadata, canonicalize, effective_uid},
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;

const DEFAULT_STREAM_LIMIT: usize = 8 * 1024 * 1024;
const MAX_STREAM_LIMIT: usize = 64 * 1024 * 1024;
const DEFAULT_TERMINATE_GRACE: Duration = Duration::from_millis(250);
const DEFAULT_REAP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_UTILITY_TIMEOUT: Duration = Duration::from_secs(provenant_core::MAX_LANE_RUNTIME_SECONDS);
const MAX_CLEANUP_BUDGET: Duration = Duration::from_secs(2);
const MAX_GIT_LOG: u64 = 1000;
const MAX_LANE_CONFIG_FILES: usize = 32;
/// The longest bounded Git stderr excerpt, in characters.
const MAX_FETCH_STDERR: usize = 1024;
/// Bound retries for Git's own lock files. Each attempt shares one operation
/// deadline, so a contending process never turns a short mutation into a queue.
const GIT_LOCK_MAX_ATTEMPTS: usize = 5;
const GIT_LOCK_BACKOFF_START: Duration = Duration::from_millis(50);
static GIT_LOCK_JITTER: AtomicU64 = AtomicU64::new(0);
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";
const GIT_COMMON: &[&str] = &[
    "--no-pager",
    "--no-optional-locks",
    "--literal-pathspecs",
    "-c",
    "submodule.recurse=false",
    "-c",
    "diff.ignoreSubmodules=all",
];
const GIT_CONFIG_OVERRIDES: [(&str, &str); 13] = [
    ("core.hooksPath", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("protocol.allow", "never"),
    ("log.showSignature", "false"),
    ("core.attributesFile", "/dev/null"),
    ("status.submoduleSummary", "false"),
    ("diff.external", ""),
    ("diff.trustExitCode", "false"),
    ("credential.helper", ""),
    ("credential.interactive", "false"),
    ("extensions.worktreeConfig", "true"),
    ("core.bare", "false"),
    ("core.fsmonitorHookVersion", "0"),
];

#[derive(Debug, Error)]
pub enum UtilityError {
    #[error("invalid pinned {tool} executable")]
    InvalidExecutable { tool: &'static str },
    #[error("utility home must be an absolute private directory")]
    InvalidHome,
    #[error("utility budget is outside its supported bounds")]
    InvalidBudget,
    #[error("utility operation has an invalid or unsupported value")]
    InvalidOperationValue,
    #[error("repository Git configuration could not be read: {cause}")]
    UnreadableGitConfiguration { cause: GitConfigCause },
    /// A core config command failure. `Display` names the command and the
    /// underlying failure in one self-contained message, and it exposes no
    /// `source`, so a chain-walking printer cannot drop or repeat the cause.
    #[error("{context}: {cause}")]
    ConfigCommand {
        context: provenant_os::git_config::ConfigContext,
        cause: Box<UtilityError>,
    },
    #[error(
        "Git configuration {key} comes from {file}, a location lanes can write, and cannot be neutralised; remove that include or move the file out of the project"
    )]
    LaneConfiguration {
        file: &'static str,
        key: &'static str,
    },
    #[error("pinned Git does not support a verified attribute source")]
    AttributeSourceUnsupported,
    #[error("verified repository was not opened with its required Git probes")]
    UnprobedRepository,
    #[error("utility {stream} exceeded its capture limit; output cannot be used as evidence")]
    Truncated { stream: &'static str },
    #[error("utility command timed out; output cannot be used as evidence")]
    TimedOut,
    #[error("utility read was cancelled; output cannot be used as evidence")]
    Cancelled,
    #[error("utility process was signalled; output cannot be used as evidence")]
    Signalled { signal: i64 },
    #[error("utility capture or transport reported data loss; output cannot be used as evidence")]
    Incomplete,
    #[error("fetching remote branch failed with exit status {status}: {stderr}")]
    FetchFailed { status: i64, stderr: String },
    #[error(
        "setting branch configuration failed with exit status {status} (lock contention: {lock_contention})"
    )]
    ConfigFailed { status: i64, lock_contention: bool },
    #[error(
        "setting branch configuration timed out after {attempts} attempts waiting out lock contention"
    )]
    ConfigLockTimedOut { attempts: usize },
    #[error("{operation} timed out after {attempts} attempts waiting out Git lock contention")]
    GitLockTimedOut {
        operation: &'static str,
        attempts: usize,
    },
    #[error(transparent)]
    Transport(TransportError),
    #[error(transparent)]
    Repo(#[from] RepoError),
    #[error(transparent)]
    Path(#[from] RepoPathError),
    #[error(transparent)]
    Filesystem(#[from] FsError),
    #[error(transparent)]
    Execution(#[from] ExecError),
}

impl From<TransportError> for UtilityError {
    fn from(error: TransportError) -> Self {
        // A config read that failed while parsing or traversing carries its
        // context in the transport error; surface it as the same typed,
        // secret-free cause as a direct config-read failure instead of hiding
        // it behind the transparent transport variant.
        match error {
            TransportError::Unreadable { cause } => Self::UnreadableGitConfiguration { cause },
            error => Self::Transport(error),
        }
    }
}

fn core_config_error(error: provenant_os::git_config::ConfigError<UtilityError>) -> UtilityError {
    config_context_error(error.context, error.source)
}

/// A bootstrap bare-setting read already returns a typed config outcome: a
/// named `ConfigCommand`, or a timeout/cancellation that must keep its own
/// variant. Propagate it unchanged. Re-wrapping it as `unreadable_config` would
/// name the file and key a second time, cut its source chain and retype a
/// timeout or cancellation as a config read failure.
fn bare_setting_error(error: crate::worktrees::WorktreeError, config: &Path) -> UtilityError {
    match error {
        crate::worktrees::WorktreeError::Utility(error) => error,
        crate::worktrees::WorktreeError::GitConfigRead(error) => core_config_error(*error),
        error => UtilityError::unreadable_config(
            "classify local core.bare",
            Some(config),
            Some("core.bare"),
            error,
        ),
    }
}

/// Attach a config command's context without rewriting typed execution
/// outcomes: a timeout, cancellation or lock exhaustion is never a "could not
/// be read" failure.
fn config_context_error(
    context: provenant_os::git_config::ConfigContext,
    error: UtilityError,
) -> UtilityError {
    match error {
        error @ (UtilityError::TimedOut
        | UtilityError::Cancelled
        | UtilityError::Signalled { .. }
        | UtilityError::Truncated { .. }
        | UtilityError::Incomplete
        | UtilityError::GitLockTimedOut { .. }
        | UtilityError::ConfigLockTimedOut { .. }) => error,
        UtilityError::Execution(ExecError::Cancelled) => UtilityError::Cancelled,
        source => UtilityError::ConfigCommand {
            context,
            cause: Box::new(source),
        },
    }
}

impl UtilityError {
    /// Build a config-read failure whose cause names only the operation, file
    /// and key. Callers must never pass config values as `detail`.
    pub(crate) fn unreadable_config(
        operation: &'static str,
        file: Option<&Path>,
        key: Option<&'static str>,
        detail: impl std::fmt::Display,
    ) -> Self {
        Self::UnreadableGitConfiguration {
            cause: GitConfigCause::new(operation, file, key, detail),
        }
    }

    /// The error's fixed text, for a variant whose text names no path, value,
    /// Git output or source error. Edges may disclose it as a failure's cause.
    pub fn safe_cause(&self) -> Option<&'static str> {
        Some(match self {
            Self::InvalidHome => "utility home must be an absolute private directory",
            Self::InvalidBudget => "utility budget is outside its supported bounds",
            Self::InvalidOperationValue => "utility operation has an invalid or unsupported value",
            Self::UnreadableGitConfiguration { .. } => {
                "repository Git configuration could not be read"
            }
            Self::AttributeSourceUnsupported => {
                "pinned Git does not support a verified attribute source"
            }
            Self::UnprobedRepository => {
                "verified repository was not opened with its required Git probes"
            }
            Self::TimedOut => "utility command timed out; output cannot be used as evidence",
            Self::Cancelled => "utility read was cancelled; output cannot be used as evidence",
            Self::Incomplete => {
                "utility capture or transport reported data loss; output cannot be used as evidence"
            }
            Self::Repo(error) => return error.safe_cause(),
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtilityBudget {
    timeout: Duration,
    terminate_grace: Duration,
    reap_timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
}

impl UtilityBudget {
    pub fn new(
        timeout: Duration,
        terminate_grace: Duration,
        reap_timeout: Duration,
        stdout_limit: usize,
        stderr_limit: usize,
    ) -> Result<Self, UtilityError> {
        if timeout.is_zero()
            || timeout > MAX_UTILITY_TIMEOUT
            || terminate_grace > MAX_CLEANUP_BUDGET
            || reap_timeout > MAX_CLEANUP_BUDGET
            || stdout_limit == 0
            || stderr_limit == 0
            || stdout_limit > MAX_STREAM_LIMIT
            || stderr_limit > MAX_STREAM_LIMIT
            || timeout
                .checked_add(terminate_grace)
                .and_then(|value| value.checked_add(reap_timeout))
                .is_none()
        {
            return Err(UtilityError::InvalidBudget);
        }
        Ok(Self {
            timeout,
            terminate_grace,
            reap_timeout,
            stdout_limit,
            stderr_limit,
        })
    }

    /// Restrict stdout for a specific read without widening the caller's budget.
    pub(crate) fn with_stdout_cap(self, cap: usize) -> Result<Self, UtilityError> {
        if cap == 0 || cap > MAX_STREAM_LIMIT {
            return Err(UtilityError::InvalidBudget);
        }
        Ok(Self {
            stdout_limit: self.stdout_limit.min(cap),
            ..self
        })
    }

    /// Restrict a utility read to the remaining command deadline.
    pub fn with_timeout_cap(self, cap: Duration) -> Result<Self, UtilityError> {
        if cap.is_zero() {
            return Err(UtilityError::InvalidBudget);
        }
        Ok(Self {
            timeout: self.timeout.min(cap),
            ..self
        })
    }

    pub fn bounded(timeout: Duration) -> Result<Self, UtilityError> {
        Self::new(
            timeout,
            DEFAULT_TERMINATE_GRACE,
            DEFAULT_REAP_TIMEOUT,
            DEFAULT_STREAM_LIMIT,
            DEFAULT_STREAM_LIMIT,
        )
    }

    /// This attempt's share of a deadline the whole operation shares: the
    /// timeout never exceeds the time still left. A share is refused when no
    /// time remains, because a zero timeout would fail a spawn outright.
    fn attempt_share(self, remaining: Duration) -> Option<Self> {
        if remaining.is_zero() {
            None
        } else {
            Some(Self {
                timeout: self.timeout.min(remaining),
                ..self
            })
        }
    }
}

/// Object kinds permitted for raw publication evidence. No caller supplies a
/// cat-file mode, format string or revision expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitObjectKind {
    Commit,
    Blob,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitRead {
    DirtyPatch,
    /// Added and removed line counts for tracked changes as NUL-delimited
    /// `added\tremoved\tpath` records, so content beginning with `+++` or
    /// `---` is counted as ordinary added or removed lines.
    Numstat,
    IndexPatch,
    Untracked,
    MergeTree {
        target: GitOid,
        head: GitOid,
    },
    IsShallow,
    CommitTime {
        tip: GitOid,
    },
    PushPatch {
        base: Option<GitOid>,
        head: GitOid,
    },
    Status,
    StatusIncludingIgnored,
    RevParseHead,
    ResolveRef {
        name: GitRefName,
    },
    /// Read only the ref OID, before quarantined object content is verified.
    ResolveRefOid {
        name: GitRefName,
    },
    /// Resolve the tree of an already identified commit.
    ResolveCommitTree {
        oid: GitOid,
    },
    ResolveRevision {
        revision: GitRevision,
    },
    SymbolicRevision {
        revision: GitRevision,
    },
    Diff {
        base: GitOid,
        head: GitOid,
        paths: Vec<RepoPath>,
    },
    ChangedPaths {
        base: GitOid,
        head: GitOid,
    },
    /// Staged changes against HEAD with their modes.
    StagedModes,
    /// Staged paths in a separately recorded attempt index, compared with its
    /// private branch tip while using this repository's verified Git config and
    /// object database.
    AttemptIndex {
        index: PathBuf,
        head: GitOid,
    },
    /// Changed paths with their old and new modes (`diff --raw`).
    ChangedModes {
        base: GitOid,
        head: GitOid,
    },
    DiffIndex {
        paths: Vec<RepoPath>,
    },
    DiffWorktree {
        paths: Vec<RepoPath>,
    },
    Log {
        base: GitOid,
        head: GitOid,
        limit: u64,
    },
    WorktreeList,
    /// List registrations with the verified common repository's bare setting.
    WorktreeListBare,
    BranchTips,
    /// The configured remote names, as Git reports them: includes, section case
    /// and quoted names follow Git rather than a hand-parsed config file.
    RemoteNames,
    /// Read remote-tracking refs for branch-name collision checks.
    RemoteBranchTips,
    FirstParentHistory {
        tip: GitOid,
    },
    MergeBase {
        left: GitOid,
        right: GitOid,
    },
    /// Exit(0) means ancestor, Exit(1) means not an ancestor. Other exits are
    /// Git errors; signal termination is rejected by `run_utility`.
    MergeBaseIsAncestor {
        ancestor: GitOid,
        tip: GitOid,
    },
    /// Enumerate every entry, with its raw blob size, in one selected tree.
    AllTreeEntries {
        oid: GitOid,
    },
    RawObject {
        kind: GitObjectKind,
        oid: GitOid,
    },
    /// Read many blobs through one `cat-file --batch` process. Standard output
    /// is `<oid> blob <size>\n<bytes>\n` per object, in request order, or
    /// `<oid> missing\n`. The caller bounds the batch to its stdout budget.
    BlobBatch {
        oids: Vec<GitOid>,
    },
    /// All selected commits, including merge side branches, excluding base.
    /// The caller separately verifies ancestry and a nonempty result.
    AncestorRange {
        base: GitOid,
        head: GitOid,
    },
    /// Print `head` when no commit in `tips` contains it, and nothing when one
    /// does, in one process however many tips there are. A tip this repository
    /// lacks contains nothing.
    Uncontained {
        head: GitOid,
        tips: Vec<GitOid>,
    },
    /// Count commits reachable from `head` but not `base` without emitting the
    /// commit list. Used for bounded, advisory checkout freshness warnings.
    AncestorCount {
        base: GitOid,
        head: GitOid,
    },
    TreeEntries {
        oid: GitOid,
        prefix: RepoPath,
    },
    IndexEntries {
        paths: Vec<RepoPath>,
    },
    /// Every index entry with the tag that shows its assume-unchanged and
    /// skip-worktree flags.
    IndexFlags,
    IndexBlob {
        path: RepoPath,
    },
    Blob {
        oid: GitOid,
        path: RepoPath,
    },
}

/// Longest command label a refusal quotes; path lists are cut, not omitted.
const COMMAND_LABEL_LIMIT: usize = 160;

impl GitRead {
    /// The Git subcommand and arguments this read runs, without the repository
    /// and hardening options every read shares, for naming a failed read.
    pub fn command_label(&self) -> String {
        let label = git_read_tail(self.clone()).map_or_else(
            |_| format!("{self:?}"),
            |tail| {
                tail.iter()
                    .map(|part| part.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ")
            },
        );
        match label.char_indices().nth(COMMAND_LABEL_LIMIT) {
            Some((end, _)) => format!("{}...", &label[..end]),
            None => label,
        }
    }
}

/// A closed mutation set. It is crate-private: callers receive only the
/// narrower policy services that own each operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GitMutation {
    BundleCreate {
        output: PathBuf,
        reference: GitRefName,
    },
    CreatePreservationRef {
        reference: GitRefName,
        tip: GitOid,
    },
    DiscardWorktree {
        path: PathBuf,
    },
    FastForward {
        head: GitOid,
    },
    WorktreeAdd {
        branch: GitRefName,
        base: Option<GitOid>,
        path: PathBuf,
        create_branch: bool,
    },
    WorktreeRemove {
        path: PathBuf,
    },
    SetBranchConfig {
        branch: GitRefName,
        field: provenant_os::git_config::BranchField,
        value: String,
    },
    DeleteRef {
        name: GitRefName,
        expected_old_oid: GitOid,
    },
}

/// Pinned absolute utility tools and a verified private home. No environment
/// from the parent process is inherited by a child.
pub struct UtilityRuntime {
    git: ExecutablePin,
    home: PrivateHome,
    /// Lane-writable locations beyond those derived from the repository, such
    /// as the run state directory that holds lane scratch.
    lane_roots: LaneRoots,
    /// Explicit host config root for effective project and host port declarations.
    host_state: PathBuf,
    host_state_available: bool,
}

/// Where a run's lane scratch and provider state live below the state
/// directory: lanes write there, and the user's config never should. The
/// temporary lane scratch now lives in `attempt-scratch/<id>/tmp` (#3947);
/// `attempts` and `children` remain for retained scratch and provider state.
pub fn lane_state_roots(state: &Path) -> Vec<PathBuf> {
    vec![
        state.join("attempts"),
        state.join("children"),
        state.join("attempt-scratch"),
    ]
}

/// Canonical project location and its verified Git origin, when present.
pub struct DiscoveredProject {
    pub location: provenant_config::ProjectLocation,
    pub repository: Option<VerifiedRepo>,
}

impl UtilityRuntime {
    /// Closed Git reads with HOME/TMPDIR pointing at a non-directory. This
    /// requires no state or temporary-directory creation and grants no mutation.
    /// The explicit host state is read only when repository lane roots are derived.
    pub fn read_only(
        git: impl AsRef<Path>,
        host_state: impl AsRef<Path>,
    ) -> Result<Self, UtilityError> {
        Ok(Self {
            git: ExecutablePin::new(git.as_ref(), "git")?,
            home: PrivateHome {
                path: PathBuf::from("/dev/null"),
                identity: None,
            },
            lane_roots: LaneRoots::default(),
            host_state: host_state.as_ref().to_owned(),
            host_state_available: true,
        })
    }

    /// Closed Git reads for callers that have no host state directory.
    pub fn read_only_without_host_state(git: impl AsRef<Path>) -> Result<Self, UtilityError> {
        let mut runtime = Self::read_only(git, "/dev/null")?;
        runtime.host_state_available = false;
        Ok(runtime)
    }
    /// Open a Git utility using the supplied host state for port declarations.
    pub fn new(
        git: impl AsRef<Path>,
        home: impl AsRef<Path>,
        host_state: impl AsRef<Path>,
    ) -> Result<Self, UtilityError> {
        Ok(Self {
            git: ExecutablePin::new(git.as_ref(), "git")?,
            home: PrivateHome::new(home.as_ref())?,
            lane_roots: LaneRoots::default(),
            host_state: host_state.as_ref().to_owned(),
            host_state_available: true,
        })
    }

    /// The pinned Git locator, for callers that run Git themselves.
    pub fn git_program_path(&self) -> &Path {
        &self.git.locator
    }

    /// Add locations that lanes can write, beyond the worktrees and scratch
    /// that follow from the repository itself.
    #[must_use]
    pub fn with_lane_roots(mut self, roots: impl IntoIterator<Item = PathBuf>) -> Self {
        self.lane_roots = LaneRoots::new(roots);
        self
    }

    /// Resolve the project layout with local bare provenance classified against
    /// the same bootstrap roots used to enforce lane configuration ownership.
    pub fn project_layout_for_repository(
        &self,
        executor: &dyn Executor,
        repo: &VerifiedRepo,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<crate::worktrees::ProjectLayout, UtilityError> {
        self.project_layout_for_repository_with_binding(executor, repo, None, budget, cancel)
    }

    /// Resolve a repository layout using a binding already established by the
    /// caller. Lane contexts may have an isolated state root that cannot
    /// re-enumerate the host's project registry.
    pub fn project_layout_for_bound_repository(
        &self,
        executor: &dyn Executor,
        repo: &VerifiedRepo,
        binding: &provenant_config::ProjectBinding,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<crate::worktrees::ProjectLayout, UtilityError> {
        if binding.common_dir() != repo.common_git_dir() {
            return Err(UtilityError::unreadable_config(
                "verify bound repository common directory",
                Some(binding.common_dir()),
                Some("core.bare"),
                "bound common directory does not match the repository",
            ));
        }
        self.project_layout_for_repository_with_binding(
            executor,
            repo,
            Some(binding),
            budget,
            cancel,
        )
    }

    fn project_layout_for_repository_with_binding(
        &self,
        executor: &dyn Executor,
        repo: &VerifiedRepo,
        bound: Option<&provenant_config::ProjectBinding>,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<crate::worktrees::ProjectLayout, UtilityError> {
        if repo.is_bare() {
            let location =
                provenant_config::ProjectLocation::new(repo.common_git_dir()).map_err(|error| {
                    UtilityError::unreadable_config(
                        "resolve bare project location",
                        Some(repo.common_git_dir()),
                        None,
                        error,
                    )
                })?;
            let binding = match bound {
                Some(binding) => binding.clone(),
                None if self.host_state_available => {
                    provenant_config::lookup_project_at_state(&self.host_state, &location)
                        .map_err(|error| {
                            UtilityError::unreadable_config(
                                "look up bare project binding",
                                Some(&self.host_state),
                                None,
                                error,
                            )
                        })?
                        .ok_or_else(|| {
                            UtilityError::unreadable_config(
                                "look up bare project binding",
                                Some(&self.host_state),
                                None,
                                "no registered project binding",
                            )
                        })?
                }
                None => {
                    return Err(UtilityError::unreadable_config(
                        "resolve bare project location",
                        None,
                        None,
                        "host project state is unavailable",
                    ));
                }
            };
            if binding.common_dir() != repo.common_git_dir() {
                return Err(UtilityError::unreadable_config(
                    "verify bare project binding",
                    Some(binding.common_dir()),
                    None,
                    "bound common directory does not match the repository",
                ));
            }
            return self.project_layout_for_binding(executor, &binding, budget, cancel);
        }
        if repo.is_primary_checkout() {
            return crate::worktrees::ProjectLayout::from_repo(repo, true).map_err(|error| {
                UtilityError::unreadable_config(
                    "read primary checkout project layout",
                    Some(repo.root_path()),
                    None,
                    error,
                )
            });
        }

        let environment = crate::worktrees::project_layout_git_environment();
        let git = self.git.program()?;
        let location = provenant_config::ProjectLocation::new(repo.common_git_dir().to_path_buf())
            .map_err(|error| {
                UtilityError::unreadable_config(
                    "resolve linked project location",
                    Some(repo.common_git_dir()),
                    None,
                    error,
                )
            })?;
        let binding = if let Some(binding) = bound {
            Some(binding.clone())
        } else if self.host_state_available {
            provenant_config::lookup_project_at_state(&self.host_state, &location).map_err(
                |error| {
                    UtilityError::unreadable_config(
                        "look up linked project binding",
                        Some(&self.host_state),
                        None,
                        error,
                    )
                },
            )?
        } else {
            None
        };
        let layout = match binding {
            Some(binding) => {
                let primary = crate::worktrees::project_layout_for_binding_primary(
                    executor,
                    &binding,
                    &git,
                    &environment,
                    budget.timeout,
                    cancel,
                )
                .map_err(|error| {
                    UtilityError::unreadable_config(
                        "read bound project primary layout",
                        Some(binding.common_dir()),
                        None,
                        error,
                    )
                })?;
                if let Some(primary) = primary {
                    Ok(primary)
                } else {
                    let bootstrap = self.bootstrap_lane_roots(repo)?;
                    let trusted_bare = crate::worktrees::RepoFacts::default()
                        .bare_setting_with_roots(repo, executor, self, budget, cancel, &bootstrap)
                        .map_err(|error| {
                            bare_setting_error(error, &repo.common_git_dir().join("config"))
                        })?;
                    crate::worktrees::project_layout_for_binding_with_bare_setting(
                        executor,
                        &binding,
                        trusted_bare,
                        &git,
                        &environment,
                        budget.timeout,
                        cancel,
                    )
                }
            }
            None => {
                let bootstrap = self.bootstrap_lane_roots(repo)?;
                let trusted_bare = crate::worktrees::RepoFacts::default()
                    .bare_setting_with_roots(repo, executor, self, budget, cancel, &bootstrap)
                    .map_err(|error| {
                        bare_setting_error(error, &repo.common_git_dir().join("config"))
                    })?;
                crate::worktrees::project_layout_for_common_with_bare_setting(
                    executor,
                    repo.common_git_dir(),
                    trusted_bare,
                    &git,
                    &environment,
                    budget.timeout,
                    cancel,
                )
            }
        }
        .map_err(|error| {
            UtilityError::unreadable_config(
                "resolve common directory project layout",
                Some(repo.common_git_dir()),
                None,
                error,
            )
        })?;
        Ok(layout)
    }

    /// Resolve a registered layout when the caller has only its host binding.
    /// A linked checkout may supply the verified Git context needed to
    /// classify bare provenance after the non-bare inventory finds no primary.
    pub fn project_layout_for_binding(
        &self,
        executor: &dyn Executor,
        binding: &provenant_config::ProjectBinding,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<crate::worktrees::ProjectLayout, UtilityError> {
        let environment = crate::worktrees::project_layout_git_environment();
        let git = self.git.program()?;
        if let Some(primary) = crate::worktrees::project_layout_for_binding_primary(
            executor,
            binding,
            &git,
            &environment,
            budget.timeout,
            cancel,
        )
        .map_err(|error| {
            UtilityError::unreadable_config(
                "read bound project primary layout",
                Some(binding.common_dir()),
                None,
                error,
            )
        })? {
            return Ok(primary);
        }

        let common = provenant_os::fs::canonicalize(binding.common_dir()).map_err(|error| {
            UtilityError::unreadable_config(
                "canonicalize bound common directory",
                Some(binding.common_dir()),
                None,
                error,
            )
        })?;
        let identity = Directory::open_anchor(&common)?.metadata()?;
        let inventory = crate::worktrees::RepoFacts::default()
            .discover_worktree_inventory(
                crate::worktrees::WorktreeInventoryQuery::new(
                    &common,
                    &git,
                    &environment,
                    executor,
                    budget.timeout,
                    cancel,
                )
                .with_bare_setting(false),
            )
            .map_err(|error| {
                UtilityError::unreadable_config(
                    "enumerate worktree inventory",
                    Some(&common),
                    None,
                    error,
                )
            })?;
        for entry in crate::worktrees::parse_worktree_list(&inventory).map_err(|error| {
            UtilityError::unreadable_config("parse worktree inventory", Some(&common), None, error)
        })? {
            if entry.bare {
                continue;
            }
            let root = provenant_os::fs::canonicalize(&entry.path).ok();
            let Some(root) = root else {
                continue;
            };
            let Ok(candidate) = VerifiedRepo::open_structure_only(&root) else {
                continue;
            };
            if candidate.common_git_dir() != common
                || candidate.private_git_dir() == common
                || !candidate.common_identity().same_identity(&identity)
            {
                continue;
            }
            let candidate = self.open_repo(executor, root, budget, cancel)?;
            return self.project_layout_for_repository(executor, &candidate, budget, cancel);
        }

        let bootstrap = self.bootstrap_roots(&common, &common, &common)?;
        let trusted_bare =
            self.bare_setting_for_common(executor, &common, budget, cancel, &bootstrap)?;
        crate::worktrees::project_layout_for_binding_with_bare_setting(
            executor,
            binding,
            trusted_bare,
            &git,
            &environment,
            budget.timeout,
            cancel,
        )
        .map_err(|error| {
            UtilityError::unreadable_config(
                "resolve bare bound project layout",
                Some(binding.common_dir()),
                None,
                error,
            )
        })
    }

    /// Resolve a common Git directory when the caller has no checkout. A
    /// registered directory resolves through its binding; an unbound one is
    /// common-only only with trusted local bare provenance.
    pub fn project_layout_for_common(
        &self,
        executor: &dyn Executor,
        common: &Path,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<crate::worktrees::ProjectLayout, UtilityError> {
        let common = provenant_os::fs::canonicalize(common).map_err(|error| {
            UtilityError::unreadable_config(
                "canonicalize common directory",
                Some(common),
                None,
                error,
            )
        })?;
        if self.host_state_available {
            let location =
                provenant_config::ProjectLocation::new(common.clone()).map_err(|error| {
                    UtilityError::unreadable_config(
                        "resolve project location",
                        Some(&common),
                        None,
                        error,
                    )
                })?;
            if let Some(binding) =
                provenant_config::lookup_project_at_state(&self.host_state, &location).map_err(
                    |error| {
                        UtilityError::unreadable_config(
                            "look up project binding",
                            Some(&self.host_state),
                            None,
                            error,
                        )
                    },
                )?
            {
                return self.project_layout_for_binding(executor, &binding, budget, cancel);
            }
        }
        let environment = crate::worktrees::project_layout_git_environment();
        let git = self.git.program()?;
        let bootstrap = self.bootstrap_roots(&common, &common, &common)?;
        let trusted_bare =
            self.bare_setting_for_common(executor, &common, budget, cancel, &bootstrap)?;
        crate::worktrees::project_layout_for_common_with_bare_setting(
            executor,
            &common,
            trusted_bare,
            &git,
            &environment,
            budget.timeout,
            cancel,
        )
        .map_err(|error| {
            UtilityError::unreadable_config(
                "resolve unbound project layout",
                Some(&common),
                None,
                error,
            )
        })
    }

    fn bare_setting_for_common(
        &self,
        executor: &dyn Executor,
        common: &Path,
        budget: UtilityBudget,
        cancel: &CancelToken,
        roots: &LaneRoots,
    ) -> Result<Option<bool>, UtilityError> {
        let git = self.git.program()?;
        let prefix = ["--git-dir"]
            .into_iter()
            .map(OsString::from)
            .chain([common.as_os_str().to_owned()])
            .chain(GIT_COMMON.iter().map(OsString::from))
            .collect::<Vec<_>>();
        let environment = crate::worktrees::project_layout_git_environment();
        let context = provenant_os::git_config::ConfigContext {
            operation: "read local core.bare",
            file: common.join("config"),
            key: Some("core.bare"),
        };
        let outcome = retry_git_lock_contention(
            "read local core.bare",
            budget,
            cancel,
            || true,
            |attempt_budget| {
                provenant_os::git_config::read(
                    context.clone(),
                    provenant_os::git_config::Read::LocalBareOrigins,
                    |tail| {
                        let mut argv = vec![git.clone().into_os_string()];
                        argv.extend(prefix.iter().cloned());
                        argv.extend(tail.iter().cloned());
                        let options = || {
                            exec_options(
                                &argv,
                                common,
                                attempt_budget,
                                &environment,
                                None,
                                Some(cancel),
                            )
                        };
                        validate_outcome(self.git.execute(executor, options)?)
                    },
                )
                .map_err(core_config_error)
            },
        )?;
        match outcome.termination {
            Termination::Exit(0) => crate::worktrees::classify_bare_origins_at_root(
                common,
                &outcome.stdout.bytes,
                roots,
                &BTreeSet::new(),
            )
            .map_err(|error| {
                UtilityError::unreadable_config(
                    "classify core.bare origins",
                    Some(&common.join("config")),
                    Some("core.bare"),
                    error,
                )
            }),
            Termination::Exit(1) => Ok(None),
            Termination::Exit(status) => Err(UtilityError::unreadable_config(
                "read local core.bare",
                Some(&common.join("config")),
                Some("core.bare"),
                format!("git config exited with status {status}"),
            )),
            Termination::Signal(signal) => Err(UtilityError::unreadable_config(
                "read local core.bare",
                Some(&common.join("config")),
                Some("core.bare"),
                format!("git config was signalled with {signal}"),
            )),
        }
    }

    /// Everything a lane can write that matters to `repo`: its own linked
    /// worktree, the project's worktree and scratch areas, and any extra roots.
    pub(crate) fn lane_roots(
        &self,
        executor: &dyn Executor,
        repo: &VerifiedRepo,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<LaneRoots, UtilityError> {
        // A verified checkout whose private directory is the common directory
        // is the primary itself. Linked worktrees need the shared resolver so
        // their own root never becomes the project-configuration owner.
        let project_root = if repo.is_primary_checkout() {
            Some(repo.root_path().to_path_buf())
        } else if repo.is_bare() {
            None
        } else {
            let layout = self.project_layout_for_repository(executor, repo, budget, cancel)?;
            layout.project().map(Path::to_path_buf)
        };
        Ok(LaneRoots::for_repository(
            repo.root_path(),
            repo.private_git_dir(),
            repo.common_git_dir(),
            project_root.as_deref(),
            &self.lane_roots,
            self.host_state_available.then_some(&self.host_state),
        )?)
    }

    fn bootstrap_lane_roots(&self, repo: &VerifiedRepo) -> Result<LaneRoots, UtilityError> {
        self.bootstrap_roots(
            repo.root_path(),
            repo.private_git_dir(),
            repo.common_git_dir(),
        )
    }

    fn bootstrap_roots(
        &self,
        root: &Path,
        private: &Path,
        common: &Path,
    ) -> Result<LaneRoots, UtilityError> {
        if self.host_state_available {
            return Ok(LaneRoots::bootstrap_for_repository(
                root,
                private,
                common,
                &self.lane_roots,
                &self.host_state,
            )?);
        }
        let mut roots = self.lane_roots.clone().into_paths();
        if private != common {
            roots.push(root.to_path_buf());
        }
        Ok(LaneRoots::new(roots))
    }

    pub fn open_repo(
        &self,
        executor: &dyn Executor,
        path: impl AsRef<Path>,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<VerifiedRepo, UtilityError> {
        if cancel.is_cancelled() {
            return Err(UtilityError::Cancelled);
        }
        self.revalidate()?;
        VerifiedRepo::open(path, |repo| {
            probe_repository(executor, repo, self, None, budget, cancel)
        })
    }

    /// Open a bare common directory only through an existing host project
    /// binding whose trusted inventory confirms that it is bare.
    pub fn open_bound_bare_repo(
        &self,
        executor: &dyn Executor,
        binding: &provenant_config::ProjectBinding,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<VerifiedRepo, UtilityError> {
        if cancel.is_cancelled() {
            return Err(UtilityError::Cancelled);
        }
        self.revalidate()?;
        let layout = self.project_layout_for_binding(executor, binding, budget, cancel)?;
        let common = canonicalize(binding.common_dir()).map_err(|error| {
            UtilityError::unreadable_config(
                "canonicalize bound common directory",
                Some(binding.common_dir()),
                None,
                error,
            )
        })?;
        if layout.project().is_some() || layout.root() != common {
            return Err(UtilityError::unreadable_config(
                "verify bare bound layout",
                Some(&common),
                None,
                "binding does not resolve to a bare common directory",
            ));
        }
        let identity = layout.directory().metadata()?;
        VerifiedRepo::open_bound_bare(&common, identity, |repo| {
            probe_repository(executor, repo, self, None, budget, cancel)
        })
    }

    /// Probe a linked worktree's own effective configuration. Its branch
    /// decides which `onbranch:` includes apply and its private directory can
    /// hold `config.worktree`, so the primary checkout's probe cannot stand in.
    /// Fails for that worktree when it includes a lane-writable file whose
    /// settings cannot be neutralised.
    pub fn probe_worktree(
        &self,
        executor: &dyn Executor,
        worktree: &mut VerifiedWorktree,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<(), UtilityError> {
        if cancel.is_cancelled() {
            return Err(UtilityError::Cancelled);
        }
        self.revalidate()?;
        let repo = worktree.repo_mut();
        let inherited = repo.probe_data().cloned();
        let data = probe_repository(executor, repo, self, inherited.as_ref(), budget, cancel)?;
        repo.set_probe_data(data)?;
        Ok(())
    }

    /// Read-only evidence supports native object alternates without granting
    /// the protected repository capability required by mutation services.
    pub fn open_read_repo(
        &self,
        executor: &dyn Executor,
        path: impl AsRef<Path>,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<ReadOnlyRepo, UtilityError> {
        if cancel.is_cancelled() {
            return Err(UtilityError::Cancelled);
        }
        self.revalidate()?;
        VerifiedRepo::open_mode(path, true, |repo| {
            probe_repository(executor, repo, self, None, budget, cancel)
        })
        .map(ReadOnlyRepo)
    }

    /// Read local `core.bare` values with their actual include origins during
    /// layout bootstrap. This read deliberately skips `HostGit`, whose roots
    /// are what the bootstrap is establishing; it executes only `git config`
    /// through the bounded repository probe environment.
    pub(crate) fn local_bare_origins(
        executor: &dyn Executor,
        repo: &VerifiedRepo,
        runtime: &UtilityRuntime,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<ExecOutcome, UtilityError> {
        let context = provenant_os::git_config::ConfigContext {
            operation: "read local core.bare",
            file: repo.common_git_dir().join("config"),
            key: Some("core.bare"),
        };
        provenant_os::git_config::read(
            context,
            provenant_os::git_config::Read::LocalBareOrigins,
            |args| run_git_probe(executor, repo, runtime, budget, cancel, &[], args.as_ref()),
        )
        .map_err(core_config_error)
    }

    /// One project-discovery owner for CLI/runtime callers. A Git marker is
    /// verified by open_repo; malformed metadata never falls back to non-Git.
    /// Non-Git workspaces bind their canonical directory, without a Git parser.
    pub fn project_location(
        &self,
        executor: &dyn Executor,
        cwd: &Path,
        budget: UtilityBudget,
        cancel: &CancelToken,
    ) -> Result<DiscoveredProject, UtilityError> {
        let cwd = canonicalize(cwd)?;
        for ancestor in cwd.ancestors() {
            let directory = Directory::open_anchor(ancestor)?;
            match directory.metadata_at(OsStr::new(".git"), false) {
                Ok(_) => {
                    let repo = self.open_repo(executor, ancestor, budget, cancel)?;
                    let location = if repo.is_primary_checkout() {
                        provenant_config::ProjectLocation::from_verified_primary_checkout(
                            repo.common_git_dir(),
                            repo.root_path(),
                        )
                    } else {
                        provenant_config::ProjectLocation::new(repo.common_git_dir())
                    }
                    .map_err(|_| UtilityError::InvalidOperationValue)?;
                    return Ok(DiscoveredProject {
                        location,
                        repository: Some(repo),
                    });
                }
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
        }
        let location = provenant_config::ProjectLocation::new(cwd)
            .map_err(|_| UtilityError::InvalidOperationValue)?;
        Ok(DiscoveredProject {
            location,
            repository: None,
        })
    }

    fn revalidate(&self) -> Result<(), UtilityError> {
        self.home.verify()?;
        Ok(())
    }
}

/// The Git executable. The pin keeps the caller's stable locator (such as
/// `/opt/homebrew/bin/git`, a symlink that `brew upgrade` repoints) and runs
/// that, so a long-lived process survives an upgrade. The locator's canonical
/// target is validated once, then re-validated only when a cheap `stat`
/// through the locator shows that the target changed, or a spawn reports
/// ENOENT.
struct ExecutablePin {
    locator: PathBuf,
    tool: &'static str,
    state: Mutex<PinState>,
}

struct PinState {
    /// Identity, owner and mode of the canonical target when it was validated.
    target: Metadata,
}

impl ExecutablePin {
    fn new(input: &Path, tool: &'static str) -> Result<Self, UtilityError> {
        let target = Self::validate(input, tool)?;
        Ok(Self {
            locator: input.to_path_buf(),
            tool,
            state: Mutex::new(PinState { target }),
        })
    }

    /// Resolve symlinks and require a regular file named `tool`, owned by the
    /// current user or root, that is not group- or world-writable. Every
    /// ancestor directory of the locator and of the canonical target must be
    /// free of world-write without the sticky bit. A group-writable ancestor
    /// owned by root or the current user is accepted: Intel Homebrew's
    /// `/usr/local/bin` is group-writable by `admin`, and only that owner or
    /// its group can replace the file.
    fn validate(input: &Path, tool: &'static str) -> Result<Metadata, UtilityError> {
        let invalid = || UtilityError::InvalidExecutable { tool };
        // Canonicalisation would silently anchor a relative path at the cwd.
        if !input.is_absolute() {
            return Err(invalid());
        }
        let path = canonicalize(input).map_err(|_| invalid())?;
        if path.file_name().and_then(OsStr::to_str) != Some(tool) {
            return Err(invalid());
        }
        for ancestor in input.ancestors().skip(1).chain(path.ancestors().skip(1)) {
            let directory = Directory::open_anchor(ancestor).map_err(|_| invalid())?;
            let identity = directory.metadata().map_err(|_| invalid())?;
            let sticky = identity.mode & 0o1000 != 0;
            let trusted_owner = identity.uid == effective_uid() || identity.uid == 0;
            if identity.kind != FileKind::Directory
                || (identity.mode & 0o002 != 0 && !sticky)
                || (identity.mode & 0o020 != 0 && !trusted_owner)
            {
                return Err(invalid());
            }
        }
        let parent =
            Directory::open_anchor(path.parent().ok_or_else(invalid)?).map_err(|_| invalid())?;
        let file = parent
            .metadata_at(path.file_name().ok_or_else(invalid)?, false)
            .map_err(|_| invalid())?;
        if !Self::acceptable_file(&file) {
            return Err(invalid());
        }
        Ok(file)
    }

    fn acceptable_file(file: &Metadata) -> bool {
        file.kind == FileKind::Regular
            && file.mode & 0o111 != 0
            && file.mode & 0o022 == 0
            && (file.uid == effective_uid() || file.uid == 0)
    }

    /// Stat through the locator: one `fstatat` that follows the symlink chain.
    fn observe(&self) -> Option<Metadata> {
        let parent = Directory::open_anchor(self.locator.parent()?).ok()?;
        parent.metadata_at(self.locator.file_name()?, true).ok()
    }

    /// The program to execute. When the stat shows the same file, owner and
    /// mode as the validated target, that is all the checking needed. When
    /// anything differs (an upgrade repointed the link, or the file was
    /// replaced or chmodded), validate the new target in full before use.
    fn program(&self) -> Result<PathBuf, UtilityError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| UtilityError::InvalidExecutable { tool: self.tool })?;
        match self.observe() {
            Some(current)
                if current.same_identity(&state.target)
                    && current.uid == state.target.uid
                    && current.mode == state.target.mode => {}
            _ => state.target = Self::validate(&self.locator, self.tool)?,
        }
        Ok(self.locator.clone())
    }

    /// Re-validate unconditionally, after a spawn reported ENOENT.
    fn revalidate(&self) -> Result<(), UtilityError> {
        let target = Self::validate(&self.locator, self.tool)?;
        self.state
            .lock()
            .map_err(|_| UtilityError::InvalidExecutable { tool: self.tool })?
            .target = target;
        Ok(())
    }

    /// Run a Git process built by `options`. If the spawn fails with ENOENT
    /// (for example while a package manager relinks the locator), re-validate
    /// the target and try once more.
    fn execute<'a>(
        &self,
        executor: &dyn Executor,
        options: impl Fn() -> ExecOptions<'a>,
    ) -> Result<ExecOutcome, UtilityError> {
        match executor.execute(options()) {
            Err(ExecError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                self.revalidate()?;
                Ok(executor.execute(options())?)
            }
            result => Ok(result?),
        }
    }

    fn execute_prepared_ref_transaction<'a>(
        &self,
        executor: &dyn Executor,
        options: impl Fn() -> ExecOptions<'a>,
        commands_through_prepare: &[u8],
        commit_after_prepare: &mut dyn FnMut() -> bool,
    ) -> Result<ExecOutcome, UtilityError> {
        match executor.execute_prepared_ref_transaction(
            options(),
            commands_through_prepare,
            commit_after_prepare,
        ) {
            Err(ExecError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                self.revalidate()?;
                Ok(executor.execute_prepared_ref_transaction(
                    options(),
                    commands_through_prepare,
                    commit_after_prepare,
                )?)
            }
            result => Ok(result?),
        }
    }
}

struct PrivateHome {
    path: PathBuf,
    identity: Option<Metadata>,
}

impl PrivateHome {
    fn new(input: &Path) -> Result<Self, UtilityError> {
        if !input.is_absolute() {
            return Err(UtilityError::InvalidHome);
        }
        let initial = Directory::open_anchor(input).map_err(|_| UtilityError::InvalidHome)?;
        let before = initial.metadata().map_err(|_| UtilityError::InvalidHome)?;
        let path = canonicalize(input).map_err(|_| UtilityError::InvalidHome)?;
        let anchor = Directory::open_anchor(&path).map_err(|_| UtilityError::InvalidHome)?;
        let identity = anchor.metadata().map_err(|_| UtilityError::InvalidHome)?;
        if identity.kind != FileKind::Directory
            || identity.uid != effective_uid()
            || identity.mode & 0o077 != 0
            || !before.same_identity(&identity)
        {
            return Err(UtilityError::InvalidHome);
        }
        Ok(Self {
            path,
            identity: Some(identity),
        })
    }

    fn verify(&self) -> Result<(), UtilityError> {
        let Some(expected) = self.identity else {
            return Ok(());
        };
        let fresh = Directory::open_anchor(&self.path).map_err(|_| UtilityError::InvalidHome)?;
        let identity = fresh.metadata().map_err(|_| UtilityError::InvalidHome)?;
        if identity.kind != FileKind::Directory
            || identity.uid != effective_uid()
            || identity.mode & 0o077 != 0
            || !expected.same_identity(&identity)
            || expected.uid != identity.uid
        {
            return Err(UtilityError::InvalidHome);
        }
        Ok(())
    }
}

pub fn run_utility(
    executor: &dyn Executor,
    operation: GitRead,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ExecOutcome, UtilityError> {
    run_utility_using_index(executor, operation, repo, runtime, budget, cancel, None)
}

pub(crate) fn run_utility_using_index(
    executor: &dyn Executor,
    operation: GitRead,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    index: Option<&Path>,
) -> Result<ExecOutcome, UtilityError> {
    if index.is_some_and(|path| !path.is_absolute()) {
        return Err(UtilityError::InvalidOperationValue);
    }
    let stdin = git_stdin(&operation);
    let attempt_index = attempt_index_file(&operation)?;
    execute_git(
        executor,
        repo,
        runtime,
        budget,
        cancel,
        GitEnvironment {
            release_scan: false,
            index_file: attempt_index.as_deref().or(index),
        },
        |attribute_source| git_args(operation, repo, attribute_source, stdin),
    )
}

/// Execute a command created by the config core through a verified repository's
/// bounded Git environment. ReadCommand cannot be constructed by callers, so
/// this capability cannot be used to invoke raw or mutating Git commands.
pub fn run_verified_git_command(
    executor: &dyn Executor,
    command: &provenant_os::git_config::ReadCommand,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ExecOutcome, UtilityError> {
    run_verified_git_command_inner(executor, command, repo, runtime, budget, cancel)
}

/// Read-only counterpart for a repository handle that cannot reach mutation
/// services.
pub fn run_verified_git_read_command(
    executor: &dyn Executor,
    command: &provenant_os::git_config::ReadCommand,
    repo: &ReadOnlyRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ExecOutcome, UtilityError> {
    run_verified_git_command_inner(executor, command, &repo.0, runtime, budget, cancel)
}

fn run_verified_git_command_inner(
    executor: &dyn Executor,
    command: &provenant_os::git_config::ReadCommand,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ExecOutcome, UtilityError> {
    execute_git(
        executor,
        repo,
        runtime,
        budget,
        cancel,
        GitEnvironment::default(),
        |attribute_source| {
            let mut args = repository_args(repo);
            args.extend(GIT_COMMON.iter().map(OsString::from));
            args.push(format!("--attr-source={attribute_source}").into());
            args.extend(command.as_ref().iter().cloned());
            Ok(GitCommandSpec {
                args,
                stdin: None,
                config_write: None,
            })
        },
    )
    .map_err(|error| match error {
        UtilityError::Execution(ExecError::Cancelled) => UtilityError::Cancelled,
        error => error,
    })
}

fn attempt_index_file(operation: &GitRead) -> Result<Option<PathBuf>, UtilityError> {
    match operation {
        GitRead::AttemptIndex { index, .. } if index.is_absolute() => Ok(Some(index.clone())),
        GitRead::AttemptIndex { .. } => Err(UtilityError::InvalidOperationValue),
        _ => Ok(None),
    }
}

/// The one hardened way host code runs Git against a remote: no hooks, no
/// fsmonitor, only the transports delivery uses, the host's own credentials
/// and SSH configuration, and a refusal to proceed when the effective
/// configuration or a transport program lives where a lane can write.
struct HostGit<'a> {
    executor: &'a dyn Executor,
    repo: &'a VerifiedRepo,
    runtime: &'a UtilityRuntime,
    env: Vec<(OsString, OsString)>,
    budget: UtilityBudget,
    cancel: &'a CancelToken,
}

impl<'a> HostGit<'a> {
    /// `home` replaces the host's `HOME` so isolated callers and fixtures keep
    /// their own configuration.
    fn new(
        executor: &'a dyn Executor,
        repo: &'a VerifiedRepo,
        runtime: &'a UtilityRuntime,
        home: Option<&Path>,
        budget: UtilityBudget,
        cancel: &'a CancelToken,
    ) -> Result<Self, UtilityError> {
        if cancel.is_cancelled() {
            return Err(UtilityError::Cancelled);
        }
        runtime.revalidate()?;
        repo.revalidate()?;
        verify_repo_binding(repo)?;
        let env = transport::environment(
            std::env::vars_os(),
            home.map(|home| ("HOME".into(), home.as_os_str().to_owned())),
        );
        let host = Self {
            executor,
            repo,
            runtime,
            env,
            budget,
            cancel,
        };
        let roots = runtime.lane_roots(executor, repo, budget, cancel)?;
        let config = repo.common_git_dir().join("config");
        transport::check_environment(
            &host.env,
            repo.root_path(),
            &roots,
            &ConfigContext::new(
                "check transport environment",
                repo.root_path(),
                Some("transport program"),
            ),
        )?;
        let listing_context = provenant_os::git_config::ConfigContext {
            operation: "read effective Git configuration",
            file: config.clone(),
            key: None,
        };
        let listing = provenant_os::git_config::read(
            listing_context,
            provenant_os::git_config::Read::Listing,
            |args| host.run(args.as_ref()),
        )
        .map_err(core_config_error)?;
        if listing.termination != Termination::Exit(0) {
            return Err(UtilityError::unreadable_config(
                "read effective Git configuration",
                Some(&config),
                None,
                format!("git config exited with {:?}", listing.termination),
            ));
        }
        let entries = transport::parse_listing(
            &listing.stdout.bytes,
            &ConfigContext::new("parse effective Git configuration", &config, None),
        )?;
        transport::check_listing(
            &entries,
            repo.root_path(),
            &roots,
            &ConfigContext::new("check effective Git configuration", &config, None),
        )?;
        host.check_include_targets(
            &roots,
            &ConfigContext::new(
                "check config include directives",
                &config,
                Some("include.path"),
            ),
        )?;
        Ok(host)
    }

    /// Git rereads configuration for the command itself, so a lane must not be
    /// able to create an include target after the listing above: refuse any
    /// directive that names a lane area, read or not.
    fn check_include_targets(
        &self,
        roots: &LaneRoots,
        ctx: &ConfigContext,
    ) -> Result<(), UtilityError> {
        let config = self.repo.common_git_dir().join("config");
        let directives_context = provenant_os::git_config::ConfigContext {
            operation: "read configuration include directives",
            file: config.clone(),
            key: Some("include directive"),
        };
        let directives = provenant_os::git_config::read(
            directives_context,
            provenant_os::git_config::Read::Directives,
            |args| self.run(args.as_ref()),
        )
        .map_err(core_config_error)?;
        if directives.termination != Termination::Exit(0) {
            return Err(UtilityError::unreadable_config(
                "read configuration include directives",
                Some(&config),
                None,
                format!("git config exited with {:?}", directives.termination),
            ));
        }
        let top = transport::parse_listing(
            &directives.stdout.bytes,
            &ConfigContext::new(
                "parse configuration include directives",
                &config,
                Some("include.path"),
            ),
        )?;
        let base = self.repo.root_path();
        let home = self
            .env
            .iter()
            .find(|(name, _)| name == "HOME")
            .map_or(base, |(_, home)| Path::new(home));
        // Every failure in the include read carries the file being read and the
        // include directive: no error may be discarded here.
        let mut read = |file: &Path| -> Result<Option<Vec<ConfigEntry>>, TransportError> {
            let ctx = ConfigContext::new(
                "read included config file",
                "<included config>",
                Some("include.path"),
            );
            match std::fs::metadata(file) {
                Ok(metadata) if !metadata.is_file() => return Ok(None),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(unreadable(&ctx, error)),
            }
            let core_context = provenant_os::git_config::ConfigContext {
                operation: "read included config file",
                file: PathBuf::from("<included config>"),
                key: Some("include.path"),
            };
            let outcome = provenant_os::git_config::read(
                core_context,
                provenant_os::git_config::Read::File(file),
                |args| self.run(args.as_ref()),
            )
            .map_err(|error| unreadable(&ctx, error.source))?;
            if outcome.termination != Termination::Exit(0) {
                return Err(unreadable(
                    &ctx,
                    format!("git config exited with {:?}", outcome.termination),
                ));
            }
            transport::parse_listing(&outcome.stdout.bytes, &ctx).map(Some)
        };
        transport::check_includes(&top, base, home, roots, &mut read, ctx)?;
        Ok(())
    }

    fn run(&self, args: &[OsString]) -> Result<ExecOutcome, UtilityError> {
        if self.cancel.is_cancelled() {
            return Err(UtilityError::Cancelled);
        }
        let mut argv = vec![self.runtime.git.program()?.into_os_string()];
        argv.extend(repository_args(self.repo));
        argv.extend(transport::config_args());
        argv.extend_from_slice(args);
        validate_outcome(self.runtime.git.execute(self.executor, || {
            exec_options(
                &argv,
                self.repo.root_path(),
                self.budget,
                &self.env,
                Some(b""),
                Some(self.cancel),
            )
        })?)
    }
}

/// What the remote advertises for a base such as `origin/main`.
#[derive(Debug)]
pub(crate) enum RemoteBase {
    NotRemote,
    Missing,
    Found(GitOid),
}

/// Host-only remote preparation. Unlike evidence reads, this must retain the
/// host's transport and credential configuration. It never edits fetch config.
/// Fetches the branch's objects and returns the exact advertised commit.
pub(crate) fn fetch_missing_remote_branch(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    home: &Path,
    base: &str,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<RemoteBase, UtilityError> {
    let base = base.strip_prefix("refs/remotes/").unwrap_or(base);
    let Some((remote, branch)) = base.split_once('/') else {
        return Ok(RemoteBase::NotRemote);
    };
    if remote.is_empty() || remote.starts_with('-') {
        return Ok(RemoteBase::NotRemote);
    }
    let host = HostGit::new(executor, repo, runtime, Some(home), budget, cancel)?;
    let run = |args: &[OsString]| host.run(args);
    let remotes = run(&["remote".into()])?;
    if remotes.termination != Termination::Exit(0)
        || !remotes
            .stdout
            .bytes
            .split(|byte| *byte == b'\n')
            .any(|name| name == remote.as_bytes())
    {
        return Ok(RemoteBase::NotRemote);
    }
    // Resolve the remote's symbolic HEAD from the advertisement itself.
    let default_branch;
    let branch = if branch == "HEAD" {
        let head = run(&[
            "ls-remote".into(),
            "--symref".into(),
            "--".into(),
            remote.into(),
            "HEAD".into(),
        ])?;
        if head.termination != Termination::Exit(0) {
            return Err(UtilityError::InvalidOperationValue);
        }
        let text = std::str::from_utf8(&head.stdout.bytes)
            .map_err(|_| UtilityError::InvalidOperationValue)?;
        let mut targets = text.lines().filter_map(|line| {
            line.strip_prefix("ref: refs/heads/")?
                .strip_suffix("\tHEAD")
        });
        default_branch = targets
            .next()
            .ok_or(UtilityError::InvalidOperationValue)?
            .to_owned();
        if targets.next().is_some() {
            return Err(UtilityError::InvalidOperationValue);
        }
        default_branch.as_str()
    } else {
        branch
    };
    // Only literal branch names qualify, never revision expressions or options.
    if GitRefName::branch(branch).is_err() {
        return Ok(RemoteBase::NotRemote);
    }
    // Fetch objects without updating any tracking ref, independently of the
    // configured refspec. The advertisement below owns the returned identity.
    let refspec = format!("refs/heads/{branch}");
    // A failed fetch can mean either a missing remote ref or a transport fault.
    let fetched = run(&[
        "fetch".into(),
        // Creation must not indirectly prune stale worktree registrations.
        "--no-auto-maintenance".into(),
        "--no-tags".into(),
        "--no-recurse-submodules".into(),
        "--no-write-fetch-head".into(),
        "--refmap=".into(),
        "--".into(),
        remote.into(),
        refspec.into(),
    ])?;
    let fetch_status = match fetched.termination {
        Termination::Exit(0) => 0,
        Termination::Exit(status) => status,
        Termination::Signal(signal) => return Err(UtilityError::Signalled { signal }),
    };
    let remote_ref = format!("refs/heads/{branch}");
    let advertised = run(&[
        "ls-remote".into(),
        "--exit-code".into(),
        "--heads".into(),
        "--".into(),
        remote.into(),
        remote_ref.clone().into(),
    ]);
    // ls-remote uses status 2 when the remote answered but advertised no
    // matching ref. Let the caller's resolution return BaseNotFound.
    match advertised {
        Ok(outcome) if outcome.termination == Termination::Exit(2) => {
            return Ok(RemoteBase::Missing);
        }
        Err(error @ (UtilityError::TimedOut | UtilityError::Cancelled)) => return Err(error),
        Err(UtilityError::Execution(ExecError::Cancelled)) => return Err(UtilityError::Cancelled),
        Ok(outcome) if fetch_status == 0 && outcome.termination == Termination::Exit(0) => {
            let output = std::str::from_utf8(&outcome.stdout.bytes)
                .map_err(|_| UtilityError::InvalidOperationValue)?;
            let mut exact = output.lines().filter_map(|line| {
                let (oid, name) = line.split_once('\t')?;
                (name == remote_ref).then_some(oid)
            });
            let oid = exact.next().ok_or(UtilityError::InvalidOperationValue)?;
            if exact.next().is_some() {
                return Err(UtilityError::InvalidOperationValue);
            }
            return GitOid::parse(oid)
                .map(RemoteBase::Found)
                .map_err(|_| UtilityError::InvalidOperationValue);
        }
        Ok(outcome) if fetch_status == 0 => {
            let status = match outcome.termination {
                Termination::Exit(status) => status,
                Termination::Signal(signal) => return Err(UtilityError::Signalled { signal }),
            };
            return Err(UtilityError::FetchFailed {
                status,
                stderr: git_stderr_excerpt(&outcome.stderr.bytes),
            });
        }
        _ => {}
    }
    Err(UtilityError::FetchFailed {
        status: fetch_status,
        stderr: git_stderr_excerpt(&fetched.stderr.bytes),
    })
}

/// Bounded, sanitised Git stderr, shared by fetches and mutations.
fn git_stderr_excerpt(bytes: &[u8]) -> String {
    provenant_core::bounded_line(&String::from_utf8_lossy(bytes), MAX_FETCH_STDERR)
}

/// Run a read for the release scan, where shallow boundaries must not hide
/// commits from the publication history check.
pub fn run_release_read_utility(
    executor: &dyn Executor,
    operation: GitRead,
    repo: &ReadOnlyRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ExecOutcome, UtilityError> {
    let stdin = git_stdin(&operation);
    let index_file = attempt_index_file(&operation)?;
    execute_git(
        executor,
        &repo.0,
        runtime,
        budget,
        cancel,
        GitEnvironment {
            release_scan: true,
            index_file: index_file.as_deref(),
        },
        |attribute_source| git_args(operation, &repo.0, attribute_source, stdin),
    )
}

fn git_stdin(operation: &GitRead) -> Option<Vec<u8>> {
    match operation {
        GitRead::BlobBatch { oids } => Some(
            oids.iter()
                .flat_map(|oid| format!("{oid}\n").into_bytes())
                .collect(),
        ),
        GitRead::Uncontained { head, tips } => Some(
            std::iter::once(format!("{head}\n"))
                .chain(tips.iter().map(|tip| format!("^{tip}\n")))
                .collect::<String>()
                .into_bytes(),
        ),
        _ => None,
    }
}

/// Query the remote's advertised HEAD using host transport credentials.
pub(crate) fn advertised_remote_head(
    executor: &dyn Executor,
    repo: &ReadOnlyRepo,
    runtime: &UtilityRuntime,
    remote: &str,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ExecOutcome, UtilityError> {
    if remote.is_empty()
        || remote.len() > 128
        || !remote
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))
        || remote.starts_with('-')
        || remote.contains("..")
    {
        return Err(UtilityError::InvalidOperationValue);
    }
    let host = HostGit::new(executor, &repo.0, runtime, None, budget, cancel)?;
    host.run(&[
        "ls-remote".into(),
        "--symref".into(),
        "--".into(),
        remote.into(),
        "HEAD".into(),
    ])
}

/// The branch the remote advertises as its HEAD, using host transport
/// credentials and the same bounded budget. `None` when the remote is absent,
/// unreachable, or does not name exactly one branch.
pub fn advertised_default_branch(
    executor: &dyn Executor,
    repo: &ReadOnlyRepo,
    runtime: &UtilityRuntime,
    remote: &str,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<Option<crate::repo::GitRefName>, UtilityError> {
    let outcome = advertised_remote_head(executor, repo, runtime, remote, budget, cancel)?;
    if outcome.termination != Termination::Exit(0) {
        return Ok(None);
    }
    let text = std::str::from_utf8(&outcome.stdout.bytes)
        .map_err(|_| UtilityError::InvalidOperationValue)?;
    let mut targets = text.lines().filter_map(|line| {
        line.strip_prefix("ref: refs/heads/")?
            .strip_suffix("\tHEAD")
    });
    let (Some(branch), None) = (targets.next(), targets.next()) else {
        return Ok(None);
    };
    Ok(crate::repo::GitRefName::branch(branch).ok())
}

/// Query one pushed branch, avoiding an unbounded remote ref listing.
pub(crate) fn advertised_remote_branch(
    executor: &dyn Executor,
    repo: &ReadOnlyRepo,
    runtime: &UtilityRuntime,
    remote: &str,
    branch: &crate::repo::GitRefName,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ExecOutcome, UtilityError> {
    if remote.is_empty()
        || remote.len() > 128
        || !remote
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))
        || remote.starts_with('-')
        || remote.contains("..")
    {
        return Err(UtilityError::InvalidOperationValue);
    }
    let host = HostGit::new(executor, &repo.0, runtime, None, budget, cancel)?;
    host.run(&[
        "ls-remote".into(),
        "--symref".into(),
        "--".into(),
        remote.into(),
        branch.as_str().into(),
    ])
}

/// Same closed reads and execution boundary, with no mutation capability.
pub fn run_read_utility(
    executor: &dyn Executor,
    operation: GitRead,
    repo: &ReadOnlyRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ExecOutcome, UtilityError> {
    run_utility(executor, operation, &repo.0, runtime, budget, cancel)
}

/// Keep the authority checks, attribute source and bounded execution identical
/// for reads and the separately typed custody mutations.
#[derive(Default)]
struct GitEnvironment<'a> {
    release_scan: bool,
    index_file: Option<&'a Path>,
}

struct GitCommandSpec {
    args: Vec<OsString>,
    stdin: Option<Vec<u8>>,
    config_write: Option<provenant_os::git_config::ConfigMutation>,
}

fn execute_git(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    selected: GitEnvironment<'_>,
    command: impl FnOnce(&str) -> Result<GitCommandSpec, UtilityError>,
) -> Result<ExecOutcome, UtilityError> {
    if cancel.is_cancelled() {
        return Err(UtilityError::Cancelled);
    }
    runtime.home.verify()?;
    repo.revalidate()?;
    verify_repo_binding(repo)?;
    let attribute_source = repo
        .probe_data()
        .ok_or(UtilityError::UnprobedRepository)?
        .attribute_source
        .as_str();
    let GitCommandSpec {
        mut args,
        stdin,
        config_write,
    } = command(attribute_source)?;
    let mut env = environment(runtime, repo);
    if let Some(index_file) = selected.index_file {
        env.push(("GIT_INDEX_FILE".into(), index_file.as_os_str().to_owned()));
    }
    if selected.release_scan {
        env.push(("GIT_SHALLOW_FILE".into(), "/dev/null".into()));
    }
    env.push(("GIT_ATTR_SOURCE".into(), attribute_source.into()));

    let execute = |tail: &[OsString]| {
        let mut argv = Vec::with_capacity(tail.len() + 1);
        argv.push(runtime.git.program()?.into_os_string());
        argv.extend(tail.iter().cloned());
        validate_outcome(runtime.git.execute(executor, || {
            exec_options(
                &argv,
                repo.root_path(),
                budget,
                &env,
                stdin.as_deref(),
                Some(cancel),
            )
        })?)
    };

    match config_write {
        Some(mutation) => {
            use provenant_os::git_config::ConfigContext;
            let context = ConfigContext::new(
                "set branch tracking configuration",
                repo.common_git_dir().join("config"),
                Some("branch tracking key"),
            );
            provenant_os::git_config::write(context, mutation, |config_args| {
                args.extend(config_args.iter().cloned());
                execute(&args)
            })
            .map_err(core_config_error)
        }
        None => execute(&args),
    }
}

pub(crate) fn validate_outcome(outcome: ExecOutcome) -> Result<ExecOutcome, UtilityError> {
    if outcome.timed_out {
        return Err(UtilityError::TimedOut);
    }
    if outcome.cancelled {
        return Err(UtilityError::Cancelled);
    }
    if outcome.stdout.truncated {
        return Err(UtilityError::Truncated { stream: "stdout" });
    }
    if outcome.stderr.truncated {
        return Err(UtilityError::Truncated { stream: "stderr" });
    }
    if let Termination::Signal(signal) = outcome.termination {
        return Err(UtilityError::Signalled { signal });
    }
    if outcome.drain_truncated
        || outcome.overflow_stopped
        || outcome.stdout.sink_lost_bytes > 0
        || outcome.stderr.sink_lost_bytes > 0
        || outcome.stdout.sink_failed
        || outcome.stderr.sink_failed
        || outcome.stdout.oversized_frames > 0
        || outcome.stderr.oversized_frames > 0
        || outcome.stdout.decoder_lost_frames > 0
        || outcome.stderr.decoder_lost_frames > 0
        || outcome.stdout.read_failed
        || outcome.stderr.read_failed
        || outcome.stdout.filter_failed
        || outcome.stderr.filter_failed
        || outcome.stdout.total_bytes != outcome.stdout.bytes.len() as u64
        || outcome.stderr.total_bytes != outcome.stderr.bytes.len() as u64
    {
        return Err(UtilityError::Incomplete);
    }
    Ok(outcome)
}

pub(crate) fn exec_options<'a>(
    argv: &'a [OsString],
    cwd: &'a Path,
    budget: UtilityBudget,
    env: &'a [(OsString, OsString)],
    stdin: Option<&'a [u8]>,
    cancel: Option<&'a CancelToken>,
) -> ExecOptions<'a> {
    let mut options = ExecOptions::new(argv, cwd, budget.timeout);
    options.env = Some(env);
    options.stdin = stdin;
    options.stop_on_output_limit = true;
    options.stdout = StreamPolicy::Capture {
        limit: budget.stdout_limit,
    };
    options.stderr = StreamPolicy::Capture {
        limit: budget.stderr_limit,
    };
    options.terminate_grace = budget.terminate_grace;
    options.reap_timeout = budget.reap_timeout;
    options.cancel = cancel;
    options
}

fn repository_args(repo: &VerifiedRepo) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("--git-dir"),
        repo.private_git_dir().as_os_str().to_owned(),
    ];
    if !repo.is_bare() {
        args.extend([
            OsString::from("--work-tree"),
            repo.root_path().as_os_str().to_owned(),
        ]);
    }
    args
}

fn git_args(
    operation: GitRead,
    repo: &VerifiedRepo,
    attribute_source: &str,
    stdin: Option<Vec<u8>>,
) -> Result<GitCommandSpec, UtilityError> {
    let mut args = repository_args(repo);
    args.extend(GIT_COMMON.iter().map(OsString::from));
    args.push(format!("--attr-source={attribute_source}").into());
    args.extend(git_read_tail(operation)?);
    Ok(GitCommandSpec {
        args,
        stdin,
        config_write: None,
    })
}

/// The subcommand and arguments of a read, after the repository and hardening
/// options every read shares.
fn git_read_tail(operation: GitRead) -> Result<Vec<OsString>, UtilityError> {
    Ok(match operation {
        GitRead::DirtyPatch => vec![
            "diff".into(),
            "--binary".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "HEAD".into(),
            "--".into(),
        ],
        GitRead::Numstat => vec![
            "diff".into(),
            "--numstat".into(),
            "-z".into(),
            "--no-renames".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "HEAD".into(),
            "--".into(),
        ],
        GitRead::IndexPatch => vec![
            "diff".into(),
            "--cached".into(),
            "--binary".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "HEAD".into(),
            "--".into(),
        ],
        GitRead::AttemptIndex { head, .. } => vec![
            "diff-index".into(),
            "--cached".into(),
            "--name-only".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "--no-renames".into(),
            "-z".into(),
            head.to_string().into(),
            "--".into(),
        ],
        GitRead::Untracked => vec![
            "ls-files".into(),
            "--others".into(),
            "-z".into(),
            "--".into(),
        ],
        GitRead::MergeTree { target, head } => vec![
            "merge-tree".into(),
            "--write-tree".into(),
            target.to_string().into(),
            head.to_string().into(),
        ],
        GitRead::CommitTime { tip } => vec![
            "show".into(),
            "-s".into(),
            "--format=%ct".into(),
            tip.to_string().into(),
            "--".into(),
        ],
        GitRead::IsShallow => vec!["rev-parse".into(), "--is-shallow-repository".into()],
        GitRead::Status => vec![
            "status".into(),
            "--porcelain=v2".into(),
            "-z".into(),
            "--branch".into(),
            "--ignore-submodules=all".into(),
        ],
        GitRead::StatusIncludingIgnored => vec![
            "status".into(),
            "--porcelain=v2".into(),
            "-z".into(),
            "--branch".into(),
            "--ignore-submodules=all".into(),
            "--ignored=matching".into(),
            "--untracked-files=all".into(),
        ],
        GitRead::RevParseHead => vec![
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            "HEAD^{commit}".into(),
        ],
        GitRead::ResolveRefOid { name } => vec![
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            name.as_str().into(),
        ],
        GitRead::ResolveRef { name } => vec![
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            format!("{}^{{commit}}", name.as_str()).into(),
        ],
        GitRead::ResolveCommitTree { oid } => vec![
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            format!("{oid}^{{tree}}").into(),
        ],
        GitRead::ResolveRevision { revision } => vec![
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            format!("{}^{{commit}}", revision.as_str()).into(),
        ],
        GitRead::SymbolicRevision { revision } => vec![
            "rev-parse".into(),
            "--symbolic-full-name".into(),
            "--verify".into(),
            "--end-of-options".into(),
            revision.as_str().into(),
        ],
        GitRead::ChangedPaths { base, head } => vec![
            "diff".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "--no-renames".into(),
            "--name-only".into(),
            "-z".into(),
            base.to_string().into(),
            head.to_string().into(),
            "--".into(),
        ],
        GitRead::StagedModes => vec![
            "diff-index".into(),
            "--cached".into(),
            "--no-renames".into(),
            "--raw".into(),
            "--no-abbrev".into(),
            "-z".into(),
            "HEAD".into(),
            "--".into(),
        ],
        GitRead::ChangedModes { base, head } => vec![
            "diff".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "--no-renames".into(),
            "--raw".into(),
            "--no-abbrev".into(),
            "-z".into(),
            base.to_string().into(),
            head.to_string().into(),
            "--".into(),
        ],
        GitRead::Diff { base, head, paths } => {
            let mut args = vec![
                "diff".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--no-renames".into(),
                "--no-color".into(),
                "--binary".into(),
                "--ignore-submodules=all".into(),
                base.to_string().into(),
                head.to_string().into(),
                "--".into(),
            ];
            append_paths(&mut args, &paths);
            args
        }
        GitRead::DiffIndex { paths } => {
            let mut args = vec![
                "diff".into(),
                "--cached".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--no-renames".into(),
                "--no-color".into(),
                "--binary".into(),
                "--ignore-submodules=all".into(),
                "--".into(),
            ];
            append_paths(&mut args, &paths);
            args
        }
        GitRead::DiffWorktree { paths } => {
            let mut args = vec![
                // `git diff` can refresh and rewrite the real index even with
                // optional locks disabled. The plumbing command only reads it.
                "diff-files".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--no-renames".into(),
                "--no-color".into(),
                "--binary".into(),
                "--ignore-submodules=all".into(),
                "--".into(),
            ];
            append_paths(&mut args, &paths);
            args
        }
        GitRead::Log { base, head, limit } => {
            validate_limit(limit)?;
            vec![
                "log".into(),
                "--no-show-signature".into(),
                "--no-decorate".into(),
                "--no-color".into(),
                "--format=%H%x00%an%x00%at%x00%s%x00".into(),
                format!("--max-count={limit}").into(),
                format!("{base}..{head}").into(),
                "--".into(),
            ]
        }
        GitRead::FirstParentHistory { tip } => vec![
            "rev-list".into(),
            "--first-parent".into(),
            tip.to_string().into(),
            "--".into(),
        ],
        GitRead::PushPatch { base, head } => {
            let mut args = vec![
                "log".into(),
                "--no-show-signature".into(),
                "--format=".into(),
                "-m".into(),
                "-p".into(),
                "-U0".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                head.to_string().into(),
            ];
            if let Some(base) = base {
                args.push(format!("^{base}").into());
            } else {
                args.extend(["--not".into(), "--remotes".into()]);
            }
            args.push("--".into());
            args
        }
        GitRead::WorktreeList => vec![
            "worktree".into(),
            "list".into(),
            "--porcelain".into(),
            "-z".into(),
        ],
        GitRead::WorktreeListBare => vec![
            "-c".into(),
            "core.bare=true".into(),
            "worktree".into(),
            "list".into(),
            "--porcelain".into(),
            "-z".into(),
        ],
        GitRead::BranchTips => vec![
            "for-each-ref".into(),
            "--format=%(refname)%00%(objectname)%00".into(),
            "refs/heads".into(),
        ],
        GitRead::RemoteNames => vec!["remote".into()],
        GitRead::RemoteBranchTips => vec![
            "for-each-ref".into(),
            "--format=%(refname)%00%(objectname)%00".into(),
            "refs/remotes".into(),
        ],
        GitRead::MergeBase { left, right } => {
            vec![
                "merge-base".into(),
                left.to_string().into(),
                right.to_string().into(),
            ]
        }
        GitRead::MergeBaseIsAncestor { ancestor, tip } => vec![
            "merge-base".into(),
            "--is-ancestor".into(),
            ancestor.to_string().into(),
            tip.to_string().into(),
        ],
        GitRead::AllTreeEntries { oid } => vec![
            "ls-tree".into(),
            "-r".into(),
            "-l".into(),
            "-z".into(),
            "--full-tree".into(),
            oid.to_string().into(),
            "--".into(),
        ],
        GitRead::BlobBatch { .. } => vec!["cat-file".into(), "--batch".into()],
        GitRead::RawObject { kind, oid } => vec![
            "cat-file".into(),
            match kind {
                GitObjectKind::Commit => "commit".into(),
                GitObjectKind::Blob => "blob".into(),
            },
            oid.to_string().into(),
        ],
        GitRead::AncestorRange { base, head } => vec![
            "rev-list".into(),
            format!("{base}..{head}").into(),
            "--".into(),
        ],
        GitRead::Uncontained { .. } => vec![
            "rev-list".into(),
            "--max-count=1".into(),
            "--ignore-missing".into(),
            "--stdin".into(),
        ],
        GitRead::AncestorCount { base, head } => vec![
            "rev-list".into(),
            "--count".into(),
            format!("{base}..{head}").into(),
            "--".into(),
        ],
        GitRead::TreeEntries { oid, prefix } => {
            let mut args = vec![
                "ls-tree".into(),
                "-r".into(),
                "-z".into(),
                "--full-tree".into(),
                oid.to_string().into(),
                "--".into(),
            ];
            args.push(prefix.as_os_str().to_owned());
            args
        }
        GitRead::IndexEntries { paths } => {
            let mut args = vec![
                "ls-files".into(),
                "--stage".into(),
                "-z".into(),
                "--".into(),
            ];
            append_paths(&mut args, &paths);
            args
        }
        GitRead::IndexFlags => vec!["ls-files".into(), "-v".into(), "-z".into(), "--".into()],
        GitRead::IndexBlob { path } => {
            let mut object = OsString::from(":");
            path.append_to(&mut object);
            vec!["cat-file".into(), "blob".into(), object]
        }
        GitRead::Blob { oid, path } => {
            let mut object = OsString::from(oid.to_string());
            object.push(":");
            path.append_to(&mut object);
            vec!["cat-file".into(), "blob".into(), object]
        }
    })
}

fn append_paths(args: &mut Vec<OsString>, paths: &[RepoPath]) {
    args.extend(paths.iter().map(|path| path.as_os_str().to_owned()));
}

/// Only the two branch tracking keys are readable through `ConfigValue`, and
/// only with a bounded, single-component-safe branch name. Nothing reaches the
/// Git command line that could be read as an option or another config key.
/// Validate that a Git config lookup names a branch remote or merge key.
pub fn validate_branch_config_key(key: &str) -> Result<(), UtilityError> {
    let Some(branch) = key.strip_prefix("branch.") else {
        return Err(UtilityError::InvalidOperationValue);
    };
    let Some(name) = branch
        .strip_suffix(".remote")
        .or_else(|| branch.strip_suffix(".merge"))
    else {
        return Err(UtilityError::InvalidOperationValue);
    };
    if name.is_empty()
        || name.len() > 256
        || name.starts_with('-')
        || name.contains("..")
        || name
            .bytes()
            .any(|byte| byte <= b' ' || !byte.is_ascii_graphic())
    {
        return Err(UtilityError::InvalidOperationValue);
    }
    Ok(())
}

fn validate_limit(limit: u64) -> Result<(), UtilityError> {
    if (1..=MAX_GIT_LOG).contains(&limit) {
        Ok(())
    } else {
        Err(UtilityError::InvalidOperationValue)
    }
}

pub(crate) fn environment(
    runtime: &UtilityRuntime,
    repo: &VerifiedRepo,
) -> Vec<(OsString, OsString)> {
    let overrides = repo
        .probe_data()
        .map_or(&[][..], |data| data.config_overrides.as_slice());
    environment_with(runtime, repo, overrides)
}

fn environment_with(
    runtime: &UtilityRuntime,
    repo: &VerifiedRepo,
    repo_overrides: &[(String, String)],
) -> Vec<(OsString, OsString)> {
    let mut env = vec![
        ("HOME".into(), runtime.home.path.as_os_str().to_owned()),
        ("TMPDIR".into(), runtime.home.path.as_os_str().to_owned()),
        ("LANG".into(), "C".into()),
        ("LC_ALL".into(), "C".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("GIT_OPTIONAL_LOCKS".into(), "0".into()),
        ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
        ("GIT_GRAFT_FILE".into(), "/dev/null".into()),
        ("GIT_ATTR_NOSYSTEM".into(), "1".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("GIT_PAGER".into(), "cat".into()),
        ("PAGER".into(), "cat".into()),
        ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        (
            "GIT_DIR".into(),
            repo.private_git_dir().as_os_str().to_owned(),
        ),
        (
            "GIT_COMMON_DIR".into(),
            repo.common_git_dir().as_os_str().to_owned(),
        ),
    ];
    if !repo.is_bare() {
        env.push((
            "GIT_WORK_TREE".into(),
            repo.root_path().as_os_str().to_owned(),
        ));
    }
    let overrides = GIT_CONFIG_OVERRIDES
        .iter()
        .map(|(key, value)| {
            if repo.is_bare() && *key == "core.bare" {
                (*key, "true")
            } else {
                (*key, *value)
            }
        })
        .chain(
            repo_overrides
                .iter()
                .filter(|(key, _)| !repo.is_bare() || key != "core.bare")
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        // Keep a scanned local core.bare=false from undoing the bare Git
        // context established by the binding and worktree inventory.
        .chain(repo.is_bare().then_some(("core.bare", "true")));
    let mut count = 0;
    for (index, (key, value)) in overrides.enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{index}").into(), key.into()));
        env.push((format!("GIT_CONFIG_VALUE_{index}").into(), value.into()));
        count += 1;
    }
    env.push(("GIT_CONFIG_COUNT".into(), count.to_string().into()));
    env
}

fn verify_repo_binding(repo: &VerifiedRepo) -> Result<(), UtilityError> {
    // Reopening binds the held root and Git database to this Executor cwd.
    let root = Directory::open_anchor(repo.root_path())?;
    let private = Directory::open_anchor(repo.private_git_dir())?;
    let common = Directory::open_anchor(repo.common_git_dir())?;
    if !root.metadata()?.same_identity(&repo.root_identity())
        || !private.metadata()?.same_identity(&repo.private_identity())
        || !common.metadata()?.same_identity(&repo.common_identity())
    {
        return Err(RepoError::IdentityChanged.into());
    }
    Ok(())
}

pub(crate) fn execute_git_mutation(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    mutation: GitMutation,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ExecOutcome, UtilityError> {
    if runtime.home.identity.is_none() {
        return Err(UtilityError::InvalidHome);
    }
    retry_git_lock_contention(
        "Git mutation",
        budget,
        cancel,
        || true,
        |attempt_budget| {
            execute_git(
                executor,
                repo,
                runtime,
                attempt_budget,
                cancel,
                GitEnvironment::default(),
                |attribute_source| {
                    let mut command = mutation_args(mutation.clone())?;
                    command
                        .args
                        .insert(0, format!("--attr-source={attribute_source}").into());
                    Ok(command)
                },
            )
        },
    )
}

/// Run host-controlled Git with the same bounded lock retry as typed mutations.
/// The callback receives its share of one deadline. Callers retain their own
/// capture checks and must disable hooks and interactive input before replay.
pub fn execute_with_git_lock_retry(
    operation: &'static str,
    timeout: Duration,
    cancel: &CancelToken,
    mut execute: impl FnMut(Duration) -> Result<ExecOutcome, UtilityError>,
) -> Result<ExecOutcome, UtilityError> {
    retry_git_lock_contention(
        operation,
        UtilityBudget::bounded(timeout)?,
        cancel,
        || true,
        |budget| execute(budget.timeout),
    )
}

/// Retry only Git's explicit lock-file collision diagnostic. Git remains the
/// atomicity owner; these attempts only give a sibling operation a short
/// chance to finish publishing its lock before the caller's budget expires.
fn retry_git_lock_contention(
    operation: &'static str,
    budget: UtilityBudget,
    cancel: &CancelToken,
    mut retry_allowed: impl FnMut() -> bool,
    mut execute: impl FnMut(UtilityBudget) -> Result<ExecOutcome, UtilityError>,
) -> Result<ExecOutcome, UtilityError> {
    let Some(deadline) = git_lock_deadline(budget.timeout) else {
        return Err(UtilityError::InvalidBudget);
    };
    let mut backoff = GIT_LOCK_BACKOFF_START;
    let mut attempt = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(UtilityError::Cancelled);
        }
        attempt += 1;
        let remaining = git_lock_remaining(deadline);
        let Some(attempt_budget) = budget.attempt_share(remaining) else {
            return Err(UtilityError::GitLockTimedOut {
                operation,
                // The first attempt may find no share left; still report the
                // attempt that was entered, never a misleading zero.
                attempts: (attempt - 1).max(1),
            });
        };
        let outcome = execute(attempt_budget)?;
        let contention = git_lock_contention(&outcome.stderr.bytes);
        if !git_lock_retry_capture_complete(&outcome)
            || !matches!(outcome.termination, Termination::Exit(status) if status != 0)
            || !contention
            || !retry_allowed()
        {
            return Ok(outcome);
        }
        // Exhausting the attempts on a lock collision is a named lock timeout,
        // never the raw non-zero outcome: callers need a cause that says why
        // the read or mutation did not complete.
        if attempt == GIT_LOCK_MAX_ATTEMPTS {
            return Err(UtilityError::GitLockTimedOut {
                operation,
                attempts: attempt,
            });
        }
        if cancel.is_cancelled() {
            return Err(UtilityError::Cancelled);
        }
        let sample = GIT_LOCK_JITTER.fetch_add(0x9e3779b97f4a7c15, Ordering::Relaxed)
            ^ u64::from(std::process::id());
        let delay = git_lock_retry_delay(backoff, sample);
        if git_lock_remaining(deadline) <= delay {
            return Err(UtilityError::GitLockTimedOut {
                operation,
                attempts: attempt,
            });
        }
        Pause::wait(
            &ThreadPause,
            DurationMicros::from_micros(delay.as_micros() as u64),
            cancel,
        );
        backoff = backoff.saturating_mul(2);
    }
}

fn git_lock_retry_capture_complete(outcome: &ExecOutcome) -> bool {
    !outcome.cancelled
        && !outcome.timed_out
        && !outcome.drain_truncated
        && !outcome.overflow_stopped
        && [&outcome.stdout, &outcome.stderr].iter().all(|stream| {
            !stream.truncated
                && !stream.read_failed
                && !stream.sink_failed
                && stream.sink_lost_bytes == 0
                && stream.oversized_frames == 0
                && stream.decoder_lost_frames == 0
                && !stream.filter_failed
        })
}

/// Git has a few stable forms for lock collisions. The config diagnostic omits
/// the `.lock` suffix in the path, but names the config lock explicitly. Other
/// mutation diagnostics must identify a `.lock` path and `File exists`; a CAS
/// mismatch, generic `File exists`, or lock error without an extant file is
/// never retried.
fn git_lock_contention(stderr: &[u8]) -> bool {
    let stderr = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    stderr.lines().any(|line| {
        line.contains("file exists")
            && (line.contains("could not lock config file")
                || ((line.contains("unable to create") || line.contains("cannot lock"))
                    && line.contains(".lock")))
    })
}

/// Delete one ref under a prepared `update-ref --stdin` transaction. The
/// decision callback runs after Git has locked the ref and acknowledged
/// `prepare`; false aborts the transaction without changing the ref.
pub(crate) fn execute_git_prepared_ref_delete(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    expected_ref: (&GitRefName, GitOid),
    budget: UtilityBudget,
    cancel: &CancelToken,
    commit_after_prepare: &mut dyn FnMut() -> bool,
) -> Result<ExecOutcome, UtilityError> {
    let (name, expected_old_oid) = expected_ref;
    if runtime.home.identity.is_none() {
        return Err(UtilityError::InvalidHome);
    }
    if cancel.is_cancelled() {
        return Err(UtilityError::Cancelled);
    }
    runtime.home.verify()?;
    repo.revalidate()?;
    verify_repo_binding(repo)?;
    let attribute_source = repo
        .probe_data()
        .ok_or(UtilityError::UnprobedRepository)?
        .attribute_source
        .as_str();
    let mut args = GIT_COMMON.iter().map(OsString::from).collect::<Vec<_>>();
    args.insert(0, format!("--attr-source={attribute_source}").into());
    args.extend(["update-ref".into(), "--stdin".into()]);
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(runtime.git.program()?.into_os_string());
    argv.extend(args);
    let mut env = environment(runtime, repo);
    env.push(("GIT_ATTR_SOURCE".into(), attribute_source.into()));
    let commands = format!(
        "option no-deref\nstart\ndelete {} {}\nprepare\n",
        name.as_str(),
        expected_old_oid
    );
    let callback_executed = std::cell::Cell::new(false);
    let outcome = retry_git_lock_contention(
        "prepared ref delete",
        budget,
        cancel,
        || !callback_executed.get(),
        |attempt_budget| {
            let options = || {
                exec_options(
                    &argv,
                    repo.root_path(),
                    attempt_budget,
                    &env,
                    None,
                    Some(cancel),
                )
            };
            let mut decide = || {
                callback_executed.set(true);
                commit_after_prepare()
            };
            runtime.git.execute_prepared_ref_transaction(
                executor,
                options,
                commands.as_bytes(),
                &mut decide,
            )
        },
    )?;
    validate_outcome(outcome)
}

/// Real time sets one Git mutation's deadline: every retry share is
/// measured against it at this single boundary.
#[allow(clippy::disallowed_methods)]
fn git_lock_deadline(timeout: Duration) -> Option<Instant> {
    Instant::now().checked_add(timeout)
}

/// The time the shared deadline still leaves, sampled at that same boundary.
#[allow(clippy::disallowed_methods)]
fn git_lock_remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn git_lock_retry_delay(backoff: Duration, sample: u64) -> Duration {
    let window = (backoff.as_micros() as u64 / 2).max(1);
    backoff.saturating_add(Duration::from_micros(sample % window))
}

/// Set one lane upstream key. Reopen the repository after the call because
/// Git replaces the common config file. Git's explicit config lock collision
/// gets the same bounded retry used by other typed mutations.
pub fn set_lane_upstream_key(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    branch: &GitRefName,
    merge: bool,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<(), UtilityError> {
    if branch.short_name().is_empty() {
        return Err(UtilityError::InvalidOperationValue);
    }
    // The lane's upstream remote comes from the one resolved forge context,
    // never a compiled-in `origin`. An absent remote is an absence, not a
    // guessed identity.
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    let project = repo.root_path();
    let ports = provenant_config::PortTable::read_project_only(project)
        .map_err(|_| UtilityError::InvalidOperationValue)?;
    let policy = provenant_config::operation_policy(project, project, &ports);
    let config = provenant_config::ForgeConfig::new(&ports, (*policy).clone());
    let git = provenant_config::ForgeGit::new(project)
        .map_err(|_| UtilityError::InvalidOperationValue)?;
    // A remote-less checkout has no upstream: write neither key. An empty
    // `branch.<name>.remote` makes Git itself crash on the next status read.
    let Some(remote) = provenant_config::ForgeContext::remote_if_any(&config, &git)
        .map_err(|_| UtilityError::InvalidOperationValue)?
        .map(|remote| remote.into_string())
    else {
        return Ok(());
    };
    let (field, value) = if merge {
        (
            provenant_os::git_config::BranchField::Merge,
            branch.as_str().to_owned(),
        )
    } else {
        (provenant_os::git_config::BranchField::Remote, remote)
    };
    let mutation = GitMutation::SetBranchConfig {
        branch: branch.clone(),
        field,
        value,
    };
    let result = execute_git_mutation(executor, repo, runtime, mutation, budget, cancel).map_err(
        |error| match error {
            UtilityError::GitLockTimedOut { attempts, .. } => {
                UtilityError::ConfigLockTimedOut { attempts }
            }
            error => error,
        },
    )?;
    match result.termination {
        Termination::Exit(0) => Ok(()),
        Termination::Exit(status) => Err(UtilityError::ConfigFailed {
            status,
            lock_contention: git_lock_contention(&result.stderr.bytes),
        }),
        Termination::Signal(signal) => Err(UtilityError::Signalled { signal }),
    }
}

/// What the effective configuration of one repository or worktree contains
/// that lanes can influence, and the overrides that neutralise it.
#[derive(PartialEq, Eq)]
struct ConfigScan {
    entries: Vec<ConfigEntry>,
    overrides: Vec<(String, String)>,
    files: Vec<PathBuf>,
    head_sensitive: bool,
    lane_files: BTreeSet<PathBuf>,
}

/// Keys that cannot affect a utility command. Its argv is fixed, with
/// `--no-textconv`, `--no-ext-diff`, no pager, no merge, no network and no
/// signing, so these settings (transport programs and credentials, editors,
/// merge and diff tools, identity and display) are inert there. Transport
/// operations apply their own, stricter refusal in `HostGit`.
fn is_inert_for_utility(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "user.",
        "color.",
        "advice.",
        "alias.",
        "pager.",
        "credential.",
        "http.",
        "url.",
        "gpg.",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
        || matches!(
            lower.as_str(),
            "core.sshcommand"
                | "core.gitproxy"
                | "core.askpass"
                | "core.pager"
                | "core.editor"
                | "sequence.editor"
                | "uploadpack.packobjectshook"
        )
        || (lower.starts_with("remote.")
            && (lower.ends_with(".uploadpack") || lower.ends_with(".receivepack")))
        || (lower.starts_with("diff.")
            && (lower.ends_with(".textconv") || lower.ends_with(".command")))
        || ["merge.", "mergetool.", "difftool."]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
}

/// Enumerate the configuration Git would read (includes followed, `onbranch:`
/// and `gitdir:` conditions evaluated for this repository's HEAD), find every
/// file lanes can write, and neutralise what such a file sets:
///
/// - every configured filter driver is disabled, whatever its origin, because
///   attributes can select one;
/// - a key set by a lane-writable file is pinned to the value the rest of the
///   configuration gives it, left alone when no utility command can reach it,
///   and otherwise cannot be neutralised, which fails the operation.
///
/// A lane-writable include target that Git did not read for this HEAD (another
/// branch's `onbranch:` condition) is not scanned; instead the handle is tied
/// to HEAD, so a branch change makes it stale and the next probe sees the file.
fn scan_configuration(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<ConfigScan, UtilityError> {
    let roots = runtime.lane_roots(executor, repo, budget, cancel)?;
    scan_configuration_with_roots(executor, repo, runtime, budget, cancel, &roots)
}

fn scan_configuration_with_roots(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    roots: &LaneRoots,
) -> Result<ConfigScan, UtilityError> {
    scan_configuration_with_policy(executor, repo, runtime, budget, cancel, roots, true)
}

fn scan_configuration_origins_with_roots(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    roots: &LaneRoots,
) -> Result<ConfigScan, UtilityError> {
    scan_configuration_with_policy(executor, repo, runtime, budget, cancel, roots, false)
}

fn scan_configuration_with_policy(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    roots: &LaneRoots,
    enforce_lane_settings: bool,
) -> Result<ConfigScan, UtilityError> {
    let listing_context = provenant_os::git_config::ConfigContext {
        operation: "list effective Git configuration",
        file: repo.common_git_dir().join("config"),
        key: None,
    };
    let outcome = provenant_os::git_config::read(
        listing_context,
        provenant_os::git_config::Read::Listing,
        |args| run_git_probe(executor, repo, runtime, budget, cancel, &[], args.as_ref()),
    )
    .map_err(core_config_error)?;
    if outcome.termination != Termination::Exit(0) {
        return Err(UtilityError::unreadable_config(
            "list effective Git configuration",
            Some(&repo.common_git_dir().join("config")),
            None,
            format!("git config exited with {:?}", outcome.termination),
        ));
    }
    let entries = transport::parse_listing(
        &outcome.stdout.bytes,
        &ConfigContext::new(
            "parse effective Git configuration",
            repo.common_git_dir().join("config"),
            None,
        ),
    )?;
    let base = repo.root_path();
    let home = runtime.home.path.as_path();
    let own: Vec<PathBuf> = [repo.private_git_dir(), repo.common_git_dir()]
        .iter()
        .flat_map(|dir| ["config", "config.worktree"].map(|name| dir.join(name)))
        .collect();

    // Files read through includes, and every declared target, present or not.
    let mut files = BTreeSet::new();
    let mut read = BTreeSet::new();
    let mut declared = Vec::new();
    for entry in &entries {
        let file = entry.file(base);
        if let Some(file) = &file
            && !own.contains(file)
            && file != Path::new("/dev/null")
        {
            files.insert(file.clone());
            read.insert(file.clone());
        }
        if let (Some(file), Some(value)) = (&file, &entry.value)
            && transport::is_include_directive(&entry.key)
        {
            let target = transport::include_target(file, value, home);
            files.insert(target.clone());
            declared.push((file.clone(), target));
        }
    }
    // A read file is lane-writable when it lies in a lane area, or when a
    // lane-writable file included it.
    let mut lane_files: BTreeSet<PathBuf> = read
        .iter()
        .filter(|file| roots.contains(file))
        .cloned()
        .collect();
    loop {
        let before = lane_files.len();
        for (from, target) in &declared {
            if lane_files.contains(from) && read.contains(target) {
                lane_files.insert(target.clone());
            }
        }
        if lane_files.len() == before {
            break;
        }
    }
    // Declared lane-writable targets that Git did not read for this HEAD can
    // still apply to a worktree on another branch, so read them directly.
    // What they set is neutralised where possible; what cannot be is left to
    // the probe of the worktree that matches.
    let mut pending: Vec<PathBuf> = declared
        .iter()
        .filter(|(from, target)| {
            !read.contains(target) && (roots.contains(target) || lane_files.contains(from))
        })
        .map(|(_, target)| target.clone())
        .collect();
    let head_sensitive = !pending.is_empty();
    let mut unread: Vec<ConfigEntry> = Vec::new();
    let mut visited = BTreeSet::new();
    while let Some(target) = pending.pop() {
        if !visited.insert(target.clone()) {
            continue;
        }
        if visited.len() > MAX_LANE_CONFIG_FILES {
            return Err(UtilityError::LaneConfiguration {
                file: "lane-writable include target",
                key: "include directive",
            });
        }
        let Some(entries) = read_config_file(executor, repo, runtime, budget, cancel, &target)?
        else {
            continue;
        };
        for entry in &entries {
            if let (Some(value), true) = (&entry.value, transport::is_include_directive(&entry.key))
            {
                let nested = transport::include_target(&target, value, home);
                files.insert(nested.clone());
                pending.push(nested);
            }
        }
        unread.extend(entries);
    }

    let mut overrides = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let lane_entries = entries
        .iter()
        .filter_map(|entry| {
            let file = entry.file(base).filter(|file| lane_files.contains(file))?;
            Some((entry.key.as_str(), Some(file)))
        })
        .chain(unread.iter().map(|entry| (entry.key.as_str(), None)));
    for (key, file) in lane_entries {
        if !seen.insert(key.to_owned()) || transport::is_include_directive(key) {
            continue;
        }
        if key.starts_with("filter.")
            || GIT_CONFIG_OVERRIDES
                .iter()
                .any(|(forced, _)| forced.eq_ignore_ascii_case(key))
            || is_inert_for_utility(key)
        {
            continue;
        }
        let good: Vec<&str> = entries
            .iter()
            .filter(|other| {
                other.key == key
                    && other
                        .file(base)
                        .is_none_or(|file| !lane_files.contains(&file))
            })
            .filter_map(|other| other.value.as_deref())
            .collect();
        match (good.as_slice(), file) {
            ([value], _) => {
                overrides.insert(key.to_owned(), (*value).to_owned());
            }
            // Not active for this HEAD: the matching worktree's probe decides.
            (_, None) => {}
            (_, Some(_)) if !enforce_lane_settings => {}
            (_, Some(_)) => {
                return Err(UtilityError::LaneConfiguration {
                    file: "lane-writable config file",
                    key: transport::key_class(key),
                });
            }
        }
    }

    // Disable every filter driver. Section and variable names are lowercase;
    // the driver name is not.
    let drivers: BTreeSet<&str> = entries
        .iter()
        .chain(&unread)
        .filter_map(|entry| entry.key.strip_prefix("filter.")?.rsplit_once('.'))
        .map(|(driver, _)| driver)
        .collect();
    for driver in drivers {
        for (variable, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            overrides.insert(format!("filter.{driver}.{variable}"), value.to_owned());
        }
    }
    Ok(ConfigScan {
        entries,
        overrides: overrides.into_iter().collect(),
        files: files.into_iter().collect(),
        head_sensitive,
        lane_files,
    })
}

pub(crate) fn lane_configuration_files(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<BTreeSet<PathBuf>, UtilityError> {
    let roots = runtime.lane_roots(executor, repo, budget, cancel)?;
    lane_configuration_files_with_roots(executor, repo, runtime, budget, cancel, &roots)
}

pub(crate) fn lane_configuration_files_with_roots(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    roots: &LaneRoots,
) -> Result<BTreeSet<PathBuf>, UtilityError> {
    let scan = scan_configuration_with_roots(executor, repo, runtime, budget, cancel, roots)?;
    lane_configuration_files_from_scan(repo, runtime, roots, scan)
}

pub(crate) fn bootstrap_lane_configuration_files_with_roots(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    roots: &LaneRoots,
) -> Result<BTreeSet<PathBuf>, UtilityError> {
    let scan =
        scan_configuration_origins_with_roots(executor, repo, runtime, budget, cancel, roots)?;
    lane_configuration_files_from_scan(repo, runtime, roots, scan)
}

fn lane_configuration_files_from_scan(
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    roots: &LaneRoots,
    scan: ConfigScan,
) -> Result<BTreeSet<PathBuf>, UtilityError> {
    let mut files = scan.lane_files;
    // An include may be named inside a lane even when Git reports the
    // resolved target as its origin. Seed the graph with the declared path.
    for entry in &scan.entries {
        if let (Some(file), Some(value)) = (entry.file(repo.root_path()), &entry.value)
            && transport::is_include_directive(&entry.key)
        {
            let target = transport::include_target(&file, value, runtime.home.path.as_path());
            if roots.contains(&target) {
                files.insert(target);
            }
        }
    }
    // A worktree's private configuration can be changed independently of the
    // common configuration, including when the common file includes it.
    files.insert(crate::transport::normalise(
        &repo.private_git_dir().join("config.worktree"),
    ));
    let mut resolved: BTreeSet<PathBuf> = files
        .iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .collect();
    loop {
        let before = (files.len(), resolved.len());
        for entry in &scan.entries {
            if let (Some(file), Some(value)) = (entry.file(repo.root_path()), &entry.value)
                && transport::is_include_directive(&entry.key)
                && (files.contains(&file)
                    || std::fs::canonicalize(&file)
                        .ok()
                        .is_some_and(|path| resolved.contains(&path)))
            {
                let target = transport::include_target(&file, value, runtime.home.path.as_path());
                if let Ok(path) = std::fs::canonicalize(&target) {
                    resolved.insert(path);
                }
                files.insert(target);
            }
        }
        if (files.len(), resolved.len()) == before {
            break;
        }
    }
    // Git can print the same included file through a different path than its
    // include directive, including a symlinked temporary or worktree root.
    for entry in &scan.entries {
        if let Some(file) = entry.file(repo.root_path())
            && std::fs::canonicalize(&file)
                .ok()
                .is_some_and(|path| resolved.contains(&path))
        {
            files.insert(file);
        }
    }
    Ok(files)
}

/// Read one config file directly, without following its includes. `None` when
/// it does not exist.
fn read_config_file(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    path: &Path,
) -> Result<Option<Vec<ConfigEntry>>, UtilityError> {
    match std::fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => return Ok(None),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(UtilityError::unreadable_config(
                "inspect included config file",
                Some(Path::new("<included config>")),
                Some("include directive"),
                error,
            ));
        }
    }
    let context = provenant_os::git_config::ConfigContext {
        operation: "read included config file",
        file: PathBuf::from("<included config>"),
        key: Some("include directive"),
    };
    let outcome = provenant_os::git_config::read(
        context,
        provenant_os::git_config::Read::File(path),
        |args| run_git_probe(executor, repo, runtime, budget, cancel, &[], args.as_ref()),
    )
    .map_err(core_config_error)?;
    if outcome.termination != Termination::Exit(0) {
        return Err(UtilityError::unreadable_config(
            "read included config file",
            Some(Path::new("<included config>")),
            None,
            format!("git config exited with {:?}", outcome.termination),
        ));
    }
    let entries = transport::parse_listing(
        &outcome.stdout.bytes,
        &ConfigContext::new(
            "parse included config file",
            "<included config>",
            Some("include.path"),
        ),
    )?;
    Ok(Some(entries))
}

/// Whether two scans of `repo` describe the same configuration view. Only
/// other branches' tracking keys from the common config may differ.
fn same_view(repo: &VerifiedRepo, first: &ConfigScan, second: &ConfigScan) -> bool {
    if first == second {
        return true;
    }
    if first.overrides != second.overrides
        || first.files != second.files
        || first.head_sensitive != second.head_sensitive
        || first.lane_files != second.lane_files
    {
        return false;
    }
    let head = repo.config_head();
    let sibling = crate::repo::SiblingTrackingKeys::for_head(&head);
    let common = crate::transport::normalise(&repo.common_git_dir().join("config"));
    let own = |entry: &&ConfigEntry| {
        !(entry.file(repo.root_path()).as_deref() == Some(common.as_path())
            && sibling.matches(entry.key.as_bytes()))
    };
    first
        .entries
        .iter()
        .filter(own)
        .eq(second.entries.iter().filter(own))
}

/// Probe one repository or worktree: neutralise lane-influenced configuration,
/// resolve its object format and prove the attribute-source option works.
/// `inherited` is the primary checkout's probe, whose object format and
/// attribute source a linked worktree shares.
fn probe_repository(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    inherited: Option<&RepoProbeData>,
    budget: UtilityBudget,
    cancel: &CancelToken,
) -> Result<RepoProbeData, UtilityError> {
    verify_repo_binding(repo)?;
    let scan = scan_configuration(executor, repo, runtime, budget, cancel)?;
    let files_digest = repo.included_digest(&scan.files, scan.head_sensitive)?;
    let attribute_source = match inherited {
        Some(data) => data.attribute_source.clone(),
        None => empty_attribute_source(executor, repo, runtime, budget, cancel, &scan.overrides)?,
    };
    let object_format = match attribute_source.len() {
        40 => RepoObjectFormat::Sha1,
        64 => RepoObjectFormat::Sha256,
        _ => return Err(UtilityError::AttributeSourceUnsupported),
    };
    // A lane could change an included file between Git reading it and the
    // digest above. Read again: the same view and the same bytes mean the
    // overrides describe what later commands will see, and any later edit
    // makes the handle stale. Sibling writers may set their own branches'
    // tracking keys in the common config meanwhile; those are not part of
    // this checkout's view, as in the repository identity digest.
    if !scan.files.is_empty() {
        let again = scan_configuration(executor, repo, runtime, budget, cancel)?;
        if !same_view(repo, &scan, &again)
            || repo.included_digest(&scan.files, scan.head_sensitive)? != files_digest
        {
            return Err(RepoError::IdentityChanged.into());
        }
    }
    Ok(RepoProbeData {
        object_format,
        attribute_source,
        config_overrides: scan.overrides,
        config_files: scan.files,
        config_files_digest: files_digest,
        config_head_sensitive: scan.head_sensitive,
    })
}

/// Resolve the repository object format once without writing an object, then
/// preflight the global attribute-source option on a submodule-safe status
/// read, or a bare-safe rev-parse. The canonical empty tree need not exist in
/// the object database.
fn empty_attribute_source(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    overrides: &[(String, String)],
) -> Result<String, UtilityError> {
    let format_args = [
        OsString::from("rev-parse"),
        OsString::from("--show-object-format"),
    ];
    let format_outcome = run_git_probe(executor, repo, runtime, budget, cancel, &[], &format_args)?;
    if format_outcome.termination != Termination::Exit(0) {
        return Err(UtilityError::AttributeSourceUnsupported);
    }
    let format = std::str::from_utf8(&format_outcome.stdout.bytes)
        .map_err(|_| UtilityError::AttributeSourceUnsupported)?
        .trim();
    let source = match format {
        "sha1" => EMPTY_TREE_SHA1,
        "sha256" => EMPTY_TREE_SHA256,
        _ => return Err(UtilityError::AttributeSourceUnsupported),
    };
    let source_option: OsString = format!("--attr-source={source}").into();
    let preflight_args = if repo.is_bare() {
        vec![
            source_option,
            OsString::from("rev-parse"),
            OsString::from("--show-object-format"),
        ]
    } else {
        vec![
            source_option,
            OsString::from("status"),
            OsString::from("--porcelain=v2"),
            OsString::from("-z"),
            OsString::from("--ignore-submodules=all"),
            OsString::from("--untracked-files=no"),
        ]
    };
    let preflight = run_git_probe(
        executor,
        repo,
        runtime,
        budget,
        cancel,
        overrides,
        &preflight_args,
    )?;
    if preflight.termination != Termination::Exit(0) {
        return Err(UtilityError::AttributeSourceUnsupported);
    }
    Ok(source.to_owned())
}

fn run_git_probe(
    executor: &dyn Executor,
    repo: &VerifiedRepo,
    runtime: &UtilityRuntime,
    budget: UtilityBudget,
    cancel: &CancelToken,
    overrides: &[(String, String)],
    command: &[OsString],
) -> Result<ExecOutcome, UtilityError> {
    let mut argv = vec![runtime.git.program()?.into_os_string()];
    argv.extend(repository_args(repo));
    argv.extend(GIT_COMMON.iter().map(OsString::from));
    argv.extend(command.iter().cloned());
    let env = environment_with(runtime, repo, overrides);
    let execute = |attempt_budget: UtilityBudget| {
        let options = || {
            exec_options(
                &argv,
                repo.root_path(),
                attempt_budget,
                &env,
                None,
                Some(cancel),
            )
        };
        validate_outcome(runtime.git.execute(executor, options)?)
    };
    // Only a config probe reads the config file a sibling writer may be
    // publishing (upstream tracking keys during settlement). Other probes run
    // once; a generic failure must never look like lock contention to retry.
    if !command.first().is_some_and(|arg| arg == "config") {
        return execute(budget);
    }
    // A config-lock collision gets a bounded retry within the same deadline,
    // with the hardened environment and post-read checks on the retried output.
    retry_git_lock_contention("Git config read", budget, cancel, || true, execute)
}

fn mutation_args(mutation: GitMutation) -> Result<GitCommandSpec, UtilityError> {
    let mut args = GIT_COMMON.iter().map(OsString::from).collect::<Vec<_>>();
    let input = match mutation {
        GitMutation::CreatePreservationRef { reference, tip } => {
            if GitRefName::parse_discard_archive(reference.as_str()).is_err()
                && GitRefName::parse_preserved_tip(reference.as_str()).is_err()
            {
                return Err(UtilityError::InvalidOperationValue);
            }
            // Preservation is a data-integrity boundary even when repository
            // defaults disable reference hardening.
            args.extend([
                "-c".into(),
                "core.fsync=reference".into(),
                "-c".into(),
                "core.fsyncMethod=fsync".into(),
                "update-ref".into(),
                reference.as_str().into(),
                tip.to_string().into(),
                "0".repeat(tip.to_string().len()).into(),
            ]);
            None
        }
        GitMutation::BundleCreate { output, reference } => {
            let output = validate_absolute_mutation_path(&output)?;
            args.extend([
                "bundle".into(),
                "create".into(),
                output.into_os_string(),
                reference.as_str().into(),
            ]);
            None
        }
        GitMutation::DiscardWorktree { path } => {
            let path = validate_absolute_mutation_path(&path)?;
            args.extend([
                "worktree".into(),
                "remove".into(),
                "--force".into(),
                "--".into(),
                path.into_os_string(),
            ]);
            None
        }
        GitMutation::FastForward { head } => {
            args.extend([
                "merge".into(),
                "--ff-only".into(),
                "--no-edit".into(),
                "--no-stat".into(),
                "--no-overwrite-ignore".into(),
                head.to_string().into(),
            ]);
            None
        }
        GitMutation::WorktreeAdd {
            branch,
            base,
            path,
            create_branch,
        } => {
            let path = validate_absolute_mutation_path(&path)?;
            // Relative worktree paths can make Git upgrade the shared repository
            // format during add, invalidating the configuration we verified.
            args.extend([
                "-c".into(),
                "worktree.useRelativePaths=false".into(),
                "worktree".into(),
                "add".into(),
            ]);
            if create_branch {
                args.push("-b".into());
                args.push(branch.short_name().into());
            }
            args.push("--".into());
            args.push(path.into_os_string());
            if let Some(base) = base {
                args.push(base.to_string().into());
            } else if !create_branch {
                args.push(branch.short_name().into());
            }
            None
        }
        GitMutation::WorktreeRemove { path } => {
            let path = validate_absolute_mutation_path(&path)?;
            args.extend(["worktree".into(), "remove".into(), "--".into()]);
            args.push(path.into_os_string());
            None
        }
        GitMutation::SetBranchConfig {
            branch,
            field,
            value,
        } => {
            return Ok(GitCommandSpec {
                args,
                stdin: None,
                config_write: Some(
                    provenant_os::git_config::ConfigMutation::SetBranchTracking {
                        branch: branch.short_name().to_owned(),
                        field,
                        value,
                        replace: true,
                    },
                ),
            });
        }
        GitMutation::DeleteRef {
            name,
            expected_old_oid,
        } => {
            args.extend([
                "update-ref".into(),
                "--no-deref".into(),
                "-d".into(),
                name.as_str().into(),
                expected_old_oid.to_string().into(),
            ]);
            None
        }
    };
    Ok(GitCommandSpec {
        args,
        stdin: input,
        config_write: None,
    })
}

fn validate_absolute_mutation_path(path: &Path) -> Result<PathBuf, UtilityError> {
    if !path.is_absolute()
        || path.as_os_str().as_encoded_bytes().contains(&0)
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::CurDir | Component::Prefix(_)
            )
        })
    {
        return Err(UtilityError::InvalidOperationValue);
    }
    Ok(path.to_path_buf())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::repo::{VerifiedWorktree, verify_worktree};
    use crate::test_support::{Fixture, add_poisoned_gitlink, assert_raw_git_runs_poison_filter};
    use provenant_os::exec::{ExecError, ExecOptions, Executor, SystemExecutor};
    use std::collections::VecDeque;
    use std::error::Error;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn executable(path: &Path, mode: u32) -> Result<(), Box<dyn Error>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, b"executable")?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    /// Point `link` at `target` atomically, as a package manager relinks.
    fn relink(link: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
        let staged = link.with_extension("new");
        std::os::unix::fs::symlink(target, &staged)?;
        fs::rename(staged, link)?;
        Ok(())
    }

    // Spec: docs/specs/run-launch.md#lane-scratch-stays-outside-the-attempt-record
    #[test]
    fn lane_state_roots_cover_launch_scratch_for_transport_refusals() -> Result<(), Box<dyn Error>>
    {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("state");
        let scratch =
            state.join("attempt-scratch/11111111111111111111111111111111/tmp/candidate-0");
        fs::create_dir_all(&scratch)?;
        let roots = transport::LaneRoots::new(lane_state_roots(&state));
        assert!(
            roots.contains(&scratch),
            "launch scratch must be lane-writable"
        );

        let config = scratch.join("evil.gitconfig");
        fs::write(&config, "")?;
        let entries = [ConfigEntry {
            origin: format!("file:{}", config.display()),
            key: "include.path".into(),
            value: Some(config.display().to_string()),
        }];
        let error = transport::check_listing(
            &entries,
            temp.path(),
            &roots,
            &ConfigContext::new("test config read", Path::new("/project/.git/config"), None),
        );
        assert!(
            matches!(error, Err(TransportError::LaneConfig { .. })),
            "a lane-written include under scratch must be refused: {error:?}"
        );
        Ok(())
    }

    // Spec: docs/specs/run-git.md#project-layout-ownership
    #[test]
    fn linked_external_common_git_uses_registered_primary_lane_roots() -> Result<(), Box<dyn Error>>
    {
        use crate::test_support::{fixture_env, run_fixture_git};
        use provenant_core::RootInputs;

        let fixture = Fixture::new()?;
        let temp = fixture._temp.path();
        let root = temp.join("external-primary");
        let common = temp.join("external-gitdir");
        let linked = temp.join("linked-checkout");
        let lane_root = root.join(".agent-worktrees");
        let included = lane_root.join("linked-config.inc");
        fs::create_dir(&root)?;
        fs::create_dir(&lane_root)?;
        let mut ports = provenant_config::PortTable::builtin();
        ports.worktree_layout.roots = vec![PathBuf::from(".agent-worktrees")];
        ports.worktree_layout.default = PathBuf::from(".agent-worktrees/<branch>");
        fs::create_dir_all(root.join(".provenant"))?;
        fs::write(
            root.join(provenant_config::PORTS_CONFIG),
            serde_json::to_vec(&ports)?,
        )?;
        fs::write(
            &included,
            "[core]\n\tbare = true\n[credential]\n\thelper = /bin/true\n[user]\n\tname = lane-config\n",
        )?;

        let env = fixture_env(&fixture.home, temp);
        let root_text = root.to_str().ok_or("non-UTF8 primary path")?;
        let common_text = common.to_str().ok_or("non-UTF8 common path")?;
        run_fixture_git(
            &fixture.executor,
            &fixture.git,
            temp,
            &env,
            &[
                "init",
                "--quiet",
                "--separate-git-dir",
                common_text,
                root_text,
            ],
        )?;
        for args in [
            vec!["config", "user.name", "Fixture"],
            vec!["config", "user.email", "fixture@example.invalid"],
            vec!["config", "extensions.worktreeConfig", "true"],
            vec!["commit", "--allow-empty", "-m", "fixture"],
        ] {
            run_fixture_git(&fixture.executor, &fixture.git, &root, &env, &args)?;
        }
        let linked_text = linked.to_str().ok_or("non-UTF8 linked path")?;
        run_fixture_git(
            &fixture.executor,
            &fixture.git,
            &root,
            &env,
            &["worktree", "add", "-b", "linked", linked_text],
        )?;
        let included_text = included.to_str().ok_or("non-UTF8 include path")?;
        run_fixture_git(
            &fixture.executor,
            &fixture.git,
            &common,
            &env,
            &["config", "--file", "config", "include.path", included_text],
        )?;

        let state = temp.join("state");
        let mut inputs = RootInputs::new(fixture.home.clone(), root.clone());
        inputs.state_dir = Some(state.clone());
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let common = common.canonicalize()?;
        let root = root.canonicalize()?;
        let configured = provenant_config::PortTable::read_for(Some(&root), &state)?;
        assert!(
            configured
                .worktree_roots_under(&root)
                .contains(&root.join(".agent-worktrees")),
            "fixture must configure the primary-owned lane root"
        );
        let runtime = UtilityRuntime::new(&fixture.git, &fixture.home, &state)?;
        let primary = runtime.open_repo(
            &fixture.executor,
            &root,
            UtilityBudget::bounded(Duration::from_secs(10))?,
            &CancelToken::new(),
        )?;
        assert_eq!(primary.private_git_dir(), common);
        let discovered = runtime.project_location(
            &fixture.executor,
            &root,
            UtilityBudget::bounded(Duration::from_secs(10))?,
            &CancelToken::new(),
        )?;
        let binding = provenant_config::bind_project(&roots, discovered.location)?;
        assert_eq!(binding.primary_checkout_hint(), Some(root.as_path()));
        let linked_repo = runtime.open_repo(
            &fixture.executor,
            &linked,
            UtilityBudget::bounded(Duration::from_secs(10))?,
            &CancelToken::new(),
        )?;
        // Opening a repo captures the configuration view so later commands
        // can be tied to it. The host transport boundary runs when a host-only
        // remote operation is requested.
        let result = fetch_missing_remote_branch(
            &fixture.executor,
            &linked_repo,
            &runtime,
            &fixture.home,
            "origin/linked",
            UtilityBudget::bounded(Duration::from_secs(10))?,
            &CancelToken::new(),
        );
        match result {
            Err(UtilityError::Transport(TransportError::LaneConfig { .. })) => {}
            Err(error) => return Err(format!("unexpected refusal: {error}").into()),
            Ok(_) => {
                return Err(
                    "host transport operation accepted config in a primary-owned lane root".into(),
                );
            }
        }
        Ok(())
    }

    #[test]
    fn bound_bare_repo_is_verified_without_worktree_context() -> Result<(), Box<dyn Error>> {
        use crate::repo::verify_worktree;
        use crate::test_support::{fixture_env, run_fixture_git};
        use provenant_core::RootInputs;

        let fixture = Fixture::new()?;
        let temp = fixture._temp.path();
        let bare = temp.join("bound-bare.git");
        let bare_text = bare.to_str().ok_or("non-UTF8 bare repository")?;
        let source_text = fixture.root.to_str().ok_or("non-UTF8 source repository")?;
        let env = fixture_env(&fixture.home, temp);
        run_fixture_git(
            &fixture.executor,
            &fixture.git,
            temp,
            &env,
            &["clone", "--quiet", "--bare", source_text, bare_text],
        )?;
        let linked = temp.join("bound-bare-linked");
        let linked_text = linked.to_str().ok_or("non-UTF8 linked checkout")?;
        run_fixture_git(
            &fixture.executor,
            &fixture.git,
            &bare,
            &env,
            &["worktree", "add", "--quiet", "-b", "lane", linked_text],
        )?;

        let state = temp.join("state");
        provenant_os::fixture::private_state_dir(&state)?;
        let mut inputs = RootInputs::new(fixture.home.clone(), bare.clone());
        inputs.state_dir = Some(state.clone());
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let binding =
            provenant_config::bind_project(&roots, provenant_config::ProjectLocation::new(&bare)?)?;
        let runtime = UtilityRuntime::new(&fixture.git, &fixture.home, &state)?;
        let recorder = RecordsGit {
            executor: &fixture.executor,
            calls: Default::default(),
        };
        let budget = UtilityBudget::bounded(Duration::from_secs(10))?;
        let cancel = CancelToken::new();
        let repo = runtime.open_bound_bare_repo(&recorder, &binding, budget, &cancel)?;
        assert!(repo.is_bare());
        assert!(!repo.is_primary_checkout());
        assert_eq!(repo.root_path(), bare.canonicalize()?);
        assert_eq!(repo.common_git_dir(), repo.root_path());
        let bare_environment = environment_with(
            &runtime,
            &repo,
            &[("core.bare".to_owned(), "false".to_owned())],
        );
        let config_count = bare_environment
            .iter()
            .find(|(key, _)| key == OsStr::new("GIT_CONFIG_COUNT"))
            .and_then(|(_, value)| value.to_str())
            .ok_or("missing Git config override count")?
            .parse::<usize>()?;
        let mut effective_core_bare = None;
        for index in 0..config_count {
            let key_name = format!("GIT_CONFIG_KEY_{index}");
            let value_name = format!("GIT_CONFIG_VALUE_{index}");
            let key = bare_environment
                .iter()
                .find(|(name, _)| name == OsStr::new(&key_name))
                .and_then(|(_, value)| value.to_str());
            if key == Some("core.bare") {
                effective_core_bare = bare_environment
                    .iter()
                    .find(|(name, _)| name == OsStr::new(&value_name))
                    .and_then(|(_, value)| value.to_str());
            }
        }
        assert_eq!(effective_core_bare, Some("true"));

        let layout = runtime
            .project_layout_for_bound_repository(&recorder, &repo, &binding, budget, &cancel)?;
        assert!(layout.project().is_none());
        assert_eq!(layout.root(), repo.common_git_dir());
        let linked = verify_worktree(&repo, &linked)?;
        assert_eq!(linked.project_root(), None);

        let listing = run_utility(
            &recorder,
            GitRead::WorktreeListBare,
            &repo,
            &runtime,
            budget,
            &cancel,
        )?;
        assert_eq!(listing.termination, Termination::Exit(0));
        let calls = recorder.calls.lock().map_err(|_| "Git call log poisoned")?;
        let bare_calls = calls.iter().filter(|(argv, _)| {
            argv.windows(2).any(|pair| {
                pair[0] == OsStr::new("--git-dir") && pair[1] == repo.common_git_dir().as_os_str()
            })
        });
        let mut saw_bare_call = false;
        for (argv, environment) in bare_calls {
            saw_bare_call = true;
            assert!(!argv.iter().any(|arg| arg == OsStr::new("--work-tree")));
            assert!(
                !environment
                    .iter()
                    .any(|(key, _)| key == OsStr::new("GIT_WORK_TREE"))
            );
        }
        assert!(
            saw_bare_call,
            "the bare repository must be probed through its common dir"
        );
        drop(calls);
        assert!(
            runtime
                .open_repo(&recorder, &bare, budget, &cancel)
                .is_err()
        );

        let primary_binding = fixture.binding()?;
        assert!(
            runtime
                .open_bound_bare_repo(&recorder, &primary_binding, budget, &cancel)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn bound_bare_repo_revalidation_refuses_a_replaced_common_directory()
    -> Result<(), Box<dyn Error>> {
        use crate::test_support::{fixture_env, run_fixture_git};
        use provenant_core::RootInputs;

        let fixture = Fixture::new()?;
        let temp = fixture._temp.path();
        let bare = temp.join("replaceable-bare.git");
        let bare_text = bare.to_str().ok_or("non-UTF8 bare repository")?;
        let source_text = fixture.root.to_str().ok_or("non-UTF8 source repository")?;
        let env = fixture_env(&fixture.home, temp);
        run_fixture_git(
            &fixture.executor,
            &fixture.git,
            temp,
            &env,
            &["clone", "--quiet", "--bare", source_text, bare_text],
        )?;

        let state = temp.join("state");
        provenant_os::fixture::private_state_dir(&state)?;
        let mut inputs = RootInputs::new(fixture.home.clone(), bare.clone());
        inputs.state_dir = Some(state.clone());
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let binding =
            provenant_config::bind_project(&roots, provenant_config::ProjectLocation::new(&bare)?)?;
        let runtime = UtilityRuntime::new(&fixture.git, &fixture.home, &state)?;
        let repo = runtime.open_bound_bare_repo(
            &fixture.executor,
            &binding,
            UtilityBudget::bounded(Duration::from_secs(10))?,
            &CancelToken::new(),
        )?;

        fs::rename(&bare, temp.join("previous-bare.git"))?;
        run_fixture_git(
            &fixture.executor,
            &fixture.git,
            temp,
            &env,
            &["init", "--quiet", "--bare", bare_text],
        )?;
        assert!(matches!(repo.revalidate(), Err(RepoError::IdentityChanged)));
        assert!(matches!(
            repo.revalidate_identity(),
            Err(RepoError::IdentityChanged)
        ));
        Ok(())
    }

    #[test]
    fn executable_pin_keeps_the_locator_and_follows_a_swapped_target() -> Result<(), Box<dyn Error>>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let (first, second) = (root.join("v1/git"), root.join("v2/git"));
        executable(&first, 0o755)?;
        executable(&second, 0o755)?;
        let link = root.join("bin/git");
        fs::create_dir(root.join("bin"))?;
        std::os::unix::fs::symlink(&first, &link)?;

        // The locator is what runs; it is never replaced by the canonical path.
        let pin = ExecutablePin::new(&link, "git")?;
        assert_eq!(pin.program()?, link);

        // `brew upgrade`: the link moves to a new version and the old one is
        // removed. The pin follows without the old target existing.
        relink(&link, &second)?;
        fs::remove_dir_all(root.join("v1"))?;
        assert_eq!(pin.program()?, link);
        let pinned = pin.state.lock().map_err(|_| "pin poisoned")?.target;
        assert!(pinned.same_identity(
            &Directory::open_anchor(&root.join("v2"))?.metadata_at(OsStr::new("git"), false)?
        ));

        // Removing the target leaves nothing to run.
        fs::remove_file(&second)?;
        assert!(matches!(
            pin.program(),
            Err(UtilityError::InvalidExecutable { tool: "git" })
        ));
        Ok(())
    }

    #[test]
    fn executable_pin_revalidates_a_replaced_or_loosened_target() -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let target = root.join("target/git");
        executable(&target, 0o755)?;
        let link = root.join("git");
        std::os::unix::fs::symlink(&target, &link)?;
        let pin = ExecutablePin::new(&link, "git")?;
        pin.program()?;

        // A sound replacement is accepted.
        let replacement = root.join("target/replacement");
        executable(&replacement, 0o755)?;
        fs::rename(&replacement, &target)?;
        pin.program()?;

        // A world-writable replacement is not.
        executable(&replacement, 0o757)?;
        fs::rename(&replacement, &target)?;
        assert!(matches!(
            pin.program(),
            Err(UtilityError::InvalidExecutable { tool: "git" })
        ));

        // Nor is a chmod in place to group-write.
        executable(&replacement, 0o755)?;
        fs::rename(&replacement, &target)?;
        pin.program()?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o775))?;
        assert!(matches!(
            pin.program(),
            Err(UtilityError::InvalidExecutable { tool: "git" })
        ));
        Ok(())
    }

    #[test]
    fn executable_pin_retries_one_spawn_after_enoent_when_the_target_is_sound()
    -> Result<(), Box<dyn Error>> {
        struct VanishesOnce(std::sync::atomic::AtomicUsize);
        impl Executor for VanishesOnce {
            fn execute(&self, _: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
                if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    return Err(ExecError::Io {
                        operation: "spawn",
                        source: std::io::ErrorKind::NotFound.into(),
                    });
                }
                Ok(ExecOutcome {
                    termination: Termination::Exit(0),
                    stdout: Default::default(),
                    stderr: Default::default(),
                    timed_out: false,
                    drain_truncated: false,
                    overflow_stopped: false,
                    cancelled: false,
                    elapsed_micros: 1,
                })
            }
        }
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let target = root.join("target/git");
        executable(&target, 0o755)?;
        let link = root.join("git");
        std::os::unix::fs::symlink(&target, &link)?;
        let pin = ExecutablePin::new(&link, "git")?;
        let argv = [link.as_os_str().to_owned()];
        let options = || ExecOptions::new(&argv, &root, Duration::from_secs(1));

        let executor = VanishesOnce(Default::default());
        pin.execute(&executor, options)?;
        assert_eq!(executor.0.load(std::sync::atomic::Ordering::SeqCst), 2);

        // With the target gone, revalidation fails and the spawn is not retried.
        let executor = VanishesOnce(Default::default());
        fs::remove_file(&target)?;
        assert!(matches!(
            pin.execute(&executor, options),
            Err(UtilityError::InvalidExecutable { tool: "git" })
        ));
        assert_eq!(executor.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn executable_pin_refuses_declared_unsafe_target_shapes() -> Result<(), Box<dyn Error>> {
        #[derive(Clone, Copy)]
        enum Refusal {
            SymlinkToOtherName,
            RelativePath,
            DanglingPath,
            WritableTarget(u32),
            LooseAncestor,
            StickyWorldWritableAncestor,
            GroupWritableAncestor,
        }

        let cases = [
            ("symlink to other name", Refusal::SymlinkToOtherName, true),
            ("relative path", Refusal::RelativePath, true),
            ("dangling path", Refusal::DanglingPath, true),
            (
                "group writable target",
                Refusal::WritableTarget(0o775),
                true,
            ),
            (
                "world writable target",
                Refusal::WritableTarget(0o757),
                true,
            ),
            (
                "group and world writable target",
                Refusal::WritableTarget(0o777),
                true,
            ),
            (
                "group writable executable mode",
                Refusal::WritableTarget(0o770),
                true,
            ),
            ("loose ancestor", Refusal::LooseAncestor, true),
            (
                "sticky world writable ancestor",
                Refusal::StickyWorldWritableAncestor,
                false,
            ),
            (
                "group writable owned ancestor",
                Refusal::GroupWritableAncestor,
                false,
            ),
        ];

        for (label, refusal, should_refuse) in cases {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let result = match refusal {
                Refusal::SymlinkToOtherName => {
                    let target = root.join("other");
                    executable(&target, 0o755)?;
                    let link = root.join("git");
                    std::os::unix::fs::symlink(target, &link)?;
                    ExecutablePin::new(&link, "git")
                }
                Refusal::RelativePath => ExecutablePin::new(Path::new("git"), "git"),
                Refusal::DanglingPath => {
                    let link = root.join("git");
                    std::os::unix::fs::symlink(root.join("missing/git"), &link)?;
                    ExecutablePin::new(&link, "git")
                }
                Refusal::WritableTarget(mode) => {
                    let target = root.join("target/git");
                    executable(&target, mode)?;
                    std::os::unix::fs::symlink(&target, root.join("git"))?;
                    ExecutablePin::new(&root.join("git"), "git")
                }
                Refusal::LooseAncestor => {
                    let target = root.join("target/nested/git");
                    executable(&target, 0o755)?;
                    fs::set_permissions(root.join("target"), fs::Permissions::from_mode(0o777))?;
                    std::os::unix::fs::symlink(&target, root.join("git"))?;
                    ExecutablePin::new(&root.join("git"), "git")
                }
                Refusal::StickyWorldWritableAncestor | Refusal::GroupWritableAncestor => {
                    let target = root.join("target/nested/git");
                    executable(&target, 0o755)?;
                    let mode = if matches!(refusal, Refusal::StickyWorldWritableAncestor) {
                        0o1777
                    } else {
                        0o775
                    };
                    fs::set_permissions(root.join("target"), fs::Permissions::from_mode(mode))?;
                    std::os::unix::fs::symlink(&target, root.join("git"))?;
                    ExecutablePin::new(&root.join("git"), "git")
                }
            };
            assert_eq!(
                matches!(result, Err(UtilityError::InvalidExecutable { tool: "git" })),
                should_refuse,
                "{label}"
            );
        }
        Ok(())
    }

    struct CredentialEchoFetch<'a>(&'a SystemExecutor);

    impl Executor for CredentialEchoFetch<'_> {
        fn execute(&self, options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
            let is_fetch = options.argv.iter().any(|arg| arg == "fetch");
            let mut outcome = self.0.execute(options)?;
            if is_fetch && outcome.termination != Termination::Exit(0) {
                outcome.stderr.bytes =
                    "fatal: https://user:secret@example.invalid/repo denied\u{202e}\n"
                        .as_bytes()
                        .to_vec();
                outcome.stderr.total_bytes = outcome.stderr.bytes.len() as u64;
            }
            Ok(outcome)
        }
    }

    #[derive(Clone, Copy)]
    enum ProbeBehavior {
        Exit(i64),
        Cancelled,
        TimedOut,
    }

    struct ControlledFetch<'a> {
        executor: &'a SystemExecutor,
        fetch_termination: Termination,
        probe_behavior: ProbeBehavior,
    }

    impl Executor for ControlledFetch<'_> {
        fn execute(&self, options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
            let is_fetch = options.argv.iter().any(|arg| arg == "fetch");
            let is_probe = options.argv.iter().any(|arg| arg == "ls-remote");
            if is_probe && matches!(self.probe_behavior, ProbeBehavior::Cancelled) {
                return Err(ExecError::Cancelled);
            }
            if is_probe {
                return Ok(ExecOutcome {
                    termination: match self.probe_behavior {
                        ProbeBehavior::Exit(status) => Termination::Exit(status),
                        ProbeBehavior::Cancelled => unreachable!(),
                        ProbeBehavior::TimedOut => Termination::Exit(0),
                    },
                    stdout: Default::default(),
                    stderr: Default::default(),
                    timed_out: matches!(self.probe_behavior, ProbeBehavior::TimedOut),
                    drain_truncated: false,
                    overflow_stopped: false,
                    cancelled: false,
                    elapsed_micros: 0,
                });
            }
            let mut outcome = self.executor.execute(options)?;
            if is_fetch {
                outcome.termination = self.fetch_termination;
                if self.fetch_termination != Termination::Exit(0) {
                    outcome.stderr.bytes = b"fetch failed".to_vec();
                    outcome.stderr.total_bytes = outcome.stderr.bytes.len() as u64;
                }
            }
            Ok(outcome)
        }
    }

    fn add_missing_test_remote(fixture: &mut Fixture) -> Result<(), Box<dyn Error>> {
        let missing_remote = fixture._temp.path().join("missing-remote.git");
        let url = format!("file://{}", missing_remote.display());
        fixture.run(&["remote", "add", "origin", &url])?;
        fixture.repo = fixture.runtime.open_repo(
            &fixture.executor,
            &fixture.root,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        Ok(())
    }

    type Call = (Vec<OsString>, Vec<(OsString, OsString)>);

    /// Records the argv and environment of every Git process it forwards.
    struct RecordsGit<'a> {
        executor: &'a SystemExecutor,
        calls: std::sync::Mutex<Vec<Call>>,
    }

    impl Executor for RecordsGit<'_> {
        fn execute(&self, options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
            self.calls.lock().map_err(|_| ExecError::Busy)?.push((
                options.argv.to_vec(),
                options.env.unwrap_or_default().to_vec(),
            ));
            self.executor.execute(options)
        }
    }

    #[test]
    fn host_transport_is_hardened_and_refuses_lane_writable_programs() -> Result<(), Box<dyn Error>>
    {
        let mut fixture = Fixture::new()?;
        let root = fixture.root.to_str().ok_or("non-UTF8 root")?.to_owned();
        fixture.run(&["remote", "add", "origin", &root])?;
        // A helper where lanes write, and one the user keeps elsewhere.
        let script = |path: &Path| -> Result<String, Box<dyn Error>> {
            executable(path, 0o755)?;
            Ok(path.to_str().ok_or("non-UTF8 helper")?.to_owned())
        };
        let lane = script(&fixture.root.join(".worktrees/lane-1/helper"))?;
        let user = script(&fixture._temp.path().join("bin/helper"))?;
        let budget = fixture.budget()?;
        let cancel = CancelToken::new();
        let recorder = RecordsGit {
            executor: &fixture.executor,
            calls: Default::default(),
        };
        let advertise = |fixture: &Fixture| -> Result<ExecOutcome, UtilityError> {
            let repo = fixture
                .runtime
                .open_read_repo(&recorder, &fixture.root, budget, &cancel)?;
            advertised_remote_head(
                &recorder,
                &repo,
                &fixture.runtime,
                "origin",
                budget,
                &cancel,
            )
        };
        let fetch = |fixture: &Fixture| -> Result<RemoteBase, UtilityError> {
            let repo = fixture
                .runtime
                .open_repo(&recorder, &fixture.root, budget, &cancel)?;
            fetch_missing_remote_branch(
                &recorder,
                &repo,
                &fixture.runtime,
                &fixture.home,
                "origin/main",
                budget,
                &cancel,
            )
        };

        // Baseline: the advertisement works, and every network-facing process
        // carries the same hardening and none of the ambient overrides.
        let outcome = advertise(&fixture)?;
        assert_eq!(outcome.termination, Termination::Exit(0));
        let calls = recorder.calls.lock().map_err(|_| "calls poisoned")?;
        let (argv, env) = calls
            .iter()
            .rev()
            .find(|(argv, _)| argv.iter().any(|arg| arg == "ls-remote"))
            .ok_or("no ls-remote")?;
        for (key, value) in transport::CONFIG {
            let expected = OsString::from(format!("{key}={value}"));
            assert!(argv.contains(&expected), "{key}");
        }
        assert!(env.contains(&("GIT_TERMINAL_PROMPT".into(), "0".into())));
        drop(calls);

        // The same programs, named by the user's config, are refused where
        // lanes can write and accepted anywhere else.
        for (key, value) in [
            ("core.sshCommand", format!("{lane} -o BatchMode=yes")),
            ("credential.helper", format!("!{lane}")),
            ("credential.https://example.invalid.helper", lane.clone()),
            ("remote.origin.uploadpack", lane.clone()),
        ] {
            fixture.run(&["config", key, &value])?;
            for result in [advertise(&fixture).map(|_| ()), fetch(&fixture).map(|_| ())] {
                assert!(
                    matches!(
                        &result,
                        Err(UtilityError::Transport(TransportError::LaneProgram { key: named, .. }))
                            if *named == transport::key_class(&key.to_ascii_lowercase())
                    ),
                    "{key}: {result:?}"
                );
            }
            fixture.run(&["config", "--unset", key])?;
        }
        for (key, value) in [
            ("core.sshCommand", format!("{user} -o BatchMode=yes")),
            ("credential.helper", format!("!{user}")),
            ("remote.origin.uploadpack", "git-upload-pack".to_owned()),
        ] {
            fixture.run(&["config", key, &value])?;
            assert_eq!(advertise(&fixture)?.termination, Termination::Exit(0));
            fixture.run(&["config", "--unset", key])?;
        }

        // An include directive that names a lane area is refused whether or
        // not Git reads its target today: a lane could create the file, or
        // make an `includeIf` condition true, before Git rereads the
        // configuration for the command itself. Relative targets resolve
        // against the including file.
        let not_yet = script_path(&fixture.root.join(".worktrees/lane-1/not-yet.cfg"))?;
        let shared = fixture._temp.path().join("shared.cfg");
        for (key, value) in [
            ("include.path", not_yet.as_str()),
            ("include.path", "../.worktrees/lane-1/not-yet.cfg"),
            (
                "includeIf.onbranch:never-checked-out.path",
                not_yet.as_str(),
            ),
            (
                "includeIf.gitdir:/nowhere/.path",
                "../.worktrees/lane-1/not-yet.cfg",
            ),
            (
                "includeIf.hasconfig:remote.*.url:never://*.path",
                not_yet.as_str(),
            ),
        ] {
            fixture.run(&["config", key, value])?;
            for result in [advertise(&fixture).map(|_| ()), fetch(&fixture).map(|_| ())] {
                assert!(
                    matches!(
                        &result,
                        Err(UtilityError::Transport(TransportError::LaneConfig { .. }))
                    ),
                    "{key}={value}: {result:?}"
                );
            }
            fixture.run(&["config", "--unset", key])?;
        }
        // The same through a file the user keeps elsewhere, which Git does read.
        fs::write(&shared, format!("[include]\n\tpath = {not_yet}\n"))?;
        fixture.run(&["config", "include.path", &script_path(&shared)?])?;
        assert!(matches!(
            advertise(&fixture),
            Err(UtilityError::Transport(TransportError::LaneConfig { .. }))
        ));
        fs::write(&shared, "[user]\n\tname = Someone\n")?;
        assert_eq!(advertise(&fixture)?.termination, Termination::Exit(0));
        fixture.run(&["config", "--unset", "include.path"])?;

        // Configuration read from a lane-writable file is refused outright.
        let included = fixture.root.join(".worktrees/lane-1/extra.cfg");
        fs::write(&included, "[user]\n\tname = Lane\n")?;
        fixture.run(&["config", "include.path", &script_path(&included)?])?;
        assert!(matches!(
            advertise(&fixture),
            Err(UtilityError::Transport(TransportError::LaneConfig { .. }))
        ));
        fixture.run(&["config", "--unset", "include.path"])?;
        fixture.root = fs::canonicalize(&fixture.root)?;
        fixture.repo = open(&fixture)?;
        assert_eq!(advertise(&fixture)?.termination, Termination::Exit(0));
        Ok(())
    }

    fn script_path(path: &Path) -> Result<String, Box<dyn Error>> {
        Ok(path.to_str().ok_or("non-UTF8 path")?.to_owned())
    }

    #[test]
    fn missing_remote_fetch_reports_bounded_sanitised_stderr() -> Result<(), Box<dyn Error>> {
        let mut fixture = Fixture::new()?;
        add_missing_test_remote(&mut fixture)?;

        let error = fetch_missing_remote_branch(
            &fixture.executor,
            &fixture.repo,
            &fixture.runtime,
            &fixture.home,
            "origin/main",
            fixture.budget()?,
            &CancelToken::new(),
        )
        .expect_err("fetch from a missing remote must fail distinctly");
        let UtilityError::FetchFailed { status, stderr } = error else {
            return Err(format!("unexpected error: {error}").into());
        };
        assert_ne!(status, 0);
        assert!(stderr.chars().count() <= MAX_FETCH_STDERR);

        fixture.run(&[
            "remote",
            "set-url",
            "origin",
            "http://user:secret@127.0.0.1:1/repo.git",
        ])?;
        fixture.repo = fixture.runtime.open_repo(
            &fixture.executor,
            &fixture.root,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        let credential_echo = CredentialEchoFetch(&fixture.executor);
        let error = fetch_missing_remote_branch(
            &credential_echo,
            &fixture.repo,
            &fixture.runtime,
            &fixture.home,
            "origin/main",
            fixture.budget()?,
            &CancelToken::new(),
        )
        .expect_err("transport failure must be reported");
        let UtilityError::FetchFailed { stderr, .. } = error else {
            return Err(format!("unexpected error: {error}").into());
        };
        assert!(stderr.contains("secret"));
        assert!(!stderr.chars().any(char::is_control));
        assert!(!stderr.contains('\u{202e}'));
        let long_secret = format!("{}https://user:secret@example.invalid/", "x".repeat(990));
        let excerpt = git_stderr_excerpt(long_secret.as_bytes());
        assert!(excerpt.contains("secret"));
        assert!(excerpt.chars().count() <= MAX_FETCH_STDERR);
        Ok(())
    }

    #[test]
    fn missing_remote_fetch_propagates_probe_and_fetch_failures() -> Result<(), Box<dyn Error>> {
        for (case, fetch_termination, probe_behavior) in [
            (
                "cancelled probe",
                Termination::Exit(1),
                ProbeBehavior::Cancelled,
            ),
            (
                "timed out probe",
                Termination::Exit(1),
                ProbeBehavior::TimedOut,
            ),
            (
                "signalled fetch",
                Termination::Signal(15),
                ProbeBehavior::Exit(2),
            ),
            (
                "successful probe after failed fetch",
                Termination::Exit(1),
                ProbeBehavior::Exit(0),
            ),
        ] {
            let mut fixture = Fixture::new()?;
            add_missing_test_remote(&mut fixture)?;
            let executor = ControlledFetch {
                executor: &fixture.executor,
                fetch_termination,
                probe_behavior,
            };
            let result = fetch_missing_remote_branch(
                &executor,
                &fixture.repo,
                &fixture.runtime,
                &fixture.home,
                "origin/main",
                fixture.budget()?,
                &CancelToken::new(),
            );
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("{case}: fetch unexpectedly succeeded"),
            };
            match (case, error) {
                ("cancelled probe", UtilityError::Cancelled)
                | ("timed out probe", UtilityError::TimedOut)
                | ("signalled fetch", UtilityError::Signalled { signal: 15 })
                | (
                    "successful probe after failed fetch",
                    UtilityError::FetchFailed { status: 1, .. },
                ) => {}
                (_, error) => return Err(format!("{case}: unexpected error: {error}").into()),
            }
        }
        Ok(())
    }

    const LOCK_CONTENTION_STDERR: &str = "warning: unable to access '.git/config': \
File exists\nfatal: could not lock config file .git/config: File exists\n";

    /// Synthetic outcome for one scripted config spawn.
    fn exit_outcome(exit: i64, stderr: &str) -> ExecOutcome {
        let mut outcome = ExecOutcome {
            termination: Termination::Exit(exit),
            stdout: Default::default(),
            stderr: Default::default(),
            timed_out: false,
            drain_truncated: false,
            overflow_stopped: false,
            cancelled: false,
            elapsed_micros: 1,
        };
        outcome.stderr.bytes = stderr.as_bytes().to_vec();
        outcome.stderr.total_bytes = stderr.len() as u64;
        outcome
    }

    #[test]
    fn output_cap_reports_truncation_when_the_child_is_stopped() {
        let mut outcome = exit_outcome(0, "");
        outcome.termination = Termination::Signal(15);
        outcome.stdout.truncated = true;
        outcome.overflow_stopped = true;
        assert!(matches!(
            validate_outcome(outcome),
            Err(UtilityError::Truncated { stream: "stdout" })
        ));
    }

    /// Answers every config spawn with the next scripted outcome instead of
    /// starting a process, records the argv of each call and may cancel the
    /// token after the first. Real Git is never launched for the tested path.
    struct ScriptedConfig {
        outcomes: Mutex<VecDeque<ExecOutcome>>,
        argvs: Mutex<Vec<Vec<OsString>>>,
        calls: AtomicUsize,
        cancel_on_first_call: Option<CancelToken>,
    }

    impl ScriptedConfig {
        fn new(outcomes: Vec<ExecOutcome>, cancel_on_first_call: Option<CancelToken>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                argvs: Default::default(),
                calls: AtomicUsize::default(),
                cancel_on_first_call,
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn argvs(&self) -> Result<Vec<Vec<OsString>>, Box<dyn Error>> {
            Ok(self.argvs.lock().map_err(|_| "argvs poisoned")?.clone())
        }
    }

    impl Executor for ScriptedConfig {
        fn execute(&self, options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
            assert!(
                options.argv.iter().any(|arg| arg == "config"),
                "unexpected spawn: {:?}",
                options.argv
            );
            self.argvs
                .lock()
                .map_err(|_| ExecError::Busy)?
                .push(options.argv.to_vec());
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            if first && let Some(cancel) = &self.cancel_on_first_call {
                cancel.cancel();
            }
            self.outcomes
                .lock()
                .map_err(|_| ExecError::Busy)?
                .pop_front()
                .ok_or_else(|| ExecError::Io {
                    operation: "scripted config",
                    source: std::io::Error::other("config script exhausted"),
                })
        }
    }

    fn branch_name() -> Result<GitRefName, Box<dyn Error>> {
        GitRefName::branch("lane/writer").map_err(|error| error.into())
    }

    /// A fixture whose checkout has one remote, so the lane upstream keys are
    /// written and the config mutation path is exercised.
    fn fixture_with_remote() -> Result<Fixture, Box<dyn Error>> {
        let mut fixture = Fixture::new()?;
        let root = fixture
            .root
            .to_str()
            .ok_or("non-UTF8 fixture root")?
            .to_owned();
        fixture.run(&["remote", "add", "origin", &root])?;
        // Adding a remote rewrites the common config the verified handle digests.
        fixture.repo = fixture.runtime.open_repo(
            &fixture.executor,
            &fixture.root,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        Ok(fixture)
    }

    /// A checkout without a remote has no upstream. Writing an empty
    /// `branch.<name>.remote` makes Git crash (SIGSEGV) on the next status read,
    /// so neither key is written and status stays readable.
    /// Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    #[test]
    fn lane_upstream_is_not_written_without_a_remote() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let branch = GitRefName::branch("lane-without-remote")?;
        for merge in [false, true] {
            set_lane_upstream_key(
                &fixture.executor,
                &fixture.repo,
                &fixture.runtime,
                &branch,
                merge,
                fixture.budget()?,
                &CancelToken::new(),
            )?;
        }
        let listed = fixture.run(&["config", "--local", "--list"])?;
        let listed = String::from_utf8_lossy(&listed.stdout.bytes);
        assert!(
            !listed.contains("branch.lane-without-remote."),
            "no upstream key is written without a remote: {listed}"
        );
        // The fixture runner fails on any non-zero exit or signal.
        fixture.run(&["status", "--porcelain=v2", "--branch"])?;
        Ok(())
    }

    #[test]
    fn lane_upstream_nonzero_exit_reports_status_without_config_data() -> Result<(), Box<dyn Error>>
    {
        let fixture = fixture_with_remote()?;
        let fake = ScriptedConfig::new(
            vec![exit_outcome(
                1,
                "fatal: credential.secret.helper = secret-value\n",
            )],
            None,
        );
        let error = set_lane_upstream_key(
            &fake,
            &fixture.repo,
            &fixture.runtime,
            &branch_name()?,
            true,
            fixture.budget()?,
            &CancelToken::new(),
        )
        .expect_err("a failed config write must be reported as ConfigFailed");
        let rendered = format!("{error} {error:?}");
        assert!(!rendered.contains("secret"));
        let UtilityError::ConfigFailed {
            status,
            lock_contention,
        } = error
        else {
            return Err(format!("unexpected error: {error}").into());
        };
        assert_eq!(status, 1);
        assert!(!lock_contention);
        assert_eq!(fake.calls(), 1, "a non-contention failure must not retry");
        let argvs = fake.argvs()?;
        let argv = argvs.first().ok_or("no config call recorded")?;
        for wanted in [
            "config",
            "--local",
            "--replace-all",
            "branch.lane/writer.merge",
            "refs/heads/lane/writer",
        ] {
            assert!(argv.contains(&OsString::from(wanted)), "{wanted}: {argv:?}");
        }
        Ok(())
    }

    #[test]
    fn git_lock_retries_require_complete_diagnostics() -> Result<(), Box<dyn Error>> {
        for loss in ["stderr_tail", "stdout_read", "sink", "decoder", "drain"] {
            let mut output = exit_outcome(
                128,
                "fatal: Unable to create '/fixture/index.lock': File exists.",
            );
            match loss {
                "stderr_tail" => output.stderr.truncated = true,
                "stdout_read" => output.stdout.read_failed = true,
                "sink" => output.stderr.sink_lost_bytes = 1,
                "decoder" => output.stdout.decoder_lost_frames = 1,
                "drain" => output.drain_truncated = true,
                _ => unreachable!(),
            }
            let mut calls = 0;
            let observed = execute_with_git_lock_retry(
                "test lock retry",
                Duration::from_secs(1),
                &CancelToken::new(),
                |_| {
                    calls += 1;
                    Ok(output.clone())
                },
            )?;
            assert_eq!(
                calls, 1,
                "incomplete {loss} evidence cannot authorise replay"
            );
            assert_eq!(
                observed, output,
                "the caller keeps the original capture outcome"
            );
        }
        Ok(())
    }

    #[test]
    fn timeout_after_lock_collision_keeps_timeout_cause() {
        let mut calls = 0;
        let error = execute_with_git_lock_retry(
            "test",
            Duration::from_secs(1),
            &CancelToken::new(),
            |_| {
                calls += 1;
                if calls == 1 {
                    Ok(exit_outcome(
                        128,
                        "fatal: Unable to create '/fixture/index.lock': File exists.",
                    ))
                } else {
                    Err(UtilityError::TimedOut)
                }
            },
        )
        .expect_err("second attempt times out");
        assert!(matches!(error, UtilityError::TimedOut));
        assert_eq!(calls, 2);
    }

    #[test]
    fn git_lock_retry_jitter_stays_bounded_and_varies() {
        let base = Duration::from_millis(50);
        let low = git_lock_retry_delay(base, 0);
        let high = git_lock_retry_delay(base, 24_999);
        assert_eq!(low, base);
        assert!(high > low && high < base + base / 2);
    }

    #[test]
    fn lane_upstream_config_lock_contention_retries_until_success() -> Result<(), Box<dyn Error>> {
        let fixture = fixture_with_remote()?;
        let outcomes = vec![
            exit_outcome(255, LOCK_CONTENTION_STDERR),
            exit_outcome(255, LOCK_CONTENTION_STDERR),
            exit_outcome(0, ""),
        ];
        let fake = ScriptedConfig::new(outcomes, None);
        set_lane_upstream_key(
            &fake,
            &fixture.repo,
            &fixture.runtime,
            &branch_name()?,
            false,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        Ok(())
    }

    // Spec: docs/specs/run-git.md#worktrees-and-refs
    #[test]
    fn git_mutations_retry_index_and_ref_lock_file_collisions() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let head = fixture.head()?;
        for stderr in [
            "fatal: Unable to create '/repo/.git/index.lock': File exists.\n",
            "fatal: cannot lock ref 'refs/heads/topic': Unable to create '/repo/.git/refs/heads/topic.lock': File exists.\n",
        ] {
            let fake = ScriptedMutation::new(vec![exit_outcome(255, stderr), exit_outcome(0, "")]);
            let outcome = execute_git_mutation(
                &fake,
                &fixture.repo,
                &fixture.runtime,
                GitMutation::FastForward { head },
                fixture.budget()?,
                &CancelToken::new(),
            )?;
            assert_eq!(outcome.termination, Termination::Exit(0));
            assert_eq!(fake.calls.load(Ordering::SeqCst), 2, "{stderr}");
        }
        Ok(())
    }

    // Spec: docs/specs/run-git.md#worktrees-and-refs
    #[test]
    fn git_mutations_do_not_retry_cas_mismatch_or_unrelated_file_exists()
    -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let head = fixture.head()?;
        for stderr in [
            "fatal: cannot lock ref 'refs/heads/topic': is at abc but expected def\n",
            "fatal: unable to create index: File exists\n",
            "fatal: Unable to create '/repo/.git/index.lock': Permission denied\n",
        ] {
            let fake = ScriptedMutation::new(vec![exit_outcome(255, stderr)]);
            let outcome = execute_git_mutation(
                &fake,
                &fixture.repo,
                &fixture.runtime,
                GitMutation::FastForward { head },
                fixture.budget()?,
                &CancelToken::new(),
            )?;
            assert_eq!(outcome.termination, Termination::Exit(255), "{stderr}");
            assert_eq!(fake.calls.load(Ordering::SeqCst), 1, "{stderr}");
        }
        Ok(())
    }

    // Spec: docs/specs/run-git.md#worktrees-and-refs
    #[test]
    fn prepared_ref_lock_collision_retries_only_before_prepare_callback()
    -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let branch = GitRefName::branch("lane/writer")?;
        let head = fixture.head()?;
        let lock_collision = exit_outcome(
            255,
            "fatal: cannot lock ref 'refs/heads/lane/writer': Unable to create '/repo/.git/refs/heads/lane/writer.lock': File exists.\n",
        );
        let fake = ScriptedPreparedRef::new(vec![
            (lock_collision.clone(), false),
            (exit_outcome(0, ""), true),
        ]);
        let decisions = AtomicUsize::new(0);
        let mut decide = || {
            decisions.fetch_add(1, Ordering::SeqCst);
            true
        };
        let outcome = execute_git_prepared_ref_delete(
            &fake,
            &fixture.repo,
            &fixture.runtime,
            (&branch, head),
            fixture.budget()?,
            &CancelToken::new(),
            &mut decide,
        )?;
        assert_eq!(outcome.termination, Termination::Exit(0));
        assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
        assert_eq!(decisions.load(Ordering::SeqCst), 1);

        let fake = ScriptedPreparedRef::new(vec![(lock_collision, true)]);
        let decisions = AtomicUsize::new(0);
        let mut decide = || {
            decisions.fetch_add(1, Ordering::SeqCst);
            true
        };
        let outcome = execute_git_prepared_ref_delete(
            &fake,
            &fixture.repo,
            &fixture.runtime,
            (&branch, head),
            fixture.budget()?,
            &CancelToken::new(),
            &mut decide,
        )?;
        assert_eq!(outcome.termination, Termination::Exit(255));
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert_eq!(decisions.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn sibling_branch_config_reads_remain_complete_during_git_lock_retry()
    -> Result<(), Box<dyn Error>> {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Condvar};

        struct Progress {
            counts: Mutex<(usize, usize)>,
            changed: Condvar,
        }
        impl Progress {
            fn write_attempt(&self) {
                self.counts.lock().unwrap().0 += 1;
                self.changed.notify_all();
            }
            fn read(&self) {
                self.counts.lock().unwrap().1 += 1;
                self.changed.notify_all();
            }
            fn wait_for(&self, attempts: usize, reads: usize) -> bool {
                let deadline = git_lock_deadline(Duration::from_secs(5)).unwrap();
                let mut counts = self.counts.lock().unwrap();
                while counts.0 < attempts || counts.1 < reads {
                    let remaining = git_lock_remaining(deadline);
                    if remaining.is_zero() {
                        break;
                    }
                    let (next, timeout) = self.changed.wait_timeout(counts, remaining).unwrap();
                    counts = next;
                    if timeout.timed_out() {
                        break;
                    }
                }
                counts.0 >= attempts && counts.1 >= reads
            }
        }
        struct AttemptProbe<'a> {
            inner: &'a dyn Executor,
            progress: Arc<Progress>,
        }
        impl Executor for AttemptProbe<'_> {
            fn execute(&self, options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
                if options.argv.iter().any(|arg| arg == "config")
                    && options.argv.iter().any(|arg| arg == "--replace-all")
                {
                    self.progress.write_attempt();
                }
                self.inner.execute(options)
            }
        }

        fn remote(fixture: &Fixture) -> Result<String, String> {
            let output = fixture
                .run(&["config", "--local", "--get", "branch.sibling-a.remote"])
                .map_err(|error| error.to_string())?;
            if output.termination != Termination::Exit(0) {
                return Err(format!("config read failed: {output:?}"));
            }
            String::from_utf8(output.stdout.bytes)
                .map(|value| value.trim().to_owned())
                .map_err(|error| error.to_string())
        }

        let mut fixture = Fixture::new()?;
        // The lane's upstream now comes from the resolved forge context, so
        // give the fixture the sole remote that makes that context "origin".
        // Without one the key legitimately becomes empty and the snapshot
        // assertion would name an absence rather than the configured remote.
        // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
        fixture.run(&[
            "remote",
            "add",
            "origin",
            fixture.root.to_str().ok_or("non-UTF8 fixture root")?,
        ])?;
        // Adding a remote rewrites the common config, which the verified
        // handle digests on every retry. Re-anchor it before the writer starts,
        // or the first revalidation reports IdentityChanged instead of
        // exercising the config.lock retry this test is about.
        fixture.repo = fixture.runtime.open_repo(
            &fixture.executor,
            &fixture.root,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        let worktrees = fixture.root.join(".worktrees");
        fs::create_dir_all(&worktrees)?;
        let head = fixture.head()?.to_string();
        for (branch, path) in [
            ("sibling-a", ".worktrees/sibling-a"),
            ("sibling-b", ".worktrees/sibling-b"),
        ] {
            let output = fixture.run(&["worktree", "add", "-b", branch, path, &head])?;
            assert_eq!(output.termination, Termination::Exit(0), "{output:?}");
        }
        fixture.run(&[
            "config",
            "--local",
            "--replace-all",
            "branch.sibling-a.remote",
            "old",
        ])?;
        let lock_path = fixture.repo.common_git_dir().join("config.lock");
        let _held = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)?;

        let progress = Arc::new(Progress {
            counts: Mutex::new((0, 0)),
            changed: Condvar::new(),
        });
        let finished = Arc::new(AtomicBool::new(false));
        let branch = GitRefName::branch("sibling-a")?;
        let fixture_ref = &fixture;
        let snapshots = std::thread::scope(|scope| -> Result<Vec<String>, Box<dyn Error>> {
            let writer_progress = Arc::clone(&progress);
            let writer_finished = Arc::clone(&finished);
            let writer = scope.spawn(move || {
                let probe = AttemptProbe {
                    inner: &fixture_ref.executor,
                    progress: writer_progress,
                };
                let result = fixture_ref
                    .budget()
                    .map_err(|error| error.to_string())
                    .and_then(|budget| {
                        set_lane_upstream_key(
                            &probe,
                            &fixture_ref.repo,
                            &fixture_ref.runtime,
                            &branch,
                            false,
                            budget,
                            &CancelToken::new(),
                        )
                        .map_err(|error| error.to_string())
                    });
                writer_finished.store(true, std::sync::atomic::Ordering::Release);
                result
            });

            let reader_progress = Arc::clone(&progress);
            let reader_finished = Arc::clone(&finished);
            let reader = scope.spawn(move || -> Result<Vec<String>, String> {
                let mut values = Vec::new();
                while !reader_finished.load(std::sync::atomic::Ordering::Acquire) {
                    let value = remote(fixture_ref)?;
                    if !matches!(value.as_str(), "old" | "origin") {
                        return Err(format!("partial or unexpected config snapshot: {value:?}"));
                    }
                    values.push(value);
                    reader_progress.read();
                }
                let value = remote(fixture_ref)?;
                if !matches!(value.as_str(), "old" | "origin") {
                    return Err(format!("partial or unexpected final snapshot: {value:?}"));
                }
                values.push(value);
                Ok(values)
            });

            let observed_retry_and_reads = progress.wait_for(2, 4);
            drop(_held);
            fs::remove_file(&lock_path)?;
            writer
                .join()
                .map_err(|_| "config writer panicked")?
                .map_err(std::io::Error::other)?;
            let values = reader
                .join()
                .map_err(|_| "config reader panicked")?
                .map_err(std::io::Error::other)?;
            assert!(
                observed_retry_and_reads,
                "readers must observe the old snapshot while Git retries its real config.lock write"
            );
            Ok(values)
        })?;
        assert!(snapshots.len() >= 5, "{snapshots:?}");
        assert!(
            snapshots.iter().any(|value| value == "old"),
            "{snapshots:?}"
        );
        assert!(
            snapshots.iter().any(|value| value == "origin"),
            "the complete new snapshot must be visible after Git's atomic rename: {snapshots:?}"
        );
        assert!(
            snapshots
                .iter()
                .all(|value| matches!(value.as_str(), "old" | "origin"))
        );
        Ok(())
    }

    #[test]
    fn lane_upstream_config_lock_contention_fails_after_the_retry_limit()
    -> Result<(), Box<dyn Error>> {
        let fixture = fixture_with_remote()?;
        let outcomes = (0..GIT_LOCK_MAX_ATTEMPTS)
            .map(|_| exit_outcome(255, LOCK_CONTENTION_STDERR))
            .collect();
        let fake = ScriptedConfig::new(outcomes, None);
        let error = set_lane_upstream_key(
            &fake,
            &fixture.repo,
            &fixture.runtime,
            &branch_name()?,
            false,
            fixture.budget()?,
            &CancelToken::new(),
        )
        .expect_err("eternal contention must report lock contention");
        let UtilityError::ConfigLockTimedOut { attempts } = error else {
            return Err(format!("unexpected error: {error}").into());
        };
        assert_eq!(
            attempts, GIT_LOCK_MAX_ATTEMPTS,
            "the exhaustion error must name every attempt it spent"
        );
        assert_eq!(
            fake.calls(),
            GIT_LOCK_MAX_ATTEMPTS,
            "attempts must be bounded by GIT_LOCK_MAX_ATTEMPTS"
        );
        Ok(())
    }

    /// Answers every config spawn with lock contention instead of starting a
    /// process, and records the timeout each attempt asked for. Real Git is
    /// never launched for the tested path.
    #[derive(Default)]
    struct ContendingConfig {
        calls: AtomicUsize,
        timeouts: Mutex<Vec<Duration>>,
    }

    impl ContendingConfig {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn timeouts(&self) -> Result<Vec<Duration>, Box<dyn Error>> {
            Ok(self
                .timeouts
                .lock()
                .map_err(|_| "timeouts poisoned")?
                .drain(..)
                .collect())
        }
    }

    impl Executor for ContendingConfig {
        fn execute(&self, options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
            assert!(
                options.argv.iter().any(|arg| arg == "config"),
                "unexpected spawn: {:?}",
                options.argv
            );
            self.timeouts
                .lock()
                .map_err(|_| ExecError::Busy)?
                .push(options.timeout);
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(exit_outcome(255, LOCK_CONTENTION_STDERR))
        }
    }

    /// Script Git mutation failures without launching Git, while recording the
    /// per-attempt timeout supplied by the shared operation deadline.
    #[derive(Default)]
    struct ScriptedMutation {
        outcomes: Mutex<VecDeque<ExecOutcome>>,
        calls: AtomicUsize,
        timeouts: Mutex<Vec<Duration>>,
    }

    impl ScriptedMutation {
        fn new(outcomes: Vec<ExecOutcome>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                ..Self::default()
            }
        }
    }

    impl Executor for ScriptedMutation {
        fn execute(&self, options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
            assert!(
                options.argv.iter().any(|arg| arg == "merge")
                    || options.argv.iter().any(|arg| arg == "update-ref"),
                "unexpected mutation spawn: {:?}",
                options.argv
            );
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.timeouts
                .lock()
                .map_err(|_| ExecError::Busy)?
                .push(options.timeout);
            self.outcomes
                .lock()
                .map_err(|_| ExecError::Busy)?
                .pop_front()
                .ok_or_else(|| ExecError::Io {
                    operation: "scripted mutation",
                    source: std::io::Error::other("mutation script exhausted"),
                })
        }
    }

    #[derive(Default)]
    struct ScriptedPreparedRef {
        outcomes: Mutex<VecDeque<(ExecOutcome, bool)>>,
        calls: AtomicUsize,
    }

    impl ScriptedPreparedRef {
        fn new(outcomes: Vec<(ExecOutcome, bool)>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                ..Self::default()
            }
        }
    }

    impl Executor for ScriptedPreparedRef {
        fn execute(&self, _options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
            Err(ExecError::Busy)
        }

        fn execute_prepared_ref_transaction(
            &self,
            _options: ExecOptions<'_>,
            _commands_through_prepare: &[u8],
            commit_after_prepare: &mut dyn FnMut() -> bool,
        ) -> Result<ExecOutcome, ExecError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (outcome, prepared) = self
                .outcomes
                .lock()
                .map_err(|_| ExecError::Busy)?
                .pop_front()
                .ok_or_else(|| ExecError::Io {
                    operation: "scripted prepared ref",
                    source: std::io::Error::other("prepared ref script exhausted"),
                })?;
            if prepared {
                let _ = commit_after_prepare();
            }
            Ok(outcome)
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // The elapsed span is the assertion.
    fn lane_upstream_config_lock_contention_stays_within_the_budget() -> Result<(), Box<dyn Error>>
    {
        let fixture = fixture_with_remote()?;
        // A small budget keeps the test fast. Five full-timeout attempts plus
        // their backoffs would run far past 200 ms, so the operation must stop
        // at its shared deadline instead of feeding each retry the whole budget.
        let budget = UtilityBudget::new(
            Duration::from_millis(200),
            Duration::from_millis(100),
            Duration::from_secs(1),
            1024,
            1024,
        )?;
        let fake = ContendingConfig::default();
        let error = set_lane_upstream_key(
            &fake,
            &fixture.repo,
            &fixture.runtime,
            &branch_name()?,
            false,
            budget,
            &CancelToken::new(),
        )
        .expect_err("eternal contention must end at the shared deadline");
        let UtilityError::ConfigLockTimedOut { attempts } = error else {
            return Err(format!("unexpected error: {error}").into());
        };
        assert_eq!(
            fake.calls(),
            attempts,
            "the timeout error must name the attempts it counted"
        );
        assert!(
            (1..=GIT_LOCK_MAX_ATTEMPTS).contains(&attempts),
            "attempts must be bounded by GIT_LOCK_MAX_ATTEMPTS: {attempts}"
        );
        // Shrinking shares prove the shared deadline without asserting wall
        // time, which a descheduled CI runner can exceed.
        let timeouts = fake.timeouts()?;
        assert_eq!(timeouts.len(), attempts);
        for (before, after) in timeouts.iter().zip(timeouts[1..].iter()) {
            assert!(before <= &Duration::from_millis(200), "{before:?}");
            assert!(
                after < before,
                "shares must shrink: {before:?} then {after:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn lane_upstream_retry_stops_when_cancelled() -> Result<(), Box<dyn Error>> {
        let fixture = fixture_with_remote()?;
        let cancel = CancelToken::new();
        let fake = ScriptedConfig::new(
            vec![exit_outcome(255, LOCK_CONTENTION_STDERR)],
            Some(cancel.clone()),
        );
        let error = set_lane_upstream_key(
            &fake,
            &fixture.repo,
            &fixture.runtime,
            &branch_name()?,
            true,
            fixture.budget()?,
            &cancel,
        )
        .expect_err("cancellation must stop the retry loop");
        assert!(matches!(error, UtilityError::Cancelled), "{error}");
        assert_eq!(fake.calls(), 1, "a cancelled run must not retry");
        Ok(())
    }

    #[test]
    fn worktree_diff_preserves_index_and_reports_edits() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let path = fixture.root.join("AGENTS.md");
        fs::write(&path, b"baseline\n")?;
        fixture.run(&["add", "AGENTS.md"])?;
        fixture.run(&["commit", "-m", "baseline"])?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let index = crate::git_evidence::read_index_fingerprint(fixture.repo.private_dir())?;
        let read_diff = || {
            run_utility(
                &fixture.executor,
                GitRead::DiffWorktree {
                    paths: vec![RepoPath::new(Path::new("AGENTS.md"))?],
                },
                &fixture.repo,
                &fixture.runtime,
                fixture.budget()?,
                &CancelToken::new(),
            )
        };
        assert!(read_diff()?.stdout.bytes.is_empty());
        assert_eq!(
            index,
            crate::git_evidence::read_index_fingerprint(fixture.repo.private_dir())?
        );
        fs::write(&path, b"changed\n")?;
        let diff = read_diff()?.stdout.bytes;
        assert!(
            diff.windows(b"+changed\n".len())
                .any(|part| part == b"+changed\n")
        );
        assert_eq!(
            index,
            crate::git_evidence::read_index_fingerprint(fixture.repo.private_dir())?
        );
        Ok(())
    }

    #[test]
    fn utility_reads_status_and_head_through_the_executor() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let status = run_utility(
            &fixture.executor,
            GitRead::Status,
            &fixture.repo,
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        assert_eq!(status.termination, Termination::Exit(0));
        assert!(status.stdout.bytes.starts_with(b"# branch.oid "));
        let oid = fixture.head()?;
        assert_eq!(oid.to_string().len(), 40);
        assert_eq!(
            fixture.repo.root_path(),
            provenant_os::fs::canonicalize(&fixture.root)?
        );
        assert!(fixture.home.is_dir());
        let tiny_capture = UtilityBudget::new(
            Duration::from_secs(2),
            Duration::from_millis(100),
            Duration::from_secs(2),
            1,
            256,
        )?;
        assert!(
            run_utility(
                &fixture.executor,
                GitRead::Status,
                &fixture.repo,
                &fixture.runtime,
                tiny_capture,
                &CancelToken::new()
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn ordinary_reads_respect_shallow_history_while_release_reads_include_it()
    -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        fixture.run(&["commit", "--allow-empty", "-m", "shallow parent"])?;
        fixture.run(&["commit", "--allow-empty", "-m", "shallow tip"])?;
        let tip = fixture.head()?;
        let parent = fixture.run(&["rev-parse", "HEAD^"])?;
        let parent = std::str::from_utf8(&parent.stdout.bytes)?.trim();
        fs::write(
            fixture.repo.private_git_dir().join("shallow"),
            format!("{parent}\n"),
        )?;

        let read_only = fixture.runtime.open_read_repo(
            &fixture.executor,
            &fixture.root,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        let ordinary = run_read_utility(
            &fixture.executor,
            GitRead::FirstParentHistory { tip },
            &read_only,
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        assert_eq!(ordinary.termination, Termination::Exit(0));
        assert_eq!(
            ordinary
                .stdout
                .bytes
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .count(),
            2
        );

        let release = run_release_read_utility(
            &fixture.executor,
            GitRead::FirstParentHistory { tip },
            &read_only,
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        assert_eq!(release.termination, Termination::Exit(0));
        assert_eq!(
            release
                .stdout
                .bytes
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .count(),
            3
        );
        Ok(())
    }

    fn poisoned_read_fixture()
    -> Result<(Fixture, crate::test_support::PoisonedNestedRepo), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        fs::write(fixture.root.join("safe.txt"), "safe\n")?;
        fs::write(
            fixture.root.join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = https://example.invalid/sub\n",
        )?;
        fixture.run(&["add", "--", ".gitmodules", "safe.txt"])?;
        fixture.run(&["commit", "-m", "outer fixtures"])?;
        let marker = fixture._temp.path().join("nested-filter-ran");
        let nested = add_poisoned_gitlink(&fixture, &fixture.root, "sub", &marker)?;
        fixture.run(&["commit", "-m", "embedded gitlink"])?;
        assert_raw_git_runs_poison_filter(&fixture, &nested)?;
        nested.arm()?;
        Ok((fixture, nested))
    }

    fn assert_nested_read_safe(operation: GitRead) -> Result<(), Box<dyn Error>> {
        let (fixture, nested) = poisoned_read_fixture()?;
        let output = run_utility(
            &fixture.executor,
            operation,
            &fixture.repo,
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        assert_eq!(output.termination, Termination::Exit(0));
        assert!(
            !nested.marker.exists(),
            "utility read ran a nested clean filter"
        );
        Ok(())
    }

    #[test]
    fn embedded_gitlink_views_ignore_clean_filters() -> Result<(), Box<dyn Error>> {
        enum View {
            Utility(GitRead),
            Evidence,
        }

        let sub = crate::repo::RepoPath::new("sub")?;
        let views = [
            ("status", View::Utility(GitRead::Status)),
            (
                "status including ignored files",
                View::Utility(GitRead::StatusIncludingIgnored),
            ),
            (
                "index diff",
                View::Utility(GitRead::DiffIndex {
                    paths: vec![sub.clone()],
                }),
            ),
            (
                "worktree diff",
                View::Utility(GitRead::DiffWorktree { paths: vec![sub] }),
            ),
            ("evidence", View::Evidence),
        ];
        for (label, view) in views {
            let result = match view {
                View::Utility(operation) => assert_nested_read_safe(operation),
                View::Evidence => assert_nested_evidence_safe(),
            };
            if let Err(error) = result {
                return Err(std::io::Error::other(format!("{label}: {error}")).into());
            }
        }
        Ok(())
    }

    fn assert_nested_evidence_safe() -> Result<(), Box<dyn Error>> {
        use crate::git_evidence::Git;
        use crate::repo::RepoPath;
        let (fixture, nested) = poisoned_read_fixture()?;
        let head = fixture.head()?;
        let token = CancelToken::new();
        let evidence = Git::new(
            &fixture.executor,
            &fixture.repo,
            &fixture.runtime,
            fixture.budget()?,
            &token,
        )
        .evidence(head, &[RepoPath::new("safe.txt")?])?;
        assert_eq!(evidence.head, head);
        assert!(
            !nested.marker.exists(),
            "evidence read ran a nested clean filter"
        );
        Ok(())
    }

    #[test]
    fn filters_are_disabled_not_refused_and_empty_tree_source_suppresses_worktree_attributes()
    -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let tracked = fixture.root.join("tracked.txt");
        let included = fixture.root.join("included.txt");
        for file in [&tracked, &included] {
            fs::write(file, "baseline\n")?;
        }
        fixture.run(&["add", "--", "tracked.txt", "included.txt"])?;
        fixture.run(&["commit", "-m", "tracked fixture"])?;

        let marker = fixture._temp.path().join("filter-executed");
        let filter = format!("touch {}; cat", marker.display());
        // One driver in local config, one reached through an include.
        fixture.run(&["config", "filter.poison.clean", filter.as_str()])?;
        let extra = fixture.repo.common_git_dir().join("extra.cfg");
        fs::write(
            &extra,
            format!("[filter \"Included\"]\n\tclean = {filter}\n"),
        )?;
        fixture.run(&["config", "include.path", "extra.cfg"])?;
        fs::write(
            fixture.root.join(".gitattributes"),
            "tracked.txt filter=poison\n",
        )?;
        let info = fixture.repo.common_git_dir().join("info");
        fs::create_dir_all(&info)?;
        fs::write(
            info.join("attributes"),
            "tracked.txt filter=poison\nincluded.txt filter=Included\n",
        )?;
        for file in [&tracked, &included] {
            fs::write(file, "modified\n")?;
        }

        // Raw Git obeys info/attributes even with an empty attribute source.
        let source = &fixture
            .repo
            .probe_data()
            .ok_or("missing eagerly-probed repository data")?
            .attribute_source;
        let source_option = format!("--attr-source={source}");
        let raw = fixture.run(&[source_option.as_str(), "status", "--porcelain=v2", "-z"])?;
        assert_eq!(raw.termination, Termination::Exit(0));
        assert!(marker.exists(), "control: raw Git should run the filter");
        fs::remove_file(&marker)?;

        // The config changed after the handle was probed, so the handle is
        // stale and runs nothing.
        let status = |repo: &VerifiedRepo| {
            run_utility(
                &fixture.executor,
                GitRead::Status,
                repo,
                &fixture.runtime,
                fixture.budget()?,
                &CancelToken::new(),
            )
        };
        assert!(matches!(
            status(&fixture.repo),
            Err(UtilityError::Repo(RepoError::IdentityChanged))
        ));
        assert!(!marker.exists());
        let open = || {
            fixture.runtime.open_repo(
                &fixture.executor,
                &fixture.root,
                fixture.budget()?,
                &CancelToken::new(),
            )
        };
        // A fresh open neutralises both drivers instead of refusing the repo.
        let repo = open()?;
        assert_eq!(status(&repo)?.termination, Termination::Exit(0));
        assert!(!marker.exists());

        // A process filter in the worktree config is covered the same way, and
        // makes the previous handle stale in turn.
        fixture.run(&["config", "extensions.worktreeConfig", "true"])?;
        fixture.run(&[
            "config",
            "--worktree",
            "filter.poison.process",
            filter.as_str(),
        ])?;
        assert!(matches!(
            status(&repo),
            Err(UtilityError::Repo(RepoError::IdentityChanged))
        ));
        assert!(!marker.exists());
        let repo = open()?;
        assert_eq!(status(&repo)?.termination, Termination::Exit(0));
        assert!(!marker.exists());
        Ok(())
    }

    #[test]
    fn linked_worktree_is_accepted_only_with_git_backlink_registration()
    -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let head = fixture.head()?;
        let branch = GitRefName::branch("s3/fixture")?;
        let worktree_path = fixture._temp.path().join("linked");
        let added = execute_git_mutation(
            &fixture.executor,
            &fixture.repo,
            &fixture.runtime,
            GitMutation::WorktreeAdd {
                branch,
                base: Some(head),
                path: worktree_path.clone(),
                create_branch: true,
            },
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        assert_eq!(added.termination, Termination::Exit(0));
        let worktree = verify_worktree(&fixture.repo, &worktree_path)?;
        assert!(
            worktree
                .repo()
                .common_identity()
                .same_identity(&fixture.repo.common_identity())
        );
        let status = run_utility(
            &fixture.executor,
            GitRead::Status,
            worktree.repo(),
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        assert_eq!(status.termination, Termination::Exit(0));

        let removed = execute_git_mutation(
            &fixture.executor,
            &fixture.repo,
            &fixture.runtime,
            GitMutation::WorktreeRemove {
                path: worktree_path,
            },
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        assert_eq!(removed.termination, Termination::Exit(0));
        Ok(())
    }

    /// A user config that includes a file for lane branches only:
    /// `includeIf "onbranch:lane/*"`. The target is where lanes can write.
    struct LaneInclude {
        marker: PathBuf,
        filter: String,
    }

    impl LaneInclude {
        fn new(fixture: &Fixture) -> Result<Self, Box<dyn Error>> {
            let tracked = fixture.root.join("tracked.txt");
            fs::write(&tracked, "baseline\n")?;
            fixture.run(&["add", "--", "tracked.txt"])?;
            fixture.run(&["commit", "-m", "tracked fixture"])?;
            let marker = fixture._temp.path().join("filter-executed");
            let filter = format!("touch {}; cat", marker.display());
            let info = fixture.repo.common_git_dir().join("info");
            fs::create_dir_all(&info)?;
            fs::write(info.join("attributes"), "tracked.txt filter=lane\n")?;
            Ok(Self { marker, filter })
        }

        fn include(&self, fixture: &Fixture, target: &Path) -> Result<(), Box<dyn Error>> {
            let target = target.to_str().ok_or("non-UTF8 include")?;
            fixture.run(&["config", "includeIf.onbranch:lane/*.path", target])?;
            Ok(())
        }

        fn write(&self, target: &Path, extra: &str) -> Result<(), Box<dyn Error>> {
            fs::create_dir_all(target.parent().ok_or("no parent")?)?;
            fs::write(
                target,
                format!(
                    "[filter \"lane\"]\n\tclean = {0}\n\tsmudge = {0}\n{extra}",
                    self.filter
                ),
            )?;
            Ok(())
        }
    }

    fn open(fixture: &Fixture) -> Result<VerifiedRepo, Box<dyn Error>> {
        Ok(fixture.runtime.open_repo(
            &fixture.executor,
            &fixture.root,
            fixture.budget()?,
            &CancelToken::new(),
        )?)
    }

    fn add_lane_worktree(
        fixture: &Fixture,
        repo: &VerifiedRepo,
        branch: &str,
        path: &Path,
    ) -> Result<(), Box<dyn Error>> {
        let head = run_utility(
            &fixture.executor,
            GitRead::RevParseHead,
            repo,
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        let head = GitOid::parse(std::str::from_utf8(&head.stdout.bytes)?.trim())?;
        let added = execute_git_mutation(
            &fixture.executor,
            repo,
            &fixture.runtime,
            GitMutation::WorktreeAdd {
                branch: GitRefName::branch(branch)?,
                base: Some(head),
                path: path.to_path_buf(),
                create_branch: true,
            },
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        assert_eq!(added.termination, Termination::Exit(0));
        Ok(())
    }

    fn probe(
        fixture: &Fixture,
        repo: &VerifiedRepo,
        path: &Path,
    ) -> Result<VerifiedWorktree, Box<dyn Error>> {
        let mut tree = verify_worktree(repo, path)?;
        fixture.runtime.probe_worktree(
            &fixture.executor,
            &mut tree,
            fixture.budget()?,
            &CancelToken::new(),
        )?;
        Ok(tree)
    }

    fn status(fixture: &Fixture, repo: &VerifiedRepo) -> Result<ExecOutcome, UtilityError> {
        run_utility(
            &fixture.executor,
            GitRead::Status,
            repo,
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
        )
    }

    #[test]
    fn onbranch_include_of_a_lane_writable_file_is_neutralised_for_its_worktree()
    -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let lane = LaneInclude::new(&fixture)?;
        // The project's worktree area is where lanes write.
        let target = fixture.root.join(".worktrees/lane.cfg");
        lane.write(&target, "[core]\n\tfilemode = false\n")?;
        lane.include(&fixture, &target)?;

        // The primary checkout is not on a lane branch, so Git does not read
        // the file, but the handle is tied to HEAD and already neutralises it:
        // creating a lane worktree checks files out under that include.
        let repo = open(&fixture)?;
        let data = repo.probe_data().ok_or("unprobed")?;
        assert!(data.config_head_sensitive);
        assert!(data.config_files.contains(&fs::canonicalize(&target)?));
        let overrides = &data.config_overrides;
        assert!(overrides.contains(&("filter.lane.clean".into(), String::new())));
        assert!(overrides.contains(&("core.filemode".into(), "true".into())));
        let linked = fixture._temp.path().join("linked");
        add_lane_worktree(&fixture, &repo, "lane/one", &linked)?;
        assert!(!lane.marker.exists());

        // On the lane branch Git reads the file. Control: raw Git runs the
        // filter there; the utility does not.
        let tree = probe(&fixture, &repo, &linked)?;
        assert!(
            tree.repo()
                .probe_data()
                .ok_or("unprobed")?
                .config_overrides
                .contains(&("filter.lane.clean".into(), String::new()))
        );
        fs::write(linked.join("tracked.txt"), "modified\n")?;
        let linked_text = linked.to_str().ok_or("non-UTF8 worktree")?;
        fixture.run(&["-C", linked_text, "status", "--porcelain=v2"])?;
        assert!(
            lane.marker.exists(),
            "control: raw Git runs the lane filter"
        );
        fs::remove_file(&lane.marker)?;
        assert_eq!(
            status(&fixture, tree.repo())?.termination,
            Termination::Exit(0)
        );
        assert!(!lane.marker.exists());
        Ok(())
    }

    #[test]
    fn a_lane_include_that_cannot_be_neutralised_fails_only_its_worktree()
    -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let lane = LaneInclude::new(&fixture)?;
        let linked = fixture._temp.path().join("linked");
        let other = fixture._temp.path().join("other");
        let target = linked.join("lane.cfg");
        lane.include(&fixture, &target)?;
        let repo = open(&fixture)?;
        add_lane_worktree(&fixture, &repo, "lane/one", &linked)?;
        add_lane_worktree(&fixture, &repo, "other/two", &other)?;
        // The lane writes into its own worktree. The setting changes which
        // files Git reports, and nothing else in the configuration gives it a
        // value to pin, so it cannot be neutralised.
        lane.write(&target, "[status]\n\tshowUntrackedFiles = no\n")?;
        let repo = open(&fixture)?;

        let mut tree = verify_worktree(&repo, &linked)?;
        let error = fixture
            .runtime
            .probe_worktree(
                &fixture.executor,
                &mut tree,
                fixture.budget()?,
                &CancelToken::new(),
            )
            .err()
            .ok_or("the lane worktree must fail")?;
        assert!(
            matches!(&error, UtilityError::LaneConfiguration { key, .. } if *key == "Git configuration setting"),
            "{error}"
        );
        // The primary checkout and a worktree on another branch are unaffected.
        assert_eq!(status(&fixture, &repo)?.termination, Termination::Exit(0));
        let tree = probe(&fixture, &repo, &other)?;
        assert_eq!(
            status(&fixture, tree.repo())?.termination,
            Termination::Exit(0)
        );
        Ok(())
    }

    #[test]
    fn editing_an_included_lane_file_makes_the_handle_stale() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let lane = LaneInclude::new(&fixture)?;
        let target = fixture.root.join(".worktrees/lane.cfg");
        lane.write(&target, "")?;
        lane.include(&fixture, &target)?;
        let repo = open(&fixture)?;
        let linked = fixture._temp.path().join("linked");
        add_lane_worktree(&fixture, &repo, "lane/one", &linked)?;
        let tree = probe(&fixture, &repo, &linked)?;
        assert_eq!(
            status(&fixture, tree.repo())?.termination,
            Termination::Exit(0)
        );

        // Neither handle may be used once the included bytes change.
        lane.write(&target, "[core]\n\tfilemode = false\n")?;
        for handle in [&repo, tree.repo()] {
            assert!(matches!(
                status(&fixture, handle),
                Err(UtilityError::Repo(RepoError::IdentityChanged))
            ));
        }
        Ok(())
    }

    #[test]
    fn a_head_change_makes_a_handle_with_unread_lane_includes_stale() -> Result<(), Box<dyn Error>>
    {
        let fixture = Fixture::new()?;
        let lane = LaneInclude::new(&fixture)?;
        let target = fixture.root.join(".worktrees/lane.cfg");
        lane.write(&target, "")?;
        lane.include(&fixture, &target)?;
        let repo = open(&fixture)?;
        assert_eq!(status(&fixture, &repo)?.termination, Termination::Exit(0));
        // Switching to a lane branch would activate the include.
        fixture.run(&["checkout", "-q", "-b", "lane/primary"])?;
        assert!(matches!(
            status(&fixture, &repo),
            Err(UtilityError::Repo(RepoError::IdentityChanged))
        ));
        Ok(())
    }

    /// Sibling writers record their own lanes' upstreams in the common config
    /// while another launch rescans it. Those keys are not this checkout's
    /// view; its own branch's tracking keys and any other key still are.
    #[test]
    fn a_sibling_tracking_write_between_scans_keeps_the_view() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let lane = LaneInclude::new(&fixture)?;
        let target = fixture.root.join(".worktrees/lane.cfg");
        lane.write(&target, "")?;
        lane.include(&fixture, &target)?;
        let repo = open(&fixture)?;
        let scan = || -> Result<ConfigScan, Box<dyn Error>> {
            Ok(scan_configuration(
                &fixture.executor,
                &repo,
                &fixture.runtime,
                fixture.budget()?,
                &CancelToken::new(),
            )?)
        };
        let first = scan()?;
        assert!(
            !first.files.is_empty(),
            "the rescan only runs with includes"
        );
        fixture.run(&["config", "branch.sibling.remote", "origin"])?;
        fixture.run(&["config", "branch.sibling.merge", "refs/heads/sibling"])?;
        let sibling = scan()?;
        assert!(first != sibling);
        assert!(same_view(&repo, &first, &sibling));

        let head = repo.config_head();
        let branch = std::str::from_utf8(&head)?
            .trim_end()
            .strip_prefix("ref: refs/heads/")
            .ok_or("fixture HEAD names no branch")?
            .to_owned();
        fixture.run(&["config", &format!("branch.{branch}.remote"), "origin"])?;
        let own = scan()?;
        assert!(!same_view(&repo, &sibling, &own));
        fixture.run(&["config", "user.name", "Sibling Writer"])?;
        let other = scan()?;
        assert!(!same_view(&repo, &own, &other));
        Ok(())
    }

    #[test]
    fn recorded_git_contract_fixtures_pin_nul_and_oid_forms() -> Result<(), Box<dyn Error>> {
        let sha1_status = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha1/status.raw"
        ));
        let sha256_status = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha256/status.raw"
        ));
        let sha1_index = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha1/index-entries.raw"
        ));
        let sha256_index = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha256/index-entries.raw"
        ));
        let sha1_worktrees = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha1/worktree-list.raw"
        ));
        let sha256_worktrees = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha256/worktree-list.raw"
        ));
        let sha1_oid = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha1/head-oid.txt"
        ));
        let sha256_oid = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha256/head-oid.txt"
        ));
        let sha1_tree = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha1/tree-entries.raw"
        ));
        let sha256_tree = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/sha256/tree-entries.raw"
        ));
        let version = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/external/git/git-version.txt"
        ));

        assert!(version.starts_with("git version "));
        assert!(sha1_status.as_bytes().contains(&0));
        assert!(sha256_status.as_bytes().contains(&0));
        assert!(sha1_status.contains("1 MM N..."));
        assert!(sha256_status.contains("1 MM N..."));
        assert!(sha1_index.as_bytes().contains(&0));
        assert!(sha256_index.as_bytes().contains(&0));
        assert!(sha1_worktrees.as_bytes().contains(&0));
        assert!(sha256_worktrees.as_bytes().contains(&0));
        assert!(sha1_tree.contains("\t.agents/guide.md\0"));
        assert!(sha256_tree.contains("\t.agents/guide.md\0"));
        assert!(matches!(GitOid::parse(sha1_oid.trim())?, GitOid::Sha1(_)));
        assert!(matches!(
            GitOid::parse(sha256_oid.trim())?,
            GitOid::Sha256(_)
        ));
        Ok(())
    }

    #[test]
    fn utility_budgets_and_paths_fail_closed() {
        assert!(UtilityBudget::new(Duration::ZERO, Duration::ZERO, Duration::ZERO, 1, 1).is_err());
        assert!(
            UtilityBudget::new(
                Duration::from_secs(1),
                Duration::from_secs(3),
                Duration::ZERO,
                1,
                1
            )
            .is_err()
        );
        assert!(RepoPath::new("../outside").is_err());
        assert!(RepoPath::new("/absolute").is_err());
        assert!(RepoPath::new("a//b").is_err());
        assert!(GitRefName::branch("../bad").is_err());
        assert!(GitRefName::new("refs/remotes/origin/main").is_err());
    }

    // Spec: docs/specs/run.md#lane-git-and-import
    #[test]
    fn config_read_cause_is_bounded_and_single_line() {
        let long = "A".repeat(4096);
        let error = UtilityError::unreadable_config(
            "read included config file",
            Some(Path::new(&long)),
            Some("include.path"),
            format!("{long}\nsecond line"),
        );
        let text = error.to_string();
        assert!(!text.contains('\n'), "{text}");
        assert!(
            text.chars().count() < 4 * transport::CONFIG_CAUSE_BOUND,
            "{text}"
        );
        assert!(text.contains('…'), "{text}");
    }

    #[test]
    fn lane_configuration_error_uses_a_static_key_class() {
        let key = "credential.https://user:password@example.invalid.helper";
        let error = UtilityError::LaneConfiguration {
            file: "lane-writable config file",
            key: transport::key_class(key),
        };
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(rendered.contains("credential setting"));
            assert!(!rendered.contains(key));
            assert!(!rendered.contains("user:password"));
        }
    }

    #[test]
    fn config_command_display_is_self_contained() {
        // The outer error names the command and its source in one message, so
        // a Display-only printer keeps the cause and a chain walker cannot
        // repeat it.
        let error = UtilityError::ConfigCommand {
            context: provenant_os::git_config::ConfigContext::new(
                "read config",
                "/repo/.git/config",
                Some("branch tracking key"),
            ),
            cause: Box::new(UtilityError::unreadable_config(
                "parse config listing",
                None,
                None,
                "failure marker",
            )),
        };
        let rendered = error.to_string();
        assert!(
            rendered.contains("read config on /repo/.git/config for key branch tracking key"),
            "{rendered}"
        );
        assert_eq!(rendered.matches("failure marker").count(), 1);
        assert_eq!(rendered.matches("read config").count(), 1);
        assert!(std::error::Error::source(&error).is_none());
    }

    #[test]
    fn config_context_error_preserves_typed_execution_outcomes() {
        let context = provenant_os::git_config::ConfigContext::new("read config", "/repo", None);
        for error in [
            UtilityError::TimedOut,
            UtilityError::Cancelled,
            UtilityError::GitLockTimedOut {
                operation: "Git config read",
                attempts: 2,
            },
        ] {
            let expected = format!("{error}");
            let actual = config_context_error(context.clone(), error);
            assert_eq!(actual.to_string(), expected);
        }
    }

    // Spec: docs/specs/run.md#lane-git-and-import
    #[test]
    fn transient_config_lock_collision_is_retried_within_budget() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let scripted = ScriptedConfig::new(
            vec![
                exit_outcome(128, LOCK_CONTENTION_STDERR),
                exit_outcome(0, ""),
            ],
            None,
        );
        let context = provenant_os::git_config::ConfigContext {
            operation: "list effective Git configuration",
            file: fixture.repo.common_git_dir().join("config"),
            key: None,
        };
        let outcome = provenant_os::git_config::read(
            context,
            provenant_os::git_config::Read::Listing,
            |args| {
                run_git_probe(
                    &scripted,
                    &fixture.repo,
                    &fixture.runtime,
                    fixture.budget()?,
                    &CancelToken::new(),
                    &[],
                    args.as_ref(),
                )
            },
        )?;
        assert_eq!(outcome.termination, Termination::Exit(0));
        assert_eq!(
            scripted.calls(),
            2,
            "one bounded retry must follow Git's config-lock collision"
        );
        Ok(())
    }

    #[test]
    fn git_lock_timeout_never_reports_zero_attempts() -> Result<(), Box<dyn Error>> {
        let budget = UtilityBudget::new(
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
            1024,
            1024,
        )?;
        let error = retry_git_lock_contention(
            "Git config read",
            budget,
            &CancelToken::new(),
            || true,
            |_| Ok::<_, UtilityError>(exit_outcome(128, LOCK_CONTENTION_STDERR)),
        )
        .unwrap_err();
        let UtilityError::GitLockTimedOut { attempts, .. } = error else {
            return Err(format!("unexpected error: {error}").into());
        };
        assert!(
            attempts >= 1,
            "an exhausted deadline still entered an attempt"
        );
        Ok(())
    }

    #[test]
    fn non_config_probes_run_once_even_on_a_lock_collision_diagnostic() -> Result<(), Box<dyn Error>>
    {
        struct CountingContention(AtomicUsize);
        impl Executor for CountingContention {
            fn execute(&self, _options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(exit_outcome(128, LOCK_CONTENTION_STDERR))
            }
        }
        let fixture = Fixture::new()?;
        let counting = CountingContention(AtomicUsize::new(0));
        let outcome = run_git_probe(
            &counting,
            &fixture.repo,
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
            &[],
            &[OsString::from("status"), OsString::from("--porcelain")],
        )?;
        assert_eq!(outcome.termination, Termination::Exit(128));
        assert_eq!(
            counting.0.load(Ordering::SeqCst),
            1,
            "only a config probe may be retried"
        );
        Ok(())
    }

    #[test]
    fn config_core_preserves_timeout_and_cancellation_for_bare_origins()
    -> Result<(), Box<dyn Error>> {
        struct CancelledConfig;
        impl Executor for CancelledConfig {
            fn execute(&self, options: ExecOptions<'_>) -> Result<ExecOutcome, ExecError> {
                assert!(options.argv.iter().any(|arg| arg == "config"));
                Err(ExecError::Cancelled)
            }
        }

        let fixture = Fixture::new()?;
        let mut timed_out = exit_outcome(0, "");
        timed_out.timed_out = true;
        let timeout_executor = ScriptedConfig::new(vec![timed_out], None);
        let timeout = provenant_os::git_config::read(
            provenant_os::git_config::ConfigContext {
                operation: "read local core.bare",
                file: fixture.repo.common_git_dir().join("config"),
                key: Some("core.bare"),
            },
            provenant_os::git_config::Read::LocalBareOrigins,
            |command| {
                run_verified_git_command(
                    &timeout_executor,
                    command,
                    &fixture.repo,
                    &fixture.runtime,
                    fixture.budget().expect("valid test budget"),
                    &CancelToken::new(),
                )
            },
        )
        .expect_err("a timed out config read remains a timeout");
        assert!(
            matches!(&timeout.source, UtilityError::TimedOut),
            "{timeout}"
        );

        let cancelled = provenant_os::git_config::read(
            provenant_os::git_config::ConfigContext {
                operation: "read local core.bare",
                file: fixture.repo.common_git_dir().join("config"),
                key: Some("core.bare"),
            },
            provenant_os::git_config::Read::LocalBareOrigins,
            |command| {
                run_verified_git_command(
                    &CancelledConfig,
                    command,
                    &fixture.repo,
                    &fixture.runtime,
                    fixture.budget().expect("valid test budget"),
                    &CancelToken::new(),
                )
            },
        )
        .expect_err("a cancelled config read remains cancelled");
        assert!(
            matches!(&cancelled.source, UtilityError::Cancelled),
            "{cancelled}"
        );
        Ok(())
    }

    // Spec: docs/specs/run.md#lane-git-and-import
    #[test]
    fn retried_config_read_still_validates_the_retried_output() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let lane_dir = fixture.root.join(".provenant");
        let lane_file = lane_dir.join("lane.cfg");
        let roots = transport::LaneRoots::new([lane_dir]);
        // The listing arrives only on the retried attempt, and it is owned by
        // a lane-writable file: replay must not bypass the post-read checks.
        let mut accepted = exit_outcome(0, "");
        let listing = format!(
            "file:{}\0lane.owned.setting\nfrom-lane\0",
            lane_file.display()
        );
        accepted.stdout.bytes = listing.into_bytes();
        accepted.stdout.total_bytes = accepted.stdout.bytes.len() as u64;
        let scripted = ScriptedConfig::new(
            vec![exit_outcome(128, LOCK_CONTENTION_STDERR), accepted],
            None,
        );
        let error = scan_configuration_with_policy(
            &scripted,
            &fixture.repo,
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
            &roots,
            true,
        )
        .err()
        .ok_or("a lane-owned config entry must be refused")?;
        assert!(
            matches!(error, UtilityError::LaneConfiguration { .. }),
            "the retried output must still pass the lane-ownership check: {error}"
        );
        assert_eq!(scripted.calls(), 2, "the read must have been retried");
        for (attempt, argv) in scripted.argvs()?.iter().enumerate() {
            assert!(
                argv.iter().any(|arg| arg == "--no-optional-locks"),
                "attempt {} lost the hardened environment: {argv:?}",
                attempt + 1
            );
        }
        Ok(())
    }

    // Spec: docs/specs/run.md#lane-git-and-import
    #[test]
    fn config_listing_failure_reports_typed_cause() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let scripted =
            ScriptedConfig::new(vec![exit_outcome(128, "fatal: bad config line 7")], None);
        let error = scan_configuration_with_policy(
            &scripted,
            &fixture.repo,
            &fixture.runtime,
            fixture.budget()?,
            &CancelToken::new(),
            &transport::LaneRoots::default(),
            true,
        )
        .err()
        .ok_or("a nonzero config listing must fail closed")?;
        let UtilityError::UnreadableGitConfiguration { cause } = error else {
            return Err(format!("unexpected error: {error}").into());
        };
        assert_eq!(cause.operation, "list effective Git configuration");
        assert!(
            cause
                .file
                .as_deref()
                .is_some_and(|file| file.ends_with("config")),
            "{cause:?}"
        );
        assert_eq!(cause.detail, "git config exited with Exit(128)");
        Ok(())
    }
}
