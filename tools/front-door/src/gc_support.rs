//! Host observations used by the existing GC composition.
use crate::worktrees::Error;
use provenant_confinement::worktrees::{WorkerObserver, WorktreeContext};
use provenant_core::{ActorId, CancelToken, Clock, GitOid, Roots};
use provenant_os::{
    clock::SystemClock,
    exec::{ExecOptions, ExecOutcome, Executor, StreamPolicy, Termination},
    fs::{Directory, LockMode, Metadata, PublishMode},
};
use provenant_run::{AttemptReader, AttemptState, ExecutionContext, LaneQuery, RunStore};
use serde::Serialize;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::Duration,
};

/// One candidate a collection pass deliberately left in place. GC never
/// deletes it without fresh custody, but the operator needs to know what
/// stayed, why, and how large it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct UncollectedItem {
    /// Candidate path, or the attempt/worktree identity when no path is known.
    pub path: PathBuf,
    /// Observed bytes; `None` when the class exposes no byte census.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Owning class, such as `cargo_cache`, `attempt_scratch` or `worktree`.
    pub class: &'static str,
    /// Why the candidate was kept: live holder, uncertain custody, retained
    /// evidence, unmerged work and similar.
    pub reason: String,
}

impl UncollectedItem {
    pub(crate) fn human_line(&self) -> String {
        match self.bytes {
            Some(bytes) => format!(
                "uncollected {} {}: {} bytes; kept: {}",
                self.class,
                self.path.display(),
                bytes,
                self.reason
            ),
            None => format!(
                "uncollected {} {}: bytes unknown; kept: {}",
                self.class,
                self.path.display(),
                self.reason
            ),
        }
    }
}

/// Read free bytes on the state volume. The production measurement handed to
/// [`collect_below_floor`]; tests inject a reading instead of depending on the
/// host's disk state.
pub(crate) fn state_volume_free_bytes(state_root: &Path) -> Result<u64, String> {
    Directory::open_anchor(state_root)
        .map_err(|error| error.to_string())
        .and_then(|volume| volume.available_bytes().map_err(|error| error.to_string()))
        .map_err(|error| format!("cannot measure free space: {error}"))
}

/// Start one bounded sweep from a natural checkpoint when the state volume is
/// below `gc.free_floor`. All inputs are read from the state root and the
/// caller's home, so this works from a detached settlement worker as well as a
/// launch, and needs no daemon. The free-space reading is injected so a test
/// never depends on ambient disk state. The configured floor and its source
/// travel with the settings.
pub(crate) fn collect_below_floor(
    state_root: &Path,
    home: &Path,
    workers: &dyn WorkerObserver,
    measure_free_bytes: impl FnOnce(&Path) -> Result<u64, String>,
) -> Result<bool, String> {
    let settings = provenant_config::GcSettings::read(state_root)
        .map_err(|error| format!("cannot read gc settings: {error}"))?;
    if !settings.schedule {
        return Ok(false);
    }
    let limits = settings
        .disk_limits(state_root)
        .map_err(|error| format!("cannot resolve gc.free_floor: {error}"))?;
    let free = measure_free_bytes(state_root)?;
    if free >= limits.free_floor {
        return Ok(false);
    }
    let globals = provenant_cli::Globals {
        state_dir: Some(state_root.to_path_buf()),
        ..Default::default()
    };
    let idle_seconds = settings
        .idle_seconds()
        .map_err(|_| "invalid gc.idle".to_owned())?;
    // The trigger fired once the bounded sweep started. An incomplete result
    // is reported by that sweep; it does not mean the checkpoint failed to
    // start collection.
    if let Err(error) = crate::worktrees::scheduled_gc(&globals, idle_seconds, workers, Some(home))
    {
        provenant_records::warning::warn(
            provenant_records::warning::Warning::new(
                provenant_records::warning::GC_SCHEDULE_FAILED,
                format!("free-floor sweep did not complete: {error}"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::GC_SCHEDULE_FAILED,
                ),
            )
            .once_per_change(),
        );
    }
    Ok(true)
}

pub(crate) fn host_git_with_stderr(
    repo: &Path,
    executor: &dyn Executor,
    args: &[&str],
    timeout: Duration,
    capture_stderr: bool,
) -> Result<ExecOutcome, Error> {
    host_git_with_cancel(repo, executor, args, timeout, capture_stderr, None, None)
}

/// Execute against a resolved endpoint without placing credentials in argv.
pub(crate) fn host_git_with_endpoint(
    repo: &Path,
    executor: &dyn Executor,
    args: &[&str],
    timeout: Duration,
    capture_stderr: bool,
    endpoint: &str,
) -> Result<ExecOutcome, Error> {
    host_git_with_cancel(
        repo,
        executor,
        args,
        timeout,
        capture_stderr,
        None,
        Some(endpoint),
    )
}

fn host_git_with_cancel(
    repo: &Path,
    executor: &dyn Executor,
    args: &[&str],
    timeout: Duration,
    capture_stderr: bool,
    cancel: Option<&CancelToken>,
    endpoint: Option<&str>,
) -> Result<ExecOutcome, Error> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    host_git_with_tail(
        repo,
        executor,
        &args,
        timeout,
        capture_stderr,
        cancel,
        endpoint,
    )
}

fn host_git_config_with_cancel(
    repo: &Path,
    executor: &dyn Executor,
    request: provenant_os::git_config::Read<'_>,
    operation: &'static str,
    key: Option<&'static str>,
    timeout: Duration,
    cancel: Option<&CancelToken>,
) -> Result<ExecOutcome, Error> {
    let context = provenant_os::git_config::ConfigContext {
        operation,
        file: PathBuf::from("<effective Git configuration>"),
        key,
    };
    provenant_os::git_config::read(context, request, |command| {
        host_git_with_tail(
            repo,
            executor,
            command.as_ref(),
            timeout,
            false,
            cancel,
            None,
        )
    })
    .map_err(|error| Error::GitConfigRead(Box::new(error)))
}

fn host_git_with_tail(
    repo: &Path,
    executor: &dyn Executor,
    args: &[OsString],
    timeout: Duration,
    capture_stderr: bool,
    cancel: Option<&CancelToken>,
    endpoint: Option<&str>,
) -> Result<ExecOutcome, Error> {
    let git = provenant_os::git::git_executable().ok_or(Error::GitUnavailable)?;
    let mut environment: Vec<(OsString, OsString)> = [
        "HOME",
        "SSH_AUTH_SOCK",
        "GH_CONFIG_DIR",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ]
    .into_iter()
    .filter_map(|key| std::env::var_os(key).map(|value| (key.into(), value)))
    .chain([
        (
            "PATH".into(),
            "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin:/opt/local/bin".into(),
        ),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("GIT_CONFIG_COUNT".into(), "0".into()),
        ("LANG".into(), "C".into()),
    ])
    .collect();

    let alias = if let Some(url) = endpoint {
        let name = provenant_os::fs::temporary_name()?;
        let alias = format!("provenant-cleanup-{}", name.to_string_lossy());
        environment.retain(|(key, _)| key != "GIT_CONFIG_COUNT");
        environment.extend([
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            (
                "GIT_CONFIG_KEY_0".into(),
                format!("remote.{alias}.url").into(),
            ),
            ("GIT_CONFIG_VALUE_0".into(), url.into()),
        ]);
        Some(alias)
    } else {
        None
    };

    // Keep Git hooks enabled: some host operations push or update refs, and
    // the selected PROVENANT_GIT wrapper enforces that hooks remain in force.
    let argv: Vec<OsString> = std::iter::once(git.as_os_str().to_owned())
            .chain(
                [
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.sshCommand=/usr/bin/ssh -oBatchMode=yes -oConnectTimeout=5 -oConnectionAttempts=1",
                    "-c",
                    "protocol.allow=never",
                    "-c",
                    "protocol.file.allow=always",
                    "-c",
                    "protocol.https.allow=always",
                    "-c",
                    "protocol.http.allow=always",
                    "-c",
                    "protocol.ssh.allow=always",
                    "-c",
                    "maintenance.auto=false",
                    "-c",
                    "gc.auto=0",
                ]
                .into_iter()
                .map(OsString::from)
                .chain(args.iter().map(|arg| {
                    if arg.to_str() == Some("provenant-cleanup") {
                        match alias.as_deref() {
                            Some(alias) => OsString::from(alias),
                            None => arg.clone(),
                        }
                    } else {
                        arg.clone()
                    }
                })),
            )
            .collect();
    let mut options = ExecOptions::new(&argv, repo, timeout);
    options.env = Some(&environment);
    options.stdin = Some(b"");
    options.stdout = StreamPolicy::Capture { limit: 64 * 1024 };
    options.stderr = if capture_stderr {
        StreamPolicy::Capture { limit: 64 * 1024 }
    } else {
        StreamPolicy::Discard
    };
    options.cancel = cancel;
    options.stop_on_output_limit = true;
    let output = executor.execute(options)?;
    if output.timed_out
        || output.cancelled
        || output.stdout.truncated
        || output.stderr.truncated
        || output.drain_truncated
        || output.overflow_stopped
        || output.stdout.sink_lost_bytes > 0
    {
        return Err(Error::GcObservation("host git operation incomplete"));
    }
    Ok(output)
}

/// The one forge remote for this checkout, when one can be named. Only the
/// remote is needed to fetch: the branch comes from the remote's own HEAD, so
/// resolving a full context would demand a default branch that is not used.
/// A checkout with no remote at all is normal for local-only GC and yields
/// `None`; an ambiguous remote, malformed port table or unreadable metadata is
/// a real resolution failure and stays an error.
fn forge_remote(
    context: &WorktreeContext<'_>,
) -> Result<Option<provenant_config::RemoteName>, Error> {
    let invalid = || Error::GcObservation("cannot resolve forge context");
    let state = context.host_state().map_err(|_| invalid())?;
    let project = context.layout.project();
    let ports = provenant_config::PortTable::read_for(project, &state).map_err(|_| invalid())?;
    // A bound bare repository has no checkout; its layout root is the common
    // Git directory, which holds the remote (a `git clone --bare` keeps
    // `remote.origin.url`). Bind it there, as the confinement retirement scope
    // does, so the fetch below records the default that scope resolves.
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    let root = project.unwrap_or_else(|| context.layout.root());
    let policy = provenant_config::operation_policy(&state, root, &ports);
    let config = provenant_config::ForgeConfig::new(&ports, (*policy).clone());
    let git = match project {
        Some(project) => provenant_config::ForgeGit::new(project),
        None => provenant_config::ForgeGit::bare(root),
    }
    .map_err(|_| invalid())?;
    // Keep the typed refusal: its remotes and close matches reach the
    // warning and its repair, instead of the circular collection message.
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    provenant_config::ForgeContext::remote_if_any(&config, &git)
        .map_err(Error::ForgeContextUnresolved)
}

/// Refresh only the writer's tracking ref. An absent remote branch is normal.
pub(crate) fn refresh_writer_tracking_ref(
    context: &WorktreeContext<'_>,
    branch: &str,
) -> Result<(), Error> {
    let Some(remote) = forge_remote(context)? else {
        return Ok(());
    };
    refresh_branch(
        context.repo.root_path(),
        context.executor,
        remote.as_str(),
        branch,
    )
    .map_err(|_| Error::GcObservation("cannot refresh writer tracking ref"))
}

fn refresh_branch(
    repo: &Path,
    executor: &dyn Executor,
    remote: &str,
    branch: &str,
) -> Result<(), Error> {
    provenant_confinement::repo::GitRefName::branch(branch)
        .map_err(|_| Error::GcObservation("invalid writer branch"))?;
    if branch == "HEAD" {
        return Err(Error::GcObservation("invalid writer branch"));
    }
    let key = format!("remote.{remote}.url");
    let url = host_git_config_with_cancel(
        repo,
        executor,
        provenant_os::git_config::Read::Get(&key),
        "read remote URL",
        Some("remote URL"),
        Duration::from_secs(5),
        None,
    )?;
    if url.termination == Termination::Exit(1) {
        return Ok(());
    }
    if url.termination != Termination::Exit(0) {
        return Err(Error::GcObservation("cannot read remote URL"));
    }
    let source = format!("refs/heads/{branch}");
    let refspec = format!("+{source}:refs/remotes/{remote}/{branch}");
    let fetched = host_git_with_stderr(
        repo,
        executor,
        &[
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--refmap=",
            remote,
            &refspec,
        ],
        Duration::from_secs(15),
        true,
    )?;
    if fetched.termination != Termination::Exit(0) {
        let missing = format!("fatal: couldn't find remote ref {source}\n");
        if fetched.stderr.bytes == missing.as_bytes() {
            return Ok(());
        }
        return Err(Error::GcObservation("cannot fetch writer branch"));
    }
    Ok(())
}

/// Fetch the remote's actual default branch, independently of local main or a
/// stale remote HEAD symref. Only this branch's remote-tracking ref is updated,
/// and the remote's HEAD symref is pointed at it so the forge context resolves
/// the advertised default.
pub(crate) fn fetch_default(
    context: &WorktreeContext<'_>,
    cancel: &CancelToken,
) -> Result<Option<(String, GitOid)>, Error> {
    let run = |args: &[&str], timeout: Duration| {
        host_git_with_cancel(
            context.repo.root_path(),
            context.executor,
            args,
            timeout,
            false,
            Some(cancel),
            None,
        )
    };
    // The remote comes from the one resolved forge context, never a hard-coded
    // `origin`; only the branch is advertised by the remote itself. A checkout
    // with no remote has nothing to fetch and reports no upstream.
    let Some(remote) = forge_remote(context)? else {
        return Ok(None);
    };
    let remote = remote.as_str();
    let advertised = run(
        &["ls-remote", "--symref", remote, "HEAD"],
        Duration::from_secs(60),
    )?;
    if advertised.termination != Termination::Exit(0) {
        return Err(Error::GcObservation(
            "cannot observe upstream default branch",
        ));
    }
    let text = std::str::from_utf8(&advertised.stdout.bytes)
        .map_err(|_| Error::GcObservation("invalid upstream default branch"))?;
    let branch = text
        .lines()
        .find_map(|line| {
            line.strip_prefix("ref: refs/heads/")?
                .strip_suffix("\tHEAD")
        })
        .ok_or(Error::GcObservation("upstream has no default branch"))?;
    provenant_confinement::repo::GitRefName::branch(branch)
        .map_err(|_| Error::GcObservation("invalid upstream default branch"))?;
    let reference = format!("refs/remotes/{remote}/{branch}");
    let refspec = format!("+refs/heads/{branch}:{reference}");
    let fetched = run(
        &[
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--refmap=",
            remote,
            &refspec,
        ],
        Duration::from_secs(60),
    )?;
    if fetched.termination != Termination::Exit(0) {
        return Err(Error::GcObservation("cannot fetch upstream default branch"));
    }
    // Record the advertised default as the remote's HEAD, as
    // `git remote set-head --auto` would. The explicit refspec above skips
    // Git's own remote-HEAD update, and the forge context reads the default
    // branch from this symref: without it the context stays unresolved and no
    // merged lane is ever retired.
    // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    let remote_head = format!("refs/remotes/{remote}/HEAD");
    let recorded = run(
        &["symbolic-ref", &remote_head, &reference],
        Duration::from_secs(10),
    )?;
    if recorded.termination != Termination::Exit(0) {
        return Err(Error::GcObservation(
            "cannot record upstream default branch",
        ));
    }
    let name =
        provenant_confinement::repo::GitRefName::remote_tracking(format!("{remote}/{branch}"))
            .map_err(|_| Error::GcObservation("invalid fetched upstream ref"))?;
    let oid = context.facts.resolve_commit(context, name, cancel)?;
    Ok(Some((reference, oid)))
}

/// Unknown stores or records protect every candidate. Observe the host store so
/// a nested lane is subject to the same terminal-state rule as its parent.
pub(crate) struct LaneSnapshot {
    states: BTreeMap<PathBuf, bool>,
    terminal_times: BTreeMap<PathBuf, i64>,
    stores: Vec<StoreSnapshot>,
    stale: std::cell::Cell<bool>,
}

pub(crate) fn refresh_if_stale<T>(
    snapshot: &RefCell<Option<T>>,
    rescan_failed: &Cell<bool>,
    is_current: impl FnOnce(&T) -> bool,
    rescan: impl FnOnce() -> Option<T>,
) {
    if rescan_failed.get() {
        return;
    }
    if snapshot.borrow().as_ref().is_some_and(is_current) {
        return;
    }
    let refreshed = rescan();
    if refreshed.is_none() {
        rescan_failed.set(true);
    }
    *snapshot.borrow_mut() = refreshed;
}

struct StoreSnapshot {
    path: PathBuf,
    root: Directory,
    database: Option<Metadata>,
    store: Option<RunStore>,
    version: Option<u64>,
}

impl LaneSnapshot {
    pub(crate) fn get(&self, path: &Path) -> Option<&bool> {
        self.is_current().then(|| self.states.get(path)).flatten()
    }

    pub(crate) fn no_live_lanes(&self, path: &Path) -> bool {
        self.is_current() && self.states.get(path).is_none_or(|terminal| *terminal)
    }

    /// Snapshot of terminal worktrees for advisory reports.
    pub(crate) fn settled_paths(&self) -> Vec<(PathBuf, bool)> {
        self.states
            .iter()
            .map(|(path, terminal)| (path.clone(), *terminal))
            .collect()
    }

    /// Reuse the lane scan only while the observed host store
    /// remains unchanged. A changed snapshot never becomes valid again.
    pub(crate) fn is_current(&self) -> bool {
        if self.stale.get() {
            return false;
        }
        let current = || -> Result<bool, Box<dyn std::error::Error>> {
            let clock = SystemClock;
            let cancel = CancelToken::new();
            let call = provenant_run::Request {
                clock: &clock,
                cancel: &cancel,
            };
            for observed in &self.stores {
                let reopened = Directory::open_anchor(&observed.path)?;
                if !observed
                    .root
                    .metadata()?
                    .same_identity(&reopened.metadata()?)
                {
                    return Ok(false);
                }
                let database = optional_metadata(&observed.root, OsStr::new("run.sqlite3"))?;
                if !same_optional_identity(observed.database, database) {
                    return Ok(false);
                }
                if let Some(store) = &observed.store
                    && Some(store.data_version(&call)?) != observed.version
                {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        let current = current().unwrap_or(false);
        self.stale.set(!current);
        current
    }
}

fn optional_metadata(
    root: &Directory,
    name: &OsStr,
) -> Result<Option<Metadata>, provenant_os::fs::FsError> {
    match root.metadata_at(name, false) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

fn same_optional_identity(before: Option<Metadata>, after: Option<Metadata>) -> bool {
    match (before, after) {
        (None, None) => true,
        (Some(before), Some(after)) => before.same_identity(&after),
        _ => false,
    }
}

/// A terminal attempt authorises only the worktree instance that existed
/// when it finished. For linked worktrees, the `.git` file is written when
/// Git creates the administrative gitdir link and remains stable afterward.
fn worktree_created_at_micros(path: &Path) -> Option<i128> {
    let modified = std::fs::metadata(path.join(".git")).ok()?.modified().ok()?;
    let since_epoch = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(i128::from(since_epoch.as_secs()) * 1_000_000 + i128::from(since_epoch.subsec_micros()))
}

fn terminal_after_worktree_creation(finished_at: i64, created_at: Option<i128>) -> bool {
    created_at.is_some_and(|created| i128::from(finished_at) > created)
}

/// Project attempt directories a report-only census may inspect: only runs
/// that are terminal and whose custody is released. `is_settled` supplies that
/// check so the filtering is shared and unit-testable without a run store.
fn settled_attempt_paths(
    state: &Path,
    ids: impl IntoIterator<Item = provenant_core::AttemptId>,
    is_settled: impl Fn(&provenant_core::AttemptId) -> bool,
) -> Vec<std::path::PathBuf> {
    ids.into_iter()
        .filter(|id| is_settled(id))
        .map(|id| state.join("attempts").join(id.to_string()))
        .collect()
}

/// The settled attempt directories of one project, checked against live run
/// state rather than inferred from directory existence. gc and host doctor
/// call this one helper so their reports cannot drift.
pub(crate) fn settled_attempt_roots(
    roots: &Roots,
    project: provenant_core::ProjectId,
    cancel: &CancelToken,
    ids: &[provenant_core::AttemptId],
) -> Vec<std::path::PathBuf> {
    if ids.is_empty() {
        return Vec::new();
    }
    let context = ExecutionContext {
        state_root: roots.state.clone(),
        project_id: project,
        actor_id: ActorId::from_bytes([0; 16]),
        read_prompts: false,
    };
    let clock = SystemClock;
    let call = provenant_run::Request {
        clock: &clock,
        cancel,
    };
    let Ok(Some(store)) = RunStore::open_disk_read_only(&context, &call) else {
        return Vec::new();
    };
    let settled = |id: &provenant_core::AttemptId| {
        store.record(*id, &call).is_ok_and(|record| {
            matches!(record.state, AttemptState::Terminal { .. })
                && store.custody_released(&record, &call).unwrap_or(false)
        })
    };
    settled_attempt_paths(roots.state.as_path(), ids.iter().copied(), settled)
}

/// Enumerate all project attempts before applying the shared settlement filter.
pub(crate) fn project_settled_attempt_roots(
    roots: &Roots,
    project: provenant_core::ProjectId,
    cancel: &CancelToken,
) -> Vec<PathBuf> {
    let context = ExecutionContext {
        state_root: roots.state.clone(),
        project_id: project,
        actor_id: ActorId::from_bytes([0; 16]),
        read_prompts: false,
    };
    let clock = SystemClock;
    let call = provenant_run::Request {
        clock: &clock,
        cancel,
    };
    let Ok(Some(store)) = RunStore::open_disk_read_only(&context, &call) else {
        return Vec::new();
    };
    let Ok(attempts) = store.attempts(&call) else {
        return Vec::new();
    };
    let ids: Vec<_> = attempts
        .flatten()
        .map(|attempt| attempt.attempt_id)
        .collect();
    settled_attempt_roots(roots, project, cancel, &ids)
}

/// Roots a host-wide report may inspect: terminal lane worktrees and settled
/// attempt directories across every registered project. A failed observation
/// contributes no roots rather than aborting the whole report.
pub(crate) fn settled_roots(roots: &Roots, cancel: &CancelToken) -> Vec<std::path::PathBuf> {
    let Ok(projects) = provenant_config::registered_projects(roots) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for project in projects {
        let project_id = project.project_id();
        if let Ok(snapshot) = lane_states(roots, project_id, cancel) {
            for (path, terminal) in snapshot.settled_paths() {
                if terminal {
                    result.push(path);
                }
            }
        }
        result.extend(project_settled_attempt_roots(roots, project_id, cancel));
    }
    result.sort();
    result.dedup();
    result
}

/// Lane states under `roots`, which bind with the same
/// `home` and `assets` as their parent.
pub(crate) fn lane_states(
    roots: &Roots,
    project: provenant_core::ProjectId,
    cancel: &CancelToken,
) -> Result<LaneSnapshot, Box<dyn std::error::Error>> {
    lane_states_with_observation(roots, project, false, cancel)
}

pub(crate) fn lane_states_with_observation(
    roots: &Roots,
    project: provenant_core::ProjectId,
    preview: bool,
    cancel: &CancelToken,
) -> Result<LaneSnapshot, Box<dyn std::error::Error>> {
    let context = ExecutionContext {
        state_root: roots.state.clone(),
        project_id: project,
        actor_id: ActorId::from_bytes([0; 16]),
        read_prompts: false,
    };
    let mut snapshot = LaneSnapshot {
        states: BTreeMap::new(),
        terminal_times: BTreeMap::new(),
        stores: Vec::new(),
        stale: std::cell::Cell::new(false),
    };
    scan_terminal(
        &context,
        roots.state.as_path(),
        &mut snapshot,
        preview,
        cancel,
    )?;
    for (path, terminal) in &mut snapshot.states {
        if cancel.is_cancelled() {
            return Err("retention snapshot cancelled".into());
        }
        if *terminal {
            *terminal = snapshot.terminal_times.get(path).is_some_and(|finished| {
                terminal_after_worktree_creation(*finished, worktree_created_at_micros(path))
            });
        }
    }
    Ok(snapshot)
}

fn scan_terminal(
    context: &ExecutionContext,
    host_state: &Path,
    snapshot: &mut LaneSnapshot,
    preview: bool,
    cancel: &CancelToken,
) -> Result<(), Box<dyn std::error::Error>> {
    let clock = SystemClock;
    let call = provenant_run::Request {
        clock: &clock,
        cancel,
    };
    if cancel.is_cancelled() {
        return Err("retention snapshot cancelled".into());
    }
    let root = Directory::open_anchor(context.state_root.as_path())?;
    let database_before = optional_metadata(&root, OsStr::new("run.sqlite3"))?;
    let store = RunStore::open_disk_read_only(context, &call)?
        .map(|store| store.with_writer_registry(host_state));
    let version = store
        .as_ref()
        .map(|store| store.data_version(&call))
        .transpose()?;
    let database = optional_metadata(&root, OsStr::new("run.sqlite3"))?;
    if !same_optional_identity(database_before, database) {
        return Err("run store changed while opening snapshot".into());
    }
    if let Some(store) = &store {
        let mut query = LaneQuery {
            targets: Vec::new(),
            all: true,
            limit: 100,
            after: 0,
            newest_first: false,
            owner: None,
            unseen_after: None,
        };
        loop {
            if cancel.is_cancelled() {
                return Err("retention snapshot cancelled".into());
            }
            let page = store.lanes(&query, &call)?;
            for attempt in page.lanes {
                if cancel.is_cancelled() {
                    return Err("retention snapshot cancelled".into());
                }
                let request = if preview {
                    store.request_observed(attempt.attempt_id, &call)?
                } else {
                    store.request(attempt.attempt_id, &call)?
                };
                let task = &request.task;
                if let Some(writer) = &task.writer {
                    if cancel.is_cancelled() {
                        return Err("retention snapshot cancelled".into());
                    }
                    if !writer.worktree.is_absolute() {
                        return Err("unknown writer path".into());
                    }
                    let path = writer.worktree.clone();
                    match &attempt.state {
                        AttemptState::Terminal { finished_at, .. } => {
                            let newest = snapshot
                                .terminal_times
                                .entry(path.clone())
                                .or_insert(i64::MIN);
                            *newest = (*newest).max(finished_at.as_micros());
                            snapshot.states.entry(path).or_insert(true);
                        }
                        _ => *snapshot.states.entry(path).or_insert(true) = false,
                    }
                }
            }
            match page.next {
                Some(next) => query.after = next,
                None => break,
            }
        }
    } else {
        // No store and no run records means no submitted lanes. Any partial
        // store, retained records or missing child database is unknown.
        if root.metadata_at(OsStr::new("run.sqlite3"), false).is_ok() {
            return Err("unobservable run store".into());
        }
        match root.open_verified_directory(OsStr::new("attempts")) {
            Ok(runs) => match runs.entries()?.next() {
                Some(Ok(_)) => return Err("unindexed run records".into()),
                Some(Err(error)) => return Err(error.into()),
                None => {}
            },
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error.into()),
        }
    }
    snapshot.stores.push(StoreSnapshot {
        path: context.state_root.as_path().to_owned(),
        root,
        database,
        store,
        version,
    });
    Ok(())
}

/// Serialise the dip latch with the event. A recovered reading rearms it;
/// dry runs never change the latch or emit an event.
pub(crate) fn disk_alert(
    roots: &Roots,
    projects: &[provenant_core::ProjectId],
    floor: u64,
    dry_run: bool,
) -> Result<Vec<String>, Error> {
    let root = Directory::open_anchor(roots.state.as_path())?;
    let free = root
        .available_bytes()
        .map_err(|_| Error::GcObservation("cannot read available disk space"))?;
    let detail =
        format!("low_disk: {free} bytes available, threshold {floor} bytes; run `provenant gc`");
    if dry_run {
        return Ok(if free < floor {
            vec![detail]
        } else {
            Vec::new()
        });
    }
    match root.mkdir(OsStr::new("gc"), 0o700) {
        Ok(()) => {}
        Err(error) if error.is_exists() => {}
        Err(error) => return Err(error.into()),
    }
    let gc = root.open_verified_directory(OsStr::new("gc"))?;
    let clock = SystemClock;
    let cancel = CancelToken::new();
    let _lock = match gc.try_lock(OsStr::new("alert.lock"), LockMode::Exclusive) {
        Ok(lock) => lock,
        Err(provenant_os::fs::FsError::LockTimeout { .. }) => {
            return Ok(vec![
                "disk alert skipped: alert item busy; next pass retries".into(),
            ]);
        }
        Err(error) => return Err(error.into()),
    };
    let latch = OsStr::new("low-disk.json");
    let latched = match gc.metadata_at(latch, false) {
        Ok(_) => true,
        Err(error) if error.is_not_found() => false,
        Err(error) => return Err(error.into()),
    };
    if free >= floor {
        if latched {
            gc.unlink(latch)?;
            gc.sync()?;
        }
        return Ok(Vec::new());
    }
    if latched {
        return Ok(Vec::new());
    }
    if projects.is_empty() {
        return Ok(vec![detail]);
    }
    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(&roots.state, &request)
        .map_err(|_| Error::GcObservation("cannot open Fabric for disk alert"))?;
    for project in projects {
        let event = provenant_fabric_store::EventRecord {
            extra: Default::default(),
            header: provenant_records::RecordHeader::V1,
            project: *project,
            actor: None,
            kind: provenant_fabric_store::EventKind::Note,
            entity: Some("gc.low_disk".into()),
            detail: detail.clone(),
            at: clock.wall_now().map_err(|_| Error::Budget)?,
        };
        store
            .note(&event, None, &request)
            .map_err(|_| Error::GcObservation("cannot record Fabric disk alert"))?;
    }
    gc.atomic_write(latch, ".low-disk-", b"true\n", PublishMode::NoReplace)?;
    Ok(vec![detail])
}

/// A paused or pending graph whose work has already landed.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct StaleGraph {
    pub project: provenant_core::ProjectId,
    pub name: String,
    pub state: &'static str,
    pub age_seconds: u64,
    pub evidence: &'static str,
}

/// Names a stale-graph scan the sweep deadline cut short, so an unchecked
/// graph is never reported as clean.
pub(crate) const STALE_GRAPH_SCAN_CUT: &str = "stale graph scan stopped at the sweep deadline";

/// List old paused/pending graphs with local landed evidence. Every read is
/// best effort: an unreadable checkpoint or store yields a warning, never a
/// refusal to collect the rest of the machine. The scan observes `cancel`,
/// the sweep deadline, between graphs so it cannot outlive `--timeout`.
/// Spec: docs/specs/disk.md#bounded-sweeps
pub(crate) fn stale_graphs(
    roots: &Roots,
    projects: &[provenant_core::ProjectId],
    age_seconds: u64,
    now_micros: i64,
    clock: &dyn Clock,
    cancel: &CancelToken,
) -> (Vec<StaleGraph>, Vec<String>) {
    use provenant_core::{AttemptId, StateRoot};
    use provenant_fabric_runtime::graph::FileJournal;
    use provenant_fabric_store::{HostStore, Request as StoreRequest};
    use provenant_records::custody::{CustodyState, Subject, SubjectKind};
    use provenant_run::{Contributions, Request as RunRequest};

    let mut warnings = Vec::new();
    let mut found = Vec::new();
    let state: &StateRoot = &roots.state;
    let request = RunRequest { clock, cancel };
    let store_request = StoreRequest { clock, cancel };
    #[allow(clippy::disallowed_methods)] // Native read-only store open deadline.
    let ledger = HostStore::open_read_only(
        state,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
    .unwrap_or(None);
    let contributions = Contributions::open_read_only(state.as_path(), &request).unwrap_or(None);
    let cut = |project: &provenant_core::ProjectId| {
        format!("{project}: {STALE_GRAPH_SCAN_CUT}; graphs from here on were not checked")
    };

    'projects: for project in projects {
        if cancel.is_cancelled() {
            warnings.push(cut(project));
            break;
        }
        let ids = match FileJournal::graph_ids(state, *project) {
            Ok(ids) => ids,
            Err(error) => {
                warnings.push(format!("{project}: stale graph scan failed: {error}"));
                continue;
            }
        };
        for name in ids {
            if cancel.is_cancelled() {
                warnings.push(cut(project));
                break 'projects;
            }
            let Some(checkpoint) = FileJournal::read_status_checkpoint(state, *project, &name)
                .unwrap_or_else(|error| {
                    warnings.push(format!(
                        "{project}/{name}: stale graph checkpoint unreadable: {error}"
                    ));
                    None
                })
            else {
                continue;
            };
            let settled = checkpoint.nodes.iter().all(|node| node.state.settled());
            let state_name = if checkpoint.pause.is_some() {
                "paused"
            } else if settled {
                "complete"
            } else {
                "pending"
            };
            if state_name == "complete" {
                continue;
            }
            let changed = FileJournal::read_events(state, *project, &name)
                .unwrap_or_default()
                .last()
                .map(|event| event.timestamp_micros);
            let Some(changed) = changed else { continue };
            let observed_age_seconds =
                u64::try_from(now_micros.saturating_sub(changed).max(0) / 1_000_000)
                    .unwrap_or(u64::MAX);
            if observed_age_seconds < age_seconds {
                continue;
            }

            let branches: std::collections::BTreeSet<String> = checkpoint
                .nodes
                .iter()
                .flat_map(|node| {
                    node.attempts
                        .iter()
                        .chain(node.previous_attempts.iter())
                        .filter_map(|attempt| attempt.attempt_ref.as_deref())
                })
                .filter_map(|reference| AttemptId::parse(reference).ok())
                .filter_map(|attempt| {
                    contributions
                        .as_ref()
                        .and_then(|store| {
                            store.branch_for_attempt(*project, attempt, &request).ok()
                        })
                        .flatten()
                })
                .collect();
            let mut evidence = None;
            for branch in &branches {
                let merged = ledger.as_ref().and_then(|ledger| {
                    ledger
                        .custody_item(
                            *project,
                            &Subject::new(SubjectKind::Branch, branch),
                            &store_request,
                        )
                        .ok()
                        .flatten()
                });
                if merged.is_some_and(|item| {
                    matches!(
                        item.state,
                        CustodyState::Landed { .. } | CustodyState::Retired { .. }
                    )
                }) {
                    evidence = Some("branch merged");
                    break;
                }
                if contributions
                    .as_ref()
                    .and_then(|store| {
                        store
                            .branch_prs_closed(*project, branch, &request)
                            .ok()
                            .flatten()
                    })
                    .unwrap_or(false)
                {
                    evidence = Some("PR closed");
                    break;
                }
            }
            let Some(evidence) = evidence else { continue };
            found.push(StaleGraph {
                project: *project,
                name,
                state: state_name,
                age_seconds: observed_age_seconds,
                evidence,
            });
        }
    }
    (found, warnings)
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)] // The worktree driver includes this module without libtest.
    use super::*;

    #[allow(
        clippy::disallowed_methods,
        reason = "the regression runs itself with isolated credential environment"
    )]
    #[test]
    fn host_git_ref_update_hooks_do_not_inherit_github_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        const CHILD: &str = "PROVENANT_GC_HOOK_TOKEN_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir()?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "gc_support::tests::host_git_ref_update_hooks_do_not_inherit_github_tokens",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("GH_TOKEN", "fixture-host-token")
                .env("GITHUB_TOKEN", "fixture-actions-token")
                .env("HOME", home.path())
                .output()?;
            assert!(
                output.status.success(),
                "hook regression child failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        let temp = tempfile::tempdir()?;
        let home = PathBuf::from(std::env::var_os("HOME").ok_or("test HOME missing")?);
        std::fs::create_dir_all(&home)?;
        let repo = temp.path().join("repo");
        let remote = temp.path().join("remote.git");
        std::fs::create_dir_all(&repo)?;
        provenant_os::fixture::run_git(
            temp.path(),
            &[
                "init",
                "--bare",
                "-q",
                remote.to_str().ok_or("remote path is not UTF-8")?,
            ],
        )?;
        provenant_os::fixture::run_git(&repo, &["init", "-q", "-b", "main"])?;
        provenant_os::fixture::run_git(&repo, &["commit", "--allow-empty", "-qm", "base"])?;
        let hooks_dir = repo.join(".git/hooks");
        provenant_os::fixture::run_git(
            &repo,
            &[
                "config",
                "core.hooksPath",
                hooks_dir.to_str().ok_or("hooks path is not UTF-8")?,
            ],
        )?;
        provenant_os::fixture::run_git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                remote.to_str().ok_or("remote path is not UTF-8")?,
            ],
        )?;

        let hook = repo.join(".git/hooks/pre-push");
        std::fs::write(
            &hook,
            b"#!/bin/sh\nprintf '%s|%s\\n' \"${GH_TOKEN-}\" \"${GITHUB_TOKEN-}\" > hook-env.txt\n",
        )?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))?;

        let executor = provenant_os::exec::SystemExecutor::new(1)?;
        let result = host_git_with_stderr(
            &repo,
            &executor,
            &["push", "origin", "HEAD:refs/heads/main"],
            Duration::from_secs(10),
            true,
        )?;
        assert_eq!(result.termination, Termination::Exit(0));
        assert_eq!(std::fs::read(repo.join("hook-env.txt"))?, b"|\n");
        Ok(())
    }

    #[test]
    fn fetched_default_is_resolved_by_repo_facts() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let state = temp.path().join("state");
        let repo = temp.path().join("repo");
        let remote = temp.path().join("remote.git");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&state)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))?;
        std::fs::create_dir_all(&repo)?;
        provenant_os::fixture::run_git(
            temp.path(),
            &["init", "--bare", remote.to_str().ok_or("remote")?],
        )?;
        for args in [
            vec!["init", "-q"],
            vec!["commit", "--allow-empty", "-qm", "base"],
            vec!["remote", "add", "origin", remote.to_str().ok_or("remote")?],
            vec!["push", "origin", "HEAD:refs/heads/main"],
        ] {
            provenant_os::fixture::run_git(&repo, &args)?;
        }
        provenant_os::fixture::run_git(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
        let mut inputs = provenant_core::RootInputs::new(home.clone(), repo.clone());
        inputs.state_dir = Some(state);
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let result = provenant_confinement::worktrees::with_context(
            &roots,
            &home,
            &repo,
            &clock,
            &cancel,
            |context| Ok(fetch_default(context, &cancel)),
        )??
        .ok_or("missing upstream")?;
        assert_eq!(result.0, "refs/remotes/origin/main");
        let actual = provenant_os::fixture::run_git(&repo, &["rev-parse", "HEAD"])?;
        assert_eq!(
            result.1,
            GitOid::parse(std::str::from_utf8(&actual)?.trim())?
        );
        // The forge context reads the default from the remote's HEAD symref,
        // which the explicit-refspec fetch does not write on its own.
        let head =
            provenant_os::fixture::run_git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD"])?;
        assert_eq!(
            std::str::from_utf8(&head)?.trim(),
            "refs/remotes/origin/main"
        );
        Ok(())
    }

    /// Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
    #[test]
    fn a_gc_dry_run_uses_the_upstream_remote_and_protects_its_default()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let state = temp.path().join("state");
        let repo = temp.path().join("repo");
        let remote = temp.path().join("upstream.git");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&state)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))?;
        std::fs::create_dir_all(&repo)?;
        provenant_os::fixture::run_git(
            temp.path(),
            &["init", "--bare", remote.to_str().ok_or("remote")?],
        )?;
        for args in [
            vec!["init", "-q", "-b", "trunk"],
            vec!["commit", "--allow-empty", "-qm", "base"],
            vec![
                "remote",
                "add",
                "upstream",
                remote.to_str().ok_or("remote")?,
            ],
            vec!["push", "upstream", "HEAD:refs/heads/trunk"],
        ] {
            provenant_os::fixture::run_git(&repo, &args)?;
        }
        provenant_os::fixture::run_git(&remote, &["symbolic-ref", "HEAD", "refs/heads/trunk"])?;
        let mut inputs = provenant_core::RootInputs::new(home.clone(), repo.clone());
        inputs.state_dir = Some(state);
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let fetched = provenant_confinement::worktrees::with_context(
            &roots,
            &home,
            &repo,
            &clock,
            &cancel,
            |context| Ok(fetch_default(context, &cancel)),
        )??
        .ok_or("missing upstream")?;
        assert_eq!(fetched.0, "refs/remotes/upstream/trunk");
        let expected = provenant_os::fixture::run_git(&remote, &["rev-parse", "trunk"])?;
        assert_eq!(
            fetched.1,
            GitOid::parse(std::str::from_utf8(&expected)?.trim())?
        );
        Ok(())
    }

    #[test]
    fn no_remote_is_a_clean_absence_for_fetch_and_refresh() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let state = temp.path().join("state");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&state)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))?;
        std::fs::create_dir_all(&repo)?;
        provenant_os::fixture::run_git(&repo, &["init", "-q"])?;
        provenant_os::fixture::run_git(&repo, &["commit", "--allow-empty", "-qm", "base"])?;
        let mut inputs = provenant_core::RootInputs::new(home.clone(), repo.clone());
        inputs.state_dir = Some(state);
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let fetched = provenant_confinement::worktrees::with_context(
            &roots,
            &home,
            &repo,
            &clock,
            &cancel,
            |context| Ok(fetch_default(context, &cancel)),
        )??;
        assert!(fetched.is_none(), "{fetched:?}");
        provenant_confinement::worktrees::with_context(
            &roots,
            &home,
            &repo,
            &clock,
            &cancel,
            |context| Ok(refresh_writer_tracking_ref(context, "lane/test")),
        )??;
        Ok(())
    }

    #[test]
    fn ambiguous_remotes_stay_a_real_resolution_failure() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let state = temp.path().join("state");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&state)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))?;
        std::fs::create_dir_all(&repo)?;
        provenant_os::fixture::run_git(&repo, &["init", "-q"])?;
        provenant_os::fixture::run_git(&repo, &["commit", "--allow-empty", "-qm", "base"])?;
        for remote in ["alpha", "beta"] {
            provenant_os::fixture::run_git(
                &repo,
                &[
                    "remote",
                    "add",
                    remote,
                    &format!("https://example.invalid/{remote}.git"),
                ],
            )?;
        }
        let mut inputs = provenant_core::RootInputs::new(home.clone(), repo.clone());
        inputs.state_dir = Some(state);
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        let clock = SystemClock::new();
        let cancel = CancelToken::new();
        let fetched = provenant_confinement::worktrees::with_context(
            &roots,
            &home,
            &repo,
            &clock,
            &cancel,
            |context| Ok(fetch_default(context, &cancel)),
        )?;
        let error = fetched.expect_err("an ambiguous remote stays a refusal");
        // The typed cause reaches the caller: both remotes are named and the
        // repair points at the declaration, not a circular collection hint.
        // Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
        let message = error.local_message();
        assert!(message.contains("alpha"), "{message}");
        assert!(message.contains("beta"), "{message}");
        assert!(error.repair().contains("git.remote"), "{}", error.repair());
        Ok(())
    }

    #[test]
    fn writer_tracking_refresh_handles_remote_branch_absence_and_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        use provenant_os::exec::SystemExecutor;
        struct TestExecutor {
            inner: SystemExecutor,
            home: PathBuf,
        }
        impl Executor for TestExecutor {
            fn execute(
                &self,
                options: ExecOptions<'_>,
            ) -> Result<ExecOutcome, provenant_os::exec::ExecError> {
                let mut env = options.env.unwrap_or_default().to_vec();
                env.retain(|(key, _)| key != "HOME" && !key.to_string_lossy().starts_with("GIT_"));
                env.push(("HOME".into(), self.home.as_os_str().to_owned()));
                env.extend(provenant_os::fixture::fixture_git_settings());
                let mut adjusted = ExecOptions::new(options.argv, options.cwd, options.timeout);
                adjusted.env = Some(&env);
                adjusted.stdin = options.stdin;
                adjusted.stdout = options.stdout;
                adjusted.stderr = options.stderr;
                adjusted.stop_on_output_limit = options.stop_on_output_limit;
                self.inner.execute(adjusted)
            }
        }
        let temp = tempfile::tempdir()?;
        let executor = TestExecutor {
            inner: SystemExecutor::new(1)?,
            home: temp.path().into(),
        };
        let bare = temp.path().join("remote.git");
        let repo = temp.path().join("repo");
        let git = |cwd: &Path, args: &[&str]| -> Result<String, Box<dyn std::error::Error>> {
            let out = host_git_with_stderr(cwd, &executor, args, Duration::from_secs(10), false)?;
            if out.termination != Termination::Exit(0) {
                return Err(format!("git failed: {args:?}").into());
            }
            Ok(String::from_utf8(out.stdout.bytes)?.trim().to_owned())
        };
        git(
            temp.path(),
            &["init", "--bare", bare.to_str().ok_or("bare path")?],
        )?;
        git(temp.path(), &["init", repo.to_str().ok_or("repo path")?])?;
        git(&repo, &["commit", "--allow-empty", "-m", "test"])?;
        git(
            &repo,
            &[
                "push",
                bare.to_str().ok_or("bare path")?,
                "HEAD:refs/heads/other/secret",
            ],
        )?;
        refresh_branch(&repo, &executor, "origin", "lane/test")?;
        for invalid in ["a*b", "../x", "-x", "HEAD"] {
            assert!(
                refresh_branch(&repo, &executor, "origin", invalid).is_err(),
                "{invalid}"
            );
        }
        git(
            &repo,
            &["remote", "add", "origin", bare.to_str().ok_or("bare path")?],
        )?;
        git(&repo, &["push", "origin", "HEAD:refs/heads/lane/test"])?;
        let expected = git(&repo, &["rev-parse", "HEAD"])?;
        git(
            &repo,
            &["update-ref", "-d", "refs/remotes/origin/lane/test"],
        )?;
        refresh_branch(&repo, &executor, "origin", "lane/test")?;
        assert_eq!(
            git(&repo, &["rev-parse", "refs/remotes/origin/lane/test"])?,
            expected
        );
        let other = host_git_with_stderr(
            &repo,
            &executor,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                "refs/remotes/origin/other/secret",
            ],
            Duration::from_secs(10),
            false,
        )?;
        assert_ne!(other.termination, Termination::Exit(0));
        refresh_branch(&repo, &executor, "origin", "missing")?;
        git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                temp.path()
                    .join("absent.git")
                    .to_str()
                    .ok_or("absent path")?,
            ],
        )?;
        assert!(refresh_branch(&repo, &executor, "origin", "lane/test").is_err());
        Ok(())
    }

    #[test]
    fn settled_attempt_paths_excludes_a_non_terminal_attempt() {
        use provenant_core::AttemptId;
        let live = AttemptId::from_bytes([1; 16]);
        let settled = AttemptId::from_bytes([2; 16]);
        let paths =
            settled_attempt_paths(Path::new("/state"), [live, settled], |id| *id == settled);
        assert_eq!(
            paths,
            vec![Path::new("/state/attempts").join(settled.to_string())]
        );
    }

    #[test]
    fn terminal_age_must_be_newer_than_worktree_creation() {
        assert!(!terminal_after_worktree_creation(99, Some(100)));
        assert!(!terminal_after_worktree_creation(100, Some(100)));
        assert!(terminal_after_worktree_creation(101, Some(100)));
        assert!(!terminal_after_worktree_creation(101, None));
    }

    #[test]
    fn stale_snapshot_is_rescanned_once() {
        let snapshot = RefCell::new(Some(1));
        let failed = Cell::new(false);
        let rescans = Cell::new(0);
        refresh_if_stale(
            &snapshot,
            &failed,
            |_| false,
            || {
                rescans.set(rescans.get() + 1);
                Some(2)
            },
        );
        assert_eq!(*snapshot.borrow(), Some(2));
        assert_eq!(rescans.get(), 1);
        refresh_if_stale(
            &snapshot,
            &failed,
            |_| true,
            || {
                rescans.set(rescans.get() + 1);
                Some(3)
            },
        );
        assert_eq!(rescans.get(), 1);
    }

    #[test]
    fn failed_rescan_is_not_retried_during_the_sweep() {
        let snapshot = RefCell::new(Some(1));
        let failed = Cell::new(false);
        let rescans = Cell::new(0);
        for _ in 0..2 {
            refresh_if_stale(
                &snapshot,
                &failed,
                |_| false,
                || {
                    rescans.set(rescans.get() + 1);
                    None::<i32>
                },
            );
        }
        assert!(snapshot.borrow().is_none());
        assert!(failed.get());
        assert_eq!(rescans.get(), 1);
    }

    /// The stale-graph advisory shares the sweep deadline: a scan the deadline
    /// cut says so, and an uncut scan never claims a cut.
    /// Spec: docs/specs/disk.md#bounded-sweeps
    #[test]
    fn a_stale_graph_scan_names_a_deadline_cut_only_when_cut()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let mut inputs = provenant_core::RootInputs::new(base.join("home"), base.join("checkout"));
        inputs.state_dir = Some(base.join("state"));
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        provenant_os::fixture::private_state_dir(roots.state.as_path())?;
        let projects = [provenant_core::ProjectId::from_bytes([41; 16])];
        for cut in [false, true] {
            let cancel = CancelToken::new();
            if cut {
                cancel.cancel();
            }
            let (stale, warnings) = stale_graphs(&roots, &projects, 0, 0, &SystemClock, &cancel);
            assert!(stale.is_empty());
            assert_eq!(
                warnings
                    .iter()
                    .any(|warning| warning.contains(STALE_GRAPH_SCAN_CUT)),
                cut,
                "{warnings:?}"
            );
        }
        Ok(())
    }
}
