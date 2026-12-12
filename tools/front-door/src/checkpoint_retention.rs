//! Retention adapter for graph checkpoints and their derived files.
use provenant_config::ByteObservation;
use provenant_core::{Clock, ProjectId, StateRoot, SweepControl};
use provenant_os::fs::{Directory, DirectoryPosition};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

struct RunGraphReferences<'a> {
    store: Option<provenant_run::RunStore>,
    request: provenant_run::Request<'a>,
    unproven: bool,
}

impl<'a> RunGraphReferences<'a> {
    fn open(
        state: &StateRoot,
        project: ProjectId,
        cancel: &'a provenant_core::CancelToken,
        clock: &'a dyn Clock,
    ) -> Result<Self, String> {
        let request = provenant_run::Request { clock, cancel };
        let context = provenant_run::ExecutionContext {
            state_root: state.clone(),
            project_id: project,
            actor_id: provenant_core::ActorId::from_bytes([0; 16]),
            read_prompts: false,
        };
        let store = provenant_run::RunStore::open_disk_read_only(&context, &request)
            .map_err(|error| error.to_string())?;
        // Without a run database, retained attempt records are the only
        // evidence left; any of them withholds proof that no graph is used.
        let unproven = store.is_none() && has_unproven_attempt_records(state.as_path());
        Ok(Self {
            store,
            request,
            unproven,
        })
    }
}

fn has_unproven_attempt_records(state: &Path) -> bool {
    match std::fs::read_dir(state.join("attempts")) {
        Ok(mut entries) => entries.next().is_some(),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

impl provenant_fabric_runtime::graph::GraphAttemptReferenceProof for RunGraphReferences<'_> {
    fn validate_unresolved(&self) -> Result<(), String> {
        if let Some(store) = &self.store {
            // Audit unresolved index/record identities across projects once
            // per collection pass. Candidate lookups below remain fresh per
            // graph while locked, so liveness decisions are not cached.
            store
                .validate_unresolved_graph_references(&self.request)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn has_live_or_unresolved_attempt(&self, graph: &str) -> Result<bool, String> {
        if self.unproven {
            return Ok(true);
        }
        self.store.as_ref().map_or(Ok(false), |store| {
            store
                .graph_has_live_or_unresolved_attempt(graph, &self.request)
                .map_err(|error| error.to_string())
        })
    }
}

pub(crate) struct MeasureReport {
    pub observation: ByteObservation,
    pub interrupted_at: Option<PathBuf>,
    pub continuation: Option<String>,
}

impl Default for MeasureReport {
    fn default() -> Self {
        Self {
            observation: ByteObservation::Unknown,
            interrupted_at: None,
            continuation: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct CollectionReport {
    pub removed: usize,
    pub interrupted_at: Option<PathBuf>,
    pub continuation: Option<String>,
}

/// Measure graph journals and the pending index without following links.
/// Directory traversal checks the sweep budget before each entry and resumes
/// from an opaque native directory cookie.
pub(crate) fn measure(
    state: &StateRoot,
    projects: impl IntoIterator<Item = ProjectId>,
    control: &SweepControl<'_>,
) -> Result<MeasureReport, String> {
    let projects = projects.into_iter().collect::<Vec<_>>();
    let resume = MeasureCursor::parse(control.detail);
    let graph_root = state.as_path().join("fabric").join("graphs");
    let resume_project = control.start_at.and_then(|candidate| {
        projects
            .iter()
            .copied()
            .find(|project| candidate.starts_with(graph_root.join(project.to_string())))
    });
    if control.start_at.is_some() && resume_project.is_none() {
        return measure(
            state,
            projects,
            &SweepControl {
                start_at: None,
                detail: None,
                cancel: control.cancel.clone(),
                keep_going: control.keep_going,
            },
        );
    }

    let root = Directory::open_anchor(state.as_path()).map_err(|error| error.to_string())?;
    let Some(fabric) = open_optional(&root, OsStr::new("fabric"))? else {
        return Ok(MeasureReport {
            observation: ByteObservation::Measured { bytes: 0 },
            ..Default::default()
        });
    };
    let Some(graphs) = open_optional(&fabric, OsStr::new("graphs"))? else {
        return Ok(MeasureReport {
            observation: ByteObservation::Measured { bytes: 0 },
            ..Default::default()
        });
    };

    let mut report = MeasureReport::default();
    let mut bytes = resume.as_ref().map_or(0, |cursor| cursor.bytes);
    let mut active = resume_project.is_none();
    for project in projects.iter().copied() {
        let project_path = graphs.anchored_path().join(project.to_string());
        let directory = match open_optional(&graphs, OsStr::new(&project.to_string()))? {
            Some(directory) => directory,
            None => continue,
        };
        let is_resume_project = resume_project == Some(project);
        if !active && !is_resume_project {
            continue;
        }
        active = true;
        let resume_pending = is_resume_project
            && resume
                .as_ref()
                .is_some_and(|cursor| cursor.phase == "pending");
        let pending = if resume_pending {
            open_optional(&directory, OsStr::new("pending"))?
        } else {
            let cursor = if is_resume_project {
                resume.as_ref().filter(|cursor| cursor.phase == "graph")
            } else {
                None
            };
            match walk_directory(
                &directory,
                &project_path,
                "graph",
                cursor,
                control.start_at,
                bytes,
                control,
            )? {
                Walk::Complete(total) => {
                    bytes = total;
                    None
                }
                Walk::Interrupted(total, path, cursor) => {
                    stop_measure(&mut report, total, path, cursor);
                    return Ok(report);
                }
                Walk::Stale => {
                    return measure(
                        state,
                        projects,
                        &SweepControl {
                            start_at: None,
                            detail: None,
                            cancel: control.cancel.clone(),
                            keep_going: control.keep_going,
                        },
                    );
                }
            }
        };

        let pending = match pending {
            Some(directory) => Some(directory),
            None => open_optional(&directory, OsStr::new("pending"))?,
        };
        if let Some(pending) = pending {
            let cursor = if is_resume_project {
                resume.as_ref().filter(|cursor| cursor.phase == "pending")
            } else {
                None
            };
            let path = pending.anchored_path();
            match walk_directory(
                &pending,
                &path,
                "pending",
                cursor,
                control.start_at,
                bytes,
                control,
            )? {
                Walk::Complete(total) => bytes = total,
                Walk::Interrupted(total, path, cursor) => {
                    stop_measure(&mut report, total, path, cursor);
                    return Ok(report);
                }
                Walk::Stale => {
                    return measure(
                        state,
                        projects,
                        &SweepControl {
                            start_at: None,
                            detail: None,
                            cancel: control.cancel.clone(),
                            keep_going: control.keep_going,
                        },
                    );
                }
            }
        }
    }
    if !active && resume_project.is_some() {
        return measure(
            state,
            projects,
            &SweepControl {
                start_at: None,
                detail: None,
                cancel: control.cancel.clone(),
                keep_going: control.keep_going,
            },
        );
    }
    report.observation = ByteObservation::Measured { bytes };
    Ok(report)
}

enum Walk {
    Complete(u64),
    Interrupted(u64, PathBuf, MeasureCursor),
    Stale,
}

fn walk_directory(
    directory: &Directory,
    display_root: &Path,
    phase: &str,
    cursor: Option<&MeasureCursor>,
    start_at: Option<&Path>,
    mut bytes: u64,
    control: &SweepControl<'_>,
) -> Result<Walk, String> {
    if cursor.is_some_and(|cursor| !cursor.matches(directory, phase)) {
        return Ok(Walk::Stale);
    }
    let initial_metadata = directory.metadata().map_err(|error| error.to_string())?;
    let mut entries = directory.entries().map_err(|error| error.to_string())?;
    if let Some(cursor) = cursor
        && entries.seek(cursor.cookie).is_err()
    {
        return Ok(Walk::Stale);
    }
    let mut target = cursor.and(start_at);
    loop {
        let before = entries.position().map_err(|error| error.to_string())?;
        let Some(item) = entries.next() else { break };
        let item = item.map_err(|error| error.to_string())?;
        let path = display_root.join(&item);
        if let Some(expected) = target {
            if expected != path {
                if !control.should_continue() {
                    return Ok(Walk::Interrupted(
                        bytes,
                        path,
                        MeasureCursor::new(phase, directory, before, bytes),
                    ));
                }
                continue;
            }
            target = None;
        }
        if !control.should_continue() {
            return Ok(Walk::Interrupted(
                bytes,
                path,
                MeasureCursor::new(phase, directory, before, bytes),
            ));
        }
        bytes = bytes.saturating_add(
            directory
                .metadata_at(&item, false)
                .map_err(|error| error.to_string())?
                .allocated,
        );
    }
    if target.is_some() {
        return Ok(Walk::Stale);
    }
    let final_metadata = directory.metadata().map_err(|error| error.to_string())?;
    if initial_metadata.device != final_metadata.device
        || initial_metadata.inode != final_metadata.inode
        || initial_metadata.modified_ns != final_metadata.modified_ns
    {
        return Ok(Walk::Stale);
    }
    Ok(Walk::Complete(bytes))
}

/// Collect aged terminal checkpoints through the graph journal owner.
pub(crate) fn collect(
    state: &StateRoot,
    projects: impl IntoIterator<Item = ProjectId>,
    retention_days: u64,
    dry_run: bool,
    clock: &dyn Clock,
    control: &SweepControl<'_>,
) -> Result<CollectionReport, String> {
    let mut report = CollectionReport::default();
    if dry_run {
        return Ok(report);
    }
    let projects = projects.into_iter().collect::<Vec<_>>();
    let before_ns = i128::from(
        clock
            .wall_now()
            .map_err(|error| error.to_string())?
            .as_micros(),
    ) * 1_000
        - i128::from(retention_days) * 86_400 * 1_000_000_000;
    let graph_root = state.as_path().join("fabric").join("graphs");
    let resume_project = control.start_at.and_then(|candidate| {
        projects
            .iter()
            .copied()
            .find(|project| candidate.starts_with(graph_root.join(project.to_string())))
    });
    let mut active = resume_project.is_none();
    // The root path and project set are already owned by the sweep driver.
    // The journal collector receives the shared cancellation token; it returns
    // at each project's boundary so the driver can persist the exact item.
    for project in projects {
        if !active && resume_project != Some(project) {
            continue;
        }
        active = true;
        if !control.should_continue() {
            report.interrupted_at = Some(graph_root.join(project.to_string()));
            report.continuation = Some("graph-collect-v1|project".into());
            return Ok(report);
        }
        let project_path = graph_root.join(project.to_string());
        let project_control = SweepControl {
            start_at: control
                .start_at
                .filter(|candidate| candidate.starts_with(&project_path)),
            detail: control
                .start_at
                .filter(|candidate| candidate.starts_with(&project_path))
                .and(control.detail),
            cancel: control.cancel.clone(),
            keep_going: control.keep_going,
        };
        let references = RunGraphReferences::open(state, project, &control.cancel, clock)?;
        let collected = provenant_fabric_runtime::graph::FileJournal::collect_terminal(
            state,
            project,
            before_ns,
            &references,
            &project_control,
            clock,
        )
        .map_err(|error| error.to_string())?;
        report.removed = report.removed.saturating_add(collected.removed);
        if collected.interrupted_at.is_some() {
            report.interrupted_at = collected.interrupted_at;
            report.continuation = collected.continuation;
            return Ok(report);
        }
    }
    Ok(report)
}

fn stop_measure(report: &mut MeasureReport, bytes: u64, path: PathBuf, cursor: MeasureCursor) {
    report.observation = ByteObservation::Partial { bytes };
    report.interrupted_at = Some(path);
    report.continuation = Some(cursor.encode());
}

struct MeasureCursor {
    phase: String,
    device: u64,
    inode: u64,
    modified_ns: i128,
    cookie: DirectoryPosition,
    bytes: u64,
}

impl MeasureCursor {
    fn new(phase: &str, directory: &Directory, cookie: DirectoryPosition, bytes: u64) -> Self {
        let metadata = directory.metadata().ok();
        Self {
            phase: phase.into(),
            device: metadata.map_or(0, |metadata| metadata.device),
            inode: metadata.map_or(0, |metadata| metadata.inode),
            modified_ns: metadata.map_or(0, |metadata| metadata.modified_ns),
            cookie,
            bytes,
        }
    }
    fn matches(&self, directory: &Directory, phase: &str) -> bool {
        self.phase == phase
            && directory.metadata().is_ok_and(|metadata| {
                metadata.device == self.device
                    && metadata.inode == self.inode
                    && metadata.modified_ns == self.modified_ns
            })
    }
    fn encode(&self) -> String {
        format!(
            "graph-measure-v1|{}|{}|{}|{}|{}|{}|{}",
            self.phase,
            self.device,
            self.inode,
            self.modified_ns,
            self.cookie.block,
            self.cookie.offset,
            self.bytes
        )
    }
    fn parse(value: Option<&str>) -> Option<Self> {
        let mut fields = value?.split('|');
        if fields.next()? != "graph-measure-v1" {
            return None;
        }
        Some(Self {
            phase: fields.next()?.into(),
            device: fields.next()?.parse().ok()?,
            inode: fields.next()?.parse().ok()?,
            modified_ns: fields.next()?.parse().ok()?,
            cookie: DirectoryPosition {
                block: fields.next()?.parse().ok()?,
                offset: fields.next()?.parse().ok()?,
            },
            bytes: fields.next()?.parse().ok()?,
        })
    }
}

fn open_optional(parent: &Directory, name: &OsStr) -> Result<Option<Directory>, String> {
    match parent.open_verified_directory(name) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
#[allow(unused_imports)] // The worktree driver includes the library without a test harness.
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;

    fn fixture_state() -> (tempfile::TempDir, StateRoot) {
        let temporary = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temporary.path()).unwrap();
        let inputs = provenant_test_support::root_inputs(&base).unwrap();
        let root = StateRoot::resolve(&inputs, &provenant_os::fs::SystemPathResolver).unwrap();
        std::fs::create_dir_all(root.as_path()).unwrap();
        std::fs::set_permissions(root.as_path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        (temporary, root)
    }

    fn old_checkpoint(root: &StateRoot, project: ProjectId, graph: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let directory = root
            .as_path()
            .join("fabric/graphs")
            .join(project.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.join(format!("graph-{graph}.json"));
        std::fs::write(&path, b"not a checkpoint").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        path
    }

    fn seed_run_attempt(
        root: &StateRoot,
        project: ProjectId,
        graph: &str,
        seed: u8,
        clock: &dyn Clock,
        cancel: &provenant_core::CancelToken,
    ) -> provenant_run::AttemptRecord {
        use provenant_core::{ActorId, AttemptId, OperationId, WallTime};
        let context = provenant_run::ExecutionContext {
            state_root: root.clone(),
            project_id: project,
            actor_id: ActorId::from_bytes([0; 16]),
            read_prompts: false,
        };
        let request = provenant_run::Request { clock, cancel };
        let store = provenant_run::RunStore::open(&context, &request).unwrap();
        let prompt = "graph retention proof";
        store
            .create(
                &provenant_run::PreparedRun {
                    attempt_id: AttemptId::from_bytes([seed; 16]),
                    operation_id: OperationId::parse(&format!("graph-retention-{seed}")).unwrap(),
                    created_at: WallTime::from_micros(i64::from(seed) + 1).unwrap(),
                    prompt: prompt.into(),
                    request: serde_json::from_value(serde_json::json!({
                        "schema_version": 1,
                        "parent": null,
                        "task": {
                            "context": {"graph_id": graph, "node_id": "node", "attempt": 1},
                            "prompt_digest": provenant_records::CanonicalV1::file_digest(prompt.as_bytes()),
                            "route": {"kind": "model", "provider": "fixture", "model": "fixture/model"},
                            "authority_digest": provenant_core::Digest::from_bytes([seed; 32]),
                            "provider_timeout_seconds": 20,
                            "delivery_id": null
                        }
                    })).unwrap(),
                },
                &request,
            )
            .unwrap()
    }

    fn make_custody_pending(
        root: &StateRoot,
        mut record: provenant_run::AttemptRecord,
        clock: &dyn Clock,
    ) {
        let reason = "terminal custody remains pending";
        record.state = provenant_run::AttemptState::Terminal {
            extra: Default::default(),
            cause: None,
            terminal_note: None,
            stop: None,
            outcome: provenant_run::Outcome::Lost,
            exit_code: None,
            finished_at: clock.wall_now().unwrap(),
            reason: Some(reason.into()),
        };
        record.terminal_basis = Some(provenant_run::TerminalBasis::Lost {
            reason: reason.into(),
        });
        record.custody_pending = Some(true);
        let bytes = provenant_records::CanonicalV1::bytes(&record)
            .unwrap()
            .as_bytes()
            .to_vec();
        let database = rusqlite::Connection::open(root.as_path().join("run.sqlite3")).unwrap();
        database
            .execute(
                "UPDATE attempts SET terminal=1,record=?1 WHERE id=?2",
                rusqlite::params![bytes, record.attempt_id.to_string()],
            )
            .unwrap();
    }

    fn collect_fixture_graph(
        root: &StateRoot,
        project: ProjectId,
        references: &dyn provenant_fabric_runtime::graph::GraphAttemptReferenceProof,
        clock: &dyn Clock,
        cancel: &provenant_core::CancelToken,
    ) -> provenant_fabric_runtime::graph::GraphCollectionReport {
        provenant_fabric_runtime::graph::FileJournal::collect_terminal(
            root,
            project,
            i128::MAX,
            references,
            &SweepControl {
                cancel: cancel.clone(),
                ..Default::default()
            },
            clock,
        )
        .unwrap()
    }

    #[test]
    fn unreadable_attempt_inventory_withholds_the_absence_proof() {
        let temporary = tempfile::tempdir().unwrap();
        assert!(!has_unproven_attempt_records(temporary.path()));
        std::fs::write(temporary.path().join("attempts"), b"not a directory").unwrap();
        assert!(has_unproven_attempt_records(temporary.path()));
    }

    #[test]
    fn run_store_proof_retains_live_and_custody_pending_graphs() {
        let project = ProjectId::from_bytes([31; 16]);
        for (seed, graph, custody_pending) in
            [(31, "g-live", false), (32, "g-custody-pending", true)]
        {
            let (_temporary, root) = fixture_state();
            let checkpoint = old_checkpoint(&root, project, graph);
            let clock = provenant_os::clock::SystemClock::new();
            let cancel = provenant_core::CancelToken::new();
            let record = seed_run_attempt(&root, project, graph, seed, &clock, &cancel);
            if custody_pending {
                make_custody_pending(&root, record, &clock);
            }
            let references = RunGraphReferences::open(&root, project, &cancel, &clock).unwrap();
            let report = collect_fixture_graph(&root, project, &references, &clock, &cancel);
            assert_eq!(report.removed, 0, "{graph}");
            assert!(checkpoint.exists(), "{graph} must remain referenced");
        }
    }

    #[test]
    fn run_store_missing_with_attempt_records_keeps_graph_unproven() {
        let (_temporary, root) = fixture_state();
        let project = ProjectId::from_bytes([33; 16]);
        let checkpoint = old_checkpoint(&root, project, "g-unproven");
        std::fs::create_dir_all(
            root.as_path()
                .join("attempts/0123456789abcdef0123456789abcdef"),
        )
        .unwrap();
        let clock = provenant_os::clock::SystemClock::new();
        let cancel = provenant_core::CancelToken::new();
        let references = RunGraphReferences::open(&root, project, &cancel, &clock).unwrap();
        let report = collect_fixture_graph(&root, project, &references, &clock, &cancel);
        assert_eq!(report.removed, 0);
        assert!(checkpoint.exists(), "an unproven attempt keeps the graph");
    }

    #[test]
    fn run_store_proof_refuses_a_mismatched_attempt_index() {
        let (_temporary, root) = fixture_state();
        let project = ProjectId::from_bytes([34; 16]);
        let checkpoint = old_checkpoint(&root, project, "g-indexed");
        let clock = provenant_os::clock::SystemClock::new();
        let cancel = provenant_core::CancelToken::new();
        let record = seed_run_attempt(&root, project, "g-indexed", 34, &clock, &cancel);
        let database = rusqlite::Connection::open(root.as_path().join("run.sqlite3")).unwrap();
        database
            .execute(
                "UPDATE attempts SET graph=?1 WHERE id=?2",
                rusqlite::params!["g-other", record.attempt_id.to_string()],
            )
            .unwrap();
        drop(database);
        let references = RunGraphReferences::open(&root, project, &cancel, &clock).unwrap();
        let error = provenant_fabric_runtime::graph::FileJournal::collect_terminal(
            &root,
            project,
            i128::MAX,
            &references,
            &SweepControl {
                cancel: cancel.clone(),
                ..Default::default()
            },
            &clock,
        )
        .err()
        .expect("a mismatched index cannot prove graph collection safe");
        assert!(
            error.to_string().contains("attempt index identity"),
            "{error}"
        );
        assert!(checkpoint.exists(), "the referenced graph remains");
    }

    #[test]
    fn measurement_walk_resumes_at_the_unread_entry() {
        let temporary = tempfile::tempdir().unwrap();
        for (name, contents) in [
            ("a", b"first".as_slice()),
            ("b", b"second"),
            ("c", b"third"),
        ] {
            std::fs::write(temporary.path().join(name), contents).unwrap();
        }
        let directory = Directory::open_anchor(temporary.path()).unwrap();
        let expected = directory
            .entries()
            .unwrap()
            .map(|entry| {
                directory
                    .metadata_at(&entry.unwrap(), false)
                    .unwrap()
                    .allocated
            })
            .sum::<u64>();
        let checks = Cell::new(0usize);
        let keep_going = || {
            let count = checks.get() + 1;
            checks.set(count);
            count <= 1
        };
        let stopped = walk_directory(
            &directory,
            temporary.path(),
            "graph",
            None,
            None,
            0,
            &SweepControl {
                keep_going: Some(&keep_going),
                ..Default::default()
            },
        )
        .unwrap();
        let Walk::Interrupted(partial, candidate, cursor) = stopped else {
            panic!("walk did not yield")
        };
        assert!(partial > 0);
        let detail = cursor.encode();
        let cursor = MeasureCursor::parse(Some(&detail)).unwrap();
        let resumed = walk_directory(
            &directory,
            temporary.path(),
            "graph",
            Some(&cursor),
            Some(&candidate),
            partial,
            &SweepControl::default(),
        )
        .unwrap();
        assert!(matches!(resumed, Walk::Complete(bytes) if bytes == expected));
    }
}
