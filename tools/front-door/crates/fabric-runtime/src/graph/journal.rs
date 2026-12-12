use super::*;

mod migration;
mod names;
mod observations;
mod status_summary;
#[cfg(test)]
pub(super) use migration::migrate_checkpoint_bytes;
pub use migration::{GRAPH_STORE_CUTOVER_ID, migrate, migrate_store, preflight_store};
pub use status_summary::StatusSummary;
mod guidance;
pub use guidance::{
    UnreadableCheckpointNotice, unreadable_graph_explanation, unreadable_graph_guidance,
};

/// Stored execution/checkpoint contract; older duplicate-pin records are rejected.
/// Version 4 typed progress warnings and renamed sealed settings; the pure
/// transform lives in [`migrate`] and runs once under the store's lock.
pub const GRAPH_STORE_SCHEMA_VERSION: u64 = 5;
pub(super) const CHECKPOINT_SCHEMA_VERSION: u64 = GRAPH_STORE_SCHEMA_VERSION;

/// Digest of a validated plan. Writers and readers share the domain and version.
pub(super) fn plan_digest(plan: &PlannedGraph) -> Result<provenant_core::Digest, CanonicalError> {
    CanonicalV1::record_digest("fabric-graph-plan", 1, plan)
}

/// Plan identity for a persisted document, without normalising its stored text.
pub fn graph_plan_digest(document: &GraphDocument) -> Result<provenant_core::Digest, JournalError> {
    let (plan, _) = validate_replay_plan(document, &replay_limits())
        .map_err(|_| JournalError::InvalidTopology)?;
    Ok(plan_digest(&plan)?)
}

/// Digest of the complete inline checkpoint and its bound execution.
/// Envelope extensions and prompt-store references are outside this payload.
pub fn checkpoint_digest(
    checkpoint: &GraphCheckpoint,
    execution: &GraphExecution,
) -> Result<provenant_core::Digest, CanonicalError> {
    CanonicalV1::record_digest("fabric-graph-checkpoint", 2, &(checkpoint, execution))
}

#[path = "events.rs"]
pub(super) mod events;
pub use events::{GraphEvent, GraphEventKind};

#[cfg(test)]
thread_local! { pub(super) static CHECKPOINT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
thread_local! { pub(super) static CHECKPOINT_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(feature = "fixture")]
thread_local! { static READ_GRAPH_IDS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) }; }

/// Take the graph IDs read by this thread since the last call.
#[cfg(feature = "fixture")]
pub fn take_checkpoint_read_ids() -> Vec<String> {
    READ_GRAPH_IDS.with(|ids| std::mem::take(&mut *ids.borrow_mut()))
}

/// A fixture-only capture of matching checkpoint reads across tick worker threads.
#[cfg(feature = "fixture")]
static SHARED_READ_CAPTURE: std::sync::Mutex<Option<(String, Vec<String>)>> =
    std::sync::Mutex::new(None);

#[cfg(feature = "fixture")]
pub fn capture_checkpoint_reads(prefix: &str) {
    if let Ok(mut capture) = SHARED_READ_CAPTURE.lock() {
        *capture = Some((prefix.to_owned(), Vec::new()));
    }
}

#[cfg(feature = "fixture")]
pub fn finish_checkpoint_read_capture() -> Vec<String> {
    SHARED_READ_CAPTURE
        .lock()
        .ok()
        .and_then(|mut capture| capture.take().map(|(_, ids)| ids))
        .unwrap_or_default()
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CrashPoint {
    PeerOrigin,
    PendingMarker,
    TerminalCheckpoint,
    SentinelBefore,
    SentinelAfter,
}
#[cfg(test)]
thread_local! { pub(super) static CRASH_POINT: std::cell::Cell<Option<CrashPoint>> = const { std::cell::Cell::new(None) }; }
#[cfg(test)]
fn inject_crash(point: CrashPoint) {
    CRASH_POINT.with(|current| {
        if current.get() == Some(point) {
            current.set(None);
            std::panic::panic_any("injected journal interruption");
        }
    });
}

#[derive(Debug, Error)]
pub enum JournalError {
    #[error("graph {graph_id}: {source}")]
    Graph {
        graph_id: String,
        #[source]
        source: Box<JournalError>,
    },
    #[error("invalid graph id for checkpoint path")]
    InvalidGraphId,
    #[error("journal was opened for a different graph")]
    GraphMismatch,
    #[error("graph name is reserved by a retained or incomplete generation")]
    NameReserved,
    #[error("graph checkpoint exceeds its byte limit")]
    TooLarge,
    #[error("checkpoint is visible but directory durability is unconfirmed")]
    DurabilityUnconfirmed(#[source] FsError),
    #[error(transparent)]
    Filesystem(#[from] FsError),
    #[error(transparent)]
    Canonical(#[from] CanonicalError),
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error("checkpoint file read failed")]
    Io(#[from] std::io::Error),
    #[error("run-store graph reference proof unavailable: {detail}")]
    RunStoreReferenceProof { detail: String },
    #[error("unsupported graph checkpoint envelope")]
    BadEnvelope,
    #[error("graph checkpoint digest does not match its contents")]
    BadDigest,
    #[error("graph checkpoint topology is incomplete or invalid")]
    InvalidTopology,
    #[error("graph checkpoint holds a node kind this release retired")]
    RetiredNodeKind,
}

impl JournalError {
    /// Whether the checkpoint cannot be interpreted by this release.
    pub fn is_unreadable(&self) -> bool {
        if let Self::Graph { source, .. } = self {
            return source.is_unreadable();
        }
        matches!(
            self,
            Self::Decode(_)
                | Self::BadEnvelope
                | Self::BadDigest
                | Self::Canonical(_)
                | Self::InvalidTopology
                | Self::RetiredNodeKind
        )
    }

    fn for_graph(self, graph_id: &str) -> Self {
        if matches!(self, Self::Graph { .. }) {
            self
        } else {
            Self::Graph {
                graph_id: graph_id.to_owned(),
                source: Box::new(self),
            }
        }
    }

    /// The underlying error, for typed recovery without discarding context.
    pub fn root_cause(&self) -> &Self {
        match self {
            Self::Graph { source, .. } => source.as_ref().root_cause(),
            other => other,
        }
    }

    pub fn is_lock_timeout(&self) -> bool {
        matches!(
            self.root_cause(),
            Self::Filesystem(FsError::LockTimeout { .. })
        )
    }

    /// Stable identifier independent of the displayed explanation.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Graph { source, .. } => source.code(),
            Self::InvalidGraphId => "invalid_graph_id",
            Self::GraphMismatch => "graph_mismatch",
            Self::NameReserved => "name_reserved",
            Self::TooLarge => "too_large",
            Self::DurabilityUnconfirmed(_) => "durability_unconfirmed",
            Self::Filesystem(_) => "filesystem",
            Self::Canonical(_) => "canonical",
            Self::Decode(_) => "decode",
            Self::Io(_) => "io",
            Self::RunStoreReferenceProof { .. } => "run_store_reference_proof",
            Self::BadEnvelope => "bad_envelope",
            Self::BadDigest => "bad_digest",
            Self::InvalidTopology => "invalid_topology",
            Self::RetiredNodeKind => "retired_node_kind",
        }
    }
}

/// Safe, atomic checkpoint file journal. The held owner lock fences concurrent
/// graph writers; all filesystem access after open is descriptor-relative.
pub struct FileJournal {
    /// Envelope extensions sit outside the checkpoint digest.
    pub(super) extra: provenant_records::ExtraFields,
    pub(super) graph_id: String,
    pub(super) directory: Directory,
    pub(super) execution: Option<GraphExecution>,
    pub(super) _lock: LockGuard,
}

/// Result of one budgeted graph checkpoint collection pass.
#[derive(Default)]
pub struct GraphCollectionReport {
    pub removed: usize,
    pub interrupted_at: Option<std::path::PathBuf>,
    pub continuation: Option<String>,
}

struct GraphAttemptReferences<'a> {
    store: Option<provenant_run::RunStore>,
    request: provenant_run::Request<'a>,
    unproven: bool,
}

impl<'a> GraphAttemptReferences<'a> {
    fn open(
        root: &StateRoot,
        project: ProjectId,
        cancel: &'a provenant_core::CancelToken,
        clock: &'a dyn Clock,
    ) -> Result<Self, JournalError> {
        let request = provenant_run::Request { clock, cancel };
        let context = provenant_run::ExecutionContext {
            state_root: root.clone(),
            project_id: project,
            actor_id: provenant_core::ActorId::from_bytes([0; 16]),
            read_prompts: false,
        };
        let store = provenant_run::RunStore::open_disk_read_only(&context, &request)
            .map_err(run_reference_error)?;
        if let Some(store) = &store {
            // Audit unresolved index/record identities across projects once
            // per collection pass. Candidate lookups below remain fresh per
            // graph while locked, so this does not cache liveness decisions.
            store
                .validate_unresolved_graph_references(&request)
                .map_err(run_reference_error)?;
        }
        // Without a run database, retained attempt records are the only
        // evidence left; any of them withholds the proof that nothing refers
        // to a graph, so collection keeps every graph.
        let unproven = store.is_none()
            && std::fs::read_dir(root.as_path().join("attempts"))
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false);
        Ok(Self {
            store,
            request,
            unproven,
        })
    }

    fn has_live_or_unresolved_attempt(&self, graph: &str) -> Result<bool, JournalError> {
        if self.unproven {
            return Ok(true);
        }
        self.store.as_ref().map_or(Ok(false), |store| {
            store
                .graph_has_live_or_unresolved_attempt(graph, &self.request)
                .map_err(run_reference_error)
        })
    }
}

fn run_reference_error(error: impl std::fmt::Display) -> JournalError {
    JournalError::RunStoreReferenceProof {
        detail: error.to_string(),
    }
}

/// Peer graphs remain referenced by an origin on another host. The retained
/// origin binding identifies that relationship, but does not prove that the
/// origin has released it. The peer protocol has no durable release receipt,
/// so preserve identified peer graphs until that proof exists. The `peer-`
/// graph-name prefix used for peer graphs survives an interrupted cleanup
/// that removed the sidecar first.
fn peer_origin_unreleased(directory: &Directory, graph_id: &str) -> Result<bool, JournalError> {
    if graph_id.starts_with("peer-") {
        return Ok(true);
    }
    match directory.open_read(OsStr::new(&format!("peer-origin-{graph_id}.json"))) {
        Ok(_) => Ok(true),
        Err(error) if error.is_not_found() => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct GraphDirectoryStamp {
    device: u64,
    inode: u64,
    modified_ns: i128,
}

impl GraphDirectoryStamp {
    fn read(directory: &Directory) -> Self {
        directory.metadata().map_or_else(
            |_| Self::default(),
            |metadata| Self {
                device: metadata.device,
                inode: metadata.inode,
                modified_ns: metadata.modified_ns,
            },
        )
    }

    fn matches(self, directory: &Directory) -> bool {
        self == Self::read(directory) && self.device != 0 && self.inode != 0
    }
}

struct GraphCollectionCursor {
    phase: String,
    id: Option<String>,
    cookie: provenant_os::fs::DirectoryPosition,
    nested: provenant_os::fs::DirectoryPosition,
    directory: GraphDirectoryStamp,
    nested_directory: GraphDirectoryStamp,
}

impl GraphCollectionCursor {
    fn checkpoints(cookie: provenant_os::fs::DirectoryPosition, directory: &Directory) -> Self {
        Self {
            phase: "checkpoints".into(),
            id: None,
            cookie,
            nested: Default::default(),
            directory: GraphDirectoryStamp::read(directory),
            nested_directory: GraphDirectoryStamp::default(),
        }
    }
    fn cleanup(
        id: &str,
        cookie: provenant_os::fs::DirectoryPosition,
        directory: &Directory,
    ) -> Self {
        Self {
            phase: "cleanup".into(),
            id: Some(id.into()),
            cookie,
            nested: Default::default(),
            directory: GraphDirectoryStamp::read(directory),
            nested_directory: GraphDirectoryStamp::default(),
        }
    }
    fn orphan_cleanup(
        id: &str,
        cookie: provenant_os::fs::DirectoryPosition,
        pending: bool,
        directory: &Directory,
    ) -> Self {
        Self {
            phase: if pending {
                "pending-cleanup".into()
            } else {
                "orphan-cleanup".into()
            },
            id: Some(id.into()),
            cookie,
            nested: Default::default(),
            directory: GraphDirectoryStamp::read(directory),
            nested_directory: GraphDirectoryStamp::default(),
        }
    }
    fn orphans(cookie: provenant_os::fs::DirectoryPosition, directory: &Directory) -> Self {
        Self {
            phase: "orphans".into(),
            id: None,
            cookie,
            nested: Default::default(),
            directory: GraphDirectoryStamp::read(directory),
            nested_directory: GraphDirectoryStamp::default(),
        }
    }
    fn pending(cookie: provenant_os::fs::DirectoryPosition, directory: &Directory) -> Self {
        Self {
            phase: "pending".into(),
            id: None,
            cookie,
            nested: Default::default(),
            directory: GraphDirectoryStamp::read(directory),
            nested_directory: GraphDirectoryStamp::default(),
        }
    }
    fn retired(cookie: provenant_os::fs::DirectoryPosition, stamp: GraphDirectoryStamp) -> Self {
        Self {
            phase: "retired".into(),
            id: None,
            cookie,
            nested: Default::default(),
            directory: stamp,
            nested_directory: GraphDirectoryStamp::default(),
        }
    }
    fn nested(
        phase: &str,
        id: &str,
        cookie: provenant_os::fs::DirectoryPosition,
        nested: provenant_os::fs::DirectoryPosition,
        directory: &Directory,
        nested_directory: GraphDirectoryStamp,
    ) -> Self {
        Self {
            phase: phase.into(),
            id: Some(id.into()),
            cookie,
            nested,
            directory: GraphDirectoryStamp::read(directory),
            nested_directory,
        }
    }
    fn encode(&self) -> String {
        format!(
            "graph-collection-v1|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.phase,
            self.id.as_deref().unwrap_or("-"),
            self.cookie.block,
            self.cookie.offset,
            self.nested.block,
            self.nested.offset,
            self.directory.device,
            self.directory.inode,
            self.directory.modified_ns,
            self.nested_directory.device,
            self.nested_directory.inode,
            self.nested_directory.modified_ns,
        )
    }
    fn parse(value: Option<&str>) -> Option<Self> {
        let mut fields = value?.split('|');
        if fields.next()? != "graph-collection-v1" {
            return None;
        }
        let phase = fields.next()?.to_owned();
        if !matches!(
            phase.as_str(),
            "checkpoints"
                | "cleanup"
                | "orphans"
                | "pending"
                | "orphan-cleanup"
                | "pending-cleanup"
                | "checkpoint-scratch"
                | "checkpoint-prompts"
                | "orphan-prompts"
                | "pending-prompts"
                | "retired"
        ) {
            return None;
        }
        let id = match fields.next()? {
            "-" => None,
            id => Some(id.to_owned()),
        };
        let block = fields.next()?.parse().ok()?;
        let offset = fields.next()?.parse().ok()?;
        let nested_block = fields.next()?.parse().ok()?;
        let nested_offset = fields.next()?.parse().ok()?;
        let directory = GraphDirectoryStamp {
            device: fields.next()?.parse().ok()?,
            inode: fields.next()?.parse().ok()?,
            modified_ns: fields.next()?.parse().ok()?,
        };
        let nested_directory = GraphDirectoryStamp {
            device: fields.next()?.parse().ok()?,
            inode: fields.next()?.parse().ok()?,
            modified_ns: fields.next()?.parse().ok()?,
        };
        if fields.next().is_some() {
            return None;
        }
        Some(Self {
            phase,
            id,
            cookie: provenant_os::fs::DirectoryPosition { block, offset },
            nested: provenant_os::fs::DirectoryPosition {
                block: nested_block,
                offset: nested_offset,
            },
            directory,
            nested_directory,
        })
    }
}

fn interrupt_graph_collection(
    report: &mut GraphCollectionReport,
    path: std::path::PathBuf,
    cursor: GraphCollectionCursor,
) {
    report.interrupted_at = Some(path);
    report.continuation = Some(cursor.encode());
}

/// One graph or node cancellation scope and its optional reason.
#[derive(Clone, Copy, Debug)]
pub struct CancellationTarget<'a> {
    pub graph_id: &'a str,
    pub node: Option<&'a str>,
    pub reason: Option<&'a str>,
}

impl FileJournal {
    /// Resolve owner-managed observation paths without creating graph state.
    /// The event log is pre-commit; the checkpoint path signals the following
    /// authoritative publication, and the sidecar changes displayed status.
    pub fn observation_paths(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Vec<std::path::PathBuf>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let directory = graph_directory(root, project)?;
            let path = directory.current_path()?;
            Ok(vec![
                path.join(events::name(graph_id)),
                path.join(checkpoint_file_name(graph_id)),
                path.join(advance_note_name(graph_id)),
            ])
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Persist cancellation without waiting for the graph's journal lock.
    pub fn request_cancellation(
        root: &StateRoot,
        project: ProjectId,
        target: CancellationTarget<'_>,
        budget: WaitBudget,
        cancel: &CancelToken,
        clock: &dyn Clock,
    ) -> Result<String, JournalError> {
        let error_graph_id = target.graph_id.to_owned();
        super::cancellation_intent::record(root, project, target, budget, cancel, clock)
            .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Whether one particular stop request still awaits graph-lock acknowledgement.
    pub fn cancellation_request_pending(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
        request_id: &str,
    ) -> Result<bool, JournalError> {
        let error_graph_id = graph_id.to_owned();
        super::cancellation_intent::pending(root, project, graph_id, request_id)
            .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Whether the graph has any unacknowledged stop request. A launch reads
    /// this while it prepares, so a stop recorded without an attempt to reach
    /// still cancels the in-flight work.
    pub fn cancellation_requested(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<bool, JournalError> {
        let error_graph_id = graph_id.to_owned();
        super::cancellation_intent::requested(root, project, graph_id)
            .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Read complete event records in order, ignoring a torn final record.
    pub fn read_events(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Vec<GraphEvent>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            match graph_directory(root, project) {
                Ok(directory) => events::read(&directory, graph_id),
                Err(error) if error.is_not_found() => Ok(Vec::new()),
                Err(error) => Err(error.into()),
            }
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }
    /// A successful explicit delivery reopens only nodes fenced by that attempt.
    pub fn retry_delivered_attempt(
        root: &StateRoot,
        project: ProjectId,
        attempt: provenant_core::AttemptId,
        budget: WaitBudget,
        cancel: &CancelToken,
        clock: &dyn Clock,
    ) -> Result<(), JournalError> {
        let attempt = attempt.to_string();
        for id in Self::graph_ids(root, project)? {
            let snapshot = match Self::read_checkpoint(root, project, &id) {
                Ok(Some(checkpoint)) => checkpoint,
                Ok(None) => continue,
                Err(error) => {
                    Self::set_advance_note(root, project, &id, Some(&error.to_string()))?;
                    continue;
                }
            };
            if snapshot.cancelled
                || !snapshot.nodes.iter().any(|node| {
                    node.state == NodeState::Failed
                        && node.attempts.last().is_some_and(|last| {
                            matches!(
                                last.outcome,
                                Some(
                                    GraphAttemptOutcome::OtherFailure
                                        | GraphAttemptOutcome::ReviewRequired
                                )
                            ) && last
                                .attempt_ref
                                .as_deref()
                                .and_then(|reference| reference.rsplit('/').next())
                                == Some(attempt.as_str())
                        })
                })
            {
                continue;
            }
            let mut journal = Self::open(root, project, &id, budget, cancel, clock)?;
            let Some(mut checkpoint) = journal.load(&id)? else {
                continue;
            };
            if checkpoint.cancelled {
                continue;
            }
            let mut changed = false;
            let mut reopened_loops = std::collections::BTreeSet::new();
            for node in &mut checkpoint.nodes {
                if node.state != NodeState::Failed {
                    continue;
                }
                if let Some(last) = node.attempts.last_mut()
                    && matches!(
                        last.outcome,
                        Some(
                            GraphAttemptOutcome::OtherFailure | GraphAttemptOutcome::ReviewRequired
                        )
                    )
                    && last
                        .attempt_ref
                        .as_deref()
                        .and_then(|reference| reference.rsplit('/').next())
                        == Some(attempt.as_str())
                {
                    if let Some(round) = &node.round {
                        reopened_loops.insert(round.loop_id.clone());
                    }
                    node.state = NodeState::Running;
                    last.state = AttemptState::Starting;
                    last.outcome = None;
                    // The retry settles again and takes a fresh settlement order.
                    last.settled = 0;
                    changed = true;
                }
            }
            if changed {
                loops::reopen_after_delivery(&mut checkpoint, &reopened_loops);
                for node in &mut checkpoint.nodes {
                    if node.state == NodeState::Blocked {
                        node.state = NodeState::Pending;
                    }
                }
                journal.save(&checkpoint)?;
            }
        }
        Ok(())
    }
    pub fn open(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
        budget: WaitBudget,
        cancel: &CancelToken,
        clock: &dyn Clock,
    ) -> Result<Self, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let root_dir = Directory::open_anchor(root.as_path())?;
            let fabric_dir = open_or_create(&root_dir, OsStr::new("fabric"))?;
            let graphs_dir = open_or_create(&fabric_dir, OsStr::new("graphs"))?;
            let graphs_dir = open_or_create(&graphs_dir, OsStr::new(&project.to_string()))?;
            let lock_name = format!("graph-{graph_id}.lock");
            let lock = graphs_dir.lock(
                OsStr::new(&lock_name),
                LockMode::Exclusive,
                budget,
                cancel,
                clock,
            )?;
            let stored = load_checkpoint(&graphs_dir, graph_id)?;
            let (extra, execution) = stored.map_or_else(
                || (Default::default(), None),
                |stored| (stored.extra, Some(stored.execution)),
            );
            Ok(Self {
                extra,
                graph_id: graph_id.to_owned(),
                directory: graphs_dir,
                execution,
                _lock: lock,
            })
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Delete a graph's durable files under its lock, running `cleanup` with
    /// the best-effort decoded checkpoint first. Returns false when the graph
    /// directory does not exist. The name reservation is kept.
    pub fn delete(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
        budget: WaitBudget,
        cancel: &CancelToken,
        clock: &dyn Clock,
        cleanup: impl FnOnce(Option<&GraphCheckpoint>) -> Result<(), Box<dyn Error>>,
    ) -> Result<bool, Box<dyn Error>> {
        if !valid_identifier(graph_id) {
            return Err(JournalError::InvalidGraphId.for_graph(graph_id).into());
        }
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let lock_name = format!("graph-{graph_id}.lock");
        let lock = directory.lock(
            OsStr::new(&lock_name),
            LockMode::Exclusive,
            budget,
            cancel,
            clock,
        )?;
        let bytes = read_checkpoint_bytes(&directory, graph_id)
            .map_err(|error| error.for_graph(graph_id))?;
        let recovered = bytes.as_deref().and_then(|bytes| {
            let bytes = prompt_store::rehydrate(&directory, graph_id, bytes).ok()?;
            let bytes = migration::upgrade_on_read(&bytes).ok()?;
            decode_verified_checkpoint(&bytes, graph_id, bytes.len() as u64).ok()
        });
        cleanup(recovered.as_ref().map(|stored| &stored.checkpoint))?;
        remove_graph_files(&directory, graph_id)?;
        directory.retire_owner_lock(OsStr::new(&lock_name), &lock)?;
        Ok(true)
    }

    /// Try the graph lock once. Stop uses this after writing its independent
    /// intent so it can return a pending receipt while a launch owns the lock.
    pub fn try_open(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Self, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let root_dir = Directory::open_anchor(root.as_path())?;
            let fabric_dir = open_or_create(&root_dir, OsStr::new("fabric"))?;
            let graphs_dir = open_or_create(&fabric_dir, OsStr::new("graphs"))?;
            let graphs_dir = open_or_create(&graphs_dir, OsStr::new(&project.to_string()))?;
            let lock_name = format!("graph-{graph_id}.lock");
            let lock = graphs_dir.try_lock(OsStr::new(&lock_name), LockMode::Exclusive)?;
            let stored = load_checkpoint(&graphs_dir, graph_id)?;
            let (extra, execution) = stored.map_or_else(
                || (Default::default(), None),
                |stored| (stored.extra, Some(stored.execution)),
            );
            Ok(Self {
                extra,
                graph_id: graph_id.to_owned(),
                directory: graphs_dir,
                execution,
                _lock: lock,
            })
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Delete a graph and its durable sidecars under the graph lock. The
    /// caller's finalizer parks queue ownership and releases external leases
    /// before deletion. If finalisation fails, the live graph remains
    /// byte-for-byte intact. Returns false when no live record exists.
    pub fn retire(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
        budget: WaitBudget,
        cancel: &CancelToken,
        clock: &dyn Clock,
        finalize: impl FnOnce(&GraphCheckpoint) -> Result<(), Box<dyn Error>>,
    ) -> Result<bool, Box<dyn Error>> {
        if !valid_identifier(graph_id) {
            return Err(JournalError::InvalidGraphId.for_graph(graph_id).into());
        }
        let journal = Self::open(root, project, graph_id, budget, cancel, clock)?;
        let Some(stored) = load_checkpoint(&journal.directory, graph_id)? else {
            return Ok(false);
        };
        let checkpoint = stored.checkpoint.clone();
        observations::index_pending_for_open_journal(root, project, &journal, &stored)?;
        observations::clear_cursor_for_open_journal(&journal)?;
        finalize(&checkpoint)?;
        remove_graph_files(&journal.directory, graph_id)?;
        journal.directory.retire_owner_lock(
            OsStr::new(&format!("graph-{graph_id}.lock")),
            &journal._lock,
        )?;
        Ok(true)
    }

    /// Give a hand-built fixture the same plan identity as a real admitted graph.
    /// Production saves never repair or replace an incoming checkpoint digest.
    #[cfg(feature = "fixture")]
    pub fn prepare_fixture_checkpoint(
        &self,
        checkpoint: &mut GraphCheckpoint,
    ) -> Result<(), JournalError> {
        let execution = self.execution.as_ref().ok_or(JournalError::BadEnvelope)?;
        checkpoint.plan_digest = graph_plan_digest(&execution.document)?.to_string();
        Ok(())
    }

    pub fn bind(&mut self, execution: GraphExecution) -> Result<(), JournalError> {
        let error_graph_id = self.graph_id.clone();
        (|| {
            if execution.document.graph_id != self.graph_id || !execution.directory.is_absolute() {
                return Err(JournalError::GraphMismatch);
            }
            if self.execution.is_none() && self.has_retained_identity()? {
                return Err(JournalError::NameReserved);
            }
            if !execution.valid_bases() {
                return Err(JournalError::BadEnvelope);
            }
            if let Some(bound) = &self.execution {
                if bound.bases != execution.bases {
                    return Err(JournalError::GraphMismatch);
                }
                // The original host execution is part of the checkpoint. A caller
                // may resume from another checkout, but cannot replace that binding
                // or discard fields retained by a newer writer.
                return Ok(());
            }
            self.execution = Some(execution);
            Ok(())
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Update host-only launch input while the graph journal lock is held.
    pub fn set_requester_path(&mut self, path: Vec<u8>) -> Result<(), JournalError> {
        let error_graph_id = self.graph_id.clone();
        (|| {
            let execution = self.execution.as_mut().ok_or(JournalError::BadEnvelope)?;
            execution.requester_path = Some(path);
            Ok(())
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    pub fn integration_base(&self) -> Option<provenant_core::GitOid> {
        self.execution
            .as_ref()
            .and_then(|execution| execution.bases)
            .and_then(|bases| bases.integration)
    }

    /// Discover the derived pending set, rebuilding it when its sentinel is absent.
    pub fn pending_graph_ids(
        root: &StateRoot,
        project: ProjectId,
    ) -> Result<Vec<String>, JournalError> {
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let markers = open_or_create(&directory, OsStr::new("pending"))?;
        match markers.open_read(OsStr::new("complete")) {
            Ok(_) => {}
            Err(error) if error.is_not_found() => {
                Self::rebuild_pending_in(root, project, &directory, &markers)?
            }
            Err(error) => return Err(error.into()),
        }
        let mut ids = Vec::new();
        for entry in markers.entries()? {
            let name = entry?;
            if let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".pending"))
                && valid_identifier(id)
            {
                ids.push(id.to_owned());
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// Rebuild by adding markers only. Concurrent saves own removals under their graph lock.
    pub fn rebuild_pending(root: &StateRoot, project: ProjectId) -> Result<(), JournalError> {
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let markers = open_or_create(&directory, OsStr::new("pending"))?;
        Self::rebuild_pending_in(root, project, &directory, &markers)
    }

    /// Collect old terminal checkpoints under their individual graph locks.
    pub fn collect_terminal(
        root: &StateRoot,
        project: ProjectId,
        before_ns: i128,
        control: &provenant_core::SweepControl<'_>,
        clock: &dyn Clock,
    ) -> Result<GraphCollectionReport, JournalError> {
        let mut report = GraphCollectionReport::default();
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(report),
            Err(error) => return Err(error.into()),
        };
        let references = GraphAttemptReferences::open(root, project, &control.cancel, clock)?;
        let cursor = GraphCollectionCursor::parse(control.detail);
        if cursor.as_ref().is_some_and(|cursor| {
            matches!(
                cursor.phase.as_str(),
                "orphans"
                    | "pending"
                    | "orphan-cleanup"
                    | "pending-cleanup"
                    | "orphan-prompts"
                    | "pending-prompts"
            )
        }) {
            return Self::collect_unreferenced_artifacts(
                root,
                project,
                &references,
                control,
                clock,
            );
        }
        if let Some(cursor) = cursor
            .as_ref()
            .filter(|cursor| cursor.phase == "checkpoint-prompts")
            && let Some(id) = cursor.id.as_deref()
        {
            let candidate = control.start_at.map_or_else(
                || directory.anchored_path().join(checkpoint_file_name(id)),
                std::path::Path::to_path_buf,
            );
            let cleaned = Self::collect_unreferenced_id(
                root,
                project,
                &directory,
                id,
                &candidate,
                &references,
                control,
                clock,
                cursor
                    .nested_directory
                    .matches(&directory)
                    .then_some(cursor.nested),
            )?;
            report.removed = report
                .removed
                .saturating_add(usize::from(cleaned.recovered));
            if let Some(path) = cleaned.interrupted_at {
                let next = cleaned.prompt_cookie.map_or_else(
                    || GraphCollectionCursor::cleanup(id, cursor.cookie, &directory),
                    |nested| {
                        GraphCollectionCursor::nested(
                            "checkpoint-prompts",
                            id,
                            cursor.cookie,
                            nested,
                            &directory,
                            GraphDirectoryStamp::read(&directory),
                        )
                    },
                );
                interrupt_graph_collection(&mut report, path, next);
                return Ok(report);
            }
        }
        let mut entries = directory.entries()?;
        if let Some(cursor) = cursor.as_ref().filter(|cursor| {
            matches!(
                cursor.phase.as_str(),
                "checkpoints" | "cleanup" | "checkpoint-scratch" | "checkpoint-prompts"
            )
        }) && (!cursor.directory.matches(&directory) || entries.seek(cursor.cookie).is_err())
        {
            entries = directory.entries()?;
        }
        loop {
            let before = entries.position()?;
            let Some(entry) = entries.next() else { break };
            let entry = entry?;
            let path = directory.anchored_path().join(&entry);
            if !control.should_continue() {
                interrupt_graph_collection(
                    &mut report,
                    path,
                    GraphCollectionCursor::checkpoints(before, &directory),
                );
                return Ok(report);
            }
            let Some(id) = entry
                .to_str()
                .and_then(|name| name.strip_prefix("graph-"))
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| valid_identifier(id))
            else {
                continue;
            };
            let cancel = &control.cancel;
            let journal = match Self::open(
                root,
                project,
                id,
                WaitBudget::nonblocking(clock.mono_now()),
                cancel,
                clock,
            ) {
                Ok(journal) => journal,
                Err(error) if error.is_lock_timeout() => continue,
                Err(error) if error.is_unreadable() => {
                    let name = checkpoint_file_name(id);
                    let metadata = match directory.metadata_at(&name, false) {
                        Ok(metadata) => metadata,
                        Err(error) if error.is_not_found() => continue,
                        Err(error) => return Err(JournalError::from(error).for_graph(id)),
                    };
                    if metadata.modified_ns < before_ns {
                        let removed = Self::collect_unreadable(
                            &directory,
                            id,
                            before_ns,
                            &references,
                            control,
                            clock,
                        )?;
                        report.removed = report.removed.saturating_add(usize::from(removed));
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            let Some(stored) = load_checkpoint(&journal.directory, id)? else {
                continue;
            };
            if stored.execution.document.peer_origin_work_key.is_some()
                || peer_origin_unreleased(&journal.directory, id)?
                || references.has_live_or_unresolved_attempt(id)?
            {
                continue;
            }
            let checkpoint = &stored.checkpoint;
            if checkpoint.pause.is_some()
                || stored_pending(&stored)
                || checkpoint.wake_at.is_some()
                || checkpoint.nodes.iter().any(|node| {
                    node.land
                        .as_ref()
                        .is_some_and(|land| land.wake_at.is_some())
                })
            {
                continue;
            }
            let name = journal.checkpoint_name();
            let metadata = journal
                .directory
                .metadata_at(&name, false)
                .map_err(|error| JournalError::from(error).for_graph(id))?;
            if metadata.modified_ns >= before_ns {
                continue;
            }
            if !control.should_continue() {
                interrupt_graph_collection(
                    &mut report,
                    path,
                    GraphCollectionCursor::cleanup(id, before, &directory),
                );
                return Ok(report);
            }
            let scratch_resume = cursor
                .as_ref()
                .filter(|cursor| {
                    cursor.phase == "checkpoint-scratch" && cursor.id.as_deref() == Some(id)
                })
                .map(|cursor| (cursor.nested, cursor.nested_directory));
            let scratch = collect_scratch_documents(&stored.execution, control, scratch_resume)?;
            if scratch.interrupted {
                interrupt_graph_collection(
                    &mut report,
                    path,
                    GraphCollectionCursor::nested(
                        "checkpoint-scratch",
                        id,
                        before,
                        scratch.cookie.unwrap_or_default(),
                        &directory,
                        scratch.directory,
                    ),
                );
                return Ok(report);
            }
            if !control.should_continue() {
                interrupt_graph_collection(
                    &mut report,
                    path,
                    GraphCollectionCursor::cleanup(id, before, &directory),
                );
                return Ok(report);
            }
            (|| -> Result<(), JournalError> {
                journal.reserve_name()?;
                if !control.should_continue() {
                    interrupt_graph_collection(
                        &mut report,
                        path.clone(),
                        GraphCollectionCursor::cleanup(id, before, &directory),
                    );
                    return Ok(());
                }
                observations::index_pending_for_open_journal(root, project, &journal, &stored)
                    .map_err(|error| JournalError::Io(std::io::Error::other(error.to_string())))?;
                observations::clear_cursor_for_open_journal(&journal)?;
                journal.directory.unlink(&name)?;
                report.removed = report.removed.saturating_add(1);
                let prompts = prompt_store::collect(&journal.directory, id, control, None)?;
                if prompts.interrupted_at.is_some() {
                    interrupt_graph_collection(
                        &mut report,
                        path.clone(),
                        GraphCollectionCursor::nested(
                            "checkpoint-prompts",
                            id,
                            before,
                            prompts.continuation.unwrap_or_default(),
                            &directory,
                            GraphDirectoryStamp::read(&directory),
                        ),
                    );
                    return Ok(());
                }
                for sidecar in [
                    unreadable_marker_name(id),
                    advance_note_name(id),
                    events::name(id),
                ] {
                    if !control.should_continue() {
                        interrupt_graph_collection(
                            &mut report,
                            path.clone(),
                            GraphCollectionCursor::orphan_cleanup(id, before, false, &directory),
                        );
                        return Ok(());
                    }
                    match journal.directory.unlink(&sidecar) {
                        Ok(()) => {}
                        Err(error) if error.is_not_found() => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                let markers = open_or_create(&journal.directory, OsStr::new("pending"))?;
                if !control.should_continue() {
                    interrupt_graph_collection(
                        &mut report,
                        path.clone(),
                        GraphCollectionCursor::orphan_cleanup(id, before, false, &directory),
                    );
                    return Ok(());
                }
                remove_pending_marker(&markers, id)?;
                journal
                    .directory
                    .sync()
                    .map_err(JournalError::DurabilityUnconfirmed)?;
                // No checkpoint mutation may follow lock retirement.
                if !control.should_continue() {
                    interrupt_graph_collection(
                        &mut report,
                        path.clone(),
                        GraphCollectionCursor::orphan_cleanup(id, before, false, &directory),
                    );
                    return Ok(());
                }
                journal
                    .directory
                    .retire_owner_lock(OsStr::new(&format!("graph-{id}.lock")), &journal._lock)?;
                Ok(())
            })()
            .map_err(|error| error.for_graph(id))?;
            if report.interrupted_at.is_some() {
                return Ok(report);
            }
        }
        let orphan_control = provenant_core::SweepControl {
            start_at: None,
            detail: None,
            cancel: control.cancel.clone(),
            keep_going: control.keep_going,
        };
        let orphan = Self::collect_unreferenced_artifacts(
            root,
            project,
            &references,
            &orphan_control,
            clock,
        )?;
        report.removed = report.removed.saturating_add(orphan.removed);
        if let Some(path) = orphan.interrupted_at {
            report.interrupted_at = Some(path);
            report.continuation = orphan.continuation;
            return Ok(report);
        }
        let retired_resume = cursor
            .as_ref()
            .filter(|cursor| cursor.phase == "retired")
            .map(|cursor| (cursor.cookie, cursor.directory));
        let retired = Self::collect_retired_archives(
            &directory,
            before_ns,
            &references,
            control,
            retired_resume,
        )?;
        report.removed = report.removed.saturating_add(retired.removed);
        if let Some(path) = retired.interrupted_at {
            interrupt_graph_collection(
                &mut report,
                path,
                GraphCollectionCursor::retired(
                    retired.cookie.unwrap_or_default(),
                    retired.directory,
                ),
            );
        }
        Ok(report)
    }

    /// Remove an unreadable checkpoint older than the retention age under its
    /// graph lock. Derived files are left for the unreferenced-artifact pass,
    /// which resumes if this sweep stops. A live writer keeps the graph.
    fn collect_unreadable(
        directory: &Directory,
        graph_id: &str,
        before_ns: i128,
        references: &GraphAttemptReferences<'_>,
        control: &provenant_core::SweepControl<'_>,
        clock: &dyn Clock,
    ) -> Result<bool, JournalError> {
        let lock_name = format!("graph-{graph_id}.lock");
        let lock = match directory.lock(
            OsStr::new(&lock_name),
            LockMode::Exclusive,
            WaitBudget::nonblocking(clock.mono_now()),
            &control.cancel,
            clock,
        ) {
            Ok(lock) => lock,
            Err(FsError::LockTimeout { .. }) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let name = checkpoint_file_name(graph_id);
        let metadata = match directory.metadata_at(&name, false) {
            Ok(metadata) => metadata,
            Err(error) if error.is_not_found() => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if metadata.modified_ns >= before_ns {
            return Ok(false);
        }
        // Re-read under the lock: a save may have repaired it since the scan.
        match load_checkpoint(directory, graph_id) {
            Err(error) if error.is_unreadable() => {}
            _ => return Ok(false),
        }
        if peer_origin_unreleased(directory, graph_id)?
            || references.has_live_or_unresolved_attempt(graph_id)?
        {
            return Ok(false);
        }
        directory.unlink(&name)?;
        directory
            .sync()
            .map_err(JournalError::DurabilityUnconfirmed)?;
        directory.retire_owner_lock(OsStr::new(&lock_name), &lock)?;
        Ok(true)
    }

    /// Delete `retired/` archives left by older releases once they are older
    /// than the retention age. Resumes at the saved directory cookie; a tree
    /// half deleted is finished on the next pass.
    fn collect_retired_archives(
        directory: &Directory,
        before_ns: i128,
        references: &GraphAttemptReferences<'_>,
        control: &provenant_core::SweepControl<'_>,
        resume: Option<(provenant_os::fs::DirectoryPosition, GraphDirectoryStamp)>,
    ) -> Result<RetiredCollection, JournalError> {
        let mut report = RetiredCollection::default();
        let retired = match directory.open_verified_directory(OsStr::new("retired")) {
            Ok(retired) => retired,
            Err(error) if error.is_not_found() => return Ok(report),
            Err(error) => return Err(error.into()),
        };
        report.directory = GraphDirectoryStamp::read(&retired);
        let mut entries = retired.entries()?;
        if let Some((cookie, stamp)) = resume {
            if stamp.matches(&retired) && entries.seek(cookie).is_ok() {
                // Resume where the previous pass stopped.
            } else {
                entries = retired.entries()?;
            }
        }
        loop {
            let before = entries.position()?;
            let Some(entry) = entries.next() else { break };
            let entry = entry?;
            let path = retired.anchored_path().join(&entry);
            if !control.should_continue() {
                report.interrupted_at = Some(path);
                report.cookie = Some(before);
                return Ok(report);
            }
            let metadata = match retired.metadata_at(&entry, false) {
                Ok(metadata) => metadata,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(error.into()),
            };
            if metadata.modified_ns >= before_ns {
                continue;
            }
            let child = match retired.open_verified_directory(&entry) {
                Ok(child) => child,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(error.into()),
            };
            if retired_archive_has_live_references(&child, references)? {
                continue;
            }
            let complete = remove_tree(&child, control)?;
            drop(child);
            if !complete {
                report.interrupted_at = Some(path);
                report.cookie = Some(before);
                return Ok(report);
            }
            match retired.rmdir(&entry) {
                Ok(()) => report.removed = report.removed.saturating_add(1),
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
        }
        retired.sync()?;
        Ok(report)
    }

    /// Resume cleanup when an earlier collection removed the checkpoint but
    /// stopped before deleting its prompt blobs or derived sidecars. Reserved
    /// graph names are durable, so the missing checkpoint is the proof that no
    /// live graph owns these derived files. The per-graph writer lock fences a
    /// concurrent admission or save while the absence is checked and artifacts
    /// are removed.
    fn collect_unreferenced_artifacts(
        root: &StateRoot,
        project: ProjectId,
        references: &GraphAttemptReferences<'_>,
        control: &provenant_core::SweepControl<'_>,
        clock: &dyn Clock,
    ) -> Result<GraphCollectionReport, JournalError> {
        let mut report = GraphCollectionReport::default();
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(report),
            Err(error) => return Err(error.into()),
        };
        let cursor = GraphCollectionCursor::parse(control.detail);
        let phase = cursor
            .as_ref()
            .map_or("orphans", |cursor| cursor.phase.as_str());
        let pending_phase = matches!(phase, "pending" | "pending-cleanup" | "pending-prompts");
        let marker_directory = if pending_phase {
            directory
                .open_verified_directory(OsStr::new("pending"))
                .ok()
        } else {
            None
        };
        let cursor_directory = marker_directory.as_ref().unwrap_or(&directory);

        if matches!(
            phase,
            "orphan-cleanup" | "pending-cleanup" | "orphan-prompts" | "pending-prompts"
        ) && let Some(cursor) = cursor.as_ref()
            && let Some(id) = cursor.id.as_deref()
        {
            let outer_path = control
                .start_at
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| directory.anchored_path().join(format!("graph-{id}.lock")));
            let prompt_resume = matches!(phase, "orphan-prompts" | "pending-prompts")
                .then_some(cursor.nested)
                .filter(|_| cursor.nested_directory.matches(&directory));
            let cleaned = Self::collect_unreferenced_id(
                root,
                project,
                &directory,
                id,
                &outer_path,
                references,
                control,
                clock,
                prompt_resume,
            )?;
            report.removed = report
                .removed
                .saturating_add(usize::from(cleaned.recovered));
            if let Some(path) = cleaned.interrupted_at {
                let next = cleaned.prompt_cookie.map_or_else(
                    || {
                        GraphCollectionCursor::orphan_cleanup(
                            id,
                            cursor.cookie,
                            pending_phase,
                            cursor_directory,
                        )
                    },
                    |nested| {
                        GraphCollectionCursor::nested(
                            if pending_phase {
                                "pending-prompts"
                            } else {
                                "orphan-prompts"
                            },
                            id,
                            cursor.cookie,
                            nested,
                            cursor_directory,
                            GraphDirectoryStamp::read(&directory),
                        )
                    },
                );
                interrupt_graph_collection(&mut report, path, next);
                return Ok(report);
            }
        }

        if !pending_phase {
            let mut entries = directory.entries()?;
            if let Some(cursor) = cursor.as_ref().filter(|_| phase.starts_with("orphan"))
                && cursor.directory.matches(&directory)
                && entries.seek(cursor.cookie).is_err()
            {
                entries = directory.entries()?;
            } else if cursor.as_ref().is_some_and(|cursor| {
                phase.starts_with("orphan") && !cursor.directory.matches(&directory)
            }) {
                entries = directory.entries()?;
            }
            loop {
                let before = entries.position()?;
                let Some(entry) = entries.next() else { break };
                let entry = entry?;
                let path = directory.anchored_path().join(&entry);
                if !control.should_continue() {
                    interrupt_graph_collection(
                        &mut report,
                        path,
                        GraphCollectionCursor::orphans(before, &directory),
                    );
                    return Ok(report);
                }
                let Some(id) = orphan_artifact_id(&entry) else {
                    continue;
                };
                // A prior candidate can remove every derived artifact for this
                // graph while this directory stream still buffers their names.
                // Do not recreate and retire a graph lock for a vanished entry.
                if !entry_exists(&directory, &entry)? {
                    continue;
                }
                let cleaned = Self::collect_unreferenced_id(
                    root, project, &directory, id, &path, references, control, clock, None,
                )?;
                report.removed = report
                    .removed
                    .saturating_add(usize::from(cleaned.recovered));
                if let Some(path) = cleaned.interrupted_at {
                    let next = cleaned.prompt_cookie.map_or_else(
                        || GraphCollectionCursor::orphan_cleanup(id, before, false, &directory),
                        |nested| {
                            GraphCollectionCursor::nested(
                                "orphan-prompts",
                                id,
                                before,
                                nested,
                                &directory,
                                GraphDirectoryStamp::read(&directory),
                            )
                        },
                    );
                    interrupt_graph_collection(&mut report, path, next);
                    return Ok(report);
                }
            }
        }

        let markers = match marker_directory {
            Some(markers) => markers,
            None => match directory.open_verified_directory(OsStr::new("pending")) {
                Ok(markers) => markers,
                Err(error) if error.is_not_found() => return Ok(report),
                Err(error) => return Err(error.into()),
            },
        };
        if !pending_phase && !control.should_continue() {
            interrupt_graph_collection(
                &mut report,
                markers.anchored_path(),
                GraphCollectionCursor::pending(Default::default(), &markers),
            );
            return Ok(report);
        }
        let mut entries = markers.entries()?;
        if pending_phase {
            if let Some(cursor) = cursor.as_ref()
                && cursor.directory.matches(&markers)
                && entries.seek(cursor.cookie).is_err()
            {
                entries = markers.entries()?;
            } else if cursor
                .as_ref()
                .is_some_and(|cursor| !cursor.directory.matches(&markers))
            {
                entries = markers.entries()?;
            }
        }
        loop {
            let before = entries.position()?;
            let Some(entry) = entries.next() else { break };
            let entry = entry?;
            let path = markers.anchored_path().join(&entry);
            if !control.should_continue() {
                interrupt_graph_collection(
                    &mut report,
                    path,
                    GraphCollectionCursor::pending(before, &markers),
                );
                return Ok(report);
            }
            let Some(id) = entry
                .to_str()
                .and_then(|name| name.strip_suffix(".pending"))
                .filter(|id| valid_identifier(id))
            else {
                continue;
            };
            let cleaned = Self::collect_unreferenced_id(
                root, project, &directory, id, &path, references, control, clock, None,
            )?;
            report.removed = report
                .removed
                .saturating_add(usize::from(cleaned.recovered));
            if let Some(path) = cleaned.interrupted_at {
                let next = cleaned.prompt_cookie.map_or_else(
                    || GraphCollectionCursor::orphan_cleanup(id, before, true, &markers),
                    |nested| {
                        GraphCollectionCursor::nested(
                            "pending-prompts",
                            id,
                            before,
                            nested,
                            &markers,
                            GraphDirectoryStamp::read(&directory),
                        )
                    },
                );
                interrupt_graph_collection(&mut report, path, next);
                return Ok(report);
            }
        }
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_unreferenced_id(
        root: &StateRoot,
        project: ProjectId,
        directory: &Directory,
        id: &str,
        candidate: &std::path::Path,
        references: &GraphAttemptReferences<'_>,
        control: &provenant_core::SweepControl<'_>,
        clock: &dyn Clock,
        prompt_resume: Option<provenant_os::fs::DirectoryPosition>,
    ) -> Result<ArtifactCleanup, JournalError> {
        let mut result = ArtifactCleanup::default();
        if !valid_identifier(id) {
            return Ok(result);
        }
        let reserved = entry_exists(directory, OsStr::new(&format!("graph-{id}.reserved")))?
            || entry_exists(directory, &events::name(id))?;
        if !reserved || entry_exists(directory, &checkpoint_file_name(id))? {
            return Ok(result);
        }
        if !control.should_continue() {
            result.interrupted_at = Some(candidate.to_path_buf());
            return Ok(result);
        }
        let journal = match Self::open(
            root,
            project,
            id,
            WaitBudget::nonblocking(clock.mono_now()),
            &control.cancel,
            clock,
        ) {
            Ok(journal) => journal,
            Err(error) if error.is_lock_timeout() || error.is_unreadable() => return Ok(result),
            Err(error) => return Err(error),
        };
        if peer_origin_unreleased(&journal.directory, id)?
            || references.has_live_or_unresolved_attempt(id)?
        {
            return Ok(result);
        }
        match journal.directory.open_read(&journal.checkpoint_name()) {
            Ok(_) => return Ok(result),
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(JournalError::from(error).for_graph(id)),
        }
        let prompts = prompt_store::collect(&journal.directory, id, control, prompt_resume)?;
        result.recovered |= prompts.removed;
        if prompts.interrupted_at.is_some() {
            result.interrupted_at = prompts.interrupted_at;
            result.prompt_cookie = prompts.continuation;
            return Ok(result);
        }
        for sidecar in [
            unreadable_marker_name(id),
            advance_note_name(id),
            events::name(id),
        ] {
            if !control.should_continue() {
                result.interrupted_at = Some(candidate.to_path_buf());
                return Ok(result);
            }
            match journal.directory.unlink(&sidecar) {
                Ok(()) => result.recovered = true,
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
        }
        match journal
            .directory
            .open_verified_directory(OsStr::new("pending"))
        {
            Ok(markers) => {
                if !control.should_continue() {
                    result.interrupted_at = Some(candidate.to_path_buf());
                    return Ok(result);
                }
                let marker = pending_marker_name(id);
                if entry_exists(&markers, &marker)? {
                    remove_pending_marker(&markers, id)?;
                    result.recovered = true;
                }
            }
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error.into()),
        }
        if !control.should_continue() {
            result.interrupted_at = Some(candidate.to_path_buf());
            return Ok(result);
        }
        journal
            .directory
            .sync()
            .map_err(JournalError::DurabilityUnconfirmed)?;
        if !control.should_continue() {
            result.interrupted_at = Some(candidate.to_path_buf());
            return Ok(result);
        }
        journal
            .directory
            .retire_owner_lock(OsStr::new(&format!("graph-{id}.lock")), &journal._lock)?;
        result.recovered = true;
        Ok(result)
    }

    fn rebuild_pending_in(
        root: &StateRoot,
        project: ProjectId,
        directory: &Directory,
        markers: &Directory,
    ) -> Result<(), JournalError> {
        for id in Self::graph_ids(root, project)? {
            match load_checkpoint(directory, &id) {
                Ok(Some(stored)) if stored_pending(&stored) => {
                    write_pending_marker(markers, &id).map_err(|error| error.for_graph(&id))?
                }
                // Leave load failures for the individual graph tick to report.
                Err(_) => {
                    write_pending_marker(markers, &id).map_err(|error| error.for_graph(&id))?
                }
                _ => {}
            }
        }
        #[cfg(test)]
        inject_crash(CrashPoint::SentinelBefore);
        markers
            .atomic_write(
                OsStr::new("complete"),
                ".sentinel.",
                b"1",
                PublishMode::Replace,
            )?
            .require_durable()
            .map_err(JournalError::DurabilityUnconfirmed)?;
        #[cfg(test)]
        inject_crash(CrashPoint::SentinelAfter);
        Ok(())
    }

    /// Remove a stale marker only while holding the graph's writer lock.
    pub fn clear_stale_pending(&mut self) -> Result<(), JournalError> {
        let error_graph_id = self.graph_id.clone();
        (|| {
            if load_checkpoint(&self.directory, &self.graph_id)?
                .as_ref()
                .is_none_or(|stored| !stored_pending(stored))
            {
                let markers = open_or_create(&self.directory, OsStr::new("pending"))?;
                remove_pending_marker(&markers, &self.graph_id)?;
            }
            Ok(())
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// The execution bound to a graph in any state, without taking the lock.
    pub fn execution(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<GraphExecution>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            match graph_directory(root, project) {
                Ok(directory) => {
                    Ok(load_checkpoint(&directory, graph_id)?.map(|stored| stored.execution))
                }
                Err(error) if error.is_not_found() => Ok(None),
                Err(error) => Err(error.into()),
            }
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    pub fn pending_execution(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<GraphExecution>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let directory = graph_directory(root, project)?;
            Ok(load_checkpoint(&directory, graph_id)?
                .and_then(|stored| stored_pending(&stored).then_some(stored.execution)))
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Read an atomic checkpoint snapshot without creating directories or
    /// acquiring the writer lock. Concurrent saves publish whole files.
    pub fn read_checkpoint(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<GraphCheckpoint>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let directory = graph_directory(root, project);
            match directory {
                Ok(directory) => {
                    Ok(load_checkpoint(&directory, graph_id)?.map(|stored| stored.checkpoint))
                }
                Err(error) if error.is_not_found() => Ok(None),
                Err(error) => Err(error.into()),
            }
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Read a status snapshot with minima recovered from its retained plan.
    pub fn read_status_checkpoint(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<GraphCheckpoint>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            Ok(Self::read_status_snapshot(root, project, graph_id)?
                .map(|(_, checkpoint)| checkpoint))
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Read the status document and checkpoint from one atomic stored record.
    /// The document is the declared topology authority for graph selectors.
    pub fn read_status_snapshot(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<(GraphExecution, GraphCheckpoint)>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let directory = match graph_directory(root, project) {
                Ok(directory) => directory,
                Err(error) if error.is_not_found() => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let Some(mut stored) = load_checkpoint(&directory, graph_id)? else {
                return Ok(None);
            };
            status_summary::recover_minima(&stored.execution, &mut stored.checkpoint)?;
            Ok(Some((stored.execution, stored.checkpoint)))
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// Read a checkpoint with compacted findings expanded for reporting.
    pub fn read_materialised_checkpoint(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<GraphCheckpoint>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let directory = match graph_directory(root, project) {
                Ok(directory) => directory,
                Err(error) if error.is_not_found() => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let Some(mut stored) = load_checkpoint(&directory, graph_id)? else {
                return Ok(None);
            };
            materialise_checkpoint_findings(&stored.execution.document, &mut stored.checkpoint)
                .map_err(|_| JournalError::BadEnvelope)?;
            Ok(Some(stored.checkpoint))
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// An unreadable or semantically inconsistent checkpoint is reported once
    /// and then skipped by later ticks over the same bytes, independently of
    /// advance errors. A changed record is reported again. Only a genuinely
    /// absent record returns `None`.
    pub fn read_checkpoint_for_tick(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<GraphCheckpoint>, Box<dyn Error>> {
        Ok(load_checkpoint_for_tick(root, project, graph_id)?.map(|stored| stored.checkpoint))
    }

    /// Retire an unreadable or semantically quarantined record under its graph
    /// lock without releasing other fences.
    pub fn retire_unreadable(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
        budget: WaitBudget,
        cancel: &CancelToken,
        clock: &dyn Clock,
        cleanup: impl FnOnce(Option<&GraphCheckpoint>) -> Result<(), Box<dyn Error>>,
    ) -> Result<bool, Box<dyn Error>> {
        fn retire_bad_record(
            directory: &Directory,
            graph_id: &str,
            cleanup: impl FnOnce(Option<&GraphCheckpoint>) -> Result<(), Box<dyn Error>>,
        ) -> Result<bool, Box<dyn Error>> {
            let bytes = read_checkpoint_bytes(directory, graph_id)
                .map_err(|error| error.for_graph(graph_id))?;
            let recovered = bytes.as_deref().and_then(|bytes| {
                let bytes = prompt_store::rehydrate(directory, graph_id, bytes).ok()?;
                let bytes = migration::upgrade_on_read(&bytes).ok()?;
                decode_verified_checkpoint(&bytes, graph_id, bytes.len() as u64).ok()
            });
            cleanup(recovered.as_ref().map(|stored| &stored.checkpoint))?;
            remove_graph_files(directory, graph_id)?;
            Ok(true)
        }
        if !valid_identifier(graph_id) {
            return Err(JournalError::InvalidGraphId.for_graph(graph_id).into());
        }
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        // A consistent checkpoint needs no retirement, readable or not. Inspect
        // the atomic snapshot first so an ordinary stop never waits on a live
        // graph writer before it can persist its cancellation request.
        match load_checkpoint(&directory, graph_id) {
            Ok(Some(stored)) if stored.checkpoint.expansion_pause_owns_graph_pause() => {
                return Ok(false);
            }
            Ok(_) => {}
            Err(error) if !error.is_unreadable() => return Err(error.into()),
            Err(_) => {}
        }
        let lock_name = format!("graph-{graph_id}.lock");
        let lock = directory.lock(
            OsStr::new(&lock_name),
            LockMode::Exclusive,
            budget,
            cancel,
            clock,
        )?;
        let removed = match load_checkpoint(&directory, graph_id) {
            Err(error) if error.is_unreadable() => {
                retire_bad_record(&directory, graph_id, cleanup)?
            }
            Ok(Some(stored)) if !stored.checkpoint.expansion_pause_owns_graph_pause() => {
                retire_bad_record(&directory, graph_id, cleanup)?
            }
            Err(error) => return Err(error.for_graph(graph_id).into()),
            Ok(_) => false,
        };
        if removed {
            directory.retire_owner_lock(OsStr::new(&lock_name), &lock)?;
        }
        Ok(removed)
    }

    /// Record why an automatic advance failed, or clear the record with
    /// `None`. It takes no graph lock, because the failure may be that lock.
    pub fn set_advance_note(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
        error: Option<&str>,
    ) -> Result<(), JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let directory = graph_directory(root, project)?;
            let name = advance_note_name(graph_id);
            let Some(error) = error else {
                return match directory.unlink(&name) {
                    Err(error) if error.is_not_found() => Ok(()),
                    other => Ok(other?),
                };
            };
            let mut end = error.len().min(MAX_ADVANCE_NOTE_BYTES);
            while !error.is_char_boundary(end) {
                end -= 1;
            }
            directory.atomic_write(
                &name,
                ".graph-advance-error.",
                &error.as_bytes()[..end],
                PublishMode::Replace,
            )?;
            Ok(())
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    /// The recorded failure of the last automatic advance, if any.
    pub fn read_advance_note(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<String>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let directory = match graph_directory(root, project) {
                Ok(directory) => directory,
                Err(error) if error.is_not_found() => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let file = match directory.open_read(&advance_note_name(graph_id)) {
                Ok(file) => file,
                Err(error) if error.is_not_found() => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let mut bytes = Vec::new();
            file.take(MAX_ADVANCE_NOTE_BYTES as u64)
                .read_to_end(&mut bytes)?;
            Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    pub(super) fn checkpoint_name(&self) -> OsString {
        checkpoint_file_name(&self.graph_id)
    }

    /// The immutable origin binding retained with the graph's name after
    /// collection removes its checkpoint. It is copied from document metadata
    /// under the same journal lock before the first attempt can launch.
    pub fn peer_origin(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<provenant_records::WorkKey>, JournalError> {
        let error_graph_id = graph_id.to_owned();
        (|| {
            if !valid_identifier(graph_id) {
                return Err(JournalError::InvalidGraphId);
            }
            let directory = match graph_directory(root, project) {
                Ok(directory) => directory,
                Err(error) if error.is_not_found() => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let bytes = match directory
                .read_stable(OsStr::new(&format!("peer-origin-{graph_id}.json")), 4096)
            {
                Ok(bytes) => bytes,
                Err(error) if error.is_not_found() => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| JournalError::BadEnvelope)
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    fn reserve_name(&self) -> Result<(), JournalError> {
        // Reserve first: a crash while publishing retained metadata must not
        // make a partially admitted launch available to different input.
        let name: OsString = format!("graph-{}.reserved", self.graph_id).into();
        self.directory
            .atomic_write(&name, ".graph-name.", b"reserved\n", PublishMode::Replace)?
            .require_durable()
            .map_err(JournalError::DurabilityUnconfirmed)?;
        self.check_peer_origin(true)
    }

    /// Finish a save whose checkpoint equals the stored one. Nothing is
    /// published, but the effects an interrupted publication may have left
    /// undone converge: the pending marker agrees with the stored state, and
    /// the directory is synced, so a repeated save never claims a durability
    /// an earlier `DurabilityUnconfirmed` save lacked.
    fn confirm_unchanged(&self, stored: &StoredCheckpoint) -> Result<(), JournalError> {
        self.check_peer_origin(false)?;
        let markers = open_or_create(&self.directory, OsStr::new("pending"))?;
        if stored_pending(stored) {
            if !entry_exists(&markers, &pending_marker_name(&self.graph_id))? {
                write_pending_marker(&markers, &self.graph_id)?;
            }
        } else {
            remove_pending_marker(&markers, &self.graph_id)?;
        }
        self.directory
            .sync()
            .map_err(JournalError::DurabilityUnconfirmed)
    }

    /// Refuse a peer-origin key that differs from the retained one. With
    /// `publish`, a missing retained key is written; without it the check only reads.
    fn check_peer_origin(&self, publish: bool) -> Result<(), JournalError> {
        if let Some(origin) = self
            .execution
            .as_ref()
            .and_then(|execution| execution.document.peer_origin_work_key.as_ref())
        {
            let origin = origin.clone();
            let name = format!("peer-origin-{}.json", self.graph_id);
            match self.directory.read_stable(OsStr::new(&name), 4096) {
                Ok(bytes) => {
                    let retained: provenant_records::WorkKey =
                        serde_json::from_slice(&bytes).map_err(|_| JournalError::BadEnvelope)?;
                    if retained != origin {
                        return Err(JournalError::GraphMismatch);
                    }
                }
                Err(error) if error.is_not_found() => {
                    if !publish {
                        return Ok(());
                    }
                    let bytes = CanonicalV1::bytes(&origin)?;
                    self.directory
                        .atomic_write(
                            OsStr::new(&name),
                            ".peer-origin.",
                            bytes.as_bytes(),
                            PublishMode::NoReplace,
                        )?
                        .require_durable()
                        .map_err(JournalError::DurabilityUnconfirmed)?;
                }
                Err(error) => return Err(error.into()),
            }
            #[cfg(test)]
            if publish {
                inject_crash(CrashPoint::PeerOrigin);
            }
        }
        Ok(())
    }

    fn has_retained_identity(&self) -> Result<bool, JournalError> {
        for name in [
            OsString::from(format!("graph-{}.reserved", self.graph_id)),
            OsString::from(format!("peer-origin-{}.json", self.graph_id)),
            OsString::from(format!("{}.events.jsonl", self.graph_id)),
        ] {
            match self.directory.open_read(&name) {
                Ok(_) => return Ok(true),
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }
}

#[derive(Default)]
struct ArtifactCleanup {
    recovered: bool,
    interrupted_at: Option<std::path::PathBuf>,
    prompt_cookie: Option<provenant_os::fs::DirectoryPosition>,
}

#[derive(Default)]
struct RetiredCollection {
    removed: usize,
    interrupted_at: Option<std::path::PathBuf>,
    cookie: Option<provenant_os::fs::DirectoryPosition>,
    directory: GraphDirectoryStamp,
}

/// Remove one directory tree without following links, checking the sweep
/// budget before every entry. False means the budget stopped it; the caller
/// retries the same tree.
fn remove_tree(
    directory: &Directory,
    control: &provenant_core::SweepControl<'_>,
) -> Result<bool, JournalError> {
    for entry in directory.entries()? {
        if !control.should_continue() {
            return Ok(false);
        }
        let name = entry?;
        let metadata = match directory.metadata_at(&name, false) {
            Ok(metadata) => metadata,
            Err(error) if error.is_not_found() => continue,
            Err(error) => return Err(error.into()),
        };
        match metadata.kind {
            provenant_os::fs::FileKind::Directory => {
                let child = directory.open_verified_directory(&name)?;
                let complete = remove_tree(&child, control)?;
                drop(child);
                if !complete {
                    return Ok(false);
                }
                directory.rmdir(&name)?;
            }
            provenant_os::fs::FileKind::Symlink => {
                directory.unlink_symlink(&name, &metadata)?;
            }
            _ => directory.unlink(&name)?,
        }
    }
    directory.sync()?;
    Ok(true)
}

fn orphan_artifact_id(entry: &OsStr) -> Option<&str> {
    let text = entry.to_str()?;
    if let Some(id) = text.strip_suffix(".events.jsonl") {
        return valid_identifier(id).then_some(id);
    }
    let name = text.strip_prefix("graph-")?;
    let id = [".lock", ".unreadable", ".advance-error"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .or_else(|| {
            name.split_once(".prompt-").and_then(|(id, digest)| {
                (digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
                    .then_some(id)
            })
        })?;
    valid_identifier(id).then_some(id)
}

fn retired_archive_has_live_references(
    directory: &Directory,
    references: &GraphAttemptReferences<'_>,
) -> Result<bool, JournalError> {
    for entry in directory.entries()? {
        let entry = entry?;
        let metadata = match directory.metadata_at(&entry, false) {
            Ok(metadata) => metadata,
            Err(error) if error.is_not_found() => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.kind == provenant_os::fs::FileKind::Directory {
            let child = directory.open_verified_directory(&entry)?;
            if retired_archive_has_live_references(&child, references)? {
                return Ok(true);
            }
            continue;
        }
        let graph_id = retired_archive_graph_id(&entry);
        let Some(graph_id) = graph_id else {
            // An unknown archived file has no graph identity to prove safe.
            return Ok(true);
        };
        if peer_origin_unreleased(directory, graph_id)?
            || references.has_live_or_unresolved_attempt(graph_id)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn retired_archive_graph_id(entry: &OsStr) -> Option<&str> {
    let text = entry.to_str()?;
    if let Some(graph_id) = text
        .strip_prefix("graph-")
        .and_then(|name| name.strip_suffix(".json"))
    {
        return valid_identifier(graph_id).then_some(graph_id);
    }
    if let Some(graph_id) = text
        .strip_prefix("graph-")
        .and_then(|name| name.strip_suffix(".reserved"))
    {
        return valid_identifier(graph_id).then_some(graph_id);
    }
    if let Some(graph_id) = text
        .strip_prefix("peer-origin-")
        .and_then(|name| name.strip_suffix(".json"))
    {
        return valid_identifier(graph_id).then_some(graph_id);
    }
    if let Some(graph_id) = text.strip_suffix(".pending") {
        return valid_identifier(graph_id).then_some(graph_id);
    }
    orphan_artifact_id(entry)
}

fn entry_exists(directory: &Directory, name: &OsStr) -> Result<bool, JournalError> {
    match directory.metadata_at(name, false) {
        Ok(_) => Ok(true),
        Err(error) if error.is_not_found() => Ok(false),
        Err(error) => Err(error.into()),
    }
}

impl GraphJournal for FileJournal {
    type Error = JournalError;

    fn load(&mut self, graph_id: &str) -> Result<Option<GraphCheckpoint>, Self::Error> {
        let error_graph_id = self.graph_id.clone();
        (|| {
            if graph_id != self.graph_id {
                return Err(JournalError::GraphMismatch);
            }
            Ok(load_checkpoint(&self.directory, graph_id)?.map(|stored| stored.checkpoint))
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    fn apply_cancellation(
        &mut self,
        document: &GraphDocument,
        checkpoint: &mut GraphCheckpoint,
    ) -> Result<bool, Self::Error> {
        let error_graph_id = self.graph_id.clone();
        super::cancellation_intent::acknowledge(self, document, checkpoint)
            .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }

    fn save(&mut self, checkpoint: &GraphCheckpoint) -> Result<(), Self::Error> {
        let error_graph_id = self.graph_id.clone();
        (|| {
            if checkpoint.graph_id != self.graph_id {
                return Err(JournalError::GraphMismatch);
            }
            let execution = self.execution.as_ref().ok_or(JournalError::BadEnvelope)?;
            if execution.bases != checkpoint.bases {
                return Err(JournalError::GraphMismatch);
            }
            let mut stored = StoredCheckpoint {
                extra: self.extra.clone(),
                status_summary: None,
                schema_version: CHECKPOINT_SCHEMA_VERSION,
                digest: checkpoint_digest(checkpoint, execution)?.to_string(),
                checkpoint: checkpoint.clone(),
                execution: execution.clone(),
            };
            let inline = CanonicalV1::bytes(&stored)?;
            let validated = decode_checkpoint_limited(
                inline.as_bytes(),
                &self.graph_id,
                inline.as_bytes().len() as u64,
            )?;
            let mut status_checkpoint = validated.checkpoint.clone();
            status_summary::recover_minima(execution, &mut status_checkpoint)?;
            stored.status_summary = Some(StatusSummary::from_checkpoint(&status_checkpoint));
            // Prompts live in the store, so the limit applies to the digest form.
            let mut compact = serde_json::to_value(&stored)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            let original = compact.clone();
            prompt_store::externalise(&self.directory, &self.graph_id, &mut compact)?;
            let mut restored = compact.clone();
            prompt_store::rehydrate_value(&self.directory, &self.graph_id, &mut restored)?;
            if restored != original {
                return Err(JournalError::BadDigest);
            }
            let bytes = CanonicalV1::bytes(&compact)?;
            if bytes.as_bytes().len() as u64 > MAX_CHECKPOINT_BYTES {
                return Err(JournalError::TooLarge);
            }
            let previous_bytes = read_checkpoint_bytes(&self.directory, &self.graph_id)?;
            let previous_publication_digest = previous_bytes
                .as_deref()
                .map(CanonicalV1::file_digest)
                .map(|digest| digest.to_string());
            let previous_current = !previous_bytes
                .as_deref()
                .is_some_and(migration::needs_upgrade);
            let previous = previous_bytes
                .map(|bytes| decode_checkpoint_in(&self.directory, &bytes, &self.graph_id))
                .transpose()?;
            let previous_checkpoint_digest = previous
                .as_ref()
                .map(|previous| {
                    CanonicalV1::record_digest("fabric-graph-event", 1, &previous.checkpoint)
                })
                .transpose()?
                .map(|digest| digest.to_string());
            // An older stored version is republished even when unchanged.
            // Otherwise a save that changes nothing publishes nothing: no event, no
            // rewritten checkpoint or reservation, no observation. A waiter
            // watches those files, so rewriting them wakes the waiter that
            // read them. The reservation is already in place, because a
            // stored checkpoint exists only after its first publication.
            if previous_current
                && previous.as_ref().is_some_and(|previous| {
                    previous.schema_version == stored.schema_version
                        && previous.digest == stored.digest
                        && previous.extra == stored.extra
                })
            {
                return self.confirm_unchanged(&stored);
            }
            self.reserve_name()?;
            let publication_digest = CanonicalV1::file_digest(bytes.as_bytes()).to_string();
            events::append_changes(
                &self.directory,
                &self.graph_id,
                previous.as_ref().map(|stored| &stored.checkpoint),
                checkpoint,
                Some(&execution.document),
                events::PublicationDigests::new(
                    &publication_digest,
                    previous_publication_digest.as_deref(),
                    previous_checkpoint_digest.as_deref(),
                ),
            )?;
            // This marker is the durable hand-off from save to host ingestion.
            // It precedes the authoritative checkpoint so a crash cannot leave
            // a committed revision with no work for the next tick.
            observations::mark_pending(&self.directory, &self.graph_id)?;
            let markers = open_or_create(&self.directory, OsStr::new("pending"))?;
            let pending = stored_pending(&stored);
            if pending {
                write_pending_marker(&markers, &self.graph_id)?;
                #[cfg(test)]
                inject_crash(CrashPoint::PendingMarker);
            }
            self.directory
                .atomic_write(
                    &self.checkpoint_name(),
                    ".graph-checkpoint.",
                    bytes.as_bytes(),
                    PublishMode::Replace,
                )?
                .require_durable()
                .map_err(JournalError::DurabilityUnconfirmed)?;
            if !pending {
                #[cfg(test)]
                inject_crash(CrashPoint::TerminalCheckpoint);
                remove_pending_marker(&markers, &self.graph_id)?;
            }
            Ok(())
        })()
        .map_err(|error: JournalError| error.for_graph(&error_graph_id))
    }
}

fn stored_pending(stored: &StoredCheckpoint) -> bool {
    let checkpoint = &stored.checkpoint;
    next_step::pending(checkpoint)
        || checkpoint.pending_steers.has_pending()
        || checkpoint
            .nodes
            .iter()
            .any(|node| matches!(node.state, NodeState::Pending | NodeState::Running))
        || !checkpoint.cancelled
            && !checkpoint.delivered
            && stored.execution.document.delivery == Some(provenant_records::run::DeliveryMode::Pr)
            && checkpoint.successful()
}

/// Remove scratch documents equal to this graph's retained document. The
/// execution directory may already have been removed.
#[derive(Default)]
struct ScratchCollection {
    interrupted: bool,
    cookie: Option<provenant_os::fs::DirectoryPosition>,
    directory: GraphDirectoryStamp,
}

fn collect_scratch_documents(
    execution: &GraphExecution,
    control: &provenant_core::SweepControl<'_>,
    resume: Option<(provenant_os::fs::DirectoryPosition, GraphDirectoryStamp)>,
) -> Result<ScratchCollection, JournalError> {
    let directory = match Directory::open_anchor(&execution.directory) {
        Ok(directory) => directory,
        Err(error) if error.is_not_found() => return Ok(ScratchCollection::default()),
        Err(error) => return Err(error.into()),
    };
    let mut directory = directory;
    for component in [".provenant", "scratch", "graphs"] {
        directory = match directory.open_verified_directory(OsStr::new(component)) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(ScratchCollection::default()),
            Err(error) => return Err(error.into()),
        };
    }
    let mut metadata = directory.metadata()?;
    if metadata.uid == provenant_os::fs::effective_uid() && metadata.mode & 0o077 != 0 {
        if !control.should_continue() {
            return Ok(ScratchCollection {
                interrupted: true,
                cookie: Some(Default::default()),
                directory: GraphDirectoryStamp::read(&directory),
            });
        }
        directory.make_private()?;
        metadata = directory.metadata()?;
    }
    if metadata.uid != provenant_os::fs::effective_uid() || metadata.mode & 0o077 != 0 {
        return Ok(ScratchCollection::default());
    }
    let mut removed = false;
    let mut entries = directory.entries()?;
    if let Some((position, _stamp)) = resume.filter(|(_, stamp)| stamp.matches(&directory))
        && entries.seek(position).is_err()
    {
        entries = directory.entries()?;
    }
    let mut report = ScratchCollection::default();
    loop {
        let before = entries.position()?;
        let Some(entry) = entries.next() else { break };
        let name = entry?;
        if !control.should_continue() {
            report.interrupted = true;
            report.cookie = Some(before);
            break;
        }
        let Ok(metadata) = directory.metadata_at(&name, false) else {
            continue;
        };
        if metadata.uid != provenant_os::fs::effective_uid() || metadata.links != 1 {
            continue;
        }
        if !control.should_continue() {
            report.interrupted = true;
            report.cookie = Some(before);
            break;
        }
        let Ok(bytes) = directory.read_stable(
            &name,
            crate::config::GraphLimits::document_bytes_bound().maximum_u64(),
        ) else {
            continue;
        };
        if !control.should_continue() {
            report.interrupted = true;
            report.cookie = Some(before);
            break;
        }
        if serde_json::from_slice::<GraphDocument>(&bytes)
            .ok()
            .as_ref()
            != Some(&execution.document)
        {
            continue;
        }
        if !directory
            .metadata_at(&name, false)
            .is_ok_and(|current| metadata.unchanged(&current))
        {
            continue;
        }
        if !control.should_continue() {
            report.interrupted = true;
            report.cookie = Some(before);
            break;
        }
        match directory.unlink(&name) {
            Ok(()) => removed = true,
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error.into()),
        }
    }
    if removed {
        directory
            .sync()
            .map_err(JournalError::DurabilityUnconfirmed)?;
    }
    report.directory = GraphDirectoryStamp::read(&directory);
    Ok(report)
}

fn pending_marker_name(graph_id: &str) -> OsString {
    format!("{graph_id}.pending").into()
}

fn write_pending_marker(markers: &Directory, graph_id: &str) -> Result<(), JournalError> {
    markers
        .atomic_write(
            &pending_marker_name(graph_id),
            ".pending.",
            b"1",
            PublishMode::Replace,
        )?
        .require_durable()
        .map_err(JournalError::DurabilityUnconfirmed)
}

fn remove_pending_marker(markers: &Directory, graph_id: &str) -> Result<(), JournalError> {
    match markers.unlink(&pending_marker_name(graph_id)) {
        Ok(()) => markers.sync().map_err(JournalError::DurabilityUnconfirmed),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn unreadable_marker_name(graph_id: &str) -> OsString {
    format!("graph-{graph_id}.unreadable").into()
}

pub(super) fn advance_note_name(graph_id: &str) -> OsString {
    format!("graph-{graph_id}.advance-error").into()
}

fn checkpoint_file_name(graph_id: &str) -> OsString {
    format!("graph-{graph_id}.json").into()
}

pub(super) fn graph_directory(root: &StateRoot, project: ProjectId) -> Result<Directory, FsError> {
    let root = Directory::open_anchor(root.as_path())?;
    let fabric = root.open_verified_directory(OsStr::new("fabric"))?;
    let graphs = fabric.open_verified_directory(OsStr::new("graphs"))?;
    graphs.open_verified_directory(OsStr::new(&project.to_string()))
}

pub(super) fn load_checkpoint(
    directory: &Directory,
    graph_id: &str,
) -> Result<Option<StoredCheckpoint>, JournalError> {
    (|| {
        read_checkpoint_bytes(directory, graph_id)?
            .map(|bytes| decode_checkpoint_in(directory, &bytes, graph_id))
            .transpose()
    })()
    .map_err(|error: JournalError| error.for_graph(graph_id))
}

/// Record an unreadable checkpoint once, keyed by the exact bytes that failed.
/// Returns true only when this observation should be reported. The marker keeps
/// the file digest and the typed reason; an identical later read is skipped and
/// changed bytes are reported again. This is independent of advance errors, so
/// an operator can always retire the record with `provenant stop -- NAME`.
fn quarantine_unreadable_once(
    directory: &Directory,
    graph_id: &str,
    bytes: &[u8],
    reason: &'static str,
) -> bool {
    let digest = CanonicalV1::file_digest(bytes).to_string();
    let name = unreadable_marker_name(graph_id);
    let mut previous = String::new();
    if let Ok(mut file) = directory.open_read(&name) {
        let _ = file.by_ref().take(128).read_to_string(&mut previous);
    }
    // Older markers held only the digest on one line; read that first line so
    // they keep quarantining the same bytes.
    let already = previous
        .lines()
        .next()
        .is_some_and(|line| line.trim() == digest);
    if already {
        return false;
    }
    let content = format!("{digest}\n{reason}");
    let _ = directory.atomic_write(
        &name,
        ".graph-unreadable.",
        content.as_bytes(),
        PublishMode::Replace,
    );
    true
}

/// Load a checkpoint for a host tick read. Unreadable records and readable
/// checkpoints whose expansion pause disagrees with the graph pause are
/// quarantined once and skipped on later ticks over the same bytes. Only a
/// genuinely absent record returns `None`; a first sighting reports a typed
/// notice, and a transport or lock error keeps its own cause.
fn load_checkpoint_for_tick(
    root: &StateRoot,
    project: ProjectId,
    graph_id: &str,
) -> Result<Option<StoredCheckpoint>, Box<dyn std::error::Error>> {
    if !valid_identifier(graph_id) {
        return Err(JournalError::InvalidGraphId.for_graph(graph_id).into());
    }
    let directory = match graph_directory(root, project) {
        Ok(directory) => directory,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let bytes = match read_checkpoint_bytes(&directory, graph_id)
        .map_err(|error| error.for_graph(graph_id))?
    {
        Some(bytes) => bytes,
        None => {
            let _ = directory.unlink(&unreadable_marker_name(graph_id));
            return Ok(None);
        }
    };
    match decode_checkpoint_in(&directory, &bytes, graph_id) {
        Ok(stored) if !stored.checkpoint.expansion_pause_owns_graph_pause() => {
            // The bytes are readable but the pause pair disagrees. Quarantine
            // it on the same byte key as a decode failure so a tick reports it
            // once and `provenant stop -- NAME` is the named next step (#4106).
            let reason = "invalid_expansion_pause";
            if quarantine_unreadable_once(&directory, graph_id, &bytes, reason) {
                Err(UnreadableCheckpointNotice(graph_id.to_owned(), reason).into())
            } else {
                Ok(None)
            }
        }
        Ok(stored) => {
            let _ = directory.unlink(&unreadable_marker_name(graph_id));
            Ok(Some(stored))
        }
        Err(error) if error.is_unreadable() => {
            let reason = error.root_cause().code();
            if quarantine_unreadable_once(&directory, graph_id, &bytes, reason) {
                Err(UnreadableCheckpointNotice(graph_id.to_owned(), reason).into())
            } else {
                Ok(None)
            }
        }
        Err(error) => Err(error.for_graph(graph_id).into()),
    }
}

/// Decode a checkpoint whose prompts may be held in the prompt store.
pub(super) fn decode_checkpoint_in(
    directory: &Directory,
    bytes: &[u8],
    graph_id: &str,
) -> Result<StoredCheckpoint, JournalError> {
    let bytes = prompt_store::rehydrate(directory, graph_id, bytes)?;
    let bytes = migration::upgrade_on_read(&bytes)?;
    decode_checkpoint_limited(&bytes, graph_id, bytes.len() as u64)
}

// The sole reader of older checkpoint envelopes. Every old record is digest-checked
// before its keys move; each step is idempotent, so a record already at the
// current version is returned untouched and a resumed cut-over changes nothing.
pub(super) fn read_checkpoint_bytes(
    directory: &Directory,
    graph_id: &str,
) -> Result<Option<Vec<u8>>, JournalError> {
    #[cfg(test)]
    CHECKPOINT_READS.with(|reads| reads.set(reads.get() + 1));
    #[cfg(feature = "fixture")]
    READ_GRAPH_IDS.with(|ids| ids.borrow_mut().push(graph_id.to_owned()));
    #[cfg(feature = "fixture")]
    if let Ok(mut capture) = SHARED_READ_CAPTURE.lock()
        && let Some((prefix, ids)) = capture.as_mut()
        && graph_id.starts_with(prefix.as_str())
    {
        ids.push(graph_id.to_owned());
    }
    let file = match directory.open_read(OsStr::new(&format!("graph-{graph_id}.json"))) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    let mut reader = file.take(MAX_CHECKPOINT_BYTES + 1);
    reader.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
        return Err(JournalError::TooLarge);
    }
    Ok(Some(bytes))
}

/// Delete a graph's checkpoint, prompt blobs, event log, markers and pending
/// entry. The caller holds the graph lock and has already run any finalizer.
/// The graph name reservation is kept so an identity is never reused.
fn remove_graph_files(directory: &Directory, graph_id: &str) -> Result<(), JournalError> {
    match directory.unlink(&checkpoint_file_name(graph_id)) {
        Ok(()) => {}
        Err(error) if error.is_not_found() => {}
        Err(error) => return Err(error.into()),
    }
    prompt_store::remove(directory, graph_id)?;
    for sidecar in [
        unreadable_marker_name(graph_id),
        advance_note_name(graph_id),
        events::name(graph_id),
        OsString::from(format!("peer-origin-{graph_id}.json")),
    ] {
        unlink_optional_sidecar(directory, &sidecar)?;
    }
    match directory.open_verified_directory(OsStr::new("pending")) {
        Ok(markers) => {
            remove_pending_marker(&markers, graph_id)?;
            markers.sync()?;
        }
        Err(error) if error.is_not_found() => {}
        Err(error) => return Err(error.into()),
    }
    directory
        .sync()
        .map_err(JournalError::DurabilityUnconfirmed)
}

fn unlink_optional_sidecar(directory: &Directory, name: &OsStr) -> Result<(), JournalError> {
    match directory.unlink(name) {
        Ok(()) => Ok(()),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
pub(super) fn decode_checkpoint(
    bytes: &[u8],
    graph_id: &str,
) -> Result<StoredCheckpoint, JournalError> {
    decode_checkpoint_limited(bytes, graph_id, MAX_CHECKPOINT_BYTES)
}

fn replay_limits() -> crate::config::GraphLimits {
    crate::config::GraphLimits {
        nodes: usize::MAX,
        edges: usize::MAX,
        routes_per_node: u16::MAX as usize,
        node_prompt_bytes: usize::MAX,
        graph_prompt_bytes: usize::MAX,
        fan_out_width: usize::MAX,
        expansion_depth: usize::MAX,
        ..Default::default()
    }
}

fn decode_checkpoint_limited(
    bytes: &[u8],
    graph_id: &str,
    max_bytes: u64,
) -> Result<StoredCheckpoint, JournalError> {
    let stored = decode_verified_checkpoint(bytes, graph_id, max_bytes.max(MAX_CHECKPOINT_BYTES))?;
    let limits = replay_limits();
    let (base, _) = validate_replay_plan(&stored.execution.document, &limits)
        .map_err(|_| JournalError::InvalidTopology)?;
    let plan_digest = plan_digest(&base)?;
    if stored.checkpoint.plan_digest != plan_digest.to_string() {
        return Err(JournalError::BadDigest);
    }
    plans::validate_persisted_topology(
        &stored.execution.document,
        &stored.checkpoint.extensions,
        &stored.checkpoint.expansions,
        &limits,
    )
    .map_err(|_| JournalError::InvalidTopology)?;
    Ok(stored)
}

fn decode_verified_checkpoint(
    bytes: &[u8],
    graph_id: &str,
    max_bytes: u64,
) -> Result<StoredCheckpoint, JournalError> {
    #[cfg(test)]
    CHECKPOINT_DECODES.with(|decodes| decodes.set(decodes.get() + 1));
    let stored: StoredCheckpoint = provenant_records::decode(
        bytes,
        Limits {
            max_bytes,
            max_depth: 64,
            max_members: MAX_CHECKPOINT_MEMBERS,
        },
    )?;
    if stored.schema_version != CHECKPOINT_SCHEMA_VERSION {
        return Err(DecodeError::UnsupportedVersion {
            found: stored.schema_version,
            line: 1,
            column: 1,
        }
        .into());
    }
    for (found, supported) in [
        (stored.checkpoint.schema_version, 2),
        (stored.execution.document.schema_version, 2),
    ] {
        if found > supported {
            return Err(DecodeError::UnsupportedVersion {
                found,
                line: 1,
                column: 1,
            }
            .into());
        }
    }
    if stored.checkpoint.schema_version != 2 {
        return Err(JournalError::BadEnvelope);
    }
    let document = &stored.execution.document;
    let has_v2 = super::validation::document_requires_v2_fields(document)
        || stored
            .execution
            .bases
            .is_some_and(|bases| bases.review.is_some())
        || stored
            .checkpoint
            .expansions
            .iter()
            .any(|expansion| nodes_have_v2(&expansion.nodes));
    // Matches validate_schema: version 2 may omit every v2 field.
    if !matches!(document.schema_version, 1 | 2)
        || document.schema_version < u64::from(minimum_schema_version(document))
        || document.schema_version == 1 && has_v2
    {
        return Err(JournalError::BadEnvelope);
    }
    let digest = checkpoint_digest(&stored.checkpoint, &stored.execution)?;
    if digest.to_string() != stored.digest {
        return Err(JournalError::BadDigest);
    }
    if !stored.execution.valid_bases() {
        return Err(JournalError::BadEnvelope);
    }
    if stored.checkpoint.graph_id != graph_id
        || stored.execution.document.graph_id != graph_id
        || !stored.execution.directory.is_absolute()
    {
        return Err(JournalError::GraphMismatch);
    }

    let mut stored = stored;
    hydrate_checkpoint(
        &mut stored.checkpoint,
        &stored.execution.document,
        stored.execution.bases,
    );
    Ok(stored)
}

#[derive(Serialize, Deserialize)]
// CHECKPOINT_SCHEMA_VERSION owns stored layout changes; v2 crosses the declared migration.
pub(super) struct StoredCheckpoint {
    /// Envelope extensions sit outside the checkpoint digest.
    #[serde(flatten)]
    pub extra: provenant_records::ExtraFields,
    #[serde(rename = "!status", default, skip_serializing_if = "Option::is_none")]
    pub(super) status_summary: Option<StatusSummary>,
    pub(super) schema_version: u64,
    pub(super) digest: String,
    pub(super) checkpoint: GraphCheckpoint,
    pub(super) execution: GraphExecution,
}

/// Review settlements and graph-specific sources that could not be read.
#[derive(Debug, Default)]
pub struct LandingReviews {
    pub reviews: Vec<ReviewSettlement>,
    pub unusable: Vec<String>,
}

/// Read typed Provenant review settlements covering exactly `head`.
/// The graph settlement writes this projection; the query never reads verdict prose.
/// `since_micros` is the earliest write that could have reviewed `head` (the
/// head commit time), so settled graphs last written before it are never read
/// or reported.
pub fn landing_reviews(
    root: &StateRoot,
    project: ProjectId,
    head: provenant_core::GitOid,
    since_micros: i64,
) -> Result<LandingReviews, JournalError> {
    let mut result = LandingReviews::default();
    let ids = match FileJournal::graph_ids_modified_since(root, project, since_micros) {
        Ok(ids) => ids,
        Err(error) => {
            result.unusable.push(format!(
                "project {project}: cannot enumerate graph review sources: {error}"
            ));
            return Ok(result);
        }
    };
    for id in ids {
        let checkpoint = match FileJournal::read_checkpoint(root, project, &id) {
            Ok(Some(checkpoint)) => checkpoint,
            Ok(None) => continue,
            Err(error) => {
                result.unusable.push(error.for_graph(&id).to_string());
                continue;
            }
        };
        for node in &checkpoint.nodes {
            if node.state == NodeState::Succeeded
                && let Some(review) = node
                    .review_settlement
                    .as_ref()
                    .filter(|review| review.head == head)
            {
                result.reviews.push(review.clone());
            }
        }
    }
    Ok(result)
}

pub(super) fn open_or_create(directory: &Directory, name: &OsStr) -> Result<Directory, FsError> {
    match directory.open_verified_directory(name) {
        Ok(child) => Ok(child),
        Err(error) if error.is_not_found() => {
            match directory.mkdir(name, 0o700) {
                Ok(()) => directory.sync()?,
                Err(error) if error.is_exists() => {}
                Err(error) => return Err(error),
            }
            directory.open_verified_directory(name)
        }
        Err(error) => Err(error),
    }
}
