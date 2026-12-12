use super::*;
use provenant_core::{
    ActorId, AttemptId, CancelToken, Clock as _, Digest, MonoTime, OperationId, ProjectId,
    RootInputs, TestClock, WallTime,
};
use provenant_os::exec::{ExecOptions, Executor, StreamPolicy, SystemExecutor, Termination};
use provenant_records::custody::Scope;
use provenant_records::{AttemptFile, CanonicalV1};
use provenant_supervisor::custody::{
    CaptureTotals, ExitObservation, PublicationState, SettlementEvidence,
};
use std::{
    ffi::OsString,
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    time::Duration,
};
type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

/// The production layout for a test attempt: its record directory under
/// `attempts/<id>` and its temporary scratch under `attempt-scratch/<id>/tmp`.
/// Fixtures that bind a private Git view must use this, not a record-local tmp.
pub(crate) fn scratch_layout(state: &Path, id: AttemptId) -> std::io::Result<(PathBuf, PathBuf)> {
    let attempt = state.join("attempts").join(id.to_string());
    let temporary = crate::plan::scratch_root(state, id).join("tmp");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(&attempt)?;
    builder.create(&temporary)?;
    Ok((attempt, temporary))
}

#[test]
fn run_store_observation_covers_commits_and_publishes_post_commit_hints() -> TestResult {
    let temporary = tempfile::tempdir()?;
    let execution = context(temporary.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let request = call(&clock, &cancel);
    let store = RunStore::open(&execution, &request)?;
    let paths = store.observation_paths();
    let state = execution.state_root.as_path();
    for expected in [
        state.join("run.sqlite3"),
        state.join("run.sqlite3-wal"),
        state.join("run.sqlite3-journal"),
        state.join(provenant_os::changes::FILE_NAME),
    ] {
        assert!(paths.contains(&expected));
    }

    let before = provenant_os::changes::read(state)?.board;
    store.write(&request, |tx| {
        tx.execute_batch("CREATE TABLE observation_fixture (value INTEGER)")?;
        Ok(())
    })?;
    let after = provenant_os::changes::read(state)?.board;
    assert_ne!(after, before);
    assert!(after.is_some());

    let before_failed_write = after;
    let failed: Result<()> =
        store.write(&request, |_tx| Err(RunError::Validation("fixture abort")));
    assert!(failed.is_err());
    assert_eq!(
        provenant_os::changes::read(state)?.board,
        before_failed_write
    );
    Ok(())
}

/// Synthetic admission facts, including a process table independent of the host.
pub(super) struct HostFacts {
    pub(super) available: u64,
    pub(super) total: u64,
    pub(super) process_used: u64,
    pub(super) disk: u64,
    pub(super) process_limit: u64,
    pub(super) identity: Option<provenant_supervisor::census::ProcessIdentity>,
    observations: std::cell::Cell<usize>,
}
impl HostFacts {
    pub(super) fn new(available: u64) -> Self {
        Self {
            available,
            total: 100,
            process_used: 1,
            disk: u64::MAX,
            process_limit: 100,
            identity: Some(Self::identity()),
            observations: std::cell::Cell::new(0),
        }
    }
    pub(super) fn observations(&self) -> usize {
        self.observations.get()
    }
    fn identity() -> provenant_supervisor::census::ProcessIdentity {
        provenant_supervisor::census::ProcessIdentity {
            boot: "test-boot".into(),
            pid: 42,
            native_start: 1,
            group_id: 42,
            session_id: 42,
        }
    }
}
impl Resources for HostFacts {
    fn memory(&self) -> std::io::Result<provenant_os::sys::resources::MemorySample> {
        Ok(provenant_os::sys::resources::MemorySample {
            available_bytes: self.available,
            total_bytes: self.total,
        })
    }
    fn disk(&self, _: &provenant_os::fs::Directory) -> std::io::Result<u64> {
        Ok(self.disk)
    }
    fn process_budget(&self) -> std::io::Result<provenant_os::sys::resources::ProcessBudget> {
        Ok(provenant_os::sys::resources::ProcessBudget {
            used: self.process_used,
            limit: self.process_limit,
        })
    }
    fn guardian_identity(&self) -> Option<provenant_supervisor::census::ProcessIdentity> {
        self.identity.clone()
    }
    fn observe_process(&self, pid: i64) -> provenant_supervisor::census::ProcessObservation {
        use provenant_supervisor::census::{ProcessFact, ProcessObservation};
        self.observations.set(self.observations.get() + 1);
        if let Some(identity) = self
            .identity
            .as_ref()
            .filter(|identity| pid == identity.pid)
        {
            ProcessObservation::Present(ProcessFact {
                identity: identity.clone(),
                parent_pid: 1,
                zombie: false,
                cpu_micros: None,
                command: None,
            })
        } else {
            ProcessObservation::Absent
        }
    }
}

#[test]
fn host_facts_can_override_resource_and_process_observations() {
    let mut facts = HostFacts::new(23);
    facts.total = 80;
    facts.process_used = 7;
    facts.process_limit = 9;
    facts.identity = None;
    let memory = facts.memory().expect("fixture memory");
    assert_eq!((memory.available_bytes, memory.total_bytes), (23, 80));
    let budget = facts.process_budget().expect("fixture budget");
    assert_eq!((budget.used, budget.limit), (7, 9));
    assert!(facts.guardian_identity().is_none());
    assert!(matches!(
        facts.observe_process(42),
        provenant_supervisor::census::ProcessObservation::Absent
    ));
}

#[test]
fn route_identity_distinguishes_missing_evidence_from_contradictions() {
    use crate::reader::{RouteIdentity as I, route_identity};
    let command = RouteRecord {
        provider: Some("command".into()),
        ..Default::default()
    };
    assert_eq!(
        route_identity(Some(&command), Some(&command), Some(&command)),
        I::Observed
    );
    let route = RouteRecord {
        provider: Some("cursor".into()),
        model: Some("cursor/model".into()),
        effort: Some("high".into()),
        account_key: Some("requested-account".into()),
        ..Default::default()
    };
    assert_eq!(
        route_identity(Some(&route), Some(&route), Some(&route)),
        I::Observed
    );
    assert_eq!(
        route_identity(Some(&route), Some(&route), None),
        I::Unobserved
    );
    let incomplete = RouteRecord {
        model: None,
        ..route.clone()
    };
    assert_eq!(
        route_identity(Some(&route), Some(&route), Some(&incomplete)),
        I::Unobserved
    );
    for changed in [
        RouteRecord {
            provider: Some("other".into()),
            ..route.clone()
        },
        RouteRecord {
            model: Some("cursor/other".into()),
            ..route.clone()
        },
        RouteRecord {
            effort: Some("low".into()),
            ..route.clone()
        },
        RouteRecord {
            account_key: Some("other-account".into()),
            ..route.clone()
        },
    ] {
        assert_eq!(
            route_identity(Some(&route), Some(&route), Some(&changed)),
            I::Mismatch
        );
        assert_eq!(
            route_identity(Some(&route), Some(&changed), Some(&route)),
            I::Mismatch
        );
    }
    assert!(!I::Unobserved.permits_success(&[]));
    assert!(I::Unobserved.permits_success(&[SettlementSignal::IdentityUnobserved]));
    assert!(!I::Mismatch.permits_success(&[SettlementSignal::IdentityUnobserved]));
}

#[test]
fn unsafe_path_reports_each_check_and_relative_path() {
    let mut messages = std::collections::BTreeSet::new();
    for (check, reason) in [
        (PathCheck::Mode, "mode"),
        (PathCheck::Owner, "owner"),
        (PathCheck::Symlink, "symlink"),
        (PathCheck::Kind, "kind"),
        (PathCheck::Links, "link count"),
        (PathCheck::Identity, "identity mismatch"),
        (PathCheck::Containment, "outside the root"),
        (PathCheck::Missing, "missing"),
    ] {
        let error = RunError::unsafe_path("runs/example/process.json", check);
        assert!(
            matches!(&error, RunError::UnsafePath { path, check: actual }
            if path == std::path::Path::new("runs/example/process.json") && *actual == check)
        );
        let message = error.to_string();
        assert!(message.contains("runs/example/process.json"), "{message}");
        assert!(message.contains(reason), "{message}");
        assert!(messages.insert(message));
    }
}

#[test]
fn unsafe_state_root_is_named_relative_to_itself() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    drop(RunStore::open(&context, &call)?);
    std::fs::set_permissions(
        context.state_root.as_path(),
        std::fs::Permissions::from_mode(0o755),
    )?;
    let error = match RunStore::open_read_only(&context, &call) {
        Err(error) => error,
        Ok(_) => panic!("unsafe state root was accepted"),
    };
    assert_eq!(
        error.to_string(),
        "run-store path . is not private or contained: mode"
    );
    let error = match RunStore::open(&context, &call) {
        Err(error) => error,
        Ok(_) => panic!("unsafe state root was accepted for writing"),
    };
    assert_eq!(
        error.to_string(),
        "run-store path . is not private or contained: mode"
    );
    Ok(())
}
#[test]
fn lane_listings_do_not_flush_a_settled_attempts_delivery_receipt() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    let _run = store.create(&input, &call)?;
    crate::dispatch_tests::seal_exit(&store, &exit())?;
    let settled = store.publish_terminal(id, 1, &publication(), &exit(), &call)?;
    assert!(matches!(
        settled.state,
        AttemptState::Terminal {
            outcome: Outcome::Succeeded,
            ..
        }
    ));
    let attempt = store.attempt_dir(id, false)?;
    let receipt = serde_json::json!({
        "schema_version": 1,
        "remote": "origin",
        "branch": "lane",
        "head": null,
        "state": {"state": "no_new_commits"},
    });
    crate::artifacts::seal(
        &attempt,
        "delivery.json",
        &serde_json::to_vec(&receipt)?,
        RECORD_LIMIT,
    )?;

    // Every settled writer in the history is read for a status or target
    // lookup; a durable flush per row made those commands take minutes under
    // disk load. Only mutation consumers need the flush.
    crate::artifacts::sync_probe::reset();
    let page = store.lanes(
        &LaneQuery {
            targets: Vec::new(),
            all: true,
            limit: 10,
            after: 0,
            newest_first: false,
            owner: None,
            unseen_after: None,
        },
        &call,
    )?;
    assert_eq!(page.lanes.len(), 1);
    assert_eq!(crate::artifacts::sync_probe::count(), 0);
    crate::artifacts::sync_probe::reset();
    store.record(id, &call)?;
    assert!(crate::artifacts::sync_probe::count() >= 1);
    Ok(())
}
#[test]
fn mutation_record_reads_sync_the_checkpoint_while_views_do_not() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    let _run = store.create(&input, &call)?;
    let record = store.record(id, &call)?;
    let attempt = store.attempt_dir(id, false)?;
    let checkpoint = serde_json::json!({
        "schema_version": 1,
        "scope": RunStore::scope(&record),
    });
    crate::artifacts::seal(
        &attempt,
        "process.json",
        &serde_json::to_vec(&checkpoint)?,
        RECORD_LIMIT,
    )?;
    crate::artifacts::seal(&attempt, "stderr.log", b"view output", CAPTURE_LIMIT)?;

    // Mutation consumers read the checkpoint durably.
    crate::artifacts::sync_probe::reset();
    store.record(id, &call)?;
    assert!(crate::artifacts::sync_probe::count() >= 1);

    // Lane listings are a view: same checkpoint, no durable flush.
    crate::artifacts::sync_probe::reset();
    let page = store.lanes(
        &LaneQuery {
            targets: Vec::new(),
            all: true,
            limit: 10,
            after: 0,
            newest_first: false,
            owner: None,
            unseen_after: None,
        },
        &call,
    )?;
    assert_eq!(page.lanes.len(), 1);
    assert_eq!(crate::artifacts::sync_probe::count(), 0);

    // Output paging is a view too.
    crate::artifacts::sync_probe::reset();
    let chunk = store.read_output(
        id,
        ArtifactPart::Stderr,
        ByteRange::default(),
        &context,
        &call,
    )?;
    assert_eq!(chunk.bytes, b"view output");
    assert_eq!(crate::artifacts::sync_probe::count(), 0);
    Ok(())
}

/// Explicit custody for requests in the standard execution-context fixture.
pub(super) fn writer_project() -> ProjectId {
    ProjectId::from_bytes([1; 16])
}

pub(super) fn context(
    base: &Path,
) -> std::result::Result<ExecutionContext, Box<dyn std::error::Error>> {
    let base = std::fs::canonicalize(base)?;
    std::fs::create_dir_all(base.join("home"))?;
    std::fs::create_dir_all(base.join("checkout"))?;
    let mut inputs = RootInputs::new(base.join("home"), base.join("checkout"));
    inputs.state_dir = Some(base.join("state"));
    Ok(ExecutionContext {
        state_root: inputs.resolve(&provenant_os::fs::SystemPathResolver)?.state,
        project_id: ProjectId::from_bytes([1; 16]),
        actor_id: ActorId::from_bytes([2; 16]),
        read_prompts: true,
    })
}
pub(super) fn clock() -> TestClock {
    TestClock::new(
        WallTime::from_micros(100).unwrap(),
        MonoTime::from_micros(0),
    )
}
pub(super) fn call<'a>(clock: &'a TestClock, cancel: &'a CancelToken) -> Request<'a> {
    Request { clock, cancel }
}
/// The provenance of a refused artifact. Any other outcome fails the test.
pub(super) fn artifact_provenance<T>(result: Result<T>) -> ArtifactProvenance {
    match result {
        Err(RunError::ArtifactMismatch(provenance)) => provenance,
        other => panic!("expected an artifact mismatch, got {:?}", other.err()),
    }
}
/// The 12-digit prefix a digest comparison reports, built without the code under test.
pub(super) fn digest_prefix(digest: impl std::fmt::Display) -> ArtifactValue {
    let text = digest.to_string();
    ArtifactValue::Digest(text.trim_start_matches("sha256:")[..12].to_string())
}
/// Give the fixture attempt its own work key: a graph named for the attempt,
/// a node and attempt number one, so fixtures that mint ids also mint keys.
pub(crate) fn rekey(prepared: &mut PreparedRun) {
    let attempt = prepared.attempt_id;
    let context = prepared
        .request
        .task
        .context
        .get_or_insert_with(Default::default);
    context.graph_id = Some(format!("lane-{attempt}"));
    context.node_id = Some("node".to_string());
    context.attempt = Some(1);
}
pub(super) fn input() -> PreparedRun {
    let mut prepared = raw_input();
    rekey(&mut prepared);
    prepared
}
fn raw_input() -> PreparedRun {
    PreparedRun {
        attempt_id: AttemptId::from_bytes([6; 16]),
        operation_id: OperationId::parse("run-test").unwrap(),
        created_at: WallTime::from_micros(100).unwrap(),
        prompt: "exact prompt".into(),
        request: CanonicalRequest {
            extra: Default::default(),
            chair: None,
            fresh_continuation: None,
            schema_version: 1,
            task: TaskRequest {
                context: None,
                extra: Default::default(),
                limit_extensions: Default::default(),
                build_heavy: false,
                title: None,
                base: None,
                fixture: None,
                head: None,
                source_head: None,
                base_ref: None,
                writer: None,
                profile: HarnessProfile::default(),
                prompt_digest: CanonicalV1::file_digest(b"exact prompt"),
                route: RequestedRoute::Model {
                    required_family: None,
                    extra: Default::default(),
                    provider: "fixture".into(),
                    model: "fixture/model".into(),
                    effort: Some("high".into()),
                },
                account: None,
                authority_digest: Digest::from_bytes([5; 32]),
                provider_timeout_seconds: 3600,
                delivery_id: None,
                deliver: None,
                access: Default::default(),
            },
            parent: None,
            lane_depth: Some(1),
            parent_attempt: None,
        },
    }
}

#[test]
fn refused_operation_is_durable_and_replay_checks_request_identity() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let input = input();
    let diagnostic = provenant_records::diagnostic::Diagnostic::new("QUEUE_FULL")
        .category("refused")
        .detail("admission queue is full");
    let store = RunStore::open(&context, &call)?;
    store.db.execute_batch("CREATE TEMP TRIGGER refusal_write_failure BEFORE INSERT ON attempts BEGIN SELECT RAISE(ABORT, 'fixture refusal write'); END")?;
    assert!(
        store
            .record_refusal(&input, diagnostic.clone(), Some("lane".into()), &call)
            .is_err()
    );
    assert!(store.operation(&input.operation_id, &call)?.is_none());
    assert!(!store.has_runs(&call)?);
    store
        .db
        .execute_batch("DROP TRIGGER refusal_write_failure")?;
    let saved = store.record_refusal(&input, diagnostic.clone(), Some("lane".into()), &call)?;
    assert_eq!(saved.refused_at, Some(input.created_at));
    drop(store);
    let store = RunStore::open(&context, &call)?;
    let replayed = store
        .operation(&input.operation_id, &call)?
        .ok_or("missing refusal")?;
    assert_eq!(replayed.refusal, Some(diagnostic.clone()));
    assert_eq!(replayed.worktree.as_deref(), Some("lane"));
    assert_eq!(store.recent_refusals(10, &call)?, vec![replayed.clone()]);
    let mut other_context = context.clone();
    other_context.actor_id = ActorId::from_bytes([9; 16]);
    let other = RunStore::open(&other_context, &call)?;
    assert!(other.recent_refusals(10, &call)?.is_empty());
    assert!(store.recent_refusals(0, &call).is_err());
    let mut changed_kind = replayed.clone();
    changed_kind.kind = OperationKind::Cancel;
    assert!(matches!(
        store.insert_refusal(changed_kind, &call),
        Err(RunError::OperationConflict)
    ));
    let mut wrong_actor = replayed.clone();
    wrong_actor.actor_id = other_context.actor_id;
    assert!(matches!(
        store.insert_refusal(wrong_actor, &call),
        Err(RunError::Validation("refused operation identity"))
    ));
    let duplicate = store.record_refusal(
        &input,
        provenant_records::diagnostic::Diagnostic::new("OTHER"),
        Some("other".into()),
        &call,
    )?;
    assert_eq!(
        duplicate, replayed,
        "a replay cannot replace the first refusal"
    );
    assert!(
        matches!(store.create(&input, &call), Err(RunError::RecordedRefusal(saved)) if *saved == diagnostic)
    );
    let mut changed = input;
    changed.request.lane_depth = Some(2);
    assert!(matches!(
        store.create(&changed, &call),
        Err(RunError::OperationConflict)
    ));
    assert!(matches!(
        store.record_refusal(&changed, diagnostic, None, &call),
        Err(RunError::OperationConflict)
    ));
    Ok(())
}

#[test]
fn refusal_notice_obligation_survives_restart_and_completes_only_for_same_facts() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let mut input = input();
    input.request.chair = Some(Chair {
        process: None,
        extra: Default::default(),
        host: provenant_core::HostId::from_bytes([1; 16]),
        actor: ActorId::from_bytes([2; 16]),
        session: None,
    });
    let store = RunStore::open(&context, &call)?;
    let record = store.record_refusal(
        &input,
        provenant_records::diagnostic::Diagnostic::new("REFUSED"),
        None,
        &call,
    )?;
    assert_eq!(
        store.pending_refusal_notices(10, &call)?,
        vec![record.clone()]
    );
    let mut changed = record.clone();
    changed.refusal = Some(provenant_records::diagnostic::Diagnostic::new("OTHER"));
    assert!(matches!(
        store.complete_refusal_notice(&changed, &call),
        Err(RunError::Conflict)
    ));
    drop(store);
    let store = RunStore::open(&context, &call)?;
    assert_eq!(
        store.pending_refusal_notices(10, &call)?,
        vec![record.clone()]
    );
    store.complete_refusal_notice(&record, &call)?;
    store.complete_refusal_notice(&record, &call)?;
    assert!(store.pending_refusal_notices(10, &call)?.is_empty());
    assert!(
        store
            .operation(&input.operation_id, &call)?
            .ok_or("missing")?
            .refusal_notice_done
    );
    for n in 10_u8..91 {
        input.operation_id = OperationId::parse(&format!("notice-{n}"))?;
        input.attempt_id = AttemptId::from_bytes([n; 16]);
        input.attempt_id = AttemptId::from_bytes([n; 16]);
        crate::tests::rekey(&mut input);
        store.record_refusal(
            &input,
            provenant_records::diagnostic::Diagnostic::new("REFUSED"),
            None,
            &call,
        )?;
    }
    // Stored records are BLOBs: SQLite JSON queries must cast these exact bytes.
    let storage: String = store.db.query_row(
        "SELECT typeof(operation_record) FROM attempts LIMIT 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(storage, "blob");
    assert_eq!(store.recent_refusals(100, &call)?.len(), 82);
    let page = store.pending_refusal_notices_after(80, 0, &call)?;
    assert_eq!(page.len(), 80);
    let after = page.last().ok_or("empty page")?.0;
    let tail = store.pending_refusal_notices_after(80, after, &call)?;
    assert_eq!(
        tail.len(),
        1,
        "failed notices in the first page cannot hide the tail"
    );
    assert_eq!(tail[0].1.operation_id.as_str(), "notice-90");
    let first = store.pending_refusal_notices(80, &call)?;
    assert_eq!(first.len(), 80);
    for pending in &first {
        store.complete_refusal_notice(pending, &call)?;
    }
    assert_eq!(store.pending_refusal_notices(80, &call)?.len(), 1);
    Ok(())
}
#[test]
fn corrupt_refusal_notices_do_not_hide_valid_notices_after_a_full_page() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut input = input();
    input.request.chair = Some(Chair {
        process: None,
        extra: Default::default(),
        host: provenant_core::HostId::from_bytes([1; 16]),
        actor: ActorId::from_bytes([2; 16]),
        session: None,
    });
    let mut expected = Vec::new();
    for n in 0_u8..164 {
        input.operation_id = OperationId::parse(&format!("corrupt-notice-{n}"))?;
        input.attempt_id = AttemptId::from_bytes([n; 16]);
        input.attempt_id = AttemptId::from_bytes([n; 16]);
        crate::tests::rekey(&mut input);
        let record = store.record_refusal(
            &input,
            provenant_records::diagnostic::Diagnostic::new("REFUSED"),
            None,
            &call,
        )?;
        if n >= 81 {
            expected.push(record);
            continue;
        }
        let mut value = serde_json::to_value(&record)?;
        let raw = if n == 0 {
            b"{malformed JSON".to_vec()
        } else {
            match n % 3 {
                0 => {
                    value["schema_version"] = serde_json::json!(999);
                    serde_json::to_vec(&value)?
                }
                1 => {
                    value["operation_id"] = serde_json::json!(format!("invalid id {n}"));
                    serde_json::to_vec(&value)?
                }
                _ => {
                    value["operation_id"] = serde_json::json!("another-operation");
                    serde_json::to_vec(&value)?
                }
            }
        };
        store.db.execute(
            "UPDATE attempts SET operation_record=?1 WHERE operation=?2",
            rusqlite::params![raw, input.operation_id.as_str()],
        )?;
    }
    let first = store.pending_refusal_notices_after(80, 0, &call)?;
    assert_eq!(first.len(), 80);
    assert_eq!(
        first
            .iter()
            .map(|(_, record)| record.clone())
            .collect::<Vec<_>>(),
        expected[..80]
    );
    let tail = store.pending_refusal_notices_after(80, first[79].0, &call)?;
    assert_eq!(
        tail.into_iter()
            .map(|(_, record)| record)
            .collect::<Vec<_>>(),
        expected[80..]
    );
    for record in &expected {
        store.complete_refusal_notice(record, &call)?;
    }
    assert!(store.pending_refusal_notices(80, &call)?.is_empty());
    Ok(())
}

#[test]
fn recorded_refusal_freezes_the_notice_setting() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut input = input();
    input
        .request
        .task
        .profile
        .knobs
        .insert("chair.refusal_notice".into(), serde_json::json!("off"));
    let record = store.record_refusal(
        &input,
        provenant_records::diagnostic::Diagnostic::new("REFUSED"),
        None,
        &call,
    )?;
    assert_eq!(
        record.refusal_notice,
        Some(provenant_records::run::RefusalNotice::Off)
    );
    assert_eq!(store.recent_refusals(1, &call)?, vec![record]);
    Ok(())
}

pub(super) fn route() -> RouteRecord {
    RouteRecord {
        provider: Some("fixture".into()),
        model: Some("fixture/model".into()),
        effort: Some("high".into()),
        account_label: None,
        ..Default::default()
    }
}
pub(super) fn publication_fact(
    outcome: Outcome,
    cause: Option<CauseKind>,
) -> provenant_records::settlement::OutcomeFact {
    provenant_records::settlement::classify::settle(
        &provenant_records::settlement::SettlementEvidence::fixture(
            provenant_records::settlement::LaneRole::Reader,
            outcome,
            cause,
        ),
    )
}

pub(super) fn publication() -> TerminalPublication<'static> {
    TerminalPublication {
        fact: publication_fact(Outcome::Succeeded, None),
        evidence: None,
        finished_at: WallTime::from_micros(200).unwrap(),
        started_at: Some(WallTime::from_micros(110).unwrap()),
        provider_ms: Some(1),
        result: "sealed result ☀",
        redacted: false,
        resolved_route: Some(route()),
        applied_route: Some(route()),
        observed_route: Some(route()),
        usage: UsageRecord::default(),
        session: None,
    }
}
pub(super) fn exit() -> ExitObservation {
    ExitObservation {
        cancel_delivered_before_exit: None,
        provider_identity_conflict: false,
        provider_identity_evidence_incomplete: false,
        provider_identity_eof_fragment: false,
        publication: PublicationState::Durable,
        scope: Scope {
            attempt: input().attempt_id,
            generation: 0,
        },
        termination: Some(Termination::Exit(0)),
        never_spawned: false,
        stop_reason: None,
        delivered_signals: vec![],
        reaped: vec![],
        omitted_reaped: 0,
        spared: vec![],
        omitted_spared: 0,
        launch_refusal: None,
        warnings: vec![],
        omitted_warnings: 0,
        // Production guardians have no live frame decoder; delivery must not need one.
        terminal_observed: false,
        unresolved_cleanup: false,
        unresolved_pids: vec![],
        settlement_evidence: SettlementEvidence::DarwinCensusAndCustodyLease,
        stdout: CaptureTotals::default(),
        stderr: CaptureTotals::default(),
    }
}
#[test]
fn a_long_step_between_transactions_does_not_expire_later_store_writes() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = RunStore::open(&context, &call)?;
    // A provider launch or a bounded wait runs far past the allowance.
    clock.wait_until(MonoTime::from_micros(60_000_000))?;
    let input = input();
    store.create(&input, &call)?;
    assert!(store.operation(&input.operation_id, &call)?.is_some());
    Ok(())
}

#[test]
fn overview_reads_committed_wal_and_bounds_rows() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let writer = RunStore::open(&context, &call)?;
    let reader = RunStore::open_read_only(&context, &call)?.ok_or("missing reader")?;
    let mut first = input();
    first.request.task.title = Some("Review changes".into());
    writer.create(&first, &call)?;
    let batch = reader.overview_attempts(1, 1_048_576, &call)?;
    assert!(!batch.truncated);
    assert_eq!(batch.attempts.len(), 1);
    assert_eq!(batch.attempts[0].title.as_deref(), Some("Review changes"));
    assert_eq!(batch.attempts[0].state, OverviewState::Queued);
    assert_eq!(batch.attempts[0].project_id, context.project_id);
    let empty = reader.overview_attempts(0, 1_048_576, &call)?;
    assert!(empty.attempts.is_empty());
    assert!(empty.truncated);
    Ok(())
}

#[test]
fn overview_bounds_aggregate_record_bytes_before_decoding() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let writer = RunStore::open(&context, &call)?;
    for n in 1..=3 {
        let mut value = input();
        value.attempt_id = AttemptId::from_bytes([n; 16]);
        value.operation_id = OperationId::parse(&format!("run-{n}"))?;
        value.attempt_id = AttemptId::from_bytes([n; 16]);
        crate::tests::rekey(&mut value);
        value.request.task.title = Some("x".repeat(200));
        writer.create(&value, &call)?;
    }
    let mut statement = writer
        .db
        .prepare("SELECT length(record) FROM attempts ORDER BY sequence DESC")?;
    let lengths = statement
        .query_map([], |row| row.get::<_, u32>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let reader = RunStore::open_read_only(&context, &call)?.ok_or("missing reader")?;
    let batch = reader.overview_attempts(3, (lengths[0] + lengths[1] - 1) as usize, &call)?;
    assert_eq!(batch.attempts.len(), 1);
    assert_eq!(batch.bytes_read, lengths[0] as usize);
    assert!(batch.truncated);

    // Invalid JSON exposes any attempt to decode a row beyond the budget.
    writer.db.execute(
        "UPDATE attempts SET record=?1 WHERE sequence=(SELECT max(sequence) FROM attempts)",
        [vec![b'x'; 4096]],
    )?;
    let batch = reader.overview_attempts(3, 100, &call)?;
    assert!(batch.attempts.is_empty());
    assert_eq!(batch.bytes_read, 0);
    assert!(batch.truncated);
    Ok(())
}

#[test]
fn read_only_data_version_detects_a_new_queued_attempt() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let writer = RunStore::open(&context, &call)?;
    let reader = RunStore::open_disk_read_only(&context, &call)?.ok_or("missing reader")?;
    let before = reader.data_version(&call)?;
    assert_eq!(reader.data_version(&call)?, before);
    writer.create(&input(), &call)?;
    let after = reader.data_version(&call)?;
    assert_ne!(after, before);
    assert_eq!(reader.data_version(&call)?, after);
    Ok(())
}

#[test]
fn protected_review_retains_candidate_and_paths_without_delivery() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut input = input();
    input.request.task.writer = Some(WriterRequest {
        extra: Default::default(),
        custody_project: Some(crate::tests::writer_project()),
        project: temp.path().to_path_buf(),
        worktree: temp.path().join("lane"),
    });
    input.request.task.deliver = Some(WriterDeliveryRequest {
        extra: Default::default(),
        mode: Default::default(),
        remote: provenant_records::run::Destination::from_name("origin").expect("fixture remote"),
        branch: "published/lane".into(),
        open_pr: false,
        fast_forward_only: false,
    });
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let id = input.attempt_id;
    let head = provenant_core::GitOid::parse(&"a".repeat(40))?;
    let attempt = store.attempt_dir(id, false)?;
    artifacts::seal(
        &attempt,
        "writer-terminal.json",
        &db::bytes(&writer::WriterTerminal {
            schema_version: 1,
            head,
            pushed_head: None,
            stop_work: None,
            warnings: Vec::new(),
        })?,
        RECORD_LIMIT,
    )?;
    let mut publication = publication();
    publication.fact.outcome = Outcome::ReviewRequired;
    publication.fact.reason = Some("protected changes require review".into());
    let mut incomplete = publication.clone();
    incomplete.fact.complete = false;
    assert!(matches!(
        store.publish_terminal(id, 1, &incomplete, &exit(), &call),
        Err(RunError::Validation(_))
    ));
    let record = store.publish_terminal(id, 1, &publication, &exit(), &call)?;
    assert_eq!(record.head, Some(head));
    assert!(record.protected_paths.is_empty());
    assert!(record.delivery.is_none());
    assert!(matches!(
        record.state,
        AttemptState::Terminal {
            outcome: Outcome::ReviewRequired,
            ..
        }
    ));
    assert_eq!(store.record(id, &call)?, record);
    assert_eq!(
        serde_json::to_value(&record)?["state"]["outcome"],
        "review_required"
    );
    assert_eq!(
        store.attempt(id, &call)?.terminal_state,
        provenant_records::run::Outcome::ReviewRequired
    );
    Ok(())
}

// A completed integrate delivery names the integrated tip, not the sealed
// writer head (which can still be the pre-integration graph base). The status
// view must re-derive that receipt so graph settlement sees the success.
#[test]
fn integrate_delivery_receipt_projects_when_head_differs_from_writer_head() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut input = input();
    input.request.task.writer = Some(WriterRequest {
        extra: Default::default(),
        custody_project: Some(crate::tests::writer_project()),
        project: temp.path().to_path_buf(),
        worktree: temp.path().join("lane"),
    });
    input.request.task.deliver = Some(WriterDeliveryRequest {
        extra: Default::default(),
        mode: provenant_records::run::DeliveryMode::Integrate("batch/next".into()),
        remote: provenant_records::run::Destination::Local,
        branch: "batch/next".into(),
        open_pr: false,
        fast_forward_only: false,
    });
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let id = input.attempt_id;
    let base = provenant_core::GitOid::parse(&"a".repeat(40))?;
    let integrated = provenant_core::GitOid::parse(&"b".repeat(40))?;
    let attempt = store.attempt_dir(id, false)?;
    artifacts::seal(
        &attempt,
        "writer-terminal.json",
        &db::bytes(&writer::WriterTerminal {
            schema_version: 1,
            head: base,
            pushed_head: None,
            stop_work: None,
            warnings: Vec::new(),
        })?,
        RECORD_LIMIT,
    )?;
    let mut publication = publication();
    publication.fact.outcome = Outcome::Succeeded;
    let record = store.publish_terminal(id, 1, &publication, &exit(), &call)?;
    assert_eq!(record.head, Some(base));
    assert!(matches!(
        record.delivery,
        Some(WriterDeliveryReceipt {
            state: WriterDeliveryState::NotAttempted { .. },
            ..
        })
    ));
    // The host integrated the lane head into batch/next and sealed the receipt.
    artifacts::seal(
        &attempt,
        "delivery.json",
        &db::bytes(&WriterDeliveryReceipt {
            extra: Default::default(),
            schema_version: 1,
            remote: provenant_records::run::Destination::Local,
            branch: "batch/next".into(),
            head: Some(integrated),
            review_acceptance: None,
            state: WriterDeliveryState::Delivered {
                extra: Default::default(),
                pull_request: None,
            },
            integration: Some(provenant_records::run::WriterIntegration {
                extra: Default::default(),
                remote: provenant_records::run::Destination::Local,
                push_url: None,
                target: "refs/heads/batch/next".into(),
                previous: Some(base),
                integrated,
            }),
        })?,
        RECORD_LIMIT,
    )?;
    let projected = store.record(id, &call)?;
    let delivered = projected.delivery.expect("delivery.json must be projected");
    assert!(matches!(
        delivered.state,
        WriterDeliveryState::Delivered { .. }
    ));
    assert_eq!(delivered.head, Some(integrated));
    assert_eq!(
        store.delivered(id, &call)?.map(|(_, receipt)| receipt),
        Some(delivered)
    );
    Ok(())
}

// Seal a terminal writer whose sealed head is `base`, then seal a delivery
// artifact built from `base` and the integrated tip `b...`. Return both the
// projected receipt and the delivered receipt so each scoping rule can be
// asserted without hand-building an AttemptRecord.
fn project_delivery_receipt(
    mode: provenant_records::run::DeliveryMode,
    build: impl FnOnce(provenant_core::GitOid, provenant_core::GitOid) -> WriterDeliveryReceipt,
) -> std::result::Result<
    (Option<WriterDeliveryReceipt>, Option<WriterDeliveryReceipt>),
    Box<dyn std::error::Error>,
> {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut input = input();
    let branch = match &mode {
        provenant_records::run::DeliveryMode::Integrate(branch) => branch.clone(),
        _ => "batch/next".into(),
    };
    input.request.task.writer = Some(WriterRequest {
        extra: Default::default(),
        custody_project: Some(crate::tests::writer_project()),
        project: temp.path().to_path_buf(),
        worktree: temp.path().join("lane"),
    });
    // Push delivery needs a named remote; the integrate cases keep the
    // local destination the integration fixture uses.
    let remote = match &mode {
        provenant_records::run::DeliveryMode::Integrate(_) => {
            provenant_records::run::Destination::Local
        }
        _ => provenant_records::run::Destination::from_name("origin").expect("fixture remote"),
    };
    input.request.task.deliver = Some(WriterDeliveryRequest {
        extra: Default::default(),
        mode,
        remote,
        branch: branch.clone(),
        open_pr: false,
        fast_forward_only: false,
    });
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let id = input.attempt_id;
    let base = provenant_core::GitOid::parse(&"a".repeat(40))?;
    let integrated = provenant_core::GitOid::parse(&"b".repeat(40))?;
    let attempt = store.attempt_dir(id, false)?;
    artifacts::seal(
        &attempt,
        "writer-terminal.json",
        &db::bytes(&writer::WriterTerminal {
            schema_version: 1,
            head: base,
            pushed_head: None,
            stop_work: None,
            warnings: Vec::new(),
        })?,
        RECORD_LIMIT,
    )?;
    let mut publication = publication();
    publication.fact.outcome = Outcome::Succeeded;
    store.publish_terminal(id, 1, &publication, &exit(), &call)?;
    artifacts::seal(
        &attempt,
        "delivery.json",
        &db::bytes(&build(base, integrated))?,
        RECORD_LIMIT,
    )?;
    let projected = store.record(id, &call)?.delivery;
    let delivered = store.delivered(id, &call)?.map(|(_, receipt)| receipt);
    Ok((projected, delivered))
}

fn delivered_receipt(
    branch: &str,
    remote: provenant_records::run::Destination,
    head: provenant_core::GitOid,
) -> WriterDeliveryReceipt {
    WriterDeliveryReceipt {
        extra: Default::default(),
        schema_version: 1,
        remote,
        branch: branch.into(),
        head: Some(head),
        review_acceptance: None,
        state: WriterDeliveryState::Delivered {
            extra: Default::default(),
            pull_request: None,
        },
        integration: None,
    }
}

// A delivery.json naming another branch cannot settle this attempt, even when
// its head matches the sealed writer head.
#[test]
fn delivery_receipt_with_wrong_branch_is_not_projected() -> TestResult {
    let (projected, delivered) = project_delivery_receipt(
        provenant_records::run::DeliveryMode::Integrate("batch/next".into()),
        |base, _| {
            delivered_receipt(
                "another-branch",
                provenant_records::run::Destination::Local,
                base,
            )
        },
    )?;
    assert!(matches!(
        projected,
        Some(WriterDeliveryReceipt {
            state: WriterDeliveryState::NotAttempted { .. },
            ..
        })
    ));
    assert_eq!(delivered, None);
    Ok(())
}

// A delivery.json naming another remote cannot settle this attempt either.
#[test]
fn delivery_receipt_with_wrong_remote_is_not_projected() -> TestResult {
    let (projected, delivered) = project_delivery_receipt(
        provenant_records::run::DeliveryMode::Integrate("batch/next".into()),
        |base, _| {
            delivered_receipt(
                "batch/next",
                provenant_records::run::Destination::from_name("another-remote")
                    .expect("fixture remote"),
                base,
            )
        },
    )?;
    assert!(matches!(
        projected,
        Some(WriterDeliveryReceipt {
            state: WriterDeliveryState::NotAttempted { .. },
            ..
        })
    ));
    assert_eq!(delivered, None);
    Ok(())
}

// A Failed receipt stays failed; it is never read as a successful delivery.
#[test]
fn failed_delivery_receipt_is_not_projected_as_delivered() -> TestResult {
    let (projected, delivered) = project_delivery_receipt(
        provenant_records::run::DeliveryMode::Integrate("batch/next".into()),
        |base, _| WriterDeliveryReceipt {
            state: WriterDeliveryState::Failed {
                extra: Default::default(),
                stage: WriterDeliveryStage::Integrate,
                reason: Some("integration_conflict".into()),
            },
            ..delivered_receipt(
                "batch/next",
                provenant_records::run::Destination::Local,
                base,
            )
        },
    )?;
    assert!(matches!(
        projected,
        Some(WriterDeliveryReceipt {
            state: WriterDeliveryState::Failed { .. },
            ..
        })
    ));
    assert_eq!(delivered, None);
    Ok(())
}

// The head-mismatch relaxation is integrate-only: a push-mode receipt whose
// head differs from the sealed writer head is not projected, so an H1 receipt
// cannot settle an undelivered H2.
#[test]
fn push_delivery_receipt_with_different_head_is_not_projected() -> TestResult {
    let (projected, delivered) = project_delivery_receipt(
        provenant_records::run::DeliveryMode::Push,
        |_, integrated| {
            delivered_receipt(
                "batch/next",
                provenant_records::run::Destination::from_name("origin").expect("fixture remote"),
                integrated,
            )
        },
    )?;
    assert!(matches!(
        projected,
        Some(WriterDeliveryReceipt {
            state: WriterDeliveryState::NotAttempted { .. },
            ..
        })
    ));
    assert_eq!(delivered, None);
    Ok(())
}

// Spec: docs/specs/run-settlement.md#identity-mismatch-keeps-writer-work
#[test]
fn review_required_identity_mismatch_keeps_the_writers_head() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut input = input();
    input.request.task.writer = Some(WriterRequest {
        extra: Default::default(),
        custody_project: Some(crate::tests::writer_project()),
        project: temp.path().to_path_buf(),
        worktree: temp.path().join("lane"),
    });
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let id = input.attempt_id;
    let head = provenant_core::GitOid::parse(&"b".repeat(40))?;
    let attempt = store.attempt_dir(id, false)?;
    artifacts::seal(
        &attempt,
        "writer-terminal.json",
        &db::bytes(&writer::WriterTerminal {
            schema_version: 1,
            head,
            pushed_head: None,
            stop_work: None,
            warnings: Vec::new(),
        })?,
        RECORD_LIMIT,
    )?;
    // The fact comes from `settle` over the same route evidence the holder
    // seals, so the reason is the classifier's own text.
    let observed = RouteRecord {
        model: Some("other/model".into()),
        ..route()
    };
    let base = provenant_core::GitOid::parse(&"a".repeat(40))?;
    let mut evidence = provenant_records::settlement::SettlementEvidence::fixture(
        // An adapter writer owes no handoff, so the reason is the mismatch alone.
        provenant_records::settlement::LaneRole::AdapterWriter,
        Outcome::Succeeded,
        None,
    );
    evidence.custody.identity.route =
        crate::holder::route_identity_fact(Some(&route()), Some(&route()), Some(&observed));
    evidence.git = Some(provenant_records::settlement::GitEvidence {
        private_view: None,
        input_head: Some(base),
        writer_head: Some(head),
        uncommitted: None,
        uncommitted_paths: Vec::new(),
        pushed_head: None,
        primary: provenant_records::settlement::PrimaryCheckout::Clean,
    });
    let mut publication = publication();
    publication.fact = provenant_records::settlement::classify::settle(&evidence);
    publication.observed_route = Some(observed);
    assert_eq!(
        publication.fact.reason.as_deref(),
        Some(
            format!(
                "warning: observed provider identity (provider fixture, model other/model, effort high) differs from the requested route (provider fixture, model fixture/model, effort high); kept commit {head} for review"
            )
            .as_str()
        )
    );
    let record = store.publish_terminal(id, 1, &publication, &exit(), &call)?;
    assert_eq!(record.head, Some(head));
    assert!(matches!(
        record.state,
        AttemptState::Terminal {
            outcome: Outcome::ReviewRequired,
            cause: Some(CauseKind::IdentityMismatch),
            ..
        }
    ));
    assert_eq!(store.record(id, &call)?, record);
    Ok(())
}

#[test]
fn missing_terminal_effects_names_the_observed_artifact() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    crate::dispatch_tests::seal_exit(&store, &exit())?;
    let attempt = store.attempt_dir(id, false)?;
    artifacts::seal(
        &attempt,
        "writer-terminal.json",
        &db::bytes(&writer::WriterTerminal {
            schema_version: 1,
            head: provenant_core::GitOid::parse(&"a".repeat(40))?,
            pushed_head: None,
            stop_work: None,
            warnings: Vec::new(),
        })?,
        RECORD_LIMIT,
    )?;
    let old = store.record(id, &call)?;
    artifacts::seal(
        &attempt,
        "terminal-effects.json",
        &db::bytes(&crate::store::TerminalEffects {
            schema_version: 1,
            scope: RunStore::scope(&old),
            effects: vec![(SettlementEffect::GitImport, EffectDisposition::Done)],
        })?,
        RECORD_LIMIT,
    )?;
    let record = store.publish_terminal(id, 1, &publication(), &exit(), &call)?;
    let attempt_path = attempt.current_path()?;
    std::fs::remove_file(attempt_path.join("terminal-effects.json"))?;
    std::fs::write(
        attempt_path.join("writer-terminal.json"),
        db::bytes(&writer::WriterTerminal {
            schema_version: 1,
            head: provenant_core::GitOid::parse(&"b".repeat(40))?,
            pushed_head: None,
            stop_work: None,
            warnings: Vec::new(),
        })?,
    )?;
    let message = store.record_observed(id, &call).unwrap_err().to_string();
    assert!(message.contains("terminal-effects.json"), "{message}");
    assert!(message.contains("TerminalEffects"), "{message}");
    assert!(matches!(store.record(id, &call), Err(RunError::Conflict)));
    artifacts::seal(
        &attempt,
        "terminal-effects.json",
        &db::bytes(&crate::store::TerminalEffects {
            schema_version: 1,
            scope: RunStore::scope(&record),
            effects: Vec::new(),
        })?,
        RECORD_LIMIT,
    )?;
    let message = store.record_observed(id, &call).unwrap_err().to_string();
    assert!(message.contains("terminal-effects.json"), "{message}");
    assert!(message.contains("TerminalEffects"), "{message}");
    assert!(matches!(store.record(id, &call), Err(RunError::Conflict)));
    Ok(())
}

#[test]
fn unreadable_warning_artifact_names_its_record() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    let attempt = store.attempt_dir(id, false)?;
    artifacts::seal(
        &attempt,
        "stall-warning.json",
        &vec![b'x'; RECORD_LIMIT as usize + 1],
        RECORD_LIMIT + 1,
    )?;
    let message = store.record_observed(id, &call).unwrap_err().to_string();
    assert!(message.contains("stall-warning.json"), "{message}");
    assert!(message.contains("attempt warning"), "{message}");
    Ok(())
}

#[test]
fn unreadable_budget_artifacts_name_their_record() -> TestResult {
    for (file, record_type) in [
        (AttemptFile::BudgetOverrun, "BudgetOverrun"),
        (AttemptFile::BudgetWrapUpRefused, "BudgetWrapUpRefused"),
    ] {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let clock = clock();
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        let id = input.attempt_id;
        store.create(&input, &call)?;
        let attempt = store.attempt_dir(id, false)?;
        artifacts::seal(&attempt, file.name(), b"invalid", RECORD_LIMIT)?;
        let message = store.record_observed(id, &call).unwrap_err().to_string();
        assert!(message.contains(file.name()), "{message}");
        assert!(message.contains(record_type), "{message}");
    }
    Ok(())
}

#[test]
fn oversized_inventory_artifact_names_its_path() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    let good = keyed_input(20, "good-inventory", "good-graph", "node", 1);
    store.create(&good, &call)?;
    let attempt = store.attempt_dir(id, false)?;
    let name = AttemptFile::BudgetOverrun.name();
    artifacts::seal(
        &attempt,
        name,
        &vec![b'x'; RECORD_LIMIT as usize + 1],
        RECORD_LIMIT + 1,
    )?;
    let message = store.record_observed(id, &call).unwrap_err().to_string();
    assert!(message.contains(name), "{message}");
    assert!(message.contains("BudgetOverrun"), "{message}");
    let query = LaneQuery {
        targets: Vec::new(),
        all: true,
        limit: 10,
        after: 0,
        newest_first: false,
        owner: None,
        unseen_after: None,
    };
    let mut seen_bad = false;
    let mut seen_good = false;
    let result = store.lanes_streaming_with_budget(
        &query,
        &call,
        || Duration::from_secs(30),
        |_, entry, _| match entry {
            Some(LaneStreamEntry::Unreadable(_, attempt, _, _, _)) if attempt == id => {
                seen_bad = true
            }
            Some(LaneStreamEntry::Lane(_, lane)) if lane.attempt_id == good.attempt_id => {
                seen_good = true
            }
            _ => {}
        },
    );
    assert!(result.is_err());
    assert!(seen_bad && seen_good, "bad={seen_bad} good={seen_good}");
    Ok(())
}

#[test]
fn unreadable_delivery_receipt_names_its_artifact() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    crate::dispatch_tests::seal_exit(&store, &exit())?;
    store.publish_terminal(id, 1, &publication(), &exit(), &call)?;
    let attempt = store.attempt_dir(id, false)?;
    artifacts::seal(&attempt, "delivery.json", b"invalid", RECORD_LIMIT)?;
    let error = store.record_observed(id, &call).unwrap_err();
    let message = error.to_string();
    let path = attempt.current_path()?.join("delivery.json");
    assert!(
        message.contains(path.to_string_lossy().as_ref()),
        "{message}"
    );
    assert!(message.contains("WriterDeliveryReceipt"), "{message}");
    Ok(())
}

#[test]
fn unreadable_attempt_inventory_identifies_the_record() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let prepared = input();
    store.create(&prepared, &call)?;
    store.db.execute(
        "UPDATE attempts SET record=?1 WHERE id=?2",
        rusqlite::params![b"invalid".as_slice(), prepared.attempt_id.to_string()],
    )?;
    let error = store
        .record_observed(prepared.attempt_id, &call)
        .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("run.sqlite3"), "{message}");
    assert!(
        message.contains(&prepared.attempt_id.to_string()),
        "{message}"
    );
    Ok(())
}

#[test]
fn record_read_is_one_snapshot_across_a_concurrent_terminal_publication() -> TestResult {
    let (new_clock, new_call, new_input) = (clock, call, input);
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let reader = RunStore::open(&context, &call)?;
    let prepared = input();
    reader.create(&prepared, &call)?;
    let id = prepared.attempt_id;
    // Another connection settles the attempt after the reader has taken the
    // pre-terminal attempt row but before it looks for the settlement receipt.
    let publisher = context.clone();
    crate::reader::AFTER_ATTEMPT_ROW.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let clock = new_clock();
            let cancel = CancelToken::new();
            let publish_call = new_call(&clock, &cancel);
            let store = RunStore::open(&publisher, &publish_call).expect("publisher store");
            seal_exit_fixture(&store, &new_input()).expect("exit fixture");
            store
                .publish_terminal(id, 1, &publication(), &exit(), &publish_call)
                .expect("terminal publication");
        }));
    });
    let torn = reader.record(id, &call);
    crate::reader::AFTER_ATTEMPT_ROW.with(|hook| hook.borrow_mut().take());
    let seen = torn?;
    assert!(
        !matches!(seen.state, AttemptState::Terminal { .. }),
        "the snapshot predates the publication: {:?}",
        seen.state
    );
    assert!(seen.settlement_receipts.is_none());
    let settled = reader.record(id, &call)?;
    assert!(matches!(settled.state, AttemptState::Terminal { .. }));
    assert!(settled.settlement_receipts.is_some());
    Ok(())
}

#[test]
fn requested_delivery_that_never_ran_is_recorded_not_attempted() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut input = input();
    input.request.task.writer = Some(WriterRequest {
        extra: Default::default(),
        custody_project: Some(crate::tests::writer_project()),
        project: temp.path().to_path_buf(),
        worktree: temp.path().join("lane"),
    });
    input.request.task.deliver = Some(WriterDeliveryRequest {
        extra: Default::default(),
        mode: Default::default(),
        remote: provenant_records::run::Destination::from_name("origin").expect("fixture remote"),
        branch: "published/lane".into(),
        open_pr: false,
        fast_forward_only: false,
    });
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let id = input.attempt_id;
    let record = store.publish_terminal(id, 1, &publication(), &exit(), &call)?;
    let receipt = record.delivery.ok_or("delivery state missing")?;
    assert_eq!(
        receipt.state,
        WriterDeliveryState::NotAttempted {
            extra: Default::default()
        }
    );
    assert_eq!(
        (receipt.remote.as_str(), receipt.head),
        (Some("origin"), None)
    );
    Ok(())
}
#[test]
fn database_initialisation_lock_preserves_wait_errors() -> TestResult {
    use provenant_os::fs::LockMode;
    use std::ffi::OsStr;

    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let store = RunStore::open(&context, &call(&clock, &cancel))?;
    let _held = store
        .root
        .try_lock(OsStr::new("run.sqlite3.lock"), LockMode::Exclusive)?;
    let request = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let contended =
        provenant_sqlite::with_busy_timeout(std::time::Duration::from_millis(50), || {
            matches!(
                db::open_database(
                    context.state_root.as_path(),
                    "run.sqlite3",
                    db::SCHEMA,
                    &request
                ),
                Err(RunError::Contention)
            )
        });
    cancel.cancel();
    let cancelled = matches!(
        db::open_database(
            context.state_root.as_path(),
            "run.sqlite3",
            db::SCHEMA,
            &request
        ),
        Err(RunError::Cancelled)
    );
    assert_eq!((contended, cancelled), (true, true));
    Ok(())
}

#[test]
fn reopening_a_current_store_does_not_wait_for_a_writer() -> TestResult {
    use provenant_os::clock::SystemClock;

    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let request = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let writer = RunStore::open(&context, &request)?;
    writer.db.execute_batch("BEGIN IMMEDIATE")?;
    let reader = RunStore::open(&context, &request)?;
    assert!(!reader.has_runs(&request)?);
    writer.db.execute_batch("ROLLBACK")?;
    Ok(())
}

#[test]
fn concurrent_first_opens_create_a_ready_store() -> TestResult {
    // Repeated fresh directories exercise both file creation and WAL setup.
    for _ in 0..16 {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let workers = (0..8)
                .map(|_| {
                    scope.spawn(|| -> std::result::Result<(), String> {
                        let clock = clock();
                        let cancel = CancelToken::new();
                        let call = call(&clock, &cancel);
                        barrier.wait();
                        let store = RunStore::open(&context, &call)
                            .map_err(|error| format!("open: {error:?}"))?;
                        assert!(!store.has_runs(&call).map_err(|error| error.to_string())?);
                        Ok(())
                    })
                })
                .collect::<Vec<_>>();
            for worker in workers {
                worker.join().map_err(|_| "open worker panicked")??;
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;
    }
    Ok(())
}

#[test]
fn opens_refuse_unsafe_database_companions() -> TestResult {
    use provenant_os::fs::Directory;
    use std::os::unix::fs::{PermissionsExt, symlink};

    for suffix in ["", "-wal", "-shm", "-journal"] {
        for kind in ["symlink", "directory", "public"] {
            let temp = tempfile::tempdir()?;
            let context = context(temp.path())?;
            let clock = clock();
            let cancel = CancelToken::new();
            let request = call(&clock, &cancel);
            drop(RunStore::open(&context, &request)?);
            let root = context.state_root.as_path();
            let directory = Directory::open_anchor(root)?;
            let target = root.join("target");
            directory.create_new(std::ffi::OsStr::new("target"))?;
            let path = root.join(format!("run.sqlite3{suffix}"));
            if suffix.is_empty() {
                std::fs::remove_file(&path)?;
            }
            let created = match kind {
                "symlink" => symlink(&target, &path),
                "directory" => std::fs::create_dir(&path),
                _ => {
                    std::fs::write(&path, [])?;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
                }
            };
            created.map_err(|error| format!("{suffix}/{kind}: {error}"))?;
            assert!(
                matches!(
                    RunStore::open(&context, &request),
                    Err(RunError::UnsafePath { .. })
                ),
                "{suffix}/{kind}"
            );
            assert!(
                matches!(
                    RunStore::open_read_only(&context, &request),
                    Err(RunError::UnsafePath { .. })
                ),
                "read-only {suffix}/{kind}"
            );
        }
    }
    Ok(())
}

#[test]
fn read_only_store_reports_whether_it_holds_a_run() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let writer = RunStore::open(&context, &call)?;
    let reader = RunStore::open_read_only(&context, &call)?.ok_or("initialised store missing")?;
    assert!(!reader.has_runs(&call)?);
    writer.create(&input(), &call)?;
    assert!(reader.has_runs(&call)?);
    Ok(())
}

// Spec: docs/specs/cli.md#output-references-and-bounded-tails
#[test]
fn missing_output_is_not_found_only_after_terminal() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    for part in [ArtifactPart::Result, ArtifactPart::Stderr] {
        let chunk = store.read_output(id, part, ByteRange::default(), &context, &call)?;
        assert!(chunk.bytes.is_empty(), "{part:?}");
        assert!(!chunk.complete, "{part:?}");
    }
    store.withdraw(
        id,
        AttemptState::Queued {
            extra: Default::default(),
        },
        Outcome::Rejected,
        "fixture rejection",
        WallTime::from_micros(200)?,
        &call,
    )?;
    assert!(matches!(
        store.read_output(
            id,
            ArtifactPart::Stderr,
            ByteRange::default(),
            &context,
            &call
        ),
        Err(RunError::NotFound)
    ));
    let result = store.read_output(
        id,
        ArtifactPart::Result,
        ByteRange::default(),
        &context,
        &call,
    )?;
    assert_eq!(
        String::from_utf8(result.bytes)?,
        CauseKind::Unrecorded.detail()
    );
    Ok(())
}

// Spec: docs/specs/run-settlement.md#retention-and-disclosure
#[test]
fn streamed_result_is_verified_and_raw_across_chunks() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let secret = format!("ghp_{}", "a".repeat(36));
    let text = format!("{} {}\n{}", "x".repeat(8189), secret, "z".repeat(1000));
    let mut done = publication();
    done.result = &text;
    store.publish_terminal(id, 1, &done, &exit(), &call)?;
    let result = store.stream_result(id, &call, None)?;
    assert_eq!(
        result.digest,
        CanonicalV1::file_digest(text.as_bytes()).to_string()
    );
    assert!(!result.source_truncated);
    assert!(result.tail.contains(&secret));
    let path = context
        .state_root
        .as_path()
        .join(format!("attempts/{id}/result.md"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        crate::artifacts::PRIVATE_MODE_REPAIRS.with(|warnings| warnings.borrow_mut().clear());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        let expected = std::path::PathBuf::from(format!("attempts/{id}/result.md"));
        assert!(
            matches!(store.stream_result(id, &call, None), Err(RunError::UnsafePath { path, check: PathCheck::Mode }) if path == expected),
            "a mode regression after settlement must refuse, not be repaired by a read"
        );
        assert!(
            crate::artifacts::PRIVATE_MODE_REPAIRS.with(|warnings| warnings.borrow().is_empty()),
            "the presentation read must not report a repair"
        );
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o077,
            0o044,
            "the presentation read must leave the mode alone"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::write(&path, vec![b'x'; text.len() + 1])?;
    assert_eq!(
        artifact_provenance(store.stream_result(id, &call, None)),
        ArtifactProvenance {
            check: ArtifactCheck::RecordedLength,
            artifact: "result.md".into(),
            expected: Some(ArtifactValue::Length(text.len() as u64)),
            actual: Some(ArtifactValue::Length(text.len() as u64 + 1)),
        }
    );
    std::fs::write(path, vec![b'x'; text.len()])?;
    assert_eq!(
        artifact_provenance(store.stream_result(id, &call, None)),
        ArtifactProvenance {
            check: ArtifactCheck::RecordedDigest,
            artifact: "result.md".into(),
            expected: Some(digest_prefix(CanonicalV1::file_digest(text.as_bytes()))),
            actual: Some(digest_prefix(CanonicalV1::file_digest(&vec![
                b'x';
                text.len()
            ]))),
        }
    );
    Ok(())
}

// Spec: docs/specs/run-settlement.md#outcome-before-release
#[test]
fn a_broadly_readable_lane_result_settles_and_is_tightened() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let text = "lane-written result";
    let mut done = publication();
    done.result = text;
    let path = context
        .state_root
        .as_path()
        .join(format!("attempts/{id}/result.md"));
    std::fs::write(&path, text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    }
    crate::artifacts::PRIVATE_MODE_REPAIRS.with(|warnings| warnings.borrow_mut().clear());
    let settled = store.publish_terminal(id, 1, &done, &exit(), &call)?;
    assert!(matches!(settled.state, AttemptState::Terminal { .. }));
    let warnings =
        crate::artifacts::PRIVATE_MODE_REPAIRS.with(|warnings| warnings.borrow().clone());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains(&format!("attempts/{id}/result.md")),
        "warning must name the repaired path: {warnings:?}"
    );
    assert!(
        warnings[0].contains("0644"),
        "warning must name the old mode: {warnings:?}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o077,
            0,
            "group and other access must be removed"
        );
    }
    assert!(!store.stream_result(id, &call, None)?.source_truncated);
    Ok(())
}

// Spec: docs/specs/run-settlement.md#outcome-before-release
#[test]
fn a_result_symlink_out_of_the_attempt_directory_still_refuses_settlement() -> TestResult {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let outside = temp.path().join("outside-result.md");
    std::fs::write(&outside, b"outside")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644))?;
    }
    let result_path = context
        .state_root
        .as_path()
        .join(format!("attempts/{id}/result.md"));
    if let Err(error) = std::fs::remove_file(&result_path) {
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
    }
    symlink(&outside, &result_path)?;
    crate::artifacts::PRIVATE_MODE_REPAIRS.with(|warnings| warnings.borrow_mut().clear());
    assert!(
        store
            .publish_terminal(id, 1, &publication(), &exit(), &call)
            .is_err(),
        "a symlink must not settle"
    );
    assert!(
        crate::artifacts::PRIVATE_MODE_REPAIRS.with(|warnings| warnings.borrow().is_empty()),
        "a symlink target must never be tightened"
    );
    assert_eq!(std::fs::read(&outside)?, b"outside");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&outside)?.permissions().mode() & 0o077,
            0o044,
            "the outside target must keep its mode"
        );
    }
    Ok(())
}

#[test]
fn appended_after_eof_names_the_recorded_and_final_lengths() -> TestResult {
    use std::io::Write as _;
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let text = "sealed result";
    let mut done = publication();
    done.result = text;
    store.publish_terminal(id, 1, &done, &exit(), &call)?;
    let path = context
        .state_root
        .as_path()
        .join(format!("attempts/{id}/result.md"));
    // Grow the file through a second handle between the streamed EOF and the
    // final metadata check, so the streamed length and digest still match the
    // record and only the final unchanged check can refuse.
    let provenance = artifact_provenance(store.stream_result_observing(id, &call, None, || {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut handle| handle.write_all(b"appended"))
            .unwrap();
    }));
    assert_eq!(
        provenance,
        ArtifactProvenance {
            check: ArtifactCheck::Stream,
            artifact: "result.md".into(),
            expected: Some(ArtifactValue::Length(text.len() as u64)),
            actual: Some(ArtifactValue::Length(text.len() as u64 + 8)),
        }
    );
    let message = provenance.to_string();
    assert!(message.contains(text.len().to_string().as_str()));
    assert!(message.contains((text.len() as u64 + 8).to_string().as_str()));
    Ok(())
}

#[test]
fn tampered_request_names_the_request_digest_that_failed() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    store.create(&input, &call)?;
    let stored = store
        .attempt_operation(input.attempt_id, &call)?
        .request_digest;
    let path = context
        .state_root
        .as_path()
        .join(format!("attempts/{}/request.json", input.attempt_id));
    let mut value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    value["lane_depth"] = 99.into();
    let raw = crate::db::bytes(&value)?;
    let recomputed = CanonicalV1::record_digest("run-request", 1, &value)?;
    std::fs::write(&path, raw)?;
    assert_eq!(
        artifact_provenance(store.request(input.attempt_id, &call)),
        ArtifactProvenance {
            check: ArtifactCheck::RequestDigest,
            artifact: "request.json".into(),
            expected: Some(digest_prefix(stored)),
            actual: Some(digest_prefix(recomputed)),
        }
    );
    Ok(())
}

#[test]
fn sealed_base_twelve_request_with_retired_policy_names_reads() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    store.create(&input, &call)?;

    let mut value = serde_json::to_value(&input.request)?;
    let mut profile = serde_json::to_value(&input.request.task.profile)?;
    profile["launch_policy"] = serde_json::json!({
        "rules": [
            {
                "code": "LEGACY_GIT",
                "boundary": "git_isolation",
                "strength": "refuse",
                "knob": null,
                "justification": "pre-rename boundary",
                "site": "fixture",
                "threshold": null,
                "refusable": false,
                "source": "dispatch"
            },
            {
                "code": "LEGACY_INTEGRITY",
                "boundary": "data_integrity",
                "strength": "refuse",
                "knob": null,
                "justification": "pre-rename boundary",
                "site": "fixture",
                "threshold": null,
                "refusable": false,
                "source": "dispatch"
            }
        ]
    });
    value["task"]
        .as_object_mut()
        .ok_or("task object")?
        .insert("profile".into(), profile);
    let raw = crate::db::bytes(&value)?;
    let digest = provenant_records::stored_record_digest("run-request", 1, &raw)?;
    let path = context
        .state_root
        .as_path()
        .join(format!("attempts/{}/request.json", input.attempt_id));
    std::fs::write(&path, &raw)?;
    let mut operation = store
        .operation(&input.operation_id, &call)?
        .ok_or("operation")?;
    operation.request_digest = digest;
    store.db.execute(
        "UPDATE attempts SET operation_record=?1 WHERE id=?2",
        rusqlite::params![crate::db::bytes(&operation)?, input.attempt_id.to_string()],
    )?;

    // Base 12 sealed the resolved policy, whose retired boundary names the
    // current types reject. It must remain readable as an unknown extra field.
    let decoded = store.request(input.attempt_id, &call)?;
    let sealed = decoded
        .task
        .profile
        .extra
        .get("launch_policy")
        .ok_or("legacy launch policy")?;
    assert_eq!(sealed["rules"][0]["boundary"], "git_isolation");
    assert_eq!(sealed["rules"][1]["boundary"], "data_integrity");
    assert_eq!(decoded.task.profile.name, input.request.task.profile.name);
    Ok(())
}

#[test]
fn sealed_request_bytes_are_verified_before_normalising_defaults() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    store.create(&input, &call)?;

    let mut value = serde_json::to_value(&input.request)?;
    let task = value["task"].as_object_mut().ok_or("task")?;
    task.insert(
        "profile".into(),
        serde_json::to_value(&input.request.task.profile)?,
    );
    // Explicit default fields are valid current-format input. Verify the
    // sealed bytes before decoding can omit those defaults on reserialization.
    let mut raw = crate::db::bytes(&value)?;
    let digest = CanonicalV1::record_digest("run-request", 1, &value)?;
    let path = context
        .state_root
        .as_path()
        .join(format!("attempts/{}/request.json", input.attempt_id));
    std::fs::write(&path, &raw)?;
    let mut operation = store
        .operation(&input.operation_id, &call)?
        .ok_or("operation")?;
    operation.request_digest = digest;
    store.db.execute(
        "UPDATE attempts SET operation_record=?1 WHERE id=?2",
        rusqlite::params![crate::db::bytes(&operation)?, input.attempt_id.to_string()],
    )?;
    let decoded = store.request(input.attempt_id, &call)?;
    assert_eq!(decoded.task.profile, input.request.task.profile);
    assert_ne!(decoded.digest()?, digest);

    raw[0] ^= 1;
    std::fs::write(&path, raw)?;
    assert_eq!(
        artifact_provenance(store.request(input.attempt_id, &call)).check,
        ArtifactCheck::RequestDigest
    );
    Ok(())
}

#[test]
fn streamed_verdict_evidence_validates_complete_large_artifacts() -> TestResult {
    for duplicate in [false, true] {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let clock = clock();
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        let id = input.attempt_id;
        store.create(&input, &call)?;
        seal_exit_fixture(&store, &input)?;
        let text = format!(
            "{}\n{}{}\nVERDICT: PASS",
            "x".repeat(5000),
            if duplicate { "VERDICT: FAIL\n" } else { "" },
            "y".repeat(20000)
        );
        let mut done = publication();
        done.result = &text;
        store.publish_terminal(id, 1, &done, &exit(), &call)?;
        let captured = store.stream_result(id, &call, None)?;
        assert!(!captured.source_truncated);
        assert!(!captured.excerpt.contains("VERDICT: FAIL"));
        assert!(!captured.tail.contains("VERDICT: FAIL"));
        assert_eq!(
            captured.verdict.as_deref(),
            if duplicate {
                None
            } else {
                Some("VERDICT: PASS")
            }
        );
        assert_eq!(captured.verdict_invalid, duplicate);
    }
    Ok(())
}

// Spec: docs/specs/run-settlement.md#retention-and-disclosure
#[test]
fn transcript_part_reads_the_raw_tail_of_the_provider_transcript() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    let _run = store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let mut done = publication();
    done.session = Some("sess-1848".into());
    store.publish_terminal(id, 1, &done, &exit(), &call)?;
    let attempt = context.state_root.as_path().join(format!("attempts/{id}"));
    let dir = attempt.join("provider-state/candidate-0/claude-config/projects/key");
    std::fs::create_dir_all(&dir)?;
    let secret = format!("ghp_{}", "a".repeat(36));
    std::fs::write(
        dir.join("sess-1848.jsonl"),
        format!("{{\"n\":1}}\n{{\"token\":\"{secret}\"}}\n"),
    )?;
    let chunk = store.read_output(
        id,
        ArtifactPart::Transcript,
        ByteRange::default(),
        &context,
        &call,
    )?;
    let text = String::from_utf8(chunk.bytes)?;
    assert!(text.contains("\"n\":1"));
    assert!(text.contains(&secret));
    let fact = store.attempt(id, &call)?;
    let transcript = fact.transcript.ok_or("missing transcript locator")?;
    assert_eq!(transcript.adapter, "fixture");
    assert_eq!(transcript.session, "sess-1848");
    Ok(())
}

#[test]
fn created_attempt_and_event_carry_the_host_and_submitting_parent() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let host = provenant_core::HostId::from_bytes([8; 16]);
    let store = RunStore::open(&context, &call)?.with_host(host);
    let parent = AttemptId::from_bytes([9; 16]);
    let mut input = input();
    input.request.parent_attempt = Some(parent);
    store.create(&input, &call)?;
    let id = input.attempt_id;
    let record = store.record(id, &call)?;
    assert_eq!(record.trace.host, Some(host));
    assert_eq!(record.trace.parent, Some(parent));
    let events = store.events(0, 64, Some(id), &call)?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].trace, record.trace);
    Ok(())
}

#[test]
fn create_publish_and_read_exact_bounded_facts() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut input = input();
    let work = provenant_records::run::WorkContext {
        work_item: Some("issue-42".into()),
        role: Some("reviewer".into()),
        ..input.request.task.context.clone().ok_or("work key")?
    };
    input.request.task.context = Some(work.clone());
    // Omitting a default profile must keep the current request's sealed digest.
    let mut unstamped = serde_json::to_value(&input.request)?;
    unstamped["task"]
        .as_object_mut()
        .ok_or("task")?
        .remove("profile");
    let decoded: CanonicalRequest = serde_json::from_value(unstamped.clone())?;
    assert_eq!(
        decoded.digest()?,
        CanonicalV1::record_digest("run-request", 1, &unstamped)?
    );
    let id = input.attempt_id;
    let run = store.create(&input, &call)?;
    assert_eq!(admission_count(&store)?, 1);
    seal_exit_fixture(&store, &input)?;
    assert!(matches!(
        store.attempt(id, &call),
        Err(RunError::Nonterminal)
    ));
    assert_eq!(store.create(&input, &call)?.attempt_id, run.attempt_id);
    let mut changed = self::input();
    changed.request.lane_depth = Some(2);
    assert!(matches!(
        store.create(&changed, &call),
        Err(RunError::OperationConflict)
    ));
    assert_eq!(
        store
            .read_output(
                id,
                ArtifactPart::Prompt,
                ByteRange::default(),
                &context,
                &call
            )?
            .bytes,
        b"exact prompt"
    );
    let mut wrong_route = publication();
    wrong_route
        .resolved_route
        .as_mut()
        .ok_or("missing fixture route")?
        .model = Some("different/model".into());
    assert!(matches!(
        store.publish_terminal(id, 1, &wrong_route, &exit(), &call),
        Err(RunError::Validation(_))
    ));
    let record = store.publish_terminal(id, 1, &publication(), &exit(), &call)?;
    assert_eq!(admission_count(&store)?, 0);
    assert_eq!(record.provider_launched, Some(true));
    assert_eq!(
        store.publish_terminal(id, 1, &publication(), &exit(), &call)?,
        record
    );
    assert_eq!(
        store.operation(&input.operation_id, &call)?.unwrap().state,
        OperationState::Terminal
    );
    let output = store.read_output(
        id,
        ArtifactPart::Result,
        ByteRange {
            offset: 7,
            max_bytes: 6,
        },
        &context,
        &call,
    )?;
    assert_eq!(output.bytes, b"result");
    assert!(output.clipped);
    assert!(!output.eof);
    assert_eq!(output.next_offset, 13);
    let all = store.read_output(
        id,
        ArtifactPart::Result,
        ByteRange::default(),
        &context,
        &call,
    )?;
    assert!(all.eof && all.complete);
    assert_eq!(all.bytes, publication().result.as_bytes());
    let fact = store.attempt(id, &call)?;
    assert_eq!(
        store.request(run.attempt_id, &call)?.task.context,
        Some(work.clone())
    );
    assert_eq!(fact.context, Some(work));
    assert_eq!(fact.output_refs[0].digest, all.digest);
    assert_eq!(fact.provider_ms, Some(1));
    let reviewer = fact
        .reviewer
        .as_ref()
        .expect("reviewer from observed route");
    assert_eq!(
        reviewer.provenance,
        provenant_records::ReviewerProvenance::Observed
    );
    // The adapter name is not a model family, and the submitter is not the reviewer.
    assert_eq!(reviewer.family, None);
    assert_ne!(reviewer.actor_id, context.actor_id);
    assert_eq!(fact.verified_owner, Some(context.actor_id));
    assert_eq!(
        store.attempts(&call)?.collect::<Result<Vec<_>>>()?,
        vec![fact]
    );
    let events = store.events(0, 64, None, &call)?;
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].revision, record.revision);
    // The edge supplied no host, so only that field stays unknown.
    let captured =
        provenant_records::telemetry_context::TelemetryContext::from_trace(&record.trace)
            .expect("attempt context captured at creation");
    assert!(captured.provenant_version.is_some());
    assert!(captured.harness_version.is_none());
    let trace = provenant_records::Trace {
        extra: record.trace.extra.clone(),
        telemetry_context: record.trace.telemetry_context.clone(),
        host: None,
        project: Some(context.project_id),
        attempt: Some(id),
        operation: Some(input.operation_id.clone()),
        actor: Some(context.actor_id),
        parent: None,
    };
    assert_eq!(record.trace, trace);
    assert_eq!(store.attempt(id, &call)?.trace, trace);
    assert!(events.iter().all(|event| event.trace == trace));
    let mut replacement = publication();
    replacement.result = "different";
    assert!(matches!(
        store.publish_terminal(id, 1, &replacement, &exit(), &call),
        Err(RunError::Conflict)
    ));
    let mut denied = context.clone();
    denied.read_prompts = false;
    assert!(matches!(
        store.read_output(
            id,
            ArtifactPart::Prompt,
            ByteRange::default(),
            &denied,
            &call
        ),
        Err(RunError::Refused)
    ));
    let mut foreign = context.clone();
    foreign.project_id = ProjectId::from_bytes([9; 16]);
    assert!(matches!(
        RunStore::open(&foreign, &call)?.attempt(id, &call),
        Err(RunError::NotFound)
    ));
    drop(store);
    assert_eq!(RunStore::open(&context, &call)?.attempts(&call)?.count(), 1);
    Ok(())
}

#[test]
fn lanes_read_last_output_time_from_supervisor_checkpoint() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    store.create(&input, &call)?;
    let expected = WallTime::parse("2026-10-25T00:00:00.000000Z")?;
    let directory = store.attempt_dir(input.attempt_id, true)?;
    artifacts::seal(
        &directory,
        "process.json",
        &serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "scope": {"run": input.attempt_id, "attempt": input.attempt_id, "generation": 0},
            "last_output_at": expected,
            "priority": 15,
            "publication_pending": false
        }))?,
        RECORD_LIMIT,
    )?;
    assert_eq!(
        store.record(input.attempt_id, &call)?.last_output_at,
        Some(expected)
    );
    assert_eq!(store.record(input.attempt_id, &call)?.priority, Some(15));
    Ok(())
}

#[test]
fn lanes_read_first_and_last_output_times_from_supervisor_checkpoint() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    store.create(&input, &call)?;
    let first = WallTime::parse("2026-10-25T00:00:00.000000Z")?;
    let last = WallTime::parse("2026-10-25T00:00:03.000000Z")?;
    let directory = store.attempt_dir(input.attempt_id, true)?;
    artifacts::seal(
        &directory,
        "process.json",
        &serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "scope": {"run": input.attempt_id, "attempt": input.attempt_id, "generation": 0},
            "first_output_at": first,
            "last_output_at": last,
            "priority": 15,
            "publication_pending": false
        }))?,
        RECORD_LIMIT,
    )?;
    let record = store.record(input.attempt_id, &call)?;
    assert_eq!(record.first_output_at, Some(first));
    assert_eq!(record.last_output_at, Some(last));
    Ok(())
}

#[test]
fn absent_first_output_time_decodes_to_none() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    store.create(&input, &call)?;
    let last = WallTime::parse("2026-10-25T00:00:03.000000Z")?;
    let directory = store.attempt_dir(input.attempt_id, true)?;
    artifacts::seal(
        &directory,
        "process.json",
        &serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "scope": {"run": input.attempt_id, "attempt": input.attempt_id, "generation": 0},
            "last_output_at": last,
            "priority": 15,
            "publication_pending": false
        }))?,
        RECORD_LIMIT,
    )?;
    let record = store.record(input.attempt_id, &call)?;
    assert_eq!(record.first_output_at, None);
    assert_eq!(record.last_output_at, Some(last));
    Ok(())
}

#[test]
fn process_checkpoint_for_another_scope_is_refused() -> TestResult {
    for checkpoint in [
        serde_json::json!({
            "schema_version": 1,
            "scope": {"run": AttemptId::from_bytes([4; 16]), "attempt": AttemptId::from_bytes([6; 16]), "generation": 9}
        }),
        serde_json::json!({"schema_version": 1, "scope": "invalid"}),
    ] {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let clock = TestClock::new(WallTime::from_micros(10_000_000)?, MonoTime::from_micros(0));
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        store.create(&input, &call)?;
        let directory = store.attempt_dir(input.attempt_id, true)?;
        artifacts::seal(
            &directory,
            "process.json",
            &serde_json::to_vec(&checkpoint)?,
            RECORD_LIMIT,
        )?;
        let id = input.attempt_id;
        assert!(
            !store
                .record_observed(id, &call)?
                .process_observation_valid
                .0
        );
        // Recovery and mutation reads refuse a checkpoint for another scope.
        assert!(store.record(id, &call).is_err());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn read_only_open_works_without_directory_write_access_or_creating_files() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let writer = RunStore::open(&context, &call)?;

    let state = context.state_root.as_path();
    let entries_before = std::fs::read_dir(state)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<std::collections::BTreeSet<_>>>()?;
    let database = state.join("run.sqlite3");
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o400))?;
    std::fs::set_permissions(state, std::fs::Permissions::from_mode(0o500))?;

    let store = RunStore::open_read_only(&context, &call)?.ok_or("initialised store missing")?;
    assert_eq!(store.attempts(&call)?.count(), 0);
    drop(store);

    std::fs::set_permissions(state, std::fs::Permissions::from_mode(0o700))?;
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600))?;
    let entries_after = std::fs::read_dir(state)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<std::collections::BTreeSet<_>>>()?;
    assert_eq!(entries_after, entries_before);
    drop(writer);
    Ok(())
}

#[test]
fn read_only_open_treats_missing_store_and_schema_as_empty() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);

    assert!(RunStore::open_read_only(&context, &call)?.is_none());
    assert!(!context.state_root.as_path().exists());

    provenant_os::fixture::private_state_dir(context.state_root.as_path())?;
    let database = context.state_root.as_path().join("run.sqlite3");
    std::fs::write(&database, [])?;
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600))?;
    assert!(RunStore::open_read_only(&context, &call)?.is_none());
    assert_eq!(std::fs::read_dir(context.state_root.as_path())?.count(), 1);
    Ok(())
}
#[test]
fn oversize_is_refused_before_publication_or_read() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    assert!(matches!(
        store.read_output(
            id,
            ArtifactPart::Prompt,
            ByteRange {
                offset: 0,
                max_bytes: OUTPUT_LIMIT + 1
            },
            &context,
            &call
        ),
        Err(RunError::TooLarge { .. })
    ));
    let huge = "x".repeat(RESULT_LIMIT as usize + 1);
    let mut publication = publication();
    publication.result = &huge;
    assert!(matches!(
        store.publish_terminal(id, 1, &publication, &exit(), &call),
        Err(RunError::TooLarge { .. })
    ));
    assert!(matches!(
        store.attempt(id, &call),
        Err(RunError::Nonterminal)
    ));
    publication.result = "complete";
    store.publish_terminal(id, 1, &publication, &exit(), &call)?;
    let path = context
        .state_root
        .as_path()
        .join(format!("attempts/{id}/result.md"));
    std::fs::write(path, &huge)?;
    assert!(matches!(
        store.read_output(
            id,
            ArtifactPart::Result,
            ByteRange::default(),
            &context,
            &call
        ),
        Err(RunError::Filesystem(
            provenant_os::fs::FsError::TooLarge { .. }
        ))
    ));
    Ok(())
}

#[test]
fn oversized_prompt_retains_code_and_projects_field_limit() -> TestResult {
    let temp = tempfile::tempdir()?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context(temp.path())?, &call)?;
    let mut request = input();
    request.prompt = format!(
        "TOKEN_SENTINEL{}",
        "é".repeat((RECORD_LIMIT / 2 + 1) as usize)
    );
    request.request.task.prompt_digest = CanonicalV1::file_digest(request.prompt.as_bytes());
    let Err(error) = store.create(&request, &call) else {
        return Err("oversized prompt accepted".into());
    };
    assert!(matches!(error, RunError::PromptTooLarge { limit } if limit == RECORD_LIMIT));
    let projection = error.diagnostic(provenant_records::diagnostic::Destination::Local);
    assert_eq!(projection.code, "INVALID");
    assert_eq!(
        projection.fact,
        Some(provenant_records::diagnostic::DiagnosticFact::PromptLimit {
            limit: RECORD_LIMIT
        })
    );
    assert!(projection.next.is_some());
    assert!(!serde_json::to_string(&projection)?.contains("TOKEN_SENTINEL"));
    assert!(
        RunError::TooLarge {
            limit: RECORD_LIMIT
        }
        .diagnostic(provenant_records::diagnostic::Destination::Local)
        .detail
        .is_none()
    );
    Ok(())
}
#[test]
fn contained_artifact_refuses_symlink_escape_for_reads_and_writes() -> TestResult {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let attempt = context.state_root.as_path().join(format!("attempts/{id}"));
    let outside = temp.path().join("outside");
    std::fs::create_dir(&outside)?;
    std::fs::write(outside.join("prompt.txt"), "credential sentinel")?;
    std::fs::rename(&attempt, attempt.with_extension("held"))?;
    symlink(&outside, &attempt)?;
    assert!(
        store
            .read_output(
                id,
                ArtifactPart::Prompt,
                ByteRange::default(),
                &context,
                &call
            )
            .is_err()
    );
    assert!(
        store
            .publish_terminal(id, 1, &publication(), &exit(), &call)
            .is_err()
    );
    assert!(!outside.join("result.md").exists());
    assert_eq!(
        std::fs::read(outside.join("prompt.txt"))?,
        b"credential sentinel"
    );
    Ok(())
}
pub(crate) fn crash_at(phase: &str) {
    let wanted = std::env::var("PROVENANT_RUN_TEST_CRASH").unwrap_or_default();
    if wanted
        .strip_prefix("withdraw-auth-")
        .or_else(|| wanted.strip_prefix("withdraw-"))
        .unwrap_or(&wanted)
        == phase
    {
        std::process::exit(73);
    }
}
fn publication_crash_worker() -> TestResult {
    let Ok(path) = std::env::var("PROVENANT_RUN_TEST_ROOT") else {
        return Ok(());
    };
    let context = context(Path::new(&path))?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    store.create(&input, &call)?;
    assert_eq!(admission_count(&store)?, 1);
    let crash = std::env::var("PROVENANT_RUN_TEST_CRASH").unwrap_or_default();
    if crash.starts_with("withdraw-") {
        store.withdraw(
            input.attempt_id,
            AttemptState::Queued {
                extra: Default::default(),
            },
            if crash.starts_with("withdraw-auth-") {
                Outcome::AuthRequired
            } else {
                Outcome::Cancelled
            },
            "cancelled before the crash",
            WallTime::from_micros(150)?,
            &call,
        )?;
        return Err("crash phase was not reached".into());
    }
    seal_exit_fixture(&store, &input)?;
    let attempt = store.attempt_dir(input.attempt_id, false)?;
    crate::artifacts::seal(
        &attempt,
        "terminal-effects.json",
        &crate::db::bytes(&crate::store::TerminalEffects {
            schema_version: 1,
            scope: RunStore::scope(&store.record(input.attempt_id, &call)?),
            effects: vec![(
                SettlementEffect::ManifestConflict,
                EffectDisposition::Failed {
                    reason: "crash-retained conflict".into(),
                    retryable: true,
                },
            )],
        })?,
        RECORD_LIMIT,
    )?;
    store.publish_terminal(input.attempt_id, 1, &publication(), &exit(), &call)?;
    Err("crash phase was not reached".into())
}
#[test]
fn publication_crashes_preserve_committed_records_and_allow_retry() -> TestResult {
    if std::env::var_os("PROVENANT_RUN_TEST_ROOT").is_some() {
        return publication_crash_worker();
    }

    let executor = SystemExecutor::new(1)?;
    for phase in [
        "reserved",
        "result",
        "sealed",
        "transaction",
        "committed",
        "withdraw-sealed",
        "withdraw-auth-sealed",
        "withdraw-auth-result",
    ] {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let argv: Vec<OsString> = vec![
            std::env::current_exe()?.into_os_string(),
            "--exact".into(),
            "tests::publication_crashes_preserve_committed_records_and_allow_retry".into(),
        ];
        let env: Vec<(OsString, OsString)> = [
            ("HOME", temp.path().join("home").into_os_string()),
            (
                "PROVENANT_STATE_DIR",
                context.state_root.as_path().as_os_str().to_owned(),
            ),
            (
                "XDG_CONFIG_HOME",
                temp.path().join("config").into_os_string(),
            ),
            (
                "CLAUDE_CONFIG_DIR",
                temp.path().join("claude").into_os_string(),
            ),
            ("CODEX_HOME", temp.path().join("codex").into_os_string()),
            (
                "PROVENANT_RUN_TEST_ROOT",
                temp.path().as_os_str().to_owned(),
            ),
            ("PROVENANT_RUN_TEST_CRASH", phase.into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v))
        .collect();
        let mut options = ExecOptions::new(&argv, temp.path(), Duration::from_secs(10));
        options.env = Some(&env);
        options.stdout = StreamPolicy::Capture { limit: 8192 };
        options.stderr = StreamPolicy::Capture { limit: 8192 };
        let output = executor.execute(options)?;
        assert_eq!(
            output.termination,
            Termination::Exit(73),
            "{}",
            String::from_utf8_lossy(&output.stderr.bytes)
        );
        let clock = clock();
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        let id = input.attempt_id;
        assert_eq!(
            store.record(id, &call)?.prompt.digest,
            input.request.task.prompt_digest
        );
        if phase != "committed" {
            assert!(matches!(
                store.attempt(id, &call),
                Err(RunError::Nonterminal)
            ));
        } else {
            assert!(store.attempt(id, &call).is_ok());
        }
        // A replay mints fresh IDs; it must land on the reserved ones.
        let mut replay = self::input();
        replay.attempt_id = AttemptId::from_bytes([9; 16]);
        replay.attempt_id = AttemptId::from_bytes([10; 16]);
        assert_eq!(store.create(&replay, &call)?.attempt_id, input.attempt_id);
        if !phase.starts_with("withdraw-") {
            seal_exit_fixture(&store, &input)?;
        }
        if matches!(phase, "sealed" | "transaction") {
            assert_eq!(admission_count(&store)?, 1);
            let mut recomputed = publication();
            recomputed.result = "different text after restart";
            assert!(matches!(
                store.publish_terminal(id, 1, &recomputed, &exit(), &call),
                Err(RunError::TerminalRecoveryRequired)
            ));
            store.recover_terminal(id, &exit(), &call)?;
            assert_eq!(admission_count(&store)?, 0);
        } else if phase.starts_with("withdraw-") {
            // The retry renders a new time and reason; the sealed intent wins.
            // With only the result sealed there is no decision to resume: the
            // retry's facts stand and the sealed bytes stay the result.
            let result_only = phase == "withdraw-auth-result";
            let dir = store.attempt_dir(id, false)?;
            let sealed_result = super::artifacts::read_sealed(&dir, "result.md", RESULT_LIMIT)?
                .ok_or("result sealed before the crash")?;
            let record = store
                .withdraw(
                    id,
                    AttemptState::Queued {
                        extra: Default::default(),
                    },
                    Outcome::Cancelled,
                    "retried",
                    WallTime::from_micros(900)?,
                    &call,
                )?
                .ok_or("withdrawal was already terminal")?;
            let sealed = WallTime::from_micros(if result_only { 900 } else { 150 })?;
            assert_eq!(
                record.result.as_ref().ok_or("result")?.digest,
                CanonicalV1::file_digest(&sealed_result)
            );
            assert!(matches!(
                record.state,
                AttemptState::Terminal { finished_at, .. } if finished_at == sealed
            ));
            assert!(record.exit_evidence.is_none());
            assert_eq!(record.provider_launched, Some(false));
            assert!(
                matches!(record.state, AttemptState::Terminal { outcome, .. }
                if outcome == if phase == "withdraw-auth-sealed" { Outcome::AuthRequired } else { Outcome::Cancelled })
            );
            assert_eq!(admission_count(&store)?, 0);
        } else if phase == "result" {
            assert_eq!(admission_count(&store)?, 1);
            let mut recomputed = publication();
            recomputed.result = "different text after restart";
            store.recover_result_only(id, &recomputed, &exit(), &call)?;
            assert_eq!(admission_count(&store)?, 0);
        } else {
            store.publish_terminal(id, 1, &publication(), &exit(), &call)?;
        }
        assert_eq!(store.events(0, 64, None, &call)?.len(), 2);
        if phase != "reserved" && !phase.starts_with("withdraw-") {
            assert!(
                matches!(store.record(id, &call)?.settlement_receipts.unwrap().manifest_conflict,
                EffectDisposition::Failed { reason, retryable: true } if reason == "crash-retained conflict")
            );
        }
        assert!(store.record(id, &call)?.terminal_basis.is_some());
        // Bytes adopted without an intent are kept but not claimed complete.
        assert_eq!(
            store
                .read_output(
                    id,
                    ArtifactPart::Result,
                    ByteRange::default(),
                    &context,
                    &call
                )?
                .complete,
            phase != "withdraw-auth-result",
            "{phase}"
        );
    }
    Ok(())
}

// Spec: docs/specs/run-settlement.md#retention-and-disclosure
#[test]
fn result_orphan_redaction_flag_describes_the_preserved_bytes() -> TestResult {
    for (text, redacted) in [
        ("clean orphan", false),
        ("ghp_abcdefghijklmnopqrstuvwxyz0123456789", false),
    ] {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let clock = clock();
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        let id = input.attempt_id;
        store.create(&input, &call)?;
        seal_exit_fixture(&store, &input)?;
        let dir = store.attempt_dir(id, false)?;
        super::artifacts::seal(&dir, "result.md", text.as_bytes(), RESULT_LIMIT)?;
        let mut facts = publication();
        facts.redacted = true;
        let record = store.recover_result_only(id, &facts, &exit(), &call)?;
        let artifact = record.result.ok_or("result")?;
        assert_eq!(artifact.redacted, redacted);
        assert_eq!(artifact.digest, CanonicalV1::file_digest(text.as_bytes()));
        assert_eq!(
            super::artifacts::read_sealed(&dir, "result.md", RESULT_LIMIT)?.as_deref(),
            Some(text.as_bytes())
        );
    }
    Ok(())
}

#[test]
fn result_only_orphan_is_not_poisoned_by_different_recomputed_text() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    super::artifacts::seal(
        &store.attempt_dir(id, false)?,
        "result.md",
        publication().result.as_bytes(),
        RESULT_LIMIT,
    )?;
    let mut recomputed = publication();
    recomputed.result = "different text after restart";
    assert_eq!(
        artifact_provenance(store.publish_terminal(id, 1, &recomputed, &exit(), &call)),
        ArtifactProvenance {
            check: ArtifactCheck::SealConflict,
            artifact: "result.md".into(),
            expected: Some(digest_prefix(CanonicalV1::file_digest(
                publication().result.as_bytes()
            ))),
            actual: Some(digest_prefix(CanonicalV1::file_digest(
                recomputed.result.as_bytes()
            ))),
        }
    );
    store.recover_result_only(id, &recomputed, &exit(), &call)?;
    assert_eq!(
        store
            .read_output(
                id,
                ArtifactPart::Result,
                ByteRange::default(),
                &context,
                &call
            )?
            .bytes,
        publication().result.as_bytes()
    );
    Ok(())
}

#[test]
fn full_database_retains_admission_and_recovers_original_terminal_intent() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    assert_eq!(admission_count(&store)?, 1);
    seal_exit_fixture(&store, &input)?;
    let pages: i64 = store
        .db
        .pragma_query_value(None, "page_count", |row| row.get(0))?;
    store.db.pragma_update(None, "max_page_count", pages)?;
    let mut publication = publication();
    publication.fact.reason = Some("x".repeat(128 * 1024));
    assert!(matches!(
        store.publish_terminal(id, 1, &publication, &exit(), &call),
        Err(RunError::Sqlite(rusqlite::Error::SqliteFailure(code, _)))
            if code.code == rusqlite::ErrorCode::DiskFull
    ));
    assert_eq!(admission_count(&store)?, 1);
    assert!(matches!(
        store.attempt(id, &call),
        Err(RunError::Nonterminal)
    ));
    assert_eq!(store.events(0, 64, None, &call)?.len(), 1);
    store.db.pragma_update(None, "max_page_count", 10000)?;
    store.recover_terminal(id, &exit(), &call)?;
    assert_eq!(admission_count(&store)?, 0);
    assert_eq!(store.events(0, 64, None, &call)?.len(), 2);
    assert_eq!(
        store
            .read_output(
                id,
                ArtifactPart::Result,
                ByteRange::default(),
                &context,
                &call
            )?
            .bytes,
        publication.result.as_bytes()
    );
    Ok(())
}

pub(super) fn seal_exit_fixture(store: &RunStore, input: &PreparedRun) -> TestResult {
    seal_observation(store, input, &exit())
}

#[test]
fn receipt_cancellation_requires_ordered_delivery() -> TestResult {
    for delivered in [None, Some(false), Some(true)] {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let clock = clock();
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        let id = input.attempt_id;
        store.create(&input, &call)?;
        let mut observation = exit();
        observation.cancel_delivered_before_exit = delivered;
        seal_observation(&store, &input, &observation)?;
        let mut publication = publication();
        publication.fact.outcome = Outcome::Cancelled;
        if delivered == Some(true) {
            publication.fact.terminal_basis = TerminalBasis::EffectiveCancellation;
        }
        let result = store.publish_terminal(id, 1, &publication, &observation, &call);
        if delivered == Some(true) {
            let record = result?;
            assert_eq!(
                record.terminal_basis,
                Some(TerminalBasis::EffectiveCancellation)
            );
        } else {
            assert!(result.is_err());
            assert!(matches!(
                store.record(id, &call)?.state,
                AttemptState::Queued { .. }
            ));
        }
    }
    Ok(())
}

#[test]
fn publication_deferred_effects_survive_commit_and_replay() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let attempt = store.attempt_dir(id, false)?;
    let effects = serde_json::json!({
        "schema_version": 1,
        "scope": RunStore::scope(&store.record(id, &call)?),
        "effects": [["manifest_conflict", {"state":"failed", "reason":"conflicting evidence", "retryable":true}]]
    });
    crate::artifacts::seal(
        &attempt,
        "terminal-effects.json",
        &serde_json::to_vec(&effects)?,
        RECORD_LIMIT,
    )?;
    store.publish_terminal(id, 1, &publication(), &exit(), &call)?;
    drop(store);
    let store = RunStore::open(&context, &call)?;
    let record = store.replay_terminal(id, &call)?;
    assert!(
        matches!(record.settlement_receipts.unwrap().manifest_conflict,
        EffectDisposition::Failed { reason, retryable: true } if reason == "conflicting evidence")
    );
    Ok(())
}

#[test]
fn publication_lock_timeout_retains_exact_sealed_decision() -> TestResult {
    provenant_sqlite::with_busy_timeout(std::time::Duration::from_millis(50), || -> TestResult {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let clock = clock();
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        let id = input.attempt_id;
        store.create(&input, &call)?;
        seal_exit_fixture(&store, &input)?;
        let run = store.attempt_dir(input.attempt_id, false)?;
        let lock = run.try_lock(
            std::ffi::OsStr::new("publication.lock"),
            provenant_os::fs::LockMode::Exclusive,
        )?;
        assert!(
            store
                .publish_terminal(id, 1, &publication(), &exit(), &call)
                .is_err()
        );
        let attempt = store.attempt_dir(id, false)?;
        let sealed =
            crate::artifacts::read_sealed(&attempt, "terminal-pending.json", RECORD_LIMIT)?
                .ok_or("decision not sealed")?;
        assert!(matches!(
            store.record(id, &call)?.state,
            AttemptState::Queued { .. }
        ));
        drop(lock);
        drop(store);
        let store = RunStore::open(&context, &call)?;
        let recovered = store.recover_terminal(id, &exit(), &call)?;
        assert_eq!(
            crate::artifacts::read_sealed(&attempt, "terminal-pending.json", RECORD_LIMIT)?
                .unwrap(),
            sealed
        );
        let pending: AttemptRecord = crate::db::decode_attempt(&sealed)?;
        assert_eq!(recovered.state, pending.state);
        assert_eq!(recovered.result, pending.result);
        assert_eq!(store.events(0, 64, None, &call)?.len(), 2);
        Ok(())
    })
}

#[test]
fn publication_postcommit_effect_failure_preserves_temporary_for_follow_up() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut input = input();
    input.request.task.writer = Some(WriterRequest {
        extra: Default::default(),
        custody_project: Some(crate::tests::writer_project()),
        project: temp.path().into(),
        worktree: temp.path().into(),
    });
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let temporary = store.temporary_path(id, &call)?;
    std::fs::write(temporary.join("payload"), b"temporary")?;
    crate::store::FAIL_EFFECT_WRITE.with(|fault| fault.set(true));
    let published = store.publish_terminal(id, 1, &publication(), &exit(), &call);
    crate::store::FAIL_EFFECT_WRITE.with(|fault| fault.set(false));
    assert!(matches!(published?.state, AttemptState::Terminal { .. }));
    assert!(
        temporary.exists(),
        "release preserves scratch while its worktree is live"
    );
    assert_eq!(std::fs::read(temporary.join("payload"))?, b"temporary");
    assert_eq!(admission_count(&store)?, 0);
    Ok(())
}

#[test]
fn publication_manifest_recovery_preserves_conflict_until_intent_is_established() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let attempt = store.attempt_dir(id, false)?;
    let archive = crate::artifacts::subdir(&attempt, std::ffi::OsStr::new("quarantine"), true)?;
    let scope = RunStore::scope(&store.record(id, &call)?);
    let intended = crate::db::bytes(
        &serde_json::json!({"schema_version":1,"scope":scope,"kind":"quarantine_manifest","disposition":"read_only"}),
    )?;
    crate::artifacts::seal(
        &archive,
        "manifest.json",
        b"conflicting evidence",
        RECORD_LIMIT,
    )?;
    assert!(
        crate::holder::seal_manifest(&archive, "manifest.json", &intended, RECORD_LIMIT).is_err()
    );
    crate::artifacts::seal(
        &attempt,
        "terminal-effects.json",
        &crate::db::bytes(&crate::store::TerminalEffects {
            schema_version: 1,
            scope,
            effects: vec![(
                SettlementEffect::ManifestConflict,
                EffectDisposition::Failed {
                    reason: "conflict".into(),
                    retryable: true,
                },
            )],
        })?,
        RECORD_LIMIT,
    )?;
    store.publish_terminal(id, 1, &publication(), &exit(), &call)?;
    drop(store);
    let store = RunStore::open(&context, &call)?;
    assert!(
        store
            .pending_effect_attempts(input.attempt_id, &call)?
            .contains(&id)
    );
    store.reconcile_terminal_effects(&store.record(id, &call)?, &call)?;
    assert_eq!(
        crate::artifacts::read_sealed(&archive, "manifest.json", RECORD_LIMIT)?.unwrap(),
        b"conflicting evidence"
    );
    assert!(matches!(
        store
            .record(id, &call)?
            .settlement_receipts
            .unwrap()
            .manifest_conflict,
        EffectDisposition::Failed {
            retryable: true,
            ..
        }
    ));
    // Model explicit host resolution while preserving the conflicting evidence.
    let path = context
        .state_root
        .as_path()
        .join(format!("attempts/{id}/quarantine"));
    std::fs::rename(
        path.join("manifest.json"),
        path.join("manifest.conflict.json"),
    )?;
    store.reconcile_terminal_effects(&store.record(id, &call)?, &call)?;
    assert_eq!(
        crate::artifacts::read_sealed(&archive, "manifest.json", RECORD_LIMIT)?.unwrap(),
        intended
    );
    assert!(matches!(
        store
            .record(id, &call)?
            .settlement_receipts
            .unwrap()
            .manifest_conflict,
        EffectDisposition::Done
    ));
    assert!(
        !store
            .pending_effect_attempts(input.attempt_id, &call)?
            .contains(&id)
    );
    Ok(())
}

#[test]
fn receipt_prelaunch_cancel_and_deadline_have_distinct_evidence() -> TestResult {
    use provenant_supervisor::machine::StopReason;
    for prelaunch in [true, false] {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let clock = clock();
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        let id = input.attempt_id;
        store.create(&input, &call)?;
        let mut observation = exit();
        observation.never_spawned = prelaunch;
        observation.termination = if prelaunch {
            None
        } else {
            Some(Termination::Exit(1))
        };
        observation.stop_reason = Some(if prelaunch {
            StopReason::ExplicitCancellation
        } else {
            StopReason::WallDeadline
        });
        observation.cancel_delivered_before_exit = Some(false);
        seal_observation(&store, &input, &observation)?;
        let dir = store.attempt_dir(id, false)?;
        // Only an explicit cancellation lives in `cancel.json`; any other host
        // stop, such as the wall deadline, is a `stop-intent.json`
        // (`read_stop_intent`, b290fda595).
        crate::artifacts::seal(
            &dir,
            if prelaunch {
                "cancel.json"
            } else {
                "stop-intent.json"
            },
            &serde_json::to_vec(
                &serde_json::json!({"schema_version":1,"scope":observation.scope,"requester":context.actor_id,"request_id":"stop-test","reason":observation.stop_reason}),
            )?,
            RECORD_LIMIT,
        )?;
        let mut publication = publication();
        publication.fact.outcome = if prelaunch {
            Outcome::Cancelled
        } else {
            Outcome::TimedOut
        };
        publication.started_at = if prelaunch {
            None
        } else {
            publication.started_at
        };
        let record = store.publish_terminal(id, 1, &publication, &observation, &call)?;
        assert_eq!(
            record.cancellation_disposition,
            if prelaunch {
                Some(CancellationDisposition::Effective)
            } else {
                None
            }
        );
        let replayed = store.replay_terminal(id, &call)?;
        assert_eq!(
            replayed.cancellation_disposition,
            record.cancellation_disposition
        );
        assert_eq!(replayed.terminal_basis, Some(TerminalBasis::ProcessExit));
    }
    Ok(())
}
pub(super) fn seal_observation(
    store: &RunStore,
    input: &PreparedRun,
    observation: &ExitObservation,
) -> TestResult {
    let mut value = serde_json::to_value(observation)?;
    value
        .as_object_mut()
        .ok_or("exit fixture")?
        .remove("publication");
    value
        .as_object_mut()
        .ok_or("exit fixture")?
        .insert("schema_version".into(), 1.into());
    let dir = store.attempt_dir(input.attempt_id, false)?;
    super::artifacts::seal(
        &dir,
        "process-exit.json",
        &serde_json::to_vec(&value)?,
        RECORD_LIMIT,
    )?;
    Ok(())
}

fn admission_count(store: &RunStore) -> std::result::Result<i64, rusqlite::Error> {
    store
        .db
        .query_row("SELECT COUNT(*) FROM admission", [], |row| row.get(0))
}

#[test]
fn prelaunch_refusal_publishes_durable_never_launched_evidence() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    let mut observation = exit();
    observation.never_spawned = true;
    observation.termination = None;
    seal_observation(&store, &input, &observation)?;
    let mut publication = publication();
    publication.fact.outcome = Outcome::QuotaLimited;
    publication.started_at = None;
    publication.provider_ms = None;
    let record = store.publish_terminal(id, 1, &publication, &observation, &call)?;
    assert_eq!(record.provider_launched, Some(false));
    assert_eq!(store.record(id, &call)?.provider_launched, Some(false));
    Ok(())
}

#[test]
fn host_stores_match_their_schema_and_refuse_other_versions_unchanged() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    // tempfile uses the umask default, which can leave group or other access;
    // the stores refuse that for their host directory. Canonical like `context`.
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
    let canonical = std::fs::canonicalize(temp.path())?;
    let host = canonical.as_path();
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let admission = crate::ledger::open(host, &call)?;
    let contributions = crate::pr_contribution::Contributions::open(host, &call)?;
    let stores = [
        ("admission.sqlite3", crate::ledger::SCHEMA, admission),
        (
            "pr-contributions.sqlite3",
            crate::pr_contribution::SCHEMA,
            contributions.0,
        ),
    ];
    for (name, schema, db) in stores {
        assert!(provenant_sqlite::schema_matches(&db, schema)?, "{name}");
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(db);
        let path = host.join(name);
        for version in [schema.version - 1, schema.version + 1] {
            let db = provenant_sqlite::open_connection(&path, false)?;
            db.pragma_update(None, "user_version", version)?;
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
            drop(db);
            let before = std::fs::read(&path)?;
            let refused = match name {
                "admission.sqlite3" => crate::ledger::open(host, &call).map(drop),
                _ => crate::pr_contribution::Contributions::open(host, &call).map(drop),
            };
            assert!(
                matches!(refused, Err(RunError::Version(found)) if found == version),
                "{name} {version}"
            );
            assert_eq!(std::fs::read(&path)?, before, "{name} {version}");
        }
    }
    Ok(())
}

#[test]
fn a_fresh_store_matches_its_schema_and_only_an_undeclared_version_is_refused() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    assert!(provenant_sqlite::schema_matches(
        &store.db,
        crate::db::SCHEMA
    )?);
    drop(store);
    let path = context.state_root.as_path().join("run.sqlite3");
    // The previous base has a declared migration and is rewritten on open.
    let older = crate::db::SCHEMA.version - 1;
    let db = provenant_sqlite::open_connection(&path, false)?;
    db.pragma_update(None, "user_version", older)?;
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(db);
    let migrated = RunStore::open(&context, &call)?;
    assert_eq!(
        provenant_sqlite::stored_version(&migrated.db)?,
        crate::db::SCHEMA.version
    );
    assert!(provenant_sqlite::schema_matches(
        &migrated.db,
        crate::db::SCHEMA
    )?);
    drop(migrated);
    // A base without a declared path is refused without changing the file.
    let newer = crate::db::SCHEMA.version + 1;
    let db = provenant_sqlite::open_connection(&path, false)?;
    db.pragma_update(None, "user_version", newer)?;
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(db);
    let before = std::fs::read(&path)?;
    assert!(matches!(
        RunStore::open(&context, &call),
        Err(RunError::Version(found)) if found == newer
    ));
    assert_eq!(std::fs::read(&path)?, before, "version {newer}");
    Ok(())
}

#[test]
fn a_store_failure_omits_source_text_at_every_destination() {
    use provenant_records::diagnostic::Destination;
    let error = RunError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(1),
        Some("no such table: TOKEN_SENTINEL /private/host\u{1b}".to_owned()),
    ));
    for destination in [Destination::Local, Destination::Remote] {
        let diagnostic = error.diagnostic(destination);
        assert_eq!(diagnostic.code, "IO");
        assert!(diagnostic.detail.is_none());
        assert!(diagnostic.next.is_some());
        let wire = serde_json::to_string(&diagnostic).unwrap();
        assert!(!wire.contains("TOKEN_SENTINEL"));
        assert!(!wire.contains("/private/host"));
        assert!(!wire.chars().any(char::is_control));
    }
}

// Spec: docs/specs/run-settlement.md#retention-and-disclosure
#[test]
fn output_slices_raw_bytes_and_keeps_artifact_binding() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    let id = input.attempt_id;
    store.create(&input, &call)?;
    seal_exit_fixture(&store, &input)?;
    let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    let raw = format!("prefix {secret} suffix");
    let mut publication = publication();
    publication.result = &raw;
    store.publish_terminal(id, 1, &publication, &exit(), &call)?;
    let output = store.read_output(
        id,
        ArtifactPart::Result,
        ByteRange::default(),
        &context,
        &call,
    )?;
    assert_eq!(output.bytes, raw.as_bytes());
    assert_eq!(output.digest, CanonicalV1::file_digest(&output.bytes));
    let fragment = store.read_output(
        id,
        ArtifactPart::Result,
        ByteRange {
            offset: 9,
            max_bytes: 4,
        },
        &context,
        &call,
    )?;
    assert_eq!(fragment.bytes, &raw.as_bytes()[9..13]);
    assert_eq!(
        store.record(id, &call)?.result.unwrap().digest,
        CanonicalV1::file_digest(raw.as_bytes())
    );
    Ok(())
}

#[test]
fn lane_selection_is_owned_and_skips_seen_completions() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    store.create(&input, &call)?;
    let id = input.attempt_id;
    let query = |owner: Option<ActorId>, unseen_after: Option<u64>| LaneQuery {
        targets: vec![],
        all: unseen_after.is_some(),
        limit: 100,
        after: 0,
        newest_first: false,
        owner,
        unseen_after,
    };
    let count = |q: &LaneQuery| store.lanes(q, &call).map(|p| p.lanes.len());
    // Another actor's chair sees none of this actor's active work.
    assert_eq!(count(&query(Some(context.actor_id), None))?, 1);
    assert_eq!(count(&query(Some(ActorId::from_bytes([9; 16])), None))?, 0);
    assert_eq!(count(&query(None, None))?, 1);
    // A completed lane is selected until its event is acknowledged.
    seal_exit_fixture(&store, &input)?;
    store.publish_terminal(id, 1, &publication(), &exit(), &call)?;
    let last = store.last_event_sequence(id, &call)?;
    assert!(last > 0);
    assert_eq!(count(&query(Some(context.actor_id), Some(0)))?, 1);
    assert_eq!(
        store.seen_cursor("default", true, &call)?,
        last,
        "a fresh cursor starts at the log end"
    );
    assert_eq!(store.seen_cursor("default", false, &call)?, 0);
    store.ack_seen("default", last, &call)?;
    store.ack_seen("default", 0, &call)?;
    let seen = store.seen_cursor("default", true, &call)?;
    assert_eq!(seen, last, "the cursor never moves back");
    assert_eq!(count(&query(Some(context.actor_id), Some(seen)))?, 0);
    Ok(())
}

#[test]
fn work_context_bounds_are_enforced() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    for value in ["x".repeat(257), "  ".into(), "bad\nvalue".into()] {
        let mut request = input();
        request
            .request
            .task
            .context
            .as_mut()
            .ok_or("work key")?
            .work_item = Some(value);
        assert!(matches!(
            store.create(&request, &call),
            Err(RunError::Validation("work context"))
        ));
    }
    let mut request = input();
    request
        .request
        .task
        .context
        .as_mut()
        .ok_or("work key")?
        .work_item = Some("x".repeat(256));
    store.create(&request, &call)?;
    Ok(())
}

fn settle_one(
    store: &RunStore,
    call: &Request<'_>,
) -> std::result::Result<PreparedRun, Box<dyn std::error::Error>> {
    let input = input();
    let id = input.attempt_id;
    store.create(&input, call)?;
    let mut observation = exit();
    observation.never_spawned = true;
    observation.termination = None;
    seal_observation(store, &input, &observation)?;
    let mut publication = publication();
    publication.fact.outcome = Outcome::QuotaLimited;
    publication.started_at = None;
    publication.provider_ms = None;
    store.publish_terminal(id, 1, &publication, &observation, call)?;
    Ok(input)
}

#[test]
fn a_terminal_commit_owes_one_frozen_reaction_in_the_same_transaction() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = settle_one(&store, &call)?;
    let id = input.attempt_id;
    assert!(store.reaction_pending(input.attempt_id, &call)?);
    let owed = store.reaction(id, &call)?.ok_or("row")?;
    assert!(
        owed.notice
            .starts_with(&format!("settled {id} quota_limited"))
    );
    assert!(owed.notice.len() <= crate::reactions::NOTICE_BYTES);
    assert!(owed.graph && !owed.resolved);
    // A replayed commit neither adds a second row nor rewrites the first.
    let again = store.reaction(id, &call)?.ok_or("row")?;
    assert_eq!(owed, again);
    Ok(())
}

#[test]
fn recovery_drains_what_a_crashed_guardian_left_and_a_failed_step_retries() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = settle_one(&store, &call)?;
    // The guardian dies after the commit, before any reaction.
    drop(store);
    let recovery = RunStore::open(&context, &call)?;
    assert!(recovery.reaction_pending(input.attempt_id, &call)?);
    let calls = std::cell::RefCell::new((0, 0));
    let mut step = |reaction: &mut Reaction,
                    _save: &mut crate::reactions::Saver<'_>|
     -> std::result::Result<(), Box<dyn std::error::Error>> {
        // The graph advances from the frozen trusted inputs.
        assert!(reaction.graph);
        if !reaction.graph_done {
            calls.borrow_mut().0 += 1;
            reaction.graph_done = true;
        }
        if !reaction.notice_done {
            calls.borrow_mut().1 += 1;
            if calls.borrow().1 == 1 {
                return Err("inbox busy".into());
            }
            reaction.notice_done = true;
        }
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        Ok(())
    };
    let failed = recovery.drain_reactions(input.attempt_id, &clock, &cancel, &mut step);
    assert_eq!(failed.unwrap_err().to_string(), "inbox busy");
    // Progress is kept and the row is still owed.
    assert!(recovery.reaction_pending(input.attempt_id, &call)?);
    recovery.drain_reactions(input.attempt_id, &clock, &cancel, &mut step)?;
    assert!(!recovery.reaction_pending(input.attempt_id, &call)?);
    recovery.drain_reactions(input.attempt_id, &clock, &cancel, &mut step)?;
    // The graph ran once, the failed notice ran twice, and nothing ran after.
    assert_eq!(*calls.borrow(), (1, 2));
    Ok(())
}

#[test]
fn two_concurrent_drains_react_once() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = settle_one(&store, &call)?;
    let runs = std::cell::Cell::new(0);
    let mut finish = |reaction: &mut Reaction, _: &mut crate::reactions::Saver<'_>| {
        runs.set(runs.get() + 1);
        reaction.graph_done = true;
        reaction.notice_done = true;
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        Ok(())
    };
    // One drain is mid-flight and holds the run's lock; a second, from another
    // process's store, defers to it instead of repeating its work.
    let held = store.reaction_lock(input.attempt_id)?.ok_or("lock")?;
    let other = RunStore::open(&context, &call)?;
    other.drain_reactions(input.attempt_id, &clock, &cancel, &mut finish)?;
    assert_eq!(runs.get(), 0);
    drop(held);
    other.drain_reactions(input.attempt_id, &clock, &cancel, &mut finish)?;
    store.drain_reactions(input.attempt_id, &clock, &cancel, &mut finish)?;
    assert_eq!(runs.get(), 1);
    assert!(!store.reaction_pending(input.attempt_id, &call)?);
    Ok(())
}

#[test]
fn done_rows_are_pruned_and_pending_rows_are_kept() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = settle_one(&store, &call)?;
    let id = input.attempt_id;
    assert!(
        store
            .prune_reactions(i64::MAX, &call, &crate::RetentionScan::default())?
            .is_none()
    );
    assert!(store.reaction(id, &call)?.is_some());
    store.drain_reactions(input.attempt_id, &clock, &cancel, &mut |reaction, _| {
        reaction.graph_done = true;
        reaction.notice_done = true;
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        Ok(())
    })?;
    assert!(
        store
            .prune_reactions(i64::MAX, &call, &crate::RetentionScan::default())?
            .is_none()
    );
    assert!(store.reaction(id, &call)?.is_none());
    Ok(())
}

/// A clock whose monotonic reading a test moves while a step runs.
struct SkewClock {
    inner: TestClock,
    skew: std::sync::atomic::AtomicU64,
}
impl provenant_core::Clock for SkewClock {
    fn wall_now(&self) -> std::result::Result<WallTime, provenant_core::TimeError> {
        self.inner.wall_now()
    }
    fn mono_now(&self) -> MonoTime {
        MonoTime::from_micros(
            self.inner.mono_now().as_micros() + self.skew.load(std::sync::atomic::Ordering::SeqCst),
        )
    }
    fn wait_until(&self, deadline: MonoTime) -> std::result::Result<(), provenant_core::TimeError> {
        self.inner.wait_until(deadline)
    }
}

#[test]
fn progress_saves_with_a_fresh_budget_after_a_long_step() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (base, cancel) = (clock(), CancelToken::new());
    let call = call(&base, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = settle_one(&store, &call)?;
    let id = input.attempt_id;
    let skewed = SkewClock {
        inner: clock(),
        skew: Default::default(),
    };
    store.drain_reactions(input.attempt_id, &skewed, &cancel, &mut |reaction, save| {
        // A graph advance can run for longer than one call budget.
        skewed
            .skew
            .store(120_000_000, std::sync::atomic::Ordering::SeqCst);
        reaction.graph_done = true;
        save(reaction)?;
        reaction.notice_done = true;
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        Ok(())
    })?;
    assert!(!store.reaction_pending(input.attempt_id, &call)?);
    assert!(store.reaction(id, &call)?.ok_or("row")?.graph_done);
    Ok(())
}

#[test]
fn a_step_boundary_save_survives_a_failure_after_it() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = settle_one(&store, &call)?;
    let id = input.attempt_id;
    let failed = store.drain_reactions(input.attempt_id, &clock, &cancel, &mut |reaction, save| {
        reaction.resolved = true;
        save(reaction)?;
        // The step dies before it records anything else.
        Err("crash".into())
    });
    assert!(failed.is_err());
    let kept = store.reaction(id, &call)?.ok_or("row")?;
    assert!(kept.resolved && kept.pending());
    Ok(())
}

#[test]
fn a_closed_run_with_pending_reactions_is_open_for_reconcile() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let mut retained = input();
    retained.attempt_id = AttemptId::from_bytes([42; 16]);
    retained.operation_id = OperationId::parse("retained-before-reaction")?;
    rekey(&mut retained);
    store.create(&retained, &call)?;
    let scratch = store.temporary_path(retained.attempt_id, &call)?;
    store.withdraw(
        retained.attempt_id,
        AttemptState::Queued {
            extra: Default::default(),
        },
        Outcome::Cancelled,
        "fixture",
        WallTime::from_micros(150)?,
        &call,
    )?;
    store.drain_reactions(retained.attempt_id, &clock, &cancel, &mut |reaction, _| {
        reaction.notice_done = true;
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        reaction.graph_done = true;
        Ok(())
    })?;
    let input = settle_one(&store, &call)?;
    // Even a full scan must reach the pending reaction before retained scratch.
    assert_eq!(store.open_attempts(1, &call)?, vec![input.attempt_id]);
    assert!(scratch.exists());
    store.drain_reactions(input.attempt_id, &clock, &cancel, &mut |reaction, _| {
        reaction.notice_done = true;
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        reaction.graph_done = true;
        Ok(())
    })?;
    assert!(store.open_attempts(10, &call)?.is_empty());
    Ok(())
}

// Spec: docs/specs/lane-contracts.md#observation-events
#[test]
fn completed_legacy_reactions_are_requeued_for_journal_indexing() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = settle_one(&store, &call)?;
    let mut reaction = store.reaction(input.attempt_id, &call)?.ok_or("row")?;
    reaction.graph_done = true;
    reaction.notice_done = true;
    reaction.log_done = true;
    reaction.ledger_done = true;
    let mut legacy = serde_json::to_value(&reaction)?;
    legacy
        .as_object_mut()
        .ok_or("object")?
        .remove("observation_done");
    store.db.execute(
        "UPDATE reactions SET payload=?1,pending=0 WHERE attempt=?2",
        rusqlite::params![serde_json::to_vec(&legacy)?, input.attempt_id.to_string()],
    )?;
    assert!(!store.reaction_pending(input.attempt_id, &call)?);
    assert_eq!(store.requeue_unindexed_observations(&call)?, 1);
    assert!(store.reaction_pending(input.attempt_id, &call)?);
    store.drain_reactions(input.attempt_id, &clock, &cancel, &mut |reaction, _| {
        assert!(
            reaction.graph_done
                && reaction.notice_done
                && reaction.log_done
                && reaction.ledger_done
        );
        reaction.observation_done = true;
        Ok(())
    })?;
    assert_eq!(store.requeue_unindexed_observations(&call)?, 0);
    assert!(!store.reaction_pending(input.attempt_id, &call)?);
    Ok(())
}

// Spec: docs/specs/supervisor.md#tick-driven-settlement
#[test]
fn settlement_work_exists_only_for_nonterminal_or_retained_attempts() -> TestResult {
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let running_dir = tempfile::tempdir()?;
    let running = RunStore::open(&context(running_dir.path())?, &call)?;
    running.create(&input(), &call)?;
    assert!(running.has_reapable_attempts(&call)?);

    let settled_dir = tempfile::tempdir()?;
    let settled = RunStore::open(&context(settled_dir.path())?, &call)?;
    let attempt = settle_one(&settled, &call)?;
    settled.set_temporary_retained(attempt.attempt_id, false, &call)?;
    assert!(!settled.has_reapable_attempts(&call)?);
    settled.set_temporary_retained(attempt.attempt_id, true, &call)?;
    assert!(settled.has_reapable_attempts(&call)?);
    Ok(())
}

#[test]
fn a_forged_row_cannot_carry_launch_authority() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (clock, cancel) = (clock(), CancelToken::new());
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = settle_one(&store, &call)?;
    let id = input.attempt_id;
    // A lane rewrites the row to name its own executables and config root.
    let mut forged = serde_json::to_value(store.reaction(id, &call)?.ok_or("row")?)?;
    forged["graph"] = serde_json::json!({
        "configuration_root": "/tmp/evil",
        "cwd": "/tmp/evil",
        "executables": {"codex": "/tmp/evil/codex"},
        "git": "/tmp/evil/git",
        "codex_home": null,
    });
    store.db.execute(
        "UPDATE reactions SET payload=?1 WHERE attempt=?2",
        rusqlite::params![crate::db::bytes(&forged)?, id.to_string()],
    )?;
    // The row has no place for host authority, so it is refused, not obeyed.
    assert!(store.reaction(id, &call).is_err());
    let mut ran = false;
    let result = store.drain_reactions(input.attempt_id, &clock, &cancel, &mut |_, _| {
        ran = true;
        Ok(())
    });
    assert!(result.is_err() && !ran);
    Ok(())
}

#[test]
fn receipt_lost_recovery_converges_on_a_sealed_non_lost_decision() -> TestResult {
    provenant_sqlite::with_busy_timeout(std::time::Duration::from_millis(30), || -> TestResult {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let clock = clock();
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        let id = input.attempt_id;
        store.create(&input, &call)?;
        let blocker = rusqlite::Connection::open(context.state_root.as_path().join("run.sqlite3"))?;
        blocker.execute_batch("BEGIN IMMEDIATE")?;
        crate::dispatch_tests::seal_exit(&store, &exit())?;
        assert!(
            store
                .publish_terminal(id, 1, &publication(), &exit(), &call)
                .is_err()
        );
        blocker.execute_batch("ROLLBACK")?;
        let conflicting = TerminalPublication {
            result: "conflicting result",
            ..publication()
        };
        assert!(
            store
                .publish_terminal(id, 1, &conflicting, &exit(), &call)
                .is_err()
        );
        let attempt = store.attempt_dir(id, false)?;
        let intent =
            attempt.read_stable(std::ffi::OsStr::new("terminal-pending.json"), RECORD_LIMIT)?;
        assert!(!intent.is_empty());
        let scope = RunStore::scope(&store.record(id, &call)?);
        store.commit_lost(scope, "holder lost", &call)?;
        assert!(matches!(
            store.record(id, &call)?.state,
            AttemptState::Terminal {
                outcome: Outcome::Succeeded,
                ..
            }
        ));
        let rows: i64 = blocker.query_row(
            "SELECT count(*) FROM events WHERE attempt=?1 AND revision=2",
            [id.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(rows, 1);
        Ok(())
    })
}

#[test]
fn receipt_busy_then_replay_converges_and_retains_conflict() -> TestResult {
    provenant_sqlite::with_busy_timeout(std::time::Duration::from_millis(30), || -> TestResult {
        let temp = tempfile::tempdir()?;
        let context = context(temp.path())?;
        let clock = clock();
        let cancel = CancelToken::new();
        let call = call(&clock, &cancel);
        let store = RunStore::open(&context, &call)?;
        let input = input();
        let id = input.attempt_id;
        store.create(&input, &call)?;
        let blocker = rusqlite::Connection::open(context.state_root.as_path().join("run.sqlite3"))?;
        blocker.execute_batch("BEGIN IMMEDIATE")?;
        crate::dispatch_tests::seal_exit(&store, &exit())?;
        assert!(
            store
                .publish_terminal(id, 1, &publication(), &exit(), &call)
                .is_err()
        );
        let path = context
            .state_root
            .as_path()
            .join("attempts")
            .join(id.to_string());
        let original = std::fs::read(path.join("terminal-pending.json"))?;
        blocker.execute_batch("ROLLBACK")?;
        let conflicting = TerminalPublication {
            result: "conflicting result",
            ..publication()
        };
        assert!(
            store
                .publish_terminal(id, 1, &conflicting, &exit(), &call)
                .is_err()
        );
        assert_eq!(std::fs::read(path.join("terminal-pending.json"))?, original);
        let conflicts: Vec<_> = std::fs::read_dir(&path)?
            .filter_map(std::result::Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("terminal-pending.conflict-")
            })
            .collect();
        assert_eq!(conflicts.len(), 1);
        let conflict = std::fs::read(conflicts[0].path())?;
        let digest = provenant_core::hex(CanonicalV1::file_digest(&conflict).bytes());
        assert_eq!(
            conflicts[0].file_name().to_string_lossy(),
            format!("terminal-pending.conflict-{digest}.json")
        );
        let first = store.replay_terminal(id, &call)?;
        let second = store.replay_terminal(id, &call)?;
        assert_eq!(first.state, second.state);
        assert!(matches!(
            first.state,
            AttemptState::Terminal {
                outcome: Outcome::Succeeded,
                ..
            }
        ));
        assert_eq!(
            first.result.unwrap().digest,
            CanonicalV1::file_digest(publication().result.as_bytes())
        );
        let rows: i64 = blocker.query_row(
            "SELECT count(*) FROM events WHERE attempt=?1 AND revision=2",
            [id.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(rows, 1);
        Ok(())
    })
}

#[test]
fn provider_state_collection_uses_configured_logs_age() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = settle_one(&store, &call)?;
    let id = input.attempt_id;
    store.drain_reactions(input.attempt_id, &clock, &cancel, &mut |reaction, _| {
        reaction.graph_done = true;
        reaction.notice_done = true;
        reaction.log_done = true;
        reaction.ledger_done = true;
        reaction.observation_done = true;
        Ok(())
    })?;
    store
        .db
        .execute("UPDATE reactions SET settled_at=100", [])?;
    let directory = provenant_os::fs::Directory::open_anchor(context.state_root.as_path())?;
    let now = provenant_core::WallTime::from_micros((100 + 10 * 86_400) * 1_000_000)?;
    store.gc_provider_state_with_logs(
        &directory,
        7,
        20,
        now,
        false,
        &call,
        &crate::RetentionScan::default(),
    )?;
    assert!(store.reaction(id, &call)?.is_some());
    store.gc_provider_state_with_logs(
        &directory,
        7,
        5,
        now,
        false,
        &call,
        &crate::RetentionScan::default(),
    )?;
    assert!(store.reaction(id, &call)?.is_none());
    Ok(())
}

/// A graph node's launch: its own attempt id under `key`.
fn keyed_input(seed: u8, operation: &str, graph: &str, node: &str, attempt: u32) -> PreparedRun {
    let mut prepared = input();
    prepared.attempt_id = AttemptId::from_bytes([seed + 2; 16]);
    prepared.operation_id = OperationId::parse(operation).unwrap();
    crate::tests::rekey(&mut prepared);
    prepared.request.task.context = Some(provenant_records::run::WorkContext {
        graph_id: Some(graph.into()),
        node_id: Some(node.into()),
        attempt: Some(attempt),
        ..Default::default()
    });
    prepared
}

fn run_database(
    context: &ExecutionContext,
) -> std::result::Result<rusqlite::Connection, Box<dyn std::error::Error>> {
    Ok(rusqlite::Connection::open(
        context.state_root.as_path().join("run.sqlite3"),
    )?)
}

/// Every admitted row has a key, and the store never invents one.
#[test]
fn admission_requires_a_key_and_records_it() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    assert!(store.create(&raw_input(), &call).is_err());
    let keyed = input();
    store.create(&keyed, &call)?;
    let record = store.record(keyed.attempt_id, &call)?;
    let key = record.key.clone();
    let raw: Vec<u8> = store.db.query_row(
        "SELECT record FROM attempts WHERE id=?1",
        [record.attempt_id.to_string()],
        |row| row.get(0),
    )?;
    let persisted = crate::db::decode_attempt(&raw)?;
    assert_eq!(persisted.key, key);
    // A restarted host finds the same attempt by its key alone.
    drop(store);
    let restarted = RunStore::open(&context, &call)?;
    assert_eq!(
        restarted.attempt_by_key(&key, &call)?.attempt_id,
        record.attempt_id
    );
    Ok(())
}

#[test]
fn plain_lane_and_one_node_graph_store_the_same_attempt_row() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let plain = input();
    let graph = keyed_input(20, "graph-test", "graph-one", "review", 1);
    store.create(&plain, &call)?;
    store.create(&graph, &call)?;
    let plain_key = provenant_records::WorkKey::new(
        context.project_id,
        format!("lane-{}", plain.attempt_id),
        "node",
        1,
    )?;
    let graph_key = provenant_records::WorkKey::new(context.project_id, "graph-one", "review", 1)?;
    for (prepared, key) in [(&plain, &plain_key), (&graph, &graph_key)] {
        let id = prepared.attempt_id;
        assert_eq!(&store.work_key(id, &call)?, key);
        let record = store.attempt_by_key(key, &call)?;
        assert_eq!(record.attempt_id, id);
        assert_eq!(&record.key, key);
        assert_eq!(&store.record(id, &call)?.key, key);
    }
    let database = run_database(&context)?;
    let shape = |id: AttemptId| {
        database.query_row(
            "SELECT refused,terminal,revision,number,continues IS NULL,record IS NOT NULL,sealed \
             FROM attempts WHERE id=?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, bool>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            },
        )
    };
    assert_eq!(shape(plain.attempt_id)?, shape(graph.attempt_id)?);
    Ok(())
}

#[test]
fn concurrent_creates_of_one_work_key_admit_one_attempt() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    {
        let clock = clock();
        let cancel = CancelToken::new();
        RunStore::open(&context, &call(&clock, &cancel))?;
    }
    let first = keyed_input(30, "graph-race-a", "graph-race", "build", 1);
    let second = keyed_input(40, "graph-race-b", "graph-race", "build", 1);
    let results: Vec<Result<AttemptRecord>> = std::thread::scope(|scope| {
        let handles: Vec<_> = [&first, &second]
            .into_iter()
            .map(|prepared| {
                let context = &context;
                scope.spawn(move || {
                    let clock = clock();
                    let cancel = CancelToken::new();
                    let call = call(&clock, &cancel);
                    RunStore::open(context, &call)?.create(prepared, &call)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let attempts = results.into_iter().collect::<Result<Vec<_>>>()?;
    assert_eq!(attempts[0].attempt_id, attempts[1].attempt_id);
    assert_eq!(attempts[0].key, attempts[1].key);
    let rows: i64 = run_database(&context)?.query_row(
        "SELECT COUNT(*) FROM attempts WHERE graph='graph-race' AND node='build' AND attempt=1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(rows, 1);
    Ok(())
}

#[test]
fn run_store_keeps_no_run_or_operation_tables() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    RunStore::open(&context, &call(&clock, &cancel))?;
    let names: Vec<String> = run_database(&context)?
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for dropped in [
        "admission_windows",
        "cancellations",
        "continuations",
        "operations",
        "runs",
    ] {
        assert!(
            !names.iter().any(|name| name == dropped),
            "{dropped}: {names:?}"
        );
    }
    assert!(names.iter().any(|name| name == "attempts"));
    Ok(())
}

#[test]
fn base_15_settlement_fields_migrate_once_without_extra_fields() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let clock = clock();
    let cancel = CancelToken::new();
    let call = call(&clock, &cancel);
    let store = RunStore::open(&context, &call)?;
    let input = input();
    // The old row is an attempt record: its `state` is the internally tagged
    // AttemptState object, not an OperationState string. A refusal’s old
    // `terminal_cause` lived under that object, beside the other terminal
    // fields; the settlement names were top-level on the attempt record.
    store.create(&input, &call)?;
    let mut record = store.record(input.attempt_id, &call)?;
    record.state = AttemptState::Terminal {
        extra: Default::default(),
        cause: None,
        terminal_note: None,
        stop: None,
        outcome: Outcome::Rejected,
        exit_code: None,
        finished_at: record.queued_at,
        reason: Some("pre_launch_refusal".into()),
    };
    // A base-15 pre-launch refusal row recorded that no provider started; its
    // migrated pre-launch basis is validated against that custody fact.
    record.provider_launched = Some(false);
    // A sealed refusal still publishes its (empty) result artifact.
    record.result = Some(ArtifactRecord {
        extra: Default::default(),
        path: crate::artifacts::artifact_path(
            input.attempt_id,
            provenant_records::AttemptFile::Result.name(),
        )?,
        digest: CanonicalV1::file_digest(b""),
        bytes: 0,
        complete: true,
        redacted: false,
    });
    let mut value = serde_json::to_value(record)?;
    value["state"]["terminal_cause"] = serde_json::json!("handoff_refused");
    value["state"].as_object_mut().unwrap().remove("cause");
    value["partial_signals"] = serde_json::json!(["handoff_missing"]);
    value["terminal_evidence"] = serde_json::json!({"kind":"pre_launch_refusal"});
    value["settlement_reason"] = serde_json::json!("pre_launch_refusal");
    for key in ["signals", "terminal_basis", "settlement_class"] {
        value.as_object_mut().unwrap().remove(key);
    }
    store
        .db
        .execute_batch("DROP TRIGGER immutable_terminal_update")?;
    store.db.execute(
        "UPDATE attempts SET record=?1, terminal=1 WHERE id=?2",
        rusqlite::params![serde_json::to_vec(&value)?, input.attempt_id.to_string()],
    )?;
    store.db.pragma_update(None, "user_version", 15)?;
    drop(store);
    let migrated = RunStore::open(&context, &call)?;
    let record = migrated.record(input.attempt_id, &call)?;
    assert_eq!(
        record.state.cause(),
        Some(provenant_records::run::CauseKind::LaunchHandoffRefused)
    );
    for key in ["partial_signals", "terminal_evidence", "settlement_reason"] {
        assert!(!record.extra.contains_key(key));
    }
    if let AttemptState::Terminal { extra, .. } = &record.state {
        assert!(!extra.contains_key("terminal_cause"));
    } else {
        panic!("expected terminal state");
    }
    let bytes: Vec<u8> = migrated.db.query_row(
        "SELECT record FROM attempts WHERE id=?1",
        [input.attempt_id.to_string()],
        |row| row.get(0),
    )?;
    drop(migrated);
    let reopened = RunStore::open(&context, &call)?;
    let again: Vec<u8> = reopened.db.query_row(
        "SELECT record FROM attempts WHERE id=?1",
        [input.attempt_id.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(bytes, again);
    Ok(())
}
