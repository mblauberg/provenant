use super::*;
use provenant_core::{Clock, ProjectId};
use provenant_os::{
    clock::SystemClock,
    fs::{Directory, SystemPathResolver},
};
use std::{convert::Infallible, ffi::OsStr, os::unix::fs::PermissionsExt};
struct Owner;

fn seed_live_run_attempt(
    root: &StateRoot,
    project: ProjectId,
    graph_id: &str,
    clock: &dyn Clock,
    cancel: &CancelToken,
) {
    seed_run_attempt_with_index_graph(root, project, graph_id, graph_id, false, clock, cancel);
}

fn seed_live_run_attempt_with_index_graph(
    root: &StateRoot,
    project: ProjectId,
    record_graph: &str,
    indexed_graph: &str,
    clock: &dyn Clock,
    cancel: &CancelToken,
) {
    seed_run_attempt_with_index_graph(
        root,
        project,
        record_graph,
        indexed_graph,
        false,
        clock,
        cancel,
    );
}

fn seed_terminal_pending_run_attempt_with_index_graph(
    root: &StateRoot,
    project: ProjectId,
    record_graph: &str,
    indexed_graph: &str,
    clock: &dyn Clock,
    cancel: &CancelToken,
) {
    seed_run_attempt_with_index_graph(
        root,
        project,
        record_graph,
        indexed_graph,
        true,
        clock,
        cancel,
    );
}

fn seed_run_attempt_with_index_graph(
    root: &StateRoot,
    project: ProjectId,
    record_graph: &str,
    indexed_graph: &str,
    terminal_pending: bool,
    clock: &dyn Clock,
    cancel: &CancelToken,
) {
    std::fs::create_dir_all(root.as_path()).unwrap();
    std::fs::set_permissions(root.as_path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let context = provenant_run::ExecutionContext {
        state_root: root.clone(),
        project_id: project,
        actor_id: provenant_core::ActorId::from_bytes([0; 16]),
        read_prompts: false,
    };
    let request = provenant_run::Request { clock, cancel };
    let store = provenant_run::RunStore::open(&context, &request).unwrap();
    let prompt = "graph collection reference";
    let prepared = provenant_run::PreparedRun {
        attempt_id: provenant_core::AttemptId::from_bytes([0x11; 16]),
        operation_id: provenant_core::OperationId::parse(&format!("gc-seed-{record_graph}"))
            .unwrap(),
        created_at: provenant_core::WallTime::from_micros(1).unwrap(),
        prompt: prompt.into(),
        request: provenant_run::CanonicalRequest {
            extra: Default::default(),
            chair: None,
            fresh_continuation: None,
            schema_version: 1,
            task: provenant_run::TaskRequest {
                context: Some(provenant_records::run::WorkContext {
                    graph_id: Some(record_graph.into()),
                    node_id: Some("node".into()),
                    attempt: Some(1),
                    ..Default::default()
                }),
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
                profile: Default::default(),
                prompt_digest: provenant_records::CanonicalV1::file_digest(prompt.as_bytes()),
                route: provenant_run::RequestedRoute::Model {
                    required_family: None,
                    extra: Default::default(),
                    provider: "fixture".into(),
                    model: "fixture/model".into(),
                    effort: Some("high".into()),
                },
                account: None,
                authority_digest: provenant_core::Digest::from_bytes([5; 32]),
                provider_timeout_seconds: 3600,
                delivery_id: None,
                deliver: None,
                access: Default::default(),
            },
            parent: None,
            lane_depth: Some(1),
            parent_attempt: None,
        },
    };
    let mut attempt_record = store.create(&prepared, &request).unwrap();
    drop(store);

    if indexed_graph != record_graph {
        let database = rusqlite::Connection::open(root.as_path().join("run.sqlite3")).unwrap();
        if terminal_pending {
            let reason = "terminal custody remains pending";
            attempt_record.state = provenant_run::AttemptState::Terminal {
                extra: Default::default(),
                cause: None,
                terminal_note: None,
                stop: None,
                outcome: provenant_run::Outcome::Lost,
                exit_code: None,
                finished_at: provenant_core::WallTime::from_micros(2).unwrap(),
                reason: Some(reason.into()),
            };
            attempt_record.terminal_basis = Some(provenant_run::TerminalBasis::Lost {
                reason: reason.into(),
            });
            attempt_record.custody_pending = Some(true);
            let record = provenant_records::CanonicalV1::bytes(&attempt_record)
                .unwrap()
                .as_bytes()
                .to_vec();
            database
                .execute(
                    "UPDATE attempts SET graph=?1,terminal=1,record=?2 WHERE id=?3",
                    rusqlite::params![indexed_graph, record, prepared.attempt_id.to_string()],
                )
                .unwrap();
        } else {
            database
                .execute(
                    "UPDATE attempts SET graph=?1 WHERE id=?2",
                    rusqlite::params![indexed_graph, prepared.attempt_id.to_string()],
                )
                .unwrap();
        }
    }
}

fn collect_terminal(
    root: &StateRoot,
    project: ProjectId,
    before_ns: i128,
    cancel: &CancelToken,
    clock: &dyn Clock,
) -> Result<usize, JournalError> {
    FileJournal::collect_terminal(
        root,
        project,
        before_ns,
        &provenant_core::SweepControl {
            cancel: cancel.clone(),
            ..Default::default()
        },
        clock,
    )
    .map(|report| report.removed)
}

fn stored_fixture() -> StoredCheckpoint {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "graph_id": "g-test",
        "nodes": [{
            "id": "reader",
            "prompt": "work for reader",
            "access": "read_only",
            "route": {"adapter": "fixture", "model": "fixture/model"}
        }]
    }))
    .unwrap();
    let execution = GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: None,
        directory: inputs.checkout.clone(),
        document: document.clone(),
    };
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(execution).unwrap();
    let mut checkpoint = advance(&document, &mut Owner, &mut journal)
        .unwrap()
        .checkpoint;
    checkpoint.nodes[0].state = NodeState::Succeeded;
    let attempt = &mut checkpoint.nodes[0].attempts[0];
    attempt.state = AttemptState::Terminal;
    attempt.outcome = Some(GraphAttemptOutcome::Succeeded);
    attempt.launched = true;
    attempt.attempt_ref = Some(format!(
        "{}/{}",
        "11111111111111111111111111111111", "22222222222222222222222222222222"
    ));
    attempt.launch_actor = "33333333333333333333333333333333".into();
    attempt.settled = 1;
    journal.save(&checkpoint).unwrap();
    let path = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");
    let bytes = std::fs::read(path).unwrap();
    decode_checkpoint_in(&journal.directory, &bytes, "g-test").unwrap()
}

#[test]
fn graph_retirement_deletes_prompt_blobs_after_finalisation()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let temp = crate::test_support::tempdir()?;
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
    let base = std::fs::canonicalize(temp.path())?;
    let inputs = provenant_test_support::root_inputs(&base)?;
    let root = StateRoot::resolve(&inputs, &SystemPathResolver)?;
    let project = ProjectId::from_bytes([8; 16]);
    let graph_id = "retire-prompts";
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5)?;
    let prompt = format!("retirement prompt {}", "x".repeat(5000));
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "graph_id": graph_id,
        "nodes": [{
            "id": "reader",
            "prompt": prompt,
            "access": "read_only",
            "route": {"adapter": "fixture", "model": "fixture/model"}
        }]
    }))?;
    let execution = GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: None,
        directory: inputs.checkout,
        document: document.clone(),
    };
    let mut journal = FileJournal::open(&root, project, graph_id, budget, &cancel, &clock)?;
    journal.bind(execution)?;
    let checkpoint = advance(&document, &mut Owner, &mut journal)?.checkpoint;
    journal.save(&checkpoint)?;
    drop(journal);

    let graph_directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    let checkpoint_path = graph_directory.join(format!("graph-{graph_id}.json"));
    let original_checkpoint = std::fs::read(&checkpoint_path)?;
    let original_prompts = std::fs::read_dir(&graph_directory)?
        .map(|entry| entry.unwrap())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("graph-{graph_id}.prompt-"))
        })
        .map(|entry| Ok((entry.file_name(), std::fs::read(entry.path())?)))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert!(
        !original_prompts.is_empty(),
        "the large prompt is externalised"
    );

    let failed = FileJournal::retire(&root, project, graph_id, budget, &cancel, &clock, |_| {
        Err(std::io::Error::other("queue retirement failed").into())
    });
    assert!(failed.is_err());
    assert_eq!(std::fs::read(&checkpoint_path)?, original_checkpoint);
    for (name, bytes) in &original_prompts {
        assert_eq!(std::fs::read(graph_directory.join(name))?, *bytes);
    }

    assert!(FileJournal::retire(
        &root,
        project,
        graph_id,
        budget,
        &cancel,
        &clock,
        |_| Ok(())
    )?);
    assert!(!checkpoint_path.exists());
    for (name, _) in original_prompts {
        assert!(!graph_directory.join(name).exists());
    }
    assert!(
        !graph_directory.join("retired").exists(),
        "retirement deletes instead of archiving"
    );
    Ok(())
}

fn fixture_plan_digest(document: &GraphDocument) -> String {
    let (plan, _) = validate_replay_plan(document, &plans::generous()).unwrap();
    plan_digest(&plan).unwrap().to_string()
}

// Spec: docs/specs/fabric.md#checkpoint-envelope
#[test]
fn save_decodes_each_checkpoint_at_most_once_and_checks_blobs() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture = stored_fixture();
    fixture.execution.directory = inputs.checkout;
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    for expected in [1, 2] {
        super::journal::CHECKPOINT_DECODES.with(|count| count.set(0));
        journal.save(&fixture.checkpoint).unwrap();
        assert_eq!(
            super::journal::CHECKPOINT_DECODES.with(|count| count.get()),
            expected
        );
    }
    let directory = journal.directory.current_path().unwrap();
    let checkpoint_path = directory.join(journal.checkpoint_name());
    let before = std::fs::read(&checkpoint_path).unwrap();
    let blob = std::fs::read_dir(directory)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("graph-g-test.prompt-")
        })
        .unwrap()
        .path();
    std::fs::write(blob, b"corrupt").unwrap();
    let mut invalid = fixture.checkpoint.clone();
    invalid.schema_version = 99;
    assert!(matches!(
        journal.save(&invalid).unwrap_err().root_cause(),
        JournalError::Decode(_)
    ));
    assert!(matches!(
        journal.save(&fixture.checkpoint).unwrap_err().root_cause(),
        JournalError::BadDigest
    ));
    assert_eq!(std::fs::read(checkpoint_path).unwrap(), before);
}

// Spec: docs/specs/fabric.md#checkpoint-envelope
// Check every intermediate publication, not just the final advance result.
struct ReadableJournal(FileJournal);

impl GraphJournal for ReadableJournal {
    type Error = JournalError;

    fn load(&mut self, id: &str) -> Result<Option<GraphCheckpoint>, Self::Error> {
        self.0.load(id)
    }

    fn save(&mut self, checkpoint: &GraphCheckpoint) -> Result<(), Self::Error> {
        self.0.save(checkpoint)?;
        let bytes = self
            .0
            .directory
            .read_stable(&self.0.checkpoint_name(), MAX_CHECKPOINT_BYTES)
            .unwrap();
        let stored = decode_checkpoint_in(&self.0.directory, &bytes, &checkpoint.graph_id).unwrap();
        assert_eq!(stored.checkpoint, *checkpoint);
        let document = &stored.execution.document;
        let limits = plans::generous();
        let (base, _) = validate_replay_plan(document, &limits).unwrap();
        let digest = plan_digest(&base).unwrap().to_string();
        let expanded = plans::expand(
            document,
            &checkpoint.extensions,
            &checkpoint.expansions,
            &limits,
        )
        .unwrap();
        let (plan, _) = validate_flat_plan(&expanded, &limits).unwrap();
        validate_checkpoint::<Infallible, JournalError>(document, checkpoint, &plan, &digest)
            .unwrap();
        Ok(())
    }
}

fn advance_reopened_prompt(prompt: &str) {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let graph_id = "graph-reader";
    let mut document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 2, "graph_id": graph_id,
        "provenance": {"parameters": {"brief": prompt, "source": prompt}},
        "nodes": [{
            "id": "reader", "prompt": prompt, "acceptance_checks": [prompt],
            "access": "read_only", "route": {"adapter": "fixture", "model": "fixture/model"}
        }]
    }))
    .unwrap();
    // Exercise the production submission path before binding or advancing.
    patch::submission(
        &mut document,
        "initial",
        &plans::generous(),
        provenant_config::PortTable::builtin().worktree_layout,
    )
    .unwrap();
    assert_eq!(
        document.provenance.as_ref().unwrap().parameters["source"],
        prompt_text::normalise_prompt_text(prompt).unwrap()
    );
    let first = {
        let mut journal = ReadableJournal(
            FileJournal::open(&root, project, graph_id, budget, &cancel, &clock).unwrap(),
        );
        journal
            .0
            .bind(GraphExecution {
                peer_origin_context: None,
                peer_submission_digest: None,
                requester_path: None,
                extra: Default::default(),
                bases: None,
                directory: inputs.checkout.clone(),
                document: document.clone(),
            })
            .unwrap();
        advance(&document, &mut Owner, &mut journal)
            .unwrap()
            .checkpoint
    };
    assert_eq!(first.nodes[0].state, NodeState::Running);
    let execution = FileJournal::pending_execution(&root, project, graph_id)
        .unwrap()
        .unwrap();
    assert_eq!(execution.document, document);
    let mut journal = ReadableJournal(
        FileJournal::open(&root, project, graph_id, budget, &cancel, &clock).unwrap(),
    );
    let second = advance(&execution.document, &mut Owner, &mut journal)
        .unwrap()
        .checkpoint;
    assert_eq!(first.plan_digest, second.plan_digest);
    // Explicit re-advance also uses the same normal form.
    advance(&document, &mut Owner, &mut journal).unwrap();
}

// Spec: docs/specs/fabric.md#checkpoint-envelope
#[test]
fn credential_prompt_pending_graph_reopens_and_advances() {
    advance_reopened_prompt(
        "Investigate AKIAIOSFODNN7EXAMPLE and ghp_abcdefghijklmnopqrstuvwxyz0123456789",
    );
}

// Spec: docs/specs/fabric.md#checkpoint-envelope
#[test]
fn checkpoint_external_text_round_trips_for_generated_prompts() {
    // Cover each text shape with padding around the external-text threshold without
    // repeating 48 durable journal lifecycles. Rotate atoms to vary their neighbours.
    let atoms = [
        "",
        "token=supersecretvalue123456789",
        "plain",
        "\n\"\\",
        "\u{0}",
        "é🦀",
        "AKIAIOSFODNN7EXAMPLE",
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "https://name:password@example.com",
    ];
    for (offset, size) in [0, 4095, 4096, 4097].into_iter().enumerate() {
        let mut prompt = String::new();
        for index in 0..atoms.len() {
            prompt.push_str(atoms[(index + offset) % atoms.len()]);
            prompt.push(' ');
        }
        prompt.push_str(&"x".repeat(size));
        advance_reopened_prompt(&prompt);
    }
}

// Spec: docs/specs/fabric.md#checkpoint-envelope
#[test]
fn landing_review_enumeration_failure_is_an_unusable_source() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    // A regular file in the directory position deterministically prevents
    // enumeration even for a privileged test runner.
    std::fs::create_dir_all(root.as_path().join("fabric/graphs")).unwrap();
    std::fs::write(
        root.as_path().join(format!("fabric/graphs/{project}")),
        b"not a directory",
    )
    .unwrap();
    let head = provenant_core::GitOid::parse(&"a".repeat(40)).unwrap();
    let found = landing_reviews(&root, project, head, 0).unwrap();
    assert!(found.reviews.is_empty());
    assert!(
        found
            .unusable
            .iter()
            .any(|warning| warning.contains(&project.to_string()))
    );
}

// Spec: docs/specs/fabric.md#checkpoint-envelope
#[test]
fn landing_review_query_reads_typed_settlement_on_only_the_exact_head() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    let head = provenant_core::GitOid::parse(&"a".repeat(40)).unwrap();
    let review = ReviewSettlement {
        attempt_id: provenant_core::AttemptId::from_bytes([7; 16]),
        head,
        base: None,
        verdict: provenant_records::workflow::ReviewVerdict::Approve,
        independent: true,
    };
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    fixture.checkpoint.nodes[0].review_settlement = Some(review.clone());
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    let corrupt = root
        .as_path()
        .join(format!("fabric/graphs/{project}/graph-broken.json"));
    std::fs::write(&corrupt, b"not a checkpoint").unwrap();
    // An unrelated graph last written before the head existed is not read.
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    std::fs::File::options()
        .write(true)
        .open(&corrupt)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
    let since_micros = 2_000_000;
    let found = landing_reviews(&root, project, head, since_micros).unwrap();
    assert_eq!(found.reviews, vec![review]);
    assert!(found.unusable.is_empty(), "{:?}", found.unusable);
    let changed = provenant_core::GitOid::parse(&"b".repeat(40)).unwrap();
    assert!(
        landing_reviews(&root, project, changed, since_micros)
            .unwrap()
            .reviews
            .is_empty()
    );
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    journal.save(&fixture.checkpoint).unwrap();
    assert!(
        landing_reviews(&root, project, head, since_micros)
            .unwrap()
            .reviews
            .is_empty()
    );

    let path = journal
        .directory
        .current_path()
        .unwrap()
        .join(journal.checkpoint_name());
    let previous = std::fs::read(&path).unwrap();
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    fixture.checkpoint.plan_digest = "wrong-plan-digest".into();
    let error = journal.save(&fixture.checkpoint).unwrap_err();
    assert!(matches!(error.root_cause(), JournalError::BadDigest));
    assert_eq!(std::fs::read(&path).unwrap(), previous);

    // A valid envelope digest must not conceal an invalid plan digest on read.
    fixture.digest = checkpoint_digest(&fixture.checkpoint, &fixture.execution)
        .unwrap()
        .to_string();
    std::fs::write(&path, CanonicalV1::bytes(&fixture).unwrap().as_bytes()).unwrap();
    let found = landing_reviews(&root, project, head, 0).unwrap();
    assert!(found.reviews.is_empty());
    assert!(found.unusable.iter().any(|error| error.contains("g-test")));
}

// Spec: docs/specs/fabric.md#checkpoint-envelope
#[test]
fn round_2_checkpoint_with_identity_key_in_parameters_resumes_and_lands() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let graph_id = "g-test";
    let credential = "AKIAIOSFODNN7EXAMPLE";
    // The credential-shaped value stays byte-for-byte in the sealed submission
    // through the store migration and replay.
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "graph_id": graph_id,
        "provenance": {"parameters": {"source": credential}},
        "nodes": [{
            "id": "reader",
            "prompt": "safe prompt",
            "access": "read_only",
            "route": {"adapter": "fixture", "model": "fixture/model"}
        }]
    }))
    .unwrap();
    assert!(document.nodes[0].template.is_none());
    let limits = plans::generous();
    let (base_plan, _) = validate_replay_plan(&document, &limits).unwrap();
    let plan_digest = plan_digest(&base_plan).unwrap().to_string();

    let mut fixture: StoredCheckpoint = stored_fixture();
    fixture.schema_version = 2;
    fixture.execution.document = document.clone();
    fixture.checkpoint.graph_id = graph_id.into();
    fixture.checkpoint.plan_digest = plan_digest;
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    let head = provenant_core::GitOid::parse(&"a".repeat(40)).unwrap();
    let review = ReviewSettlement {
        attempt_id: provenant_core::AttemptId::from_bytes([7; 16]),
        head,
        base: None,
        verdict: provenant_records::workflow::ReviewVerdict::Approve,
        independent: true,
    };
    fixture.checkpoint.nodes[0].review_settlement = Some(review.clone());
    fixture.digest = checkpoint_digest(&fixture.checkpoint, &fixture.execution)
        .unwrap()
        .to_string();

    let path = root
        .as_path()
        .join(format!("fabric/graphs/{project}/graph-{graph_id}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, CanonicalV1::bytes(&fixture).unwrap().as_bytes()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    migrate_store(root.as_path()).unwrap();

    let mut journal = FileJournal::open(&root, project, graph_id, budget, &cancel, &clock).unwrap();
    // Stored checkpoint in round-2 normal form must resume without BadCheckpoint/BadDigest.
    let ((run, found), calls) = prompt_text::trace(|| {
        let execution = FileJournal::execution(&root, project, graph_id)
            .unwrap()
            .unwrap();
        assert_eq!(execution.document, document);
        let run = resume(&execution.document, &mut Owner, &mut journal).unwrap();
        let found = landing_reviews(&root, project, head, 0).unwrap();
        (run, found)
    });
    assert!(
        calls.is_empty(),
        "stored text re-entered normalisation: {calls:?}"
    );
    assert_eq!(run.checkpoint.nodes[0].state, NodeState::Succeeded);
    assert!(document.nodes[0].template.is_none());
    assert_eq!(found.reviews, vec![review]);
    assert!(found.unusable.is_empty());
    let reopened = FileJournal::execution(&root, project, graph_id)
        .unwrap()
        .unwrap();
    assert_eq!(reopened.document, document);
    assert_eq!(run.checkpoint.plan_digest, fixture.checkpoint.plan_digest);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn watching_the_checkpoint_observes_publication_after_the_precommit_event_log() {
    use provenant_os::changes::watch::{WaitOutcome, Watcher};
    use std::time::Duration;

    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let fixture: StoredCheckpoint =
        serde_json::from_str(include_str!("../fixtures/graph-checkpoint.json")).unwrap();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(&root, &request).unwrap();
    let before_index = store.observations(project, 0, 100, &request).unwrap();
    assert!(
        before_index.items.is_empty(),
        "save leaves shared indexing to tick"
    );
    drop(journal);
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        1
    );
    let first = store.observations(project, 0, 100, &request).unwrap();
    assert_eq!(first.items.len(), 1);
    assert_eq!(
        first.items[0].kind,
        provenant_records::lane_contract::ObservationKind::GraphCheckpoint
    );
    assert_eq!(first.items[0].detail["graph"], "g-test");
    // Re-ingestion after a completed pass has no graph work to do.
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        0
    );
    let paths = FileJournal::observation_paths(&root, project, "g-test").unwrap();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    let checkpoint = paths[1].clone();
    assert!(paths.contains(&checkpoint));
    let mut watcher = Watcher::subscribe(&[checkpoint]).unwrap();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();

    // An identical save publishes nothing, so the watcher needs a real change.
    let mut changed = fixture.checkpoint.clone();
    changed.nodes[0].advance_note = Some("changed".into());
    journal.save(&changed).unwrap();
    changed.nodes[0].advance_note = Some("changed again".into());
    journal.save(&changed).unwrap();

    assert_eq!(
        store
            .observations(project, 0, 100, &request)
            .unwrap()
            .items
            .len(),
        1,
        "both saves leave indexing to the host tick"
    );
    drop(journal);
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        2
    );

    assert_eq!(
        store
            .observations(project, 0, 100, &request)
            .unwrap()
            .items
            .len(),
        3
    );
    assert!(
        directory
            .join(super::journal::events::name("g-test"))
            .is_file()
    );
    assert_eq!(
        watcher.wait(Duration::from_secs(2)).unwrap(),
        WaitOutcome::Changed
    );
}

#[test]
fn deferred_index_keeps_each_commit_and_waits_for_a_live_graph_writer() {
    use super::journal::{CRASH_POINT, CrashPoint};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([7; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let fixture = stored_fixture();
    let mut checkpoint = fixture.checkpoint.clone();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal
        .bind(GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: fixture.execution.bases,
            directory: inputs.checkout,
            document: fixture.execution.document,
        })
        .unwrap();

    journal.save(&checkpoint).unwrap();
    checkpoint.nodes[0].advance_note = Some("second committed checkpoint".into());
    journal.save(&checkpoint).unwrap();
    checkpoint.nodes[0].advance_note = Some("third committed checkpoint".into());
    CRASH_POINT.with(|point| point.set(Some(CrashPoint::TerminalCheckpoint)));
    assert!(catch_unwind(AssertUnwindSafe(|| journal.save(&checkpoint))).is_err());

    let marker = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("observation-pending/g-test.pending");
    assert!(
        marker.is_file(),
        "the durable marker survives a post-publication crash"
    );
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        0,
        "tick does not clear a marker while the writer still holds the graph lock"
    );
    assert!(marker.is_file());
    drop(journal);

    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        3
    );
    assert!(!marker.exists());
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        0
    );

    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(&root, &request).unwrap();
    let observations = store.observations(project, 0, 100, &request).unwrap();
    assert_eq!(observations.items.len(), 3);
    assert_ne!(
        observations.items[0].detail["publication_digest"],
        observations.items[1].detail["publication_digest"]
    );
    assert_ne!(
        observations.items[1].detail["publication_digest"],
        observations.items[2].detail["publication_digest"]
    );
}

#[test]
fn prepublication_crash_indexes_only_the_old_commit_then_retry_once() {
    use super::journal::{CRASH_POINT, CrashPoint};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([17; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let fixture = stored_fixture();
    let mut checkpoint = fixture.checkpoint.clone();
    checkpoint.nodes[0].state = NodeState::Running;
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&checkpoint).unwrap();
    drop(journal);

    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        1
    );
    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(&root, &request).unwrap();
    assert_eq!(
        store
            .observations(project, 0, 100, &request)
            .unwrap()
            .items
            .len(),
        1
    );

    checkpoint.nodes[0].advance_note = Some("candidate before checkpoint publication".into());
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    CRASH_POINT.with(|point| point.set(Some(CrashPoint::PendingMarker)));
    assert!(catch_unwind(AssertUnwindSafe(|| journal.save(&checkpoint))).is_err());
    drop(journal);

    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        0
    );
    assert_eq!(
        store
            .observations(project, 0, 100, &request)
            .unwrap()
            .items
            .len(),
        1
    );

    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&checkpoint).unwrap();
    drop(journal);
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        1
    );
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        0
    );
    let observations = store.observations(project, 0, 100, &request).unwrap();
    assert_eq!(observations.items.len(), 2);
    assert_ne!(
        observations.items[0].detail["digest"],
        observations.items[1].detail["digest"]
    );
    assert_ne!(
        observations.items[0].detail["publication_digest"],
        observations.items[1].detail["publication_digest"]
    );
}

#[test]
fn read_upgraded_legacy_checkpoint_can_retry_its_first_linked_publication() {
    use super::journal::{CRASH_POINT, CrashPoint};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([20; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture = stored_fixture();
    let mut checkpoint = fixture.checkpoint.clone();
    checkpoint.nodes[0].state = NodeState::Pending;
    checkpoint.nodes[0].attempts.clear();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&checkpoint).unwrap();
    let directory = journal.directory.current_path().unwrap();
    drop(journal);

    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(&root, &request).unwrap();
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        1
    );

    let checkpoint_path = directory.join("graph-g-test.json");
    fixture.checkpoint = checkpoint.clone();
    let mut legacy: serde_json::Value = serde_json::to_value(&fixture).unwrap();
    legacy["schema_version"] = 4.into();
    legacy["checkpoint"]["asks"] = serde_json::json!([{"ask_id":"old-ask"}]);
    legacy["checkpoint"]["ask_actor"] = "chair".into();
    legacy["checkpoint"]["pause_asks"] = 1.into();
    legacy["checkpoint"]["nodes"][0]["owner_notified"] = true.into();
    legacy["digest"] = CanonicalV1::record_digest(
        "fabric-graph-checkpoint",
        2,
        &(&legacy["checkpoint"], &legacy["execution"]),
    )
    .unwrap()
    .to_string()
    .into();
    let legacy_checkpoint = legacy["checkpoint"].clone();
    let legacy_event_digest =
        CanonicalV1::record_digest("fabric-graph-event", 1, &legacy_checkpoint)
            .unwrap()
            .to_string();
    let checkpoint_path_events = directory.join(super::journal::events::name("g-test"));
    let mut events: Vec<serde_json::Value> = std::fs::read_to_string(&checkpoint_path_events)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let legacy_event = events
        .iter_mut()
        .rev()
        .find(|event| event["details"]["publication_digest"].is_string())
        .unwrap();
    legacy_event["digest"] = legacy_event_digest.into();
    let details = legacy_event["details"].as_object_mut().unwrap();
    for field in [
        "publication_digest",
        "previous_publication_digest",
        "previous_checkpoint_digest",
        "publication_link_digest",
    ] {
        details.remove(field);
    }
    std::fs::write(
        &checkpoint_path_events,
        events
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    std::fs::write(
        &checkpoint_path,
        CanonicalV1::bytes(&legacy).unwrap().as_bytes(),
    )
    .unwrap();
    let cutover = super::journal::migrate_store(root.as_path()).unwrap();
    assert_eq!(cutover.changed.len(), 1, "{cutover:?}");

    checkpoint.nodes[0].advance_note = Some("first linked revision".into());
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    CRASH_POINT.with(|point| point.set(Some(CrashPoint::PendingMarker)));
    assert!(catch_unwind(AssertUnwindSafe(|| journal.save(&checkpoint))).is_err());
    drop(journal);
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        0
    );
    assert_eq!(
        store
            .observations(project, 0, 100, &request)
            .unwrap()
            .items
            .len(),
        1
    );

    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&checkpoint).unwrap();
    drop(journal);
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        1
    );
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        0
    );
    let observations = store.observations(project, 0, 100, &request).unwrap();
    assert_eq!(observations.items.len(), 2);
    assert_ne!(
        observations.items[0].detail["publication_digest"],
        observations.items[1].detail["publication_digest"]
    );
}

#[test]
fn damaged_publication_link_keeps_marker_and_does_not_silently_skip_commits() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([18; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let fixture = stored_fixture();
    let mut checkpoint = fixture.checkpoint.clone();
    checkpoint.nodes[0].state = NodeState::Running;
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&checkpoint).unwrap();
    checkpoint.nodes[0].advance_note = Some("second commit".into());
    journal.save(&checkpoint).unwrap();
    let events_path = journal
        .directory
        .current_path()
        .unwrap()
        .join(super::journal::events::name("g-test"));
    drop(journal);

    let original_events = std::fs::read_to_string(&events_path).unwrap();
    let mut records: Vec<serde_json::Value> = original_events
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let current = records
        .iter_mut()
        .rev()
        .find(|record| record["details"]["publication_digest"].is_string())
        .unwrap();
    current["details"]["previous_publication_digest"] = "sha256:tampered".into();
    let mut damaged = records
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    damaged.push('\n');
    std::fs::write(&events_path, damaged).unwrap();

    assert!(FileJournal::index_pending_observations(&root, project).is_err());
    let marker = events_path
        .parent()
        .unwrap()
        .join("observation-pending/g-test.pending");
    assert!(
        marker.is_file(),
        "a broken committed chain keeps durable work pending"
    );
    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(&root, &request).unwrap();
    assert!(
        store
            .observations(project, 0, 100, &request)
            .unwrap()
            .items
            .is_empty()
    );

    let mut records: Vec<serde_json::Value> = original_events
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let current = records
        .iter_mut()
        .rev()
        .find(|record| record["details"]["publication_digest"].is_string())
        .unwrap();
    let event_digest = current["digest"].as_str().unwrap().to_owned();
    let details = &current["details"];
    let publication_digest = details["publication_digest"].as_str().unwrap().to_owned();
    let previous_checkpoint_digest = details["previous_checkpoint_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    let missing_predecessor = "sha256:missing";
    let link_digest = CanonicalV1::record_digest(
        "fabric-graph-publication-link",
        1,
        &(
            event_digest.as_str(),
            publication_digest.as_str(),
            Some(missing_predecessor),
            Some(previous_checkpoint_digest.as_str()),
        ),
    )
    .unwrap()
    .to_string();
    current["details"]["previous_publication_digest"] = missing_predecessor.into();
    current["details"]["publication_link_digest"] = link_digest.into();
    let damaged = records
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&events_path, damaged).unwrap();
    assert!(FileJournal::index_pending_observations(&root, project).is_err());
    assert!(
        marker.is_file(),
        "an absent linked predecessor remains dirty"
    );
    assert!(
        store
            .observations(project, 0, 100, &request)
            .unwrap()
            .items
            .is_empty()
    );
}

#[test]
fn corrupt_checkpoint_warns_once_keeps_its_marker_and_allows_changed_bytes_to_retry() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([19; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let fixture = stored_fixture();
    let mut checkpoint = fixture.checkpoint.clone();
    checkpoint.nodes[0].state = NodeState::Running;
    for graph_id in ["a-bad", "z-good"] {
        let mut execution = fixture.execution.clone();
        execution.document.graph_id = graph_id.to_owned();
        let mut graph_checkpoint = checkpoint.clone();
        graph_checkpoint.graph_id = graph_id.to_owned();
        graph_checkpoint.plan_digest = fixture_plan_digest(&execution.document);
        let mut journal =
            FileJournal::open(&root, project, graph_id, budget, &cancel, &clock).unwrap();
        journal.bind(execution).unwrap();
        journal.save(&graph_checkpoint).unwrap();
    }
    let graph_directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    let bad_checkpoint = graph_directory.join("graph-a-bad.json");
    let valid_bytes = std::fs::read(&bad_checkpoint).unwrap();
    std::fs::write(&bad_checkpoint, b"not a checkpoint").unwrap();

    assert!(FileJournal::index_pending_observations(&root, project).is_err());
    let bad_marker = graph_directory.join("observation-pending/a-bad.pending");
    assert!(
        bad_marker.is_file(),
        "the unreadable graph keeps its marker"
    );
    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(&root, &request).unwrap();
    assert_eq!(
        store
            .observations(project, 0, 100, &request)
            .unwrap()
            .items
            .len(),
        1
    );

    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        0
    );
    assert!(
        bad_marker.is_file(),
        "the same corrupt bytes are not re-reported or cleared"
    );
    std::fs::write(&bad_checkpoint, valid_bytes).unwrap();
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        1
    );
    assert!(!bad_marker.exists());
    assert_eq!(
        FileJournal::index_pending_observations(&root, project).unwrap(),
        0
    );
    assert_eq!(
        store
            .observations(project, 0, 100, &request)
            .unwrap()
            .items
            .len(),
        2
    );
}

#[test]
fn a_repeated_identical_save_publishes_nothing_and_a_real_change_does() {
    use std::os::unix::fs::MetadataExt;
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    let directory = journal.directory.current_path().unwrap();
    let marker = directory.join("pending").join("g-test.pending");
    let published = [
        directory.join(journal.checkpoint_name()),
        directory.join("graph-g-test.reserved"),
        directory.join(super::journal::events::name("g-test")),
    ];
    // Identity, modification time and bytes: a rewrite changes at least one.
    let stamp = || {
        published
            .iter()
            .map(|path| {
                let metadata = std::fs::metadata(path).unwrap();
                (
                    metadata.ino(),
                    metadata.mtime(),
                    metadata.mtime_nsec(),
                    std::fs::read(path).unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let before = stamp();
    assert!(marker.is_file(), "a running graph is pending");

    for _ in 0..3 {
        super::journal::CHECKPOINT_DECODES.with(|count| count.set(0));
        journal.save(&fixture.checkpoint).unwrap();
        assert_eq!(
            super::journal::CHECKPOINT_DECODES.with(|count| count.get()),
            2,
            "one validation decode and one load of the stored checkpoint"
        );
        assert!(
            stamp() == before,
            "an unchanged save rewrote a published file"
        );
    }

    // An interrupted publication converges: a lost marker is restored.
    std::fs::remove_file(&marker).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    assert!(marker.is_file());
    assert!(stamp() == before);

    // A real change still publishes the checkpoint and its event.
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    journal.save(&fixture.checkpoint).unwrap();
    let after = stamp();
    assert_ne!(after[0].3, before[0].3, "the checkpoint was not rewritten");
    assert!(
        after[2].3.len() > before[2].3.len(),
        "no event was appended"
    );
    assert!(!marker.exists(), "a settled graph is not pending");

    // A stale marker beside an unchanged settled checkpoint is removed.
    let settled = stamp();
    std::fs::write(&marker, b"1").unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    assert!(!marker.exists());
    assert!(stamp() == settled);
}

#[test]
fn interrupted_peer_origin_publication_never_reuses_the_launch_name() {
    use super::journal::{CRASH_POINT, CrashPoint};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let origin = provenant_records::WorkKey::new(project, "origin", "writer", 1).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    fixture.execution.document.peer_origin_work_key = Some(origin.clone());
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    CRASH_POINT.with(|point| point.set(Some(CrashPoint::PeerOrigin)));
    assert!(catch_unwind(AssertUnwindSafe(|| journal.save(&fixture.checkpoint))).is_err());
    drop(journal);
    assert_eq!(
        FileJournal::peer_origin(&root, project, "g-test").unwrap(),
        Some(origin)
    );
    assert!(
        FileJournal::reserved_graph_ids(&root, project)
            .unwrap()
            .iter()
            .any(|id| id == "g-test")
    );
    fixture.execution.document.nodes[0].prompt = "changed input".into();
    let mut retry = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    assert_eq!(
        retry.bind(fixture.execution).unwrap_err().code(),
        "name_reserved"
    );
}

#[test]
fn terminal_checkpoint_with_superseded_header_is_retired() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    drop(FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap());
    let path = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");
    let mut stored = stored_fixture();
    stored.schema_version = 1;
    std::fs::write(&path, CanonicalV1::bytes(&stored).unwrap().as_bytes()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        FileJournal::read_status_checkpoint(&root, project, "g-test")
            .unwrap_err()
            .is_unreadable()
    );
    assert!(
        FileJournal::retire_unreadable(
            &root,
            project,
            "g-test",
            budget,
            &cancel,
            &clock,
            |checkpoint| {
                assert!(checkpoint.is_none());
                Ok(())
            }
        )
        .unwrap()
    );
    assert!(!path.exists());
    assert!(
        !root
            .as_path()
            .join("fabric/graphs")
            .join(project.to_string())
            .join("retired")
            .exists(),
        "retiring an unreadable record deletes it instead of archiving"
    );
}

#[test]
fn interrupted_terminal_collection_resumes_derived_cleanup() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let fixture: StoredCheckpoint = stored_fixture();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);

    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    let prompt_blobs = || {
        std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("graph-g-test.prompt-"))
            })
            .count()
    };
    assert!(prompt_blobs() > 0);
    FileJournal::set_advance_note(&root, project, "g-test", Some("interrupted cleanup")).unwrap();
    let pending = directory.join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    std::fs::write(pending.join("g-test.pending"), b"1").unwrap();
    std::fs::remove_file(directory.join("graph-g-test.json")).unwrap();

    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        1
    );
    assert_eq!(prompt_blobs(), 0);
    assert!(!directory.join("graph-g-test.advance-error").exists());
    assert!(!pending.join("g-test.pending").exists());
    assert!(directory.join("graph-g-test.reserved").exists());
    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
}

#[test]
fn orphan_prompt_cleanup_resumes_from_the_saved_directory_cookie() {
    use std::cell::Cell;

    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let fixture: StoredCheckpoint = stored_fixture();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);

    let directory = graph_directory(&root, project).unwrap();
    let mut prompts = serde_json::json!({
        "nodes": (0..128)
            .map(|index| serde_json::json!({"prompt": format!("orphan prompt {index}")}))
            .collect::<Vec<_>>()
    });
    prompt_store::externalise(&directory, "g-test", &mut prompts).unwrap();
    directory.unlink(OsStr::new("graph-g-test.json")).unwrap();
    std::fs::write(
        directory
            .current_path()
            .unwrap()
            .join("graph-g-test.advance-error"),
        b"stale",
    )
    .unwrap();
    let metadata = directory.metadata().unwrap();
    let detail = format!(
        "graph-collection-v1|orphans|-|0|0|0|0|{}|{}|{}|0|0|0",
        metadata.device, metadata.inode, metadata.modified_ns
    );
    let candidate_root = directory.anchored_path();
    let entries = directory.entries().unwrap().count();
    let checks = Cell::new(0usize);
    let keep_going = || {
        let count = checks.get() + 1;
        checks.set(count);
        count <= entries + 1
    };
    let first = FileJournal::collect_terminal(
        &root,
        project,
        i128::MAX,
        &provenant_core::SweepControl {
            start_at: Some(&candidate_root),
            detail: Some(&detail),
            cancel: cancel.clone(),
            keep_going: Some(&keep_going),
        },
        &clock,
    )
    .unwrap();
    assert!(first.interrupted_at.is_some());
    let candidate = first.interrupted_at.unwrap();
    let continuation = first.continuation.unwrap();
    assert!(continuation.contains("|orphan-prompts|"), "{continuation}");

    let resumed = FileJournal::collect_terminal(
        &root,
        project,
        i128::MAX,
        &provenant_core::SweepControl {
            start_at: Some(&candidate),
            detail: Some(&continuation),
            cancel: CancelToken::new(),
            ..Default::default()
        },
        &clock,
    )
    .unwrap();
    assert!(resumed.interrupted_at.is_none());
    let remaining_prompts = directory
        .entries()
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.to_string_lossy().contains(".prompt-"))
        .count();
    assert_eq!(remaining_prompts, 0);
    assert!(
        !directory
            .current_path()
            .unwrap()
            .join("graph-g-test.advance-error")
            .exists()
    );
    assert!(
        directory
            .current_path()
            .unwrap()
            .join("graph-g-test.reserved")
            .exists()
    );
}

#[test]
fn interrupted_marker_and_sentinel_publications_converge() {
    use super::journal::{CRASH_POINT, CrashPoint};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    assert!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .is_empty()
    );
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    CRASH_POINT.with(|point| point.set(Some(CrashPoint::PendingMarker)));
    assert!(catch_unwind(AssertUnwindSafe(|| journal.save(&fixture.checkpoint))).is_err());
    drop(journal);
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["g-test"]
    );
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.clear_stale_pending().unwrap();
    assert!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .is_empty()
    );
    journal.save(&fixture.checkpoint).unwrap();
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    CRASH_POINT.with(|point| point.set(Some(CrashPoint::TerminalCheckpoint)));
    assert!(catch_unwind(AssertUnwindSafe(|| journal.save(&fixture.checkpoint))).is_err());
    drop(journal);
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["g-test"]
    );
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.clear_stale_pending().unwrap();
    assert!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .is_empty()
    );
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    let sentinel = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("pending/complete");
    for stage in [CrashPoint::SentinelBefore, CrashPoint::SentinelAfter] {
        std::fs::remove_file(&sentinel).unwrap();
        CRASH_POINT.with(|point| point.set(Some(stage)));
        assert!(
            catch_unwind(AssertUnwindSafe(|| FileJournal::pending_graph_ids(
                &root, project
            )))
            .is_err()
        );
        assert_eq!(
            FileJournal::pending_graph_ids(&root, project).unwrap(),
            ["g-test"]
        );
    }
}

#[test]
fn manual_resume_publishes_marker_before_reopened_checkpoint() {
    use super::journal::{CRASH_POINT, CrashPoint};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version":1,"graph_id":"resume-test","nodes":[{"id":"one","prompt":"work",
            "access":"read_only","route":{"adapter":"fixture","model":"fixture/model"}}]
    }))
    .unwrap();
    let mut journal =
        FileJournal::open(&root, project, "resume-test", budget, &cancel, &clock).unwrap();
    journal
        .bind(GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: None,
            directory: inputs.checkout.clone(),
            document: document.clone(),
        })
        .unwrap();
    let mut owner = Owner;
    let mut run = advance_with_budget(
        &document,
        &mut owner,
        &mut journal,
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
    run.checkpoint.cancelled = true;
    run.checkpoint.nodes[0].state = NodeState::Pending;
    run.checkpoint.nodes[0].attempts.clear();
    journal.save(&run.checkpoint).unwrap();
    let stopped = advance_with_budget(
        &document,
        &mut owner,
        &mut journal,
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
    assert_eq!(stopped.checkpoint.nodes[0].state, NodeState::Skipped);
    assert!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .is_empty()
    );
    CRASH_POINT.with(|point| point.set(Some(CrashPoint::PendingMarker)));
    let interrupted = catch_unwind(AssertUnwindSafe(|| {
        resume(&document, &mut owner, &mut journal)
    }));
    assert!(interrupted.is_err(), "{interrupted:?}");
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["resume-test"]
    );
    assert!(
        FileJournal::read_checkpoint(&root, project, "resume-test")
            .unwrap()
            .unwrap()
            .cancelled
    );
    let reopened = resume(&document, &mut owner, &mut journal).unwrap();
    assert_eq!(reopened.checkpoint.nodes[0].state, NodeState::Running);
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["resume-test"]
    );
}

#[test]
fn a_pending_graph_publishes_marker_before_pending_checkpoint() {
    use super::journal::{CRASH_POINT, CrashPoint};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    assert!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .is_empty()
    );
    // A node still in flight makes the graph pending.
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    CRASH_POINT.with(|point| point.set(Some(CrashPoint::PendingMarker)));
    assert!(catch_unwind(AssertUnwindSafe(|| journal.save(&fixture.checkpoint))).is_err());
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["g-test"]
    );
    // The marker was published, but the checkpoint it announces was not.
    assert_eq!(
        FileJournal::read_checkpoint(&root, project, "g-test")
            .unwrap()
            .unwrap()
            .nodes[0]
            .state,
        NodeState::Succeeded
    );
    journal.save(&fixture.checkpoint).unwrap();
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["g-test"]
    );
    assert!(
        FileJournal::pending_execution(&root, project, "g-test")
            .unwrap()
            .is_some()
    );
    // Settling the node retires the marker.
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    journal.save(&fixture.checkpoint).unwrap();
    assert!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .is_empty()
    );
}

fn checkpoint_scale_fixture(
    completed: usize,
    pending: usize,
) -> (tempfile::TempDir, StateRoot, ProjectId) {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    drop(FileJournal::open(&root, project, "initial", budget, &cancel, &clock).unwrap());
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    let mut stored: StoredCheckpoint = stored_fixture();
    for number in 0..completed + pending {
        let id = format!("graph-{number:04}");
        stored.checkpoint.graph_id = id.clone();
        stored.execution.document.graph_id = id.clone();
        stored.checkpoint.plan_digest = fixture_plan_digest(&stored.execution.document);
        stored.checkpoint.nodes[0].state = if number < completed {
            NodeState::Succeeded
        } else {
            NodeState::Running
        };
        stored.digest = checkpoint_digest(&stored.checkpoint, &stored.execution)
            .unwrap()
            .to_string();
        let bytes = CanonicalV1::bytes(&stored).unwrap();
        std::fs::write(directory.join(format!("graph-{id}.json")), bytes.as_bytes()).unwrap();
    }
    (temp, root, project)
}

#[test]
fn pending_index_reads_only_pending_checkpoints_after_rebuild() {
    let (_temp, root, project) = checkpoint_scale_fixture(12, 3);
    let ids = FileJournal::pending_graph_ids(&root, project).unwrap();
    assert_eq!(ids.len(), 3);
    assert_eq!(
        ids,
        (12..15)
            .map(|number| format!("graph-{number:04}"))
            .collect::<Vec<_>>()
    );
    super::journal::CHECKPOINT_READS.with(|reads| reads.set(0));
    let ids = FileJournal::pending_graph_ids(&root, project).unwrap();
    for id in ids {
        assert!(
            FileJournal::read_checkpoint_for_tick(&root, project, &id)
                .unwrap()
                .is_some()
        );
    }
    assert_eq!(
        super::journal::CHECKPOINT_READS.with(|reads| reads.get()),
        3
    );
}

#[test]
fn name_probes_agree_with_the_directory_listing() {
    let (_temp, root, project) = checkpoint_scale_fixture(0, 1);
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    // Each kind of entry that reserves a name, in runs that end either side of
    // the doubling steps, plus a name outside its run.
    let write = |name: String| std::fs::write(directory.join(name), b"").unwrap();
    for length in 1..=9_u64 {
        for k in 2..2 + length {
            write(match k % 3 {
                0 => format!("graph-run{length}-{k}.json"),
                1 => format!("graph-run{length}-{k}.reserved"),
                _ => format!("run{length}-{k}.events.jsonl"),
            });
        }
        write(format!("graph-run{length}-{}.reserved", length + 400));
        write(format!("graph-run{length}-{}.lock", length + 2));
    }
    let listed = FileJournal::reserved_graph_ids(&root, project).unwrap();
    assert!(listed.is_sorted());
    for length in 1..=9_u64 {
        assert_eq!(
            FileJournal::last_graph_suffix(&root, project, &format!("run{length}"), 2).unwrap(),
            Some(length + 1)
        );
        for k in 1..length + 4 {
            let id = format!("run{length}-{k}");
            assert_eq!(
                FileJournal::graph_id_reserved(&root, project, &id).unwrap(),
                listed.contains(&id),
                "{id}"
            );
        }
    }
    assert_eq!(
        FileJournal::last_graph_suffix(&root, project, "absent", 2).unwrap(),
        None
    );
    // Names taken at every doubling step are not a run: only 2 and 3 are.
    for k in (0..64).map(|bit| (1_u64 << bit) + 1).chain([u64::MAX]) {
        write(format!("graph-steps-{k}.reserved"));
    }
    assert_eq!(
        FileJournal::last_graph_suffix(&root, project, "steps", 2).unwrap(),
        Some(3)
    );
}

#[test]
#[ignore = "manual checkpoint read timing"]
#[allow(
    clippy::print_stderr,
    reason = "this ignored test prints its own timing report"
)]
fn checkpoint_read_timing_at_scale() {
    let (_temp, root, project) = checkpoint_scale_fixture(5000, 20);
    // Build the markers before timing the steady-state pending path.
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .len(),
        20
    );

    let clock = SystemClock::new();
    let started = clock.mono_now();
    let all = FileJournal::graph_ids(&root, project).unwrap();
    assert_eq!(all.len(), 5020);
    for id in &all {
        assert!(
            FileJournal::read_checkpoint_for_tick(&root, project, id)
                .unwrap()
                .is_some()
        );
    }
    let all_elapsed = clock
        .mono_now()
        .as_micros()
        .saturating_sub(started.as_micros());

    let started = clock.mono_now();
    let pending = FileJournal::pending_graph_ids(&root, project).unwrap();
    assert_eq!(pending.len(), 20);
    for id in &pending {
        assert!(
            FileJournal::read_checkpoint_for_tick(&root, project, id)
                .unwrap()
                .is_some()
        );
    }
    let pending_elapsed = clock
        .mono_now()
        .as_micros()
        .saturating_sub(started.as_micros());
    eprintln!("checkpoint reads: all 5020: {all_elapsed} us; pending 20: {pending_elapsed} us");
}

#[test]
fn checkpoint_collection_keeps_pending_graphs_and_reserves_collected_names() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    journal.save(&fixture.checkpoint).unwrap();
    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    // Bind the delivery document to its own journal: a resumed journal keeps
    // the original execution rather than accepting a replacement document.
    let mut delivery = fixture.execution.clone();
    delivery.document.graph_id = "g-delivery".into();
    delivery.document.delivery = Some(provenant_records::run::DeliveryMode::Pr);
    delivery.document.integration_branch = Some("main".into());
    delivery.bases = GraphBaseBinding::new(
        None,
        Some(provenant_core::GitOid::parse(&"a".repeat(40)).unwrap()),
    );
    let mut delivery_checkpoint = fixture.checkpoint.clone();
    delivery_checkpoint.plan_digest = fixture_plan_digest(&delivery.document);
    delivery_checkpoint.bases = delivery.bases;
    delivery_checkpoint.delivery_required = true;
    delivery_checkpoint.graph_id = "g-delivery".into();
    let mut journal =
        FileJournal::open(&root, project, "g-delivery", budget, &cancel, &clock).unwrap();
    journal.bind(delivery).unwrap();
    journal.save(&delivery_checkpoint).unwrap();
    drop(journal);
    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    let mut journal =
        FileJournal::open(&root, project, "g-delivery", budget, &cancel, &clock).unwrap();
    delivery_checkpoint.delivered = true;
    journal.save(&delivery_checkpoint).unwrap();
    drop(journal);
    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        1
    );
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    let events = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("g-test.events.jsonl");
    assert!(events.exists(), "the saved graph has an event log");
    assert_eq!(
        collect_terminal(&root, project, 0, &cancel, &clock).unwrap(),
        0
    );
    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        1
    );
    assert!(
        FileJournal::read_checkpoint(&root, project, "g-test")
            .unwrap()
            .is_none()
    );
    assert!(
        !events.exists(),
        "the event log is collected with the graph"
    );
    assert!(
        !root
            .as_path()
            .join("fabric/graphs")
            .join(project.to_string())
            .join("graph-g-test.lock")
            .exists()
    );
    let reserved = FileJournal::reserved_graph_ids(&root, project).unwrap();
    assert!(reserved.iter().any(|id| id == "g-test"));
    assert!(matches!(
        crate::graph::template::decide_graph_name("g-test", "changed", true, &reserved, |_| None),
        Ok(crate::graph::template::NameDecision::Create { id, .. }) if id == "g-test-2"
    ));
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    assert_eq!(
        journal.bind(fixture.execution.clone()).unwrap_err().code(),
        "name_reserved"
    );
}

#[test]
fn terminal_collection_indexes_pending_checkpoint_before_removing_its_source() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([9; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let fixture = stored_fixture();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);

    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        1
    );
    assert!(
        FileJournal::read_checkpoint(&root, project, "g-test")
            .unwrap()
            .is_none()
    );

    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(&root, &request).unwrap();
    let observations = store.observations(project, 0, 100, &request).unwrap();
    assert_eq!(observations.items.len(), 1);
    assert_eq!(observations.items[0].detail["graph"], "g-test");
}

#[test]
fn checkpoint_collection_deletes_an_old_unreadable_graph_and_its_derived_files() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let checkpoint = directory.join("graph-g-bad.json");
    std::fs::write(&checkpoint, b"not a checkpoint").unwrap();
    std::fs::set_permissions(&checkpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    // A write before the head existed: retention may delete it.
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    std::fs::File::options()
        .write(true)
        .open(&checkpoint)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
    let prompt = directory.join(format!("graph-g-bad.prompt-{}", "a".repeat(64)));
    std::fs::write(&prompt, b"prompt").unwrap();
    let events = directory.join("g-bad.events.jsonl");
    std::fs::write(&events, b"event\n").unwrap();
    std::fs::write(directory.join("graph-g-bad.unreadable"), b"quarantined").unwrap();
    std::fs::write(directory.join("graph-g-bad.reserved"), b"1").unwrap();

    let now_ns = i128::from(clock.wall_now().unwrap().as_micros()) * 1_000;
    let removed = collect_terminal(&root, project, now_ns, &cancel, &clock).unwrap();
    assert!(removed > 0, "the unreadable graph is collected");
    assert!(!checkpoint.exists());
    assert!(!prompt.exists());
    assert!(!events.exists());
    assert!(!directory.join("graph-g-bad.unreadable").exists());
    assert!(!directory.join("graph-g-bad.lock").exists());
    assert!(
        directory.join("graph-g-bad.reserved").exists(),
        "the name reservation survives collection"
    );
}

#[test]
fn checkpoint_collection_keeps_an_old_unreadable_graph_named_by_a_live_attempt() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let checkpoint = directory.join("graph-g-live.json");
    std::fs::write(&checkpoint, b"not a checkpoint").unwrap();
    std::fs::set_permissions(&checkpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    std::fs::File::options()
        .write(true)
        .open(&checkpoint)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
    let prompt = directory.join(format!("graph-g-live.prompt-{}", "a".repeat(64)));
    let events = directory.join("g-live.events.jsonl");
    let unreadable = directory.join("graph-g-live.unreadable");
    std::fs::write(&prompt, b"prompt").unwrap();
    std::fs::write(&events, b"event\n").unwrap();
    std::fs::write(&unreadable, b"quarantined").unwrap();
    std::fs::write(directory.join("graph-g-live.reserved"), b"1").unwrap();
    seed_live_run_attempt(&root, project, "g-live", &clock, &cancel);

    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    assert!(
        checkpoint.exists(),
        "a live attempt keeps its graph checkpoint"
    );
    assert!(
        prompt.exists(),
        "prompt data remains with its referenced graph"
    );
    assert!(
        events.exists(),
        "event data remains with its referenced graph"
    );
    assert!(
        unreadable.exists(),
        "the unreadable marker remains with its graph"
    );
}

#[test]
fn checkpoint_collection_refuses_live_attempt_with_mismatched_graph_index() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let checkpoint = directory.join("graph-g-live.json");
    std::fs::write(&checkpoint, b"not a checkpoint").unwrap();
    std::fs::set_permissions(&checkpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    std::fs::File::options()
        .write(true)
        .open(&checkpoint)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
    let prompt = directory.join(format!("graph-g-live.prompt-{}", "a".repeat(64)));
    std::fs::write(&prompt, b"prompt").unwrap();
    std::fs::write(directory.join("graph-g-live.reserved"), b"1").unwrap();
    seed_live_run_attempt_with_index_graph(
        &root,
        project,
        "g-live",
        "g-indexed-elsewhere",
        &clock,
        &cancel,
    );

    let error = collect_terminal(&root, project, i128::MAX, &cancel, &clock)
        .expect_err("a mismatched live reference cannot prove collection safe");
    assert!(
        error.to_string().contains("attempt index identity"),
        "{error}"
    );
    assert!(checkpoint.exists(), "the graph checkpoint is retained");
    assert!(
        prompt.exists(),
        "prompt data remains with its referenced graph"
    );
    assert!(
        directory.join("graph-g-live.reserved").exists(),
        "the graph reservation is retained"
    );
}

#[test]
fn checkpoint_collection_refuses_custody_pending_mismatch_in_terminal_attempt() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let checkpoint = directory.join("graph-g-live.json");
    std::fs::write(&checkpoint, b"not a checkpoint").unwrap();
    std::fs::set_permissions(&checkpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    std::fs::File::options()
        .write(true)
        .open(&checkpoint)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
    let prompt = directory.join(format!("graph-g-live.prompt-{}", "a".repeat(64)));
    std::fs::write(&prompt, b"prompt").unwrap();
    std::fs::write(directory.join("graph-g-live.reserved"), b"1").unwrap();
    seed_terminal_pending_run_attempt_with_index_graph(
        &root,
        project,
        "g-live",
        "g-indexed-elsewhere",
        &clock,
        &cancel,
    );

    let error = collect_terminal(&root, project, i128::MAX, &cancel, &clock)
        .expect_err("a custody-pending attempt cannot be hidden by its graph index");
    assert!(
        error.to_string().contains("attempt index identity"),
        "{error}"
    );
    assert!(checkpoint.exists(), "the graph checkpoint is retained");
    assert!(
        prompt.exists(),
        "prompt data remains with its referenced graph"
    );
    assert!(
        directory.join("graph-g-live.reserved").exists(),
        "the graph reservation is retained"
    );
}

#[test]
fn checkpoint_collection_refuses_live_attempt_with_mismatched_project_index() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let checkpoint = directory.join("graph-g-live.json");
    std::fs::write(&checkpoint, b"not a checkpoint").unwrap();
    std::fs::set_permissions(&checkpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    std::fs::File::options()
        .write(true)
        .open(&checkpoint)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
    let prompt = directory.join(format!("graph-g-live.prompt-{}", "a".repeat(64)));
    std::fs::write(&prompt, b"prompt").unwrap();
    std::fs::write(directory.join("graph-g-live.reserved"), b"1").unwrap();
    seed_live_run_attempt(&root, project, "g-live", &clock, &cancel);
    let database = rusqlite::Connection::open(root.as_path().join("run.sqlite3")).unwrap();
    database
        .execute(
            "UPDATE attempts SET project=?1 WHERE id=?2",
            rusqlite::params![
                ProjectId::from_bytes([2; 16]).to_string(),
                provenant_core::AttemptId::from_bytes([0x11; 16]).to_string()
            ],
        )
        .unwrap();

    let error = collect_terminal(&root, project, i128::MAX, &cancel, &clock)
        .expect_err("a record naming this project cannot be hidden by the project index");
    assert!(
        error.to_string().contains("attempt index identity"),
        "{error}"
    );
    assert!(checkpoint.exists(), "the graph checkpoint is retained");
    assert!(
        prompt.exists(),
        "prompt data remains with its referenced graph"
    );
    assert!(
        directory.join("graph-g-live.reserved").exists(),
        "the graph reservation is retained"
    );
}

#[test]
fn checkpoint_collection_keeps_peer_origin_graph_without_release_proof() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let origin = provenant_records::WorkKey::new(project, "origin", "writer", 1).unwrap();
    let mut fixture = stored_fixture();
    fixture.execution.document.peer_origin_work_key = Some(origin.clone());
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);

    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    assert!(
        FileJournal::read_checkpoint(&root, project, "g-test")
            .unwrap()
            .is_some(),
        "an origin binding keeps readable peer graph files without a release receipt"
    );
    assert_eq!(
        FileJournal::peer_origin(&root, project, "g-test").unwrap(),
        Some(origin)
    );
}

#[test]
fn checkpoint_collection_keeps_unreadable_peer_graph_with_origin_binding() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let graph_id = "g-unreadable-peer";
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let checkpoint = directory.join(format!("graph-{graph_id}.json"));
    std::fs::write(&checkpoint, b"not a checkpoint").unwrap();
    std::fs::set_permissions(&checkpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    std::fs::File::options()
        .write(true)
        .open(&checkpoint)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
    let origin_sidecar = directory.join(format!("peer-origin-{graph_id}.json"));
    std::fs::write(&origin_sidecar, b"{}").unwrap();

    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    assert!(
        checkpoint.exists(),
        "the origin binding keeps unreadable peer files"
    );
    assert!(origin_sidecar.exists(), "the origin binding remains intact");
}

#[test]
fn checkpoint_collection_keeps_peer_orphan_artifacts_after_binding_sidecar_loss() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let graph_id = format!("peer-{}", "b".repeat(40));
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let events = directory.join(format!("{graph_id}.events.jsonl"));
    let reservation = directory.join(format!("graph-{graph_id}.reserved"));
    std::fs::write(&events, b"event\n").unwrap();
    std::fs::write(&reservation, b"1").unwrap();
    let retained_graph_id = "g-origin-orphan";
    let retained_events = directory.join(format!("{retained_graph_id}.events.jsonl"));
    let retained_reservation = directory.join(format!("graph-{retained_graph_id}.reserved"));
    let origin_sidecar = directory.join(format!("peer-origin-{retained_graph_id}.json"));
    std::fs::write(&retained_events, b"event\n").unwrap();
    std::fs::write(&retained_reservation, b"1").unwrap();
    std::fs::write(&origin_sidecar, b"{}").unwrap();

    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    assert!(events.exists(), "orphan cleanup keeps peer event data");
    assert!(reservation.exists(), "orphan cleanup keeps peer identity");
    assert!(
        retained_events.exists(),
        "orphan cleanup keeps origin-referenced event data"
    );
    assert!(retained_reservation.exists());
    assert!(origin_sidecar.exists());
}

#[test]
fn checkpoint_collection_keeps_archives_with_peer_origin_binding() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let archive = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("retired/archive-peer-origin");
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::write(archive.join("graph-g-peer-origin.json"), b"{}").unwrap();
    std::fs::write(archive.join("peer-origin-g-peer-origin.json"), b"{}").unwrap();
    let name_only = archive.parent().unwrap().join("archive-peer-name-only");
    std::fs::create_dir_all(&name_only).unwrap();
    std::fs::write(
        name_only.join(format!("graph-peer-{}.json", "c".repeat(40))),
        b"{}",
    )
    .unwrap();

    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    assert!(
        archive.exists(),
        "archive cleanup keeps a peer-origin binding"
    );
    assert!(archive.join("graph-g-peer-origin.json").exists());
    assert!(
        name_only.exists(),
        "the peer name keeps an archive after sidecar loss"
    );
}

#[test]
fn checkpoint_collection_keeps_orphan_artifacts_named_by_a_live_attempt() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let prompt = directory.join(format!("graph-g-live.prompt-{}", "a".repeat(64)));
    let events = directory.join("g-live.events.jsonl");
    std::fs::write(&prompt, b"prompt").unwrap();
    std::fs::write(&events, b"event\n").unwrap();
    std::fs::write(directory.join("graph-g-live.reserved"), b"1").unwrap();
    seed_live_run_attempt(&root, project, "g-live", &clock, &cancel);

    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    assert!(
        prompt.exists(),
        "orphan cleanup retains referenced prompt data"
    );
    assert!(
        events.exists(),
        "orphan cleanup retains referenced event data"
    );
}

#[test]
fn checkpoint_collection_refuses_when_the_run_store_cannot_prove_references() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let checkpoint = directory.join("graph-g-bad.json");
    std::fs::write(&checkpoint, b"not a checkpoint").unwrap();
    std::fs::create_dir_all(root.as_path()).unwrap();
    std::fs::set_permissions(root.as_path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let run_store = root.as_path().join("run.sqlite3");
    std::fs::write(&run_store, b"not a run store").unwrap();
    std::fs::set_permissions(&run_store, std::fs::Permissions::from_mode(0o600)).unwrap();

    assert!(collect_terminal(&root, project, i128::MAX, &cancel, &clock).is_err());
    assert!(
        checkpoint.exists(),
        "unknown custody keeps every graph file"
    );
}

#[test]
fn checkpoint_collection_deletes_old_unreferenced_archives_and_keeps_live_references() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    let retired = directory.join("retired");
    let old = retired.join("g-old-123");
    std::fs::create_dir_all(old.join("pending")).unwrap();
    std::fs::write(old.join("graph-g-old.json"), b"{}").unwrap();
    std::fs::write(old.join("pending/g-old.pending"), b"1").unwrap();
    let live = retired.join("g-live-456");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(live.join("graph-g-live.json"), b"not a checkpoint").unwrap();
    let fresh = retired.join("g-fresh-456");
    std::fs::create_dir_all(&fresh).unwrap();
    let epoch = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    std::fs::File::open(&old)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(epoch))
        .unwrap();
    std::fs::File::open(&live)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(epoch))
        .unwrap();
    seed_live_run_attempt(&root, project, "g-live", &clock, &cancel);

    let cutoff_ns = (i128::from(clock.wall_now().unwrap().as_micros()) - 86_400_000_000) * 1_000;
    assert_eq!(
        collect_terminal(&root, project, cutoff_ns, &cancel, &clock).unwrap(),
        1
    );
    assert!(!old.exists(), "an old unreferenced archive is deleted");
    assert!(live.exists(), "an archive named by a live attempt is kept");
    assert!(fresh.exists(), "an archive inside the age is kept");
}

#[test]
fn checkpoint_collection_removes_matching_scratch_documents() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    fixture.execution.directory = inputs.checkout.clone();
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    let scratch = fixture
        .execution
        .directory
        .join(".provenant/scratch/graphs");
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o755)).unwrap();
    let bytes = serde_json::to_vec(&fixture.execution.document).unwrap();
    let digest = CanonicalV1::file_digest(&bytes).to_string();
    let generated = scratch.join(format!("preset-{}.json", &digest[7..]));
    std::fs::write(&generated, &bytes).unwrap();
    std::fs::set_permissions(&generated, std::fs::Permissions::from_mode(0o600)).unwrap();
    let operator = scratch.join("operator.json");
    std::fs::write(&operator, &bytes).unwrap();
    let revised = scratch.join("revised.json");
    std::fs::write(&revised, b"operator updated this file").unwrap();
    let mut other = fixture.execution.document.clone();
    other.graph_id = "another".into();
    let other_bytes = serde_json::to_vec(&other).unwrap();
    let other_hash = CanonicalV1::file_digest(&other_bytes).to_string();
    let other_path = scratch.join(format!("preset-{}.json", &other_hash[7..]));
    std::fs::write(&other_path, other_bytes).unwrap();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        0
    );
    assert!(generated.exists());
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    assert_eq!(
        collect_terminal(&root, project, 0, &cancel, &clock).unwrap(),
        0
    );
    assert!(generated.exists());
    assert_eq!(
        collect_terminal(&root, project, i128::MAX, &cancel, &clock).unwrap(),
        1
    );
    assert!(!generated.exists());
    assert_eq!(
        std::fs::metadata(&scratch).unwrap().permissions().mode() & 0o077,
        0
    );
    assert!(!operator.exists());
    assert!(revised.exists());
    assert!(other_path.exists());
}

#[test]
fn rebuild_keeps_healthy_graph_pending_beside_oversized_checkpoint() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::remove_dir_all(directory.join("pending")).unwrap();
    std::fs::File::create(directory.join("graph-bad.json"))
        .unwrap()
        .set_len(MAX_CHECKPOINT_BYTES + 1)
        .unwrap();

    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["bad", "g-test"]
    );
    assert!(directory.join("pending/complete").is_file());
    let error = FileJournal::read_checkpoint_for_tick(&root, project, "bad").unwrap_err();
    assert_eq!(
        error.downcast_ref::<JournalError>().unwrap().code(),
        "too_large"
    );
    assert!(error.to_string().contains("bad"));
    assert!(
        FileJournal::read_checkpoint_for_tick(&root, project, "g-test")
            .unwrap()
            .is_some()
    );
}

#[test]
fn pending_markers_follow_saves_and_rebuild_after_loss() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    assert!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .is_empty()
    );
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    journal.save(&fixture.checkpoint).unwrap();
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["g-test"]
    );
    let markers = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("pending");
    std::fs::remove_dir_all(&markers).unwrap();
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["g-test"]
    );
    fixture.checkpoint.nodes[0].state = NodeState::Succeeded;
    journal.save(&fixture.checkpoint).unwrap();
    assert!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .is_empty()
    );
    // A crash after publishing a marker but before publishing pending state
    // leaves a harmless marker, which is cleared under the journal lock.
    std::fs::write(markers.join("g-test.pending"), b"1").unwrap();
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["g-test"]
    );
    journal.clear_stale_pending().unwrap();
    assert!(
        FileJournal::pending_graph_ids(&root, project)
            .unwrap()
            .is_empty()
    );
    drop(journal);
    std::fs::remove_file(markers.join("complete")).unwrap();
    std::fs::write(
        root.as_path()
            .join("fabric/graphs")
            .join(project.to_string())
            .join("graph-g-test.json"),
        b"invalid",
    )
    .unwrap();
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["g-test"]
    );
    // Reported once, then skipped until the bytes change.
    assert!(
        FileJournal::read_checkpoint_for_tick(&root, project, "g-test")
            .unwrap_err()
            .to_string()
            .contains("g-test")
    );
    assert!(
        FileJournal::read_checkpoint_for_tick(&root, project, "g-test")
            .unwrap()
            .is_none()
    );
}
impl AttemptOwner for Owner {
    type Error = Infallible;
    fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
        provenant_config::PortTable::builtin().worktree_layout
    }
    fn actor(&self) -> String {
        "fixture-actor".into()
    }
    fn observe_or_start(
        &mut self,
        _: &AttemptKey,
        _: NodeInput<'_>,
        _: &GraphRoute,
        _: AccessMode,
        _: Option<&str>,
        _: Replay<'_>,
    ) -> Result<AttemptObservation, Infallible> {
        Ok(AttemptObservation::Pending {
            attempt_ref: Some("fixture-attempt".into()),
        })
    }
}

struct PinnedOwner(GraphBaseBinding);

impl AttemptOwner for PinnedOwner {
    type Error = Infallible;

    fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
        provenant_config::PortTable::builtin().worktree_layout
    }

    fn actor(&self) -> String {
        "pinned-fixture-actor".into()
    }

    fn bound_graph_bases(
        &self,
    ) -> (
        Option<provenant_core::GitOid>,
        Option<provenant_core::GitOid>,
    ) {
        (self.0.review, self.0.integration)
    }

    fn observe_or_start(
        &mut self,
        _: &AttemptKey,
        _: NodeInput<'_>,
        _: &GraphRoute,
        _: AccessMode,
        _: Option<&str>,
        _: Replay<'_>,
    ) -> Result<AttemptObservation, Infallible> {
        Ok(AttemptObservation::Pending {
            attempt_ref: Some("fixture-attempt".into()),
        })
    }
}

#[test]
fn launched_route_fallback_history_is_readable() {
    let mut stored: StoredCheckpoint = stored_fixture();
    let node = &mut stored.checkpoint.nodes[0];
    node.attempts[0].launched = true;
    node.attempts[0].outcome = Some(GraphAttemptOutcome::UsageLimited);
    let mut next = node.attempts[0].clone();
    next.key.route_index = 1;
    next.key.attempt = 2;
    node.attempts.push(next);
    stored.digest = checkpoint_digest(&stored.checkpoint, &stored.execution)
        .unwrap()
        .to_string();
    let decoded = decode_checkpoint(&serde_json::to_vec(&stored).unwrap(), "g-test").unwrap();
    assert_eq!(decoded.checkpoint.nodes[0].attempts.len(), 2);
}
#[test]
fn delivery_retry_reopens_only_the_matching_failed_attempt() {
    for outcome in [
        GraphAttemptOutcome::OtherFailure,
        GraphAttemptOutcome::ReviewRequired,
    ] {
        assert_delivery_retry_reopens_matching_attempt(outcome);
    }
}

fn assert_delivery_retry_reopens_matching_attempt(outcome: GraphAttemptOutcome) {
    let temp = crate::test_support::tempdir().expect("state fixture");
    let base = std::fs::canonicalize(temp.path()).expect("absolute state");
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).expect("private state");
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).expect("state root");
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).expect("budget");
    let mut legacy: StoredCheckpoint = stored_fixture();
    let node = &mut legacy.checkpoint.nodes[0];
    node.state = NodeState::Failed;
    node.attempts[0].outcome = Some(outcome);
    {
        let mut journal =
            FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).expect("journal");
        journal.bind(legacy.execution).expect("bind execution");
        journal.save(&legacy.checkpoint).expect("failed delivery");
    }
    FileJournal::retry_delivered_attempt(
        &root,
        project,
        provenant_core::AttemptId::from_bytes([7; 16]),
        budget,
        &cancel,
        &clock,
    )
    .expect("unrelated pickup");
    assert_eq!(
        FileJournal::read_checkpoint(&root, project, "g-test")
            .expect("checkpoint")
            .expect("graph")
            .nodes[0]
            .state,
        NodeState::Failed
    );
    FileJournal::retry_delivered_attempt(
        &root,
        project,
        "22222222222222222222222222222222".parse().expect("attempt"),
        budget,
        &cancel,
        &clock,
    )
    .expect("successful pickup");
    let checkpoint = FileJournal::read_checkpoint(&root, project, "g-test")
        .expect("checkpoint")
        .expect("graph");
    assert_eq!(checkpoint.nodes[0].state, NodeState::Running);
    assert_eq!(
        checkpoint.nodes[0].attempts[0].state,
        AttemptState::Starting
    );
    assert_eq!(checkpoint.nodes[0].attempts[0].outcome, None);
    assert!(
        FileJournal::pending_execution(&root, project, "g-test")
            .expect("pending graph")
            .is_some()
    );
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).expect("pending marker"),
        ["g-test"]
    );
}
// Spec: docs/specs/state.md#graph-checkpoints-cover-persisted-text
#[test]
fn tick_reports_corrupt_checkpoints_once_until_bytes_change_or_retired() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    fixture.checkpoint.nodes[0].state = NodeState::Running;
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    let path = base
        .join("state/fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");
    let valid = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"{} ").unwrap();
    // The ordinary strict read still reproduces the same error.
    assert!(FileJournal::read_checkpoint(&root, project, "g-test").is_err());
    let first = FileJournal::read_checkpoint_for_tick(&root, project, "g-test").unwrap_err();
    assert!(first.to_string().contains("provenant stop -- g-test"));
    assert!(first.to_string().contains("decode"));
    // The same corrupt bytes are quarantined: later ticks skip them instead of
    // retrying the decode on every pass, independently of advance errors.
    let marker = path.with_file_name("graph-g-test.unreadable");
    assert!(
        FileJournal::read_checkpoint_for_tick(&root, project, "g-test")
            .unwrap()
            .is_none()
    );
    assert!(marker.is_file());
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().nth(1),
        Some("decode")
    );
    FileJournal::set_advance_note(&root, project, "g-test", Some("another error")).unwrap();
    FileJournal::set_advance_note(&root, project, "g-test", None).unwrap();
    assert!(
        FileJournal::read_checkpoint_for_tick(&root, project, "g-test")
            .unwrap()
            .is_none()
    );
    // Restoring valid bytes clears the quarantine.
    std::fs::write(&path, &valid).unwrap();
    assert!(
        FileJournal::read_checkpoint_for_tick(&root, project, "g-test")
            .unwrap()
            .is_some()
    );
    assert!(!marker.exists());
    // A digest-mismatched checkpoint is reported once with its typed reason.
    let mut bad_digest: serde_json::Value = serde_json::from_slice(&valid).unwrap();
    bad_digest["digest"] = "sha256:bad".into();
    bad_digest["checkpoint"]["nodes"][0]["state"] = "succeeded".into();
    bad_digest["checkpoint"]["cancelled"] = true.into();
    let bad_bytes = serde_json::to_vec(&bad_digest).unwrap();
    std::fs::write(&path, &bad_bytes).unwrap();
    std::fs::remove_dir_all(path.parent().unwrap().join("pending")).unwrap();
    assert_eq!(
        FileJournal::pending_graph_ids(&root, project).unwrap(),
        ["g-test"]
    );
    let status_error = FileJournal::read_status_snapshot(&root, project, "g-test").unwrap_err();
    assert_eq!(status_error.code(), "bad_digest");
    assert!(status_error.to_string().contains("g-test"));
    let error = FileJournal::read_checkpoint(&root, project, "g-test").unwrap_err();
    assert_eq!(error.code(), "bad_digest");
    assert!(error.to_string().contains("g-test"));
    let notice = FileJournal::read_checkpoint_for_tick(&root, project, "g-test").unwrap_err();
    assert!(notice.to_string().contains("bad_digest"));
    assert!(notice.to_string().contains("provenant stop -- g-test"));
    assert!(
        FileJournal::read_checkpoint_for_tick(&root, project, "g-test")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().nth(1),
        Some("bad_digest")
    );
    // Changed bytes are a new observation and are reported again.
    std::fs::write(&path, b"{} ").unwrap();
    assert!(FileJournal::read_checkpoint_for_tick(&root, project, "g-test").is_err());
}

// Spec: docs/specs/state.md#graph-checkpoints-cover-persisted-text
#[test]
fn tick_quarantines_a_disagreeing_expansion_pause_with_a_retire_step() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    // The shape from #4106: a refused expansion owns an InvalidPlanExpansion
    // pause, while a later structural pause took over the graph pause.
    fixture.checkpoint.nodes[0].expansion_pause = Some("fragment invalid".into());
    fixture.checkpoint.nodes[0].expansion_cause = Some(NodeDecisionCause::PlanExpansionPaused {
        active: true,
        fallback: false,
        structural_limit: None,
        fragment_error: None,
    });
    fixture
        .checkpoint
        .set_pause(PauseCause::StructuralLimit, "limits.nodes");
    assert!(!fixture.checkpoint.expansion_pause_owns_graph_pause());
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    let path = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");
    let first = FileJournal::read_checkpoint_for_tick(&root, project, "g-test").unwrap_err();
    assert!(
        first.to_string().contains("invalid_expansion_pause"),
        "{first}"
    );
    assert!(
        first.to_string().contains("provenant stop -- g-test"),
        "{first}"
    );
    let marker = path.with_file_name("graph-g-test.unreadable");
    assert!(marker.is_file());
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().nth(1),
        Some("invalid_expansion_pause")
    );
    // The same bytes are quarantined: the next tick skips them instead of
    // repeating the validation error forever.
    assert!(
        FileJournal::read_checkpoint_for_tick(&root, project, "g-test")
            .unwrap()
            .is_none()
    );
    // `provenant stop -- g-test` retires the quarantined record.
    assert!(
        FileJournal::retire_unreadable(&root, project, "g-test", budget, &cancel, &clock, |_| Ok(
            ()
        ))
        .unwrap()
    );
    assert!(!path.exists());
    assert!(!marker.exists());
}

#[test]
fn tick_reports_undecodable_undelivered_pr_with_skipped_node() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    fixture.execution.document.delivery = Some(provenant_records::run::DeliveryMode::Pr);
    fixture.execution.document.integration_branch = Some("main".into());
    fixture.execution.bases = GraphBaseBinding::new(
        None,
        Some(provenant_core::GitOid::parse(&"a".repeat(40)).unwrap()),
    );
    fixture.checkpoint.bases = fixture.execution.bases;
    fixture.checkpoint.delivery_required = true;
    fixture.checkpoint.plan_digest = fixture_plan_digest(&fixture.execution.document);
    fixture.checkpoint.nodes[0].state = NodeState::Skipped;
    fixture.checkpoint.delivered = false;
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);
    let path = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");
    let mut checkpoint: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    checkpoint["digest"] = "sha256:bad".into();
    std::fs::write(&path, serde_json::to_vec(&checkpoint).unwrap()).unwrap();
    assert!(FileJournal::read_checkpoint_for_tick(&root, project, "g-test").is_err());
    // The same corrupt bytes are quarantined: the next tick skips them.
    assert!(
        FileJournal::read_checkpoint_for_tick(&root, project, "g-test")
            .unwrap()
            .is_none()
    );
}
#[test]
fn advance_note_is_recorded_replaced_and_cleared_and_rebind_keeps_directory() {
    let root = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(root.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "graph_id": "errors",
        "nodes": [{
            "id": "one",
            "prompt": "test",
            "access": "read_only",
            "route": {"adapter": "fixture", "model": "fixture"}
        }]
    }))
    .unwrap();
    let read = || FileJournal::read_advance_note(&root, project, "errors").unwrap();
    assert_eq!(read(), None);
    let mut journal = FileJournal::open(&root, project, "errors", budget, &cancel, &clock).unwrap();
    for directory in [inputs.checkout.clone(), inputs.home.clone()] {
        journal
            .bind(GraphExecution {
                peer_origin_context: None,
                peer_submission_digest: None,
                requester_path: None,
                extra: Default::default(),
                bases: None,
                directory,
                document: document.clone(),
            })
            .unwrap();
    }
    advance(&document, &mut Owner, &mut journal).unwrap();
    let execution = FileJournal::execution(&root, project, "errors")
        .unwrap()
        .unwrap();
    assert_eq!(execution.directory, inputs.checkout);
    // Recording takes no graph lock, so it works while the journal is held.
    let set = |error| FileJournal::set_advance_note(&root, project, "errors", error).unwrap();
    set(Some("first"));
    assert_eq!(read().as_deref(), Some("first"));
    set(Some("second"));
    assert_eq!(read().as_deref(), Some("second"));
    let long = "é".repeat(MAX_ADVANCE_NOTE_BYTES);
    set(Some(&long));
    assert_eq!(read().unwrap().len(), MAX_ADVANCE_NOTE_BYTES);
    set(None);
    assert_eq!(read(), None);
    set(None);
    drop(journal);
    let mut journal = FileJournal::open(&root, project, "errors", budget, &cancel, &clock).unwrap();
    journal
        .bind(GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: None,
            directory: inputs.home.clone(),
            document: document.clone(),
        })
        .unwrap();
    advance(&document, &mut Owner, &mut journal).unwrap();
    assert_eq!(
        FileJournal::execution(&root, project, "errors")
            .unwrap()
            .unwrap()
            .directory,
        inputs.checkout
    );
}
#[test]
fn schema_two_document_with_optional_fields_absent_reloads() {
    let root = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(root.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "graph_id": "plain-v2",
        "nodes": [{
            "id": "one",
            "prompt": "test",
            "access": "read_only",
            "route": {"adapter": "fixture", "model": "fixture"}
        }]
    }))
    .unwrap();
    let checkpoint = {
        let mut journal =
            FileJournal::open(&root, project, "plain-v2", budget, &cancel, &clock).unwrap();
        journal
            .bind(GraphExecution {
                peer_origin_context: None,
                peer_submission_digest: None,
                requester_path: None,
                extra: Default::default(),
                bases: None,
                directory: inputs.checkout.clone(),
                document: document.clone(),
            })
            .unwrap();
        advance(&document, &mut Owner, &mut journal)
            .unwrap()
            .checkpoint
    };
    assert_eq!(
        FileJournal::read_checkpoint(&root, project, "plain-v2").unwrap(),
        Some(checkpoint.clone())
    );
    let mut journal =
        FileJournal::open(&root, project, "plain-v2", budget, &cancel, &clock).unwrap();
    assert_eq!(journal.load("plain-v2").unwrap(), Some(checkpoint));
}
#[test]
fn checkpoint_reopens_with_project_isolation_and_detects_tampering() {
    let root = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(root.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "graph_id": "reopen",
        "integration_branch": "integration",
        "nodes": [{
            "id": "one",
            "prompt": "test",
            "access": "read_only",
            "route": {"adapter": "fixture", "model": "fixture"}
        }]
    }))
    .unwrap();
    let integration = provenant_core::GitOid::parse(&"a".repeat(40)).unwrap();
    let bases = GraphBaseBinding::new(None, Some(integration)).unwrap();
    let execution = GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: Some(bases),
        directory: inputs.checkout.clone(),
        document: document.clone(),
    };
    assert!(
        FileJournal::read_checkpoint(&root, project, "reopen")
            .unwrap()
            .is_none()
    );
    assert!(!root.as_path().join("fabric/graphs").exists());
    let checkpoint = {
        let mut journal =
            FileJournal::open(&root, project, "reopen", budget, &cancel, &clock).unwrap();
        journal.bind(execution.clone()).unwrap();
        let checkpoint = advance(&document, &mut PinnedOwner(bases), &mut journal)
            .unwrap()
            .checkpoint;
        assert_eq!(checkpoint.bases, Some(bases));
        // Status must remain available while the writer holds its lock.
        assert_eq!(
            FileJournal::read_checkpoint(&root, project, "reopen").unwrap(),
            Some(checkpoint.clone())
        );
        checkpoint
    };
    assert_eq!(
        FileJournal::graph_ids(&root, project).unwrap(),
        vec!["reopen"]
    );
    assert_eq!(
        FileJournal::pending_execution(&root, project, "reopen").unwrap(),
        Some(execution.clone())
    );
    let stored: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            root.as_path()
                .join(format!("fabric/graphs/{project}/graph-reopen.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(stored["checkpoint"].get("bases").is_none());
    let integration_text = integration.to_string();
    assert_eq!(
        stored["execution"]["bases"]["integration"].as_str(),
        Some(integration_text.as_str())
    );
    {
        let mut journal =
            FileJournal::open(&root, project, "reopen", budget, &cancel, &clock).unwrap();
        let hydrated = journal.load("reopen").unwrap().unwrap();
        assert_eq!(hydrated, checkpoint);
        assert_eq!(hydrated.bases, Some(bases));
        assert_eq!(journal.integration_base(), Some(integration));
        let changed_integration = provenant_core::GitOid::parse(&"b".repeat(40)).unwrap();
        let changed_bases = GraphBaseBinding::new(None, Some(changed_integration)).unwrap();
        assert_eq!(
            journal
                .bind(GraphExecution {
                    bases: Some(changed_bases),
                    ..execution.clone()
                })
                .unwrap_err()
                .code(),
            "graph_mismatch"
        );
    }
    {
        let other_project = ProjectId::from_bytes([2; 16]);
        assert!(
            FileJournal::read_checkpoint(&root, other_project, "reopen")
                .unwrap()
                .is_none()
        );
        assert!(
            !root
                .as_path()
                .join(format!("fabric/graphs/{other_project}"))
                .exists()
        );
    }
    let lock = root
        .as_path()
        .join(format!("fabric/graphs/{project}/graph-reopen.lock"));
    std::fs::remove_file(&lock).unwrap();
    assert!(
        FileJournal::read_checkpoint(&root, project, "missing")
            .unwrap()
            .is_none()
    );
    assert!(
        FileJournal::read_checkpoint(&root, project, "reopen")
            .unwrap()
            .is_some()
    );
    assert!(!lock.exists());
    let path = root
        .as_path()
        .join(format!("fabric/graphs/{project}/graph-reopen.json"));
    let mut stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    stored["checkpoint"]["graph_id"] = serde_json::json!("changed");
    std::fs::write(path, serde_json::to_vec(&stored).unwrap()).unwrap();
    assert_eq!(
        FileJournal::read_checkpoint(&root, project, "reopen")
            .unwrap_err()
            .code(),
        "bad_digest"
    );
    assert_eq!(
        FileJournal::open(&root, project, "reopen", budget, &cancel, &clock)
            .err()
            .unwrap()
            .code(),
        "bad_digest"
    );
}

#[test]
fn bound_attempt_manifest_survives_file_journal_reopen_and_reattachment() {
    type Observation = (AttemptKey, Option<String>, Option<String>, Option<String>);
    #[derive(Default)]
    struct RecordingOwner {
        observed: Vec<Observation>,
    }
    impl AttemptOwner for RecordingOwner {
        type Error = Infallible;
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }
        fn actor(&self) -> String {
            "fixture-actor".into()
        }
        fn observe_or_start(
            &mut self,
            key: &AttemptKey,
            node: NodeInput<'_>,
            _: &GraphRoute,
            _: AccessMode,
            _: Option<&str>,
            replay: Replay<'_>,
        ) -> Result<AttemptObservation, Infallible> {
            self.observed.push((
                key.clone(),
                node.source_commit.map(str::to_owned),
                node.review_base.map(str::to_owned),
                replay.stored_ref.map(str::to_owned),
            ));
            Ok(AttemptObservation::Pending {
                attempt_ref: Some("fixture-attempt".into()),
            })
        }
    }
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base_dir = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base_dir).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let source = "1".repeat(40);
    let review = "2".repeat(40);
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version":2,"graph_id":"pinned-replay","nodes":[{
            "id":"review","prompt":"review","access":"read_only",
            "source":{"type":"commit","commit":source}, "review_base":review,
            "route":{"adapter":"fixture","model":"fixture/model"}
        }]
    }))
    .unwrap();
    let execution = GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: None,
        directory: inputs.checkout.clone(),
        document: document.clone(),
    };
    let mut owner = RecordingOwner::default();
    let first = {
        let mut journal =
            FileJournal::open(&root, project, "pinned-replay", budget, &cancel, &clock).unwrap();
        journal.bind(execution.clone()).unwrap();
        let mut checkpoint = advance(&document, &mut owner, &mut journal)
            .unwrap()
            .checkpoint;
        checkpoint.nodes[0].attempts[0]
            .input_manifest
            .as_mut()
            .unwrap()
            .extra
            .insert("future".into(), serde_json::json!({"preserved":true}));
        journal.save(&checkpoint).unwrap();
        checkpoint
    };
    let replay = {
        let mut journal =
            FileJournal::open(&root, project, "pinned-replay", budget, &cancel, &clock).unwrap();
        let mut rebound = execution;
        rebound.directory = base_dir.join("state");
        journal.bind(rebound).unwrap();
        advance(&document, &mut owner, &mut journal)
            .unwrap()
            .checkpoint
    };
    assert_eq!(first, replay);
    assert_eq!(owner.observed.len(), 2);
    assert_eq!(owner.observed[0].0, owner.observed[1].0);
    assert_eq!(owner.observed[1].1.as_deref(), Some(source.as_str()));
    assert_eq!(owner.observed[1].2.as_deref(), Some(review.as_str()));
    assert_eq!(owner.observed[1].3.as_deref(), Some("fixture-attempt"));
    assert_eq!(
        replay.nodes[0].attempts[0]
            .input_manifest
            .as_ref()
            .unwrap()
            .extra["future"]["preserved"],
        true
    );
    assert_eq!(
        FileJournal::execution(&root, project, "pinned-replay")
            .unwrap()
            .unwrap()
            .directory,
        inputs.checkout
    );
}

#[test]
fn implicit_writer_binding_reattaches_without_resolving_the_moved_head() {
    struct BoundOwner {
        head: String,
        bindings: usize,
        sources: Vec<String>,
    }
    impl AttemptOwner for BoundOwner {
        type Error = Infallible;
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }
        fn actor(&self) -> String {
            "fixture".into()
        }
        fn bind_writer_worktree(
            &mut self,
            _: &str,
        ) -> Result<Option<WriterWorktreeBinding>, Infallible> {
            self.bindings += 1;
            Ok(Some(WriterWorktreeBinding {
                extra: Default::default(),
                carry_examined: false,
                carried_paths: Vec::new(),
                shared_worktree: None,
                source_directory_identity: None,
                worktree: "/fixture/lane".into(),
                head: self.head.clone(),
            }))
        }
        fn observe_or_start(
            &mut self,
            _: &AttemptKey,
            node: NodeInput<'_>,
            _: &GraphRoute,
            _: AccessMode,
            worktree: Option<&str>,
            _: Replay<'_>,
        ) -> Result<AttemptObservation, Infallible> {
            assert_eq!(worktree, Some("/fixture/lane"));
            self.sources.push(node.source_commit.unwrap().to_owned());
            Ok(AttemptObservation::Pending {
                attempt_ref: Some("fixture-attempt".into()),
            })
        }
    }
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let directory = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&directory).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version":2, "graph_id":"implicit-reattach", "nodes":[{
            "id":"write", "prompt":"write", "access":"worktree_write", "worktree":"lane",
            "route":{"adapter":"fixture","model":"fixture/model"}
        }]
    }))
    .unwrap();
    let execution = GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: None,
        directory: inputs.checkout.clone(),
        document: document.clone(),
    };
    let first_head = "1".repeat(40);
    let mut owner = BoundOwner {
        head: first_head.clone(),
        bindings: 0,
        sources: Vec::new(),
    };
    let first = {
        let mut journal =
            FileJournal::open(&root, project, "implicit-reattach", budget, &cancel, &clock)
                .unwrap();
        journal.bind(execution.clone()).unwrap();
        advance(&document, &mut owner, &mut journal)
            .unwrap()
            .checkpoint
    };
    owner.head = "2".repeat(40);
    let replay = {
        let mut journal =
            FileJournal::open(&root, project, "implicit-reattach", budget, &cancel, &clock)
                .unwrap();
        journal.bind(execution).unwrap();
        advance(&document, &mut owner, &mut journal)
            .unwrap()
            .checkpoint
    };
    assert_eq!(owner.bindings, 1);
    assert_eq!(owner.sources, vec![first_head.clone(), first_head]);
    assert_eq!(
        first.nodes[0].attempts[0].key,
        replay.nodes[0].attempts[0].key
    );
    assert_eq!(
        first.nodes[0].writer_binding,
        replay.nodes[0].writer_binding
    );
}

#[test]
fn retired_checkpoint_cleanup_is_verified_and_failure_keeps_record() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    drop(FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap());
    let path = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");
    let mut stored: StoredCheckpoint = stored_fixture();
    stored.digest =
        "sha256:0000000000000000000000000000000000000000000000000000000000000000".into();
    std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
    let failed = FileJournal::retire_unreadable(
        &root,
        project,
        "g-test",
        budget,
        &cancel,
        &clock,
        |checkpoint| {
            assert!(checkpoint.is_none());
            Err("cleanup failed".into())
        },
    );
    assert!(failed.is_err());
    assert!(path.exists());
    assert!(
        FileJournal::retire_unreadable(
            &root,
            project,
            "g-test",
            budget,
            &cancel,
            &clock,
            |checkpoint| {
                assert!(checkpoint.is_none());
                Ok(())
            }
        )
        .unwrap()
    );
    assert!(!path.exists());
}

#[test]
fn prompts_are_stored_by_digest_and_collected_with_the_graph() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut fixture: StoredCheckpoint = stored_fixture();
    fixture.execution.directory = inputs.checkout.clone();
    let node = fixture.execution.document.nodes[0].clone();
    let state = fixture.checkpoint.nodes[0].clone();
    fixture.execution.document.nodes.clear();
    fixture.checkpoint.nodes.clear();
    for index in 0..8 {
        let mut node = node.clone();
        node.id = format!("n{index}");
        node.depends_on.clear();
        node.prompt = format!("{index}{}", "x".repeat(16 * 1024));
        fixture.execution.document.nodes.push(node);
        let mut state = state.clone();
        state.id = format!("n{index}");
        fixture.checkpoint.nodes.push(state);
    }
    fixture.checkpoint.plan_digest = fixture_plan_digest(&fixture.execution.document);
    let inline = CanonicalV1::bytes(&fixture).unwrap().as_bytes().len();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    journal.bind(fixture.execution.clone()).unwrap();
    journal.save(&fixture.checkpoint).unwrap();
    drop(journal);

    let directory = graph_directory(&root, project).unwrap();
    let stored = read_checkpoint_bytes(&directory, "g-test")
        .unwrap()
        .unwrap();
    assert!(stored.len() < inline / 4, "{} vs {inline}", stored.len());
    assert!(!String::from_utf8(stored).unwrap().contains("xxxx"));
    let loaded = FileJournal::read_checkpoint(&root, project, "g-test")
        .unwrap()
        .unwrap();
    assert_eq!(loaded, fixture.checkpoint);
    let execution = FileJournal::execution(&root, project, "g-test")
        .unwrap()
        .unwrap();
    assert_eq!(
        execution.document.nodes[3].prompt,
        fixture.execution.document.nodes[3].prompt
    );

    // A missing blob makes the checkpoint unreadable rather than silently empty.
    let blobs = |directory: &Directory| {
        directory
            .entries()
            .unwrap()
            .map(|name| name.unwrap().to_string_lossy().into_owned())
            .filter(|name| name.contains(".prompt-"))
            .collect::<Vec<_>>()
    };
    assert_eq!(blobs(&directory).len(), 8);
    assert!(
        prompt_store::collect(
            &directory,
            "g-test",
            &provenant_core::SweepControl::default(),
            None,
        )
        .unwrap()
        .removed
    );
    assert!(blobs(&directory).is_empty());
    assert!(load_checkpoint(&directory, "g-test").is_err());
}

#[test]
fn inline_prompt_checkpoints_still_decode() {
    let fixture: StoredCheckpoint = stored_fixture();
    let temp = crate::test_support::tempdir().unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    let bytes = CanonicalV1::bytes(&fixture).unwrap();
    let stored = decode_checkpoint_in(&directory, bytes.as_bytes(), "g-test").unwrap();
    assert_eq!(stored.checkpoint, fixture.checkpoint);
}

/// Use the real journal and a durable-operation stand-in at the process edge.
/// A recovered supervisor has a new actor, but must replay the original key
/// and launch actor rather than accepting another provider process.
mod launch_recovery {
    use super::*;
    use std::sync::{Arc, Mutex, mpsc};

    const ATTEMPT: &str = "22222222222222222222222222222222";

    struct Fixture {
        _temp: tempfile::TempDir,
        root: StateRoot,
        project: ProjectId,
        execution: GraphExecution,
    }

    impl Fixture {
        fn new(nodes: serde_json::Value) -> Self {
            let temp = crate::test_support::tempdir().unwrap();
            let base = std::fs::canonicalize(temp.path()).unwrap();
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
            let inputs = provenant_test_support::root_inputs(&base).unwrap();
            let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
            Self {
                _temp: temp,
                root,
                project: ProjectId::from_bytes([1; 16]),
                execution: GraphExecution {
                    peer_origin_context: None,
                    peer_submission_digest: None,

                    requester_path: None,
                    extra: Default::default(),
                    bases: None,
                    directory: inputs.checkout.clone(),
                    document: serde_json::from_value(serde_json::json!({
                        "schema_version":2, "graph_id":"launch-recovery", "nodes":nodes
                    }))
                    .unwrap(),
                },
            }
        }

        fn single() -> Self {
            Self::new(serde_json::json!([{
                "id":"reader", "prompt":"work", "access":"read_only",
                "route":{"adapter":"fixture", "model":"fixture/model"}
            }]))
        }

        fn open(&self) -> FileJournal {
            let clock = SystemClock;
            let mut journal = FileJournal::open(
                &self.root,
                self.project,
                &self.execution.document.graph_id,
                WaitBudget::cli(clock.mono_now(), 5).unwrap(),
                &CancelToken::new(),
                &clock,
            )
            .unwrap();
            journal.bind(self.execution.clone()).unwrap();
            journal
        }

        fn checkpoint(&self) -> GraphCheckpoint {
            FileJournal::read_checkpoint(
                &self.root,
                self.project,
                &self.execution.document.graph_id,
            )
            .unwrap()
            .unwrap()
        }
    }

    #[derive(Default)]
    struct Ledger {
        starts: Vec<(AttemptKey, String)>,
        calls: Vec<(AttemptKey, String, Option<String>)>,
    }

    struct ProcessOwner {
        actor: &'static str,
        ledger: Arc<Mutex<Ledger>>,
        terminal: bool,
        failed_node: Option<&'static str>,
        barrier: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
        crash: bool,
    }

    impl ProcessOwner {
        fn new(actor: &'static str, ledger: Arc<Mutex<Ledger>>) -> Self {
            Self {
                actor,
                ledger,
                terminal: false,
                failed_node: None,
                barrier: None,
                crash: false,
            }
        }
    }

    impl AttemptOwner for ProcessOwner {
        type Error = Infallible;
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }

        fn actor(&self) -> String {
            self.actor.into()
        }

        fn observe_or_start(
            &mut self,
            key: &AttemptKey,
            _: NodeInput<'_>,
            _: &GraphRoute,
            _: AccessMode,
            _: Option<&str>,
            replay: Replay<'_>,
        ) -> Result<AttemptObservation, Infallible> {
            {
                let mut ledger = self.ledger.lock().unwrap();
                let operation = (key.clone(), replay.launch_actor.to_owned());
                if !ledger.starts.contains(&operation) {
                    ledger.starts.push(operation);
                }
                ledger.calls.push((
                    key.clone(),
                    replay.launch_actor.to_owned(),
                    replay.stored_ref.map(str::to_owned),
                ));
            }
            // No timing guess: the observer confirms that the owner is inside
            // this call and keeps its journal lock until explicitly released.
            if let Some((entered, release)) = self.barrier.take() {
                entered.send(()).unwrap();
                release
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
            }
            assert!(
                !self.crash,
                "injected loss before saving the accepted reference"
            );
            let reference = format!(
                "fixture/{}",
                if key.node_id == "other" {
                    "33333333333333333333333333333333"
                } else {
                    ATTEMPT
                }
            );
            if self.terminal || self.failed_node == Some(key.node_id.as_str()) {
                Ok(AttemptObservation::Terminal {
                    attempt_ref: Some(reference),
                    outcome: if self.failed_node == Some(key.node_id.as_str()) {
                        GraphAttemptOutcome::OtherFailure
                    } else {
                        GraphAttemptOutcome::Succeeded
                    },
                    launched: true,
                    result: None,
                    result_warning: None,
                    result_path: None,
                    branch: None,
                    commit: None,
                    settlement_class: Some(provenant_records::run::SettlementClass::Completed),
                    stop: None,
                    cause: None,
                })
            } else {
                Ok(AttemptObservation::Pending {
                    attempt_ref: Some(reference),
                })
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum InterruptAt {
        BeforeLaunch,
        ReferenceSave,
        BeforeSettlementSave,
        AfterSettlementSave,
    }

    struct InterruptedJournal {
        inner: FileJournal,
        point: InterruptAt,
    }

    impl GraphJournal for InterruptedJournal {
        type Error = JournalError;

        fn load(&mut self, id: &str) -> Result<Option<GraphCheckpoint>, JournalError> {
            self.inner.load(id)
        }

        fn save(&mut self, checkpoint: &GraphCheckpoint) -> Result<(), JournalError> {
            let attempt = checkpoint.nodes[0].attempts.last();
            let selected = attempt.is_some_and(|attempt| match self.point {
                InterruptAt::BeforeLaunch => {
                    attempt.state == AttemptState::Starting && attempt.attempt_ref.is_none()
                }
                InterruptAt::ReferenceSave => {
                    attempt.attempt_ref.is_some() && attempt.outcome.is_none()
                }
                InterruptAt::BeforeSettlementSave | InterruptAt::AfterSettlementSave => {
                    attempt.outcome.is_some()
                }
            });
            if selected
                && matches!(
                    self.point,
                    InterruptAt::ReferenceSave | InterruptAt::BeforeSettlementSave
                )
            {
                panic!("injected interruption before {:?}", self.point);
            }
            self.inner.save(checkpoint)?;
            assert!(!selected, "injected interruption after {:?}", self.point);
            Ok(())
        }
    }

    #[test]
    fn durable_launch_boundaries_recover_one_process_under_the_original_actor() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        for point in [
            InterruptAt::BeforeLaunch,
            InterruptAt::ReferenceSave,
            InterruptAt::BeforeSettlementSave,
            InterruptAt::AfterSettlementSave,
        ] {
            let fixture = Fixture::single();
            let ledger = Arc::new(Mutex::new(Ledger::default()));
            let mut first = ProcessOwner::new("original-actor", ledger.clone());
            if matches!(
                point,
                InterruptAt::BeforeSettlementSave | InterruptAt::AfterSettlementSave
            ) {
                advance(&fixture.execution.document, &mut first, &mut fixture.open()).unwrap();
                first.terminal = true;
            }
            let interrupted = catch_unwind(AssertUnwindSafe(|| {
                let mut journal = InterruptedJournal {
                    inner: fixture.open(),
                    point,
                };
                advance(&fixture.execution.document, &mut first, &mut journal).unwrap();
            }));
            assert!(interrupted.is_err(), "{point:?}");
            let saved = fixture.checkpoint();
            let attempt = &saved.nodes[0].attempts[0];
            assert_eq!(attempt.launch_actor, "original-actor", "{point:?}");
            assert_eq!(attempt.key.route_index, 0);
            assert_eq!(
                ledger.lock().unwrap().starts.len(),
                usize::from(point != InterruptAt::BeforeLaunch),
                "{point:?}"
            );
            if matches!(
                point,
                InterruptAt::BeforeLaunch | InterruptAt::ReferenceSave
            ) {
                assert_eq!(attempt.attempt_ref, None, "{point:?}");
            }
            let before_recovery = ledger.lock().unwrap().calls.len();
            let mut recovered = ProcessOwner::new("recovery-actor", ledger.clone());
            recovered.terminal = true;
            let completed = resume(
                &fixture.execution.document,
                &mut recovered,
                &mut fixture.open(),
            )
            .unwrap();
            assert_eq!(completed.status, GraphStatus::Complete, "{point:?}");
            let saved = fixture.checkpoint();
            assert_eq!(saved.nodes[0].state, NodeState::Succeeded);
            assert_eq!(saved.nodes[0].attempts.len(), 1);
            assert_eq!(saved.nodes[0].attempts[0].key, attempt.key);
            assert_eq!(saved.nodes[0].attempts[0].launch_actor, "original-actor");
            let calls = {
                let ledger = ledger.lock().unwrap();
                assert_eq!(
                    ledger.starts,
                    [(attempt.key.clone(), "original-actor".into())]
                );
                for (key, actor, _) in &ledger.calls[before_recovery..] {
                    assert_eq!(key, &attempt.key);
                    assert_eq!(actor, "original-actor");
                }
                if point == InterruptAt::AfterSettlementSave {
                    assert_eq!(ledger.calls.len(), before_recovery);
                }
                ledger.calls.len()
            };
            advance(
                &fixture.execution.document,
                &mut recovered,
                &mut fixture.open(),
            )
            .unwrap();
            assert_eq!(ledger.lock().unwrap().calls.len(), calls);
        }
    }

    fn assert_lock_timeout<T>(result: Result<T, JournalError>) {
        assert!(result.err().is_some_and(|error| error.is_lock_timeout()));
    }

    #[test]
    fn concurrent_advance_tick_and_resume_keep_one_launch_and_the_bound_execution() {
        for crash in [false, true] {
            let fixture = Fixture::single();
            let ledger = Arc::new(Mutex::new(Ledger::default()));
            std::thread::scope(|scope| {
                let (entered, at_owner) = mpsc::channel();
                let (release, released) = mpsc::channel();
                let holder_fixture = &fixture;
                let holder_ledger = ledger.clone();
                let holder = scope.spawn(move || {
                    let mut owner = ProcessOwner::new("original-actor", holder_ledger);
                    owner.barrier = Some((entered, released));
                    owner.crash = crash;
                    let mut journal = holder_fixture.open();
                    advance(&holder_fixture.execution.document, &mut owner, &mut journal).unwrap()
                });
                at_owner
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                let before = fixture.checkpoint();
                let clock = SystemClock;
                let cancel = CancelToken::new();
                let open = |budget| {
                    FileJournal::open(
                        &fixture.root,
                        fixture.project,
                        &fixture.execution.document.graph_id,
                        budget,
                        &cancel,
                        &clock,
                    )
                };
                // Settlement waits are bounded; a held owner cannot be bypassed.
                assert_lock_timeout(open(WaitBudget::up_to(
                    clock.mono_now(),
                    DurationMicros::from_micros(20_000),
                )));
                // This is the nonblocking open used by tick_graphs. Its caller
                // treats exactly this timeout as a skip, never an advance error.
                assert_lock_timeout(open(WaitBudget::nonblocking(clock.mono_now())));
                // Manual resume must acquire custody before bind or resume.
                assert_lock_timeout(open(WaitBudget::up_to(
                    clock.mono_now(),
                    DurationMicros::from_micros(20_000),
                )));
                assert_eq!(fixture.checkpoint(), before);
                assert_eq!(ledger.lock().unwrap().starts.len(), 1);
                release.send(()).unwrap();
                assert_eq!(holder.join().is_err(), crash);
            });
            let saved = fixture.checkpoint();
            let original = &saved.nodes[0].attempts[0];
            assert_eq!(original.attempt_ref.is_none(), crash);
            let mut journal = fixture.open();
            let mut from_other_checkout = fixture.execution.clone();
            from_other_checkout.directory = fixture.root.as_path().join("other-checkout");
            journal.bind(from_other_checkout).unwrap();
            let mut resumed = ProcessOwner::new("manual-resume-actor", ledger.clone());
            resumed.terminal = true;
            let run = resume(&fixture.execution.document, &mut resumed, &mut journal).unwrap();
            assert_eq!(run.status, GraphStatus::Complete);
            assert_eq!(run.checkpoint.nodes[0].attempts.len(), 1);
            assert_eq!(run.checkpoint.nodes[0].attempts[0].key, original.key);
            assert_eq!(
                journal.execution.as_ref().unwrap().directory,
                fixture.execution.directory
            );
            let ledger = ledger.lock().unwrap();
            assert_eq!(
                ledger.starts,
                [(original.key.clone(), "original-actor".into())]
            );
            let (key, actor, reference) = ledger.calls.last().unwrap();
            assert_eq!(key, &original.key);
            assert_eq!(actor, "original-actor");
            assert_eq!(reference, &original.attempt_ref);
        }
    }

    #[test]
    fn delivery_retry_cannot_reopen_a_failed_node_during_a_held_advance() {
        let fixture = Fixture::new(serde_json::json!([
            {"id":"delivered", "prompt":"work", "access":"read_only",
                "route":{"adapter":"fixture", "model":"fixture/model"}},
            {"id":"other", "prompt":"other work", "access":"read_only",
                "route":{"adapter":"fixture", "model":"fixture/model"}}
        ]));
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        // Seed both real attempts, with a delivery failure on the first node.
        let mut seed = ProcessOwner::new("original-actor", ledger.clone());
        seed.failed_node = Some("delivered");
        advance(&fixture.execution.document, &mut seed, &mut fixture.open()).unwrap();
        assert_eq!(fixture.checkpoint().nodes[0].state, NodeState::Failed);
        std::thread::scope(|scope| {
            let (entered, at_owner) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let holder_fixture = &fixture;
            let holder_ledger = ledger.clone();
            let holder = scope.spawn(move || {
                let mut owner = ProcessOwner::new("settlement-actor", holder_ledger);
                owner.barrier = Some((entered, released));
                advance(
                    &holder_fixture.execution.document,
                    &mut owner,
                    &mut holder_fixture.open(),
                )
                .unwrap()
            });
            at_owner
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let before = fixture.checkpoint();
            let clock = SystemClock;
            assert_lock_timeout(FileJournal::retry_delivered_attempt(
                &fixture.root,
                fixture.project,
                ATTEMPT.parse().unwrap(),
                WaitBudget::up_to(clock.mono_now(), DurationMicros::from_micros(20_000)),
                &CancelToken::new(),
                &clock,
            ));
            assert_eq!(fixture.checkpoint(), before);
            assert_eq!(ledger.lock().unwrap().starts.len(), 2);
            release.send(()).unwrap();
            holder.join().unwrap();
        });
        let clock = SystemClock;
        FileJournal::retry_delivered_attempt(
            &fixture.root,
            fixture.project,
            ATTEMPT.parse().unwrap(),
            WaitBudget::cli(clock.mono_now(), 5).unwrap(),
            &CancelToken::new(),
            &clock,
        )
        .unwrap();
        let reopened = fixture.checkpoint();
        assert_eq!(reopened.nodes[0].state, NodeState::Running);
        assert_eq!(reopened.nodes[0].attempts[0].state, AttemptState::Starting);
        assert_eq!(reopened.nodes[0].attempts[0].outcome, None);
        assert_eq!(reopened.nodes[1].attempts[0].outcome, None);
        let mut final_owner = ProcessOwner::new("retry-actor", ledger.clone());
        final_owner.terminal = true;
        let complete = advance(
            &fixture.execution.document,
            &mut final_owner,
            &mut fixture.open(),
        )
        .unwrap();
        assert_eq!(complete.status, GraphStatus::Complete);
        assert!(
            complete
                .checkpoint
                .nodes
                .iter()
                .all(|node| { node.state == NodeState::Succeeded && node.attempts.len() == 1 })
        );
        assert_eq!(ledger.lock().unwrap().starts.len(), 2);
    }
}

// Binding is the first of the two paths that enforce the subject/base
// agreement (journal.rs bind and decode). A subject whose base disagrees with
// the bound review base must be refused before any checkpoint is stored.
#[test]
fn bind_refuses_a_subject_that_disagrees_with_the_bound_review_base() {
    let temp = crate::test_support::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();

    let mut document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "graph_id": "g-test",
        "nodes": [{
            "id": "reader",
            "prompt": "work for reader",
            "access": "read_only",
            "route": {"adapter": "fixture", "model": "fixture/model"}
        }]
    }))
    .unwrap();
    document.subject = Some(provenant_records::subject::PinnedSubject {
        extra: Default::default(),
        base: Some(provenant_core::GitOid::parse(&"a".repeat(40)).unwrap()),
        head: provenant_core::GitOid::parse(&"1".repeat(40)).unwrap(),
        origin: provenant_records::subject::SubjectOrigin::LocalRef {
            name: "main".into(),
        },
        pinned_at: provenant_core::WallTime::from_micros(1).unwrap(),
        policy: provenant_records::subject::SubjectPolicy::Pinned,
        repository: None,
        base_ref: None,
        policy_source: None,
        followed_from: Vec::new(),
    });

    let make_execution = |graph_id: &str, review: &str| GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: GraphBaseBinding::new(Some(provenant_core::GitOid::parse(review).unwrap()), None),
        directory: inputs.checkout.clone(),
        document: GraphDocument {
            graph_id: graph_id.to_owned(),
            ..document.clone()
        },
    };

    let mut agreeing = FileJournal::open(
        &root,
        project,
        "g-agree",
        WaitBudget::cli(clock.mono_now(), 5).unwrap(),
        &cancel,
        &clock,
    )
    .unwrap();
    assert!(
        agreeing
            .bind(make_execution("g-agree", &"a".repeat(40)))
            .is_ok()
    );

    let mut disagreeing = FileJournal::open(
        &root,
        project,
        "g-disagree",
        WaitBudget::cli(clock.mono_now(), 5).unwrap(),
        &cancel,
        &clock,
    )
    .unwrap();
    let error = disagreeing
        .bind(make_execution("g-disagree", &"b".repeat(40)))
        .expect_err("a subject base must agree with the bound review base");
    assert!(matches!(error.root_cause(), JournalError::BadEnvelope));
}

#[test]
fn v2_checkpoint_migrates_and_is_published_under_the_journal_lock() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    drop(FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap());
    let path = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");
    let mut value = serde_json::to_value(stored_fixture()).unwrap();
    value["schema_version"] = 2.into();
    value["checkpoint"]["nodes"][0]["advance_error_code"] = "writer_declared_stop".into();
    value["checkpoint"]["nodes"][0]["advance_error"] = "waiting".into();
    let digest = CanonicalV1::record_digest(
        "fabric-graph-checkpoint",
        2,
        &(&value["checkpoint"], &value["execution"]),
    )
    .unwrap();
    value["digest"] = digest.to_string().into();
    std::fs::write(&path, CanonicalV1::bytes(&value).unwrap().as_bytes()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(decode_checkpoint(&std::fs::read(&path).unwrap(), "g-test").is_err());
    migrate_store(root.as_path()).unwrap();
    let journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    let stored = load_checkpoint(&journal.directory, "g-test")
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.checkpoint.nodes[0].advance_code.as_deref(),
        Some("declared_stop")
    );
    assert_eq!(
        stored.checkpoint.nodes[0].advance_note.as_deref(),
        Some("waiting")
    );
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["schema_version"], CHECKPOINT_SCHEMA_VERSION);
    assert!(
        saved["checkpoint"]["nodes"][0]
            .get("advance_error_code")
            .is_none()
    );
}

/// Spec: docs/specs/agent-native.md#310-store-migrations
#[test]
fn v3_checkpoint_cut_over_types_warnings_and_renames_sealed_settings() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    drop(FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap());
    let path = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");

    let mut value = serde_json::to_value(stored_fixture()).unwrap();
    assert_eq!(value["schema_version"], CHECKPOINT_SCHEMA_VERSION);
    value["schema_version"] = 3.into();
    value["checkpoint"]["nodes"][0]["warnings"] = serde_json::json!(["legacy note"]);
    value["execution"]["accept_inconclusive_without_blocking"] = true.into();
    value["execution"]["lanes.isolation"] = "shared".into();
    value["execution"]["source"] = "builtin".into();
    value["digest"] = CanonicalV1::record_digest(
        "fabric-graph-checkpoint",
        2,
        &(&value["checkpoint"], &value["execution"]),
    )
    .unwrap()
    .to_string()
    .into();
    let valid = CanonicalV1::bytes(&value).unwrap().as_bytes().to_vec();
    assert!(decode_checkpoint(&valid, "g-test").is_err());
    value["digest"] = "sha256:corrupt".into();
    let corrupt = CanonicalV1::bytes(&value).unwrap().as_bytes().to_vec();
    std::fs::write(&path, &corrupt).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    // A checkpoint whose digest does not verify keeps its bytes and is named,
    // rather than blocking every other graph's cut-over.
    let skipped = migrate_store(root.as_path()).unwrap();
    assert!(skipped.changed.is_empty(), "{skipped:?}");
    assert_eq!(
        skipped.unverified,
        vec![format!("{project}/graph-g-test.json")]
    );
    assert_eq!(std::fs::read(&path).unwrap(), corrupt);
    assert!(
        !root
            .as_path()
            .join("fabric/graphs")
            .join(format!("migrating-{CHECKPOINT_SCHEMA_VERSION}"))
            .exists()
    );
    std::fs::write(&path, &valid).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    // A reader migrates an older checkpoint in memory, so no reader depends
    // on the cut-over having run, and reading writes nothing.
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    assert!(
        journal.load("g-test").unwrap().is_some(),
        "older checkpoint reads"
    );
    drop(journal);
    assert_eq!(std::fs::read(&path).unwrap(), valid);

    // A graph whose journal lock a live lane holds keeps its bytes and is
    // named; the pass neither waits nor aborts.
    let graph_dir = Directory::open_anchor(path.parent().unwrap()).unwrap();
    let holder = graph_dir
        .try_lock(OsStr::new("graph-g-test.lock"), LockMode::Exclusive)
        .unwrap();
    let busy = migrate_store(root.as_path()).unwrap();
    assert!(busy.changed.is_empty(), "{busy:?}");
    assert_eq!(
        busy.unverified,
        vec![format!("{project}/graph-g-test.json")]
    );
    assert_eq!(std::fs::read(&path).unwrap(), valid);
    drop(holder);

    // A graph the pass skipped converges on its next save, even one that
    // changes nothing logically.
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    let mut journal = FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap();
    let loaded = journal.load("g-test").unwrap().unwrap();
    journal.save(&loaded).unwrap();
    drop(journal);
    let republished: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(republished["schema_version"], CHECKPOINT_SCHEMA_VERSION);
    std::fs::write(&path, &valid).unwrap();

    let changed = migrate_store(root.as_path()).unwrap();
    assert_eq!(changed.changed.len(), 1, "{changed:?}");
    assert!(changed.unverified.is_empty(), "{changed:?}");
    assert!(
        !root
            .as_path()
            .join("fabric/graphs")
            .join(format!("migrating-{CHECKPOINT_SCHEMA_VERSION}"))
            .exists(),
        "marker removed after a complete cut-over"
    );
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["schema_version"], CHECKPOINT_SCHEMA_VERSION);
    let warning = &saved["checkpoint"]["nodes"][0]["warnings"][0];
    assert_eq!(warning["code"], "LEGACY_WARNING");
    assert_eq!(warning["message"], "legacy note");
    assert_eq!(warning["source"]["layer"], "default");
    let execution = &saved["execution"];
    assert!(
        execution
            .get("accept_inconclusive_without_blocking")
            .is_none()
    );
    assert_eq!(execution["accept_below"], "blocking");
    assert!(execution.get("lanes.isolation").is_none());
    assert_eq!(
        execution["lanes.read_source"],
        provenant_config::READ_SOURCE_LIVE
    );
    assert_eq!(execution["source"], "default");

    let mut off_value = serde_json::to_value(stored_fixture()).unwrap();
    off_value["schema_version"] = 3.into();
    off_value["execution"]["accept_inconclusive_without_blocking"] = false.into();
    let off = migrate(3, CHECKPOINT_SCHEMA_VERSION, off_value).unwrap();
    assert_eq!(off["execution"]["accept_below"], "off");

    let again = migrate_store(root.as_path()).unwrap();
    assert!(
        again.changed.is_empty() && again.unverified.is_empty(),
        "resumed pass is idempotent: {again:?}"
    );
}

/// Spec: docs/specs/agent-native.md#310-store-migrations
#[test]
fn v4_checkpoint_cut_over_retires_asks_and_inbox_receipts() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    drop(FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap());
    let path = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");

    let mut value = serde_json::to_value(stored_fixture()).unwrap();
    value["schema_version"] = 4.into();
    let checkpoint = &mut value["checkpoint"];
    checkpoint["asks"] = serde_json::json!([{"ask_id":"pause-1","kind":"pause","session":"chair","request":"hrq-1"}]);
    checkpoint["ask_actor"] = "chair".into();
    checkpoint["pause_asks"] = 1.into();
    checkpoint["nodes"][0]["owner_notified"] = true.into();
    checkpoint["nodes"][0]["delivery_park"] = serde_json::json!({
        "transition_id":"park-1", "operation_id":"park-1",
        "attempt_ref":null, "reason":"operation_error", "handoff":"h",
        "head":null, "evidence":[], "request_id":"hrq-1"
    });
    checkpoint["nodes"][0]["delivery_review_disposition"] = serde_json::json!({
        "operation_id":"queue-control-op", "request_id":"hrq-1",
        "answer_id":"hra-1", "head":"a".repeat(40), "reason":"why"
    });
    checkpoint["nodes"][0]["land"] = serde_json::json!({
        "tier":"substantial", "policy":"ask", "policy_source":"default",
        "branch":"work", "head":"a".repeat(40),
        "authorised_by":{"type":"chair","ask_id":"land.ask-1"}
    });
    checkpoint["nodes"][0]["loop_cause"] = serde_json::json!({"kind":"loop_ask_closed"});
    checkpoint["nodes"][0]["loop_pause_code"] = "loop_ask_closed".into();
    checkpoint["delivery_queue_controls"] = serde_json::json!({
        "intents": {"queue-control-op": {
            "digest":"digest",
            "metadata":{"action":"accept","expected_revision":0,"operation_id":"queue-control-op"},
            "graph_id":"g-test",
            "payload":{},
            "phase":"answered",
            "request_id":"hrq-1",
            "answer_id":"hra-1"
        }}
    });
    checkpoint["nodes"][0]["warnings"] = serde_json::json!([
        {"code":"MIGRATION_TEST", "message":"typed warning", "source":{"layer":"default"}}
    ]);
    // The same progress may survive under nested dependency snapshots and
    // retired expansions. Keep ordinary result warnings as plain text.
    let mut progress = checkpoint["nodes"][0].clone();
    progress["outputs"] = serde_json::json!({"warnings":["result warning"]});
    let mut snapshot = progress.clone();
    snapshot["settled_dependency_snapshots"] = serde_json::json!({"reader":progress.clone()});
    checkpoint["nodes"][0]["settled_dependency_snapshots"] = serde_json::json!({"reader":snapshot});
    checkpoint["expansions"] = serde_json::json!([{
        "source":"reader", "nodes":[],
        "retired":{"reason":"redo", "progress":[progress.clone()],
            "expansion":{"source":"reader", "nodes":[],
                "retired":{"reason":"prior redo", "progress":[progress],
                    "expansion":{"source":"reader", "nodes":[]}}}}
    }]);
    // Exercise the complete legacy shape as a raw transform. Some fields belong
    // to different node kinds, so this synthetic combination is not a valid plan.
    let progress_paths = [
        "/checkpoint/nodes/0",
        "/checkpoint/nodes/0/settled_dependency_snapshots/reader",
        "/checkpoint/nodes/0/settled_dependency_snapshots/reader/settled_dependency_snapshots/reader",
        "/checkpoint/expansions/0/retired/progress/0",
        "/checkpoint/expansions/0/retired/expansion/retired/progress/0",
    ];
    for version in 2..CHECKPOINT_SCHEMA_VERSION {
        let mut legacy = value.clone();
        legacy["schema_version"] = version.into();
        for path in progress_paths {
            let node = legacy.pointer_mut(path).unwrap();
            if version < 4 {
                node["warnings"] = serde_json::json!(["legacy warning"]);
            }
            if version == 2 {
                node["advance_error_code"] = "writer_declared_stop".into();
                node["advance_error"] = "waiting".into();
            }
        }
        let transformed = migrate(version, CHECKPOINT_SCHEMA_VERSION, legacy).unwrap();
        for path in progress_paths {
            let node = transformed.pointer(path).unwrap();
            assert_eq!(
                node["warnings"][0]["code"],
                if version < 4 {
                    "LEGACY_WARNING"
                } else {
                    "MIGRATION_TEST"
                }
            );
            if version == 2 {
                assert_eq!(node["advance_code"], "declared_stop");
                assert_eq!(node["advance_note"], "waiting");
                assert!(node.get("advance_error_code").is_none());
                assert!(node.get("advance_error").is_none());
            }
            assert_eq!(node["delivery_park"]["transition_id"], "park-1");
            assert!(node["delivery_park"].get("request_id").is_none());
            assert!(node["delivery_park"].get("operation_id").is_none());
            assert!(
                node["delivery_review_disposition"]
                    .get("request_id")
                    .is_none()
            );
            assert!(
                node["delivery_review_disposition"]
                    .get("answer_id")
                    .is_none()
            );
            assert_eq!(
                node["loop_cause"],
                serde_json::json!({"kind":"loop_paused"})
            );
            assert_eq!(node["loop_pause_code"], "loop_paused");
            assert_eq!(node["land"]["policy"], "chair");
            assert!(node["land"]["authorised_by"].get("ask_id").is_none());
        }
        assert_eq!(
            transformed["checkpoint"]["nodes"][0]["settled_dependency_snapshots"]["reader"]["outputs"]
                ["warnings"],
            serde_json::json!(["result warning"]),
        );
        let intent =
            &transformed["checkpoint"]["delivery_queue_controls"]["intents"]["queue-control-op"];
        assert_eq!(intent["phase"], "pending");
        assert!(intent.get("request_id").is_none());
        assert!(intent.get("answer_id").is_none());
    }

    // Cut over a valid checkpoint with ask-owned fields and a stale deadline.
    let mut value = serde_json::to_value(stored_fixture()).unwrap();
    value["schema_version"] = 4.into();
    value["checkpoint"]["asks"] = serde_json::json!([{"ask_id":"pause-1"}]);
    value["checkpoint"]["ask_actor"] = "chair".into();
    value["checkpoint"]["pause_asks"] = 1.into();
    value["checkpoint"]["nodes"][0]["owner_notified"] = true.into();
    value["checkpoint"]["wake_at"] =
        serde_json::to_value(provenant_core::WallTime::from_micros(1).unwrap()).unwrap();
    value["digest"] = CanonicalV1::record_digest(
        "fabric-graph-checkpoint",
        2,
        &(&value["checkpoint"], &value["execution"]),
    )
    .unwrap()
    .to_string()
    .into();
    let bytes = CanonicalV1::bytes(&value).unwrap().as_bytes().to_vec();
    std::fs::write(&path, &bytes).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let migration = migrate_store(root.as_path()).unwrap();
    assert_eq!(migration.changed.len(), 1, "{migration:?}");
    assert!(migration.unverified.is_empty(), "{migration:?}");
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["schema_version"], CHECKPOINT_SCHEMA_VERSION);
    let checkpoint = &saved["checkpoint"];
    for field in ["asks", "ask_actor", "pause_asks"] {
        assert!(checkpoint.get(field).is_none(), "{field} was not retired");
    }
    assert!(checkpoint["nodes"][0].get("owner_notified").is_none());
    assert!(checkpoint["wake_at"].is_null());
}

#[test]
fn graph_store_preflight_checks_checkpoint_directory_writeability() {
    if provenant_os::fs::effective_uid() == 0 {
        return;
    }
    let temp = crate::test_support::tempdir().unwrap();
    let graphs = temp.path().join("fabric/graphs");
    let project = graphs.join(ProjectId::from_bytes([1; 16]).to_string());
    std::fs::create_dir_all(&project).unwrap();
    let mut value = serde_json::to_value(stored_fixture()).unwrap();
    value["schema_version"] = 4.into();
    value["digest"] = CanonicalV1::record_digest(
        "fabric-graph-checkpoint",
        2,
        &(&value["checkpoint"], &value["execution"]),
    )
    .unwrap()
    .to_string()
    .into();
    let checkpoint = project.join("graph-g-test.json");
    std::fs::write(&checkpoint, CanonicalV1::bytes(&value).unwrap().as_bytes()).unwrap();
    std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o500)).unwrap();

    let result = super::journal::preflight_store(temp.path());

    std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        result.is_err(),
        "unwritable graph directory passed preflight"
    );
}

#[test]
fn graph_store_preflight_refuses_a_nonregular_checkpoint_lock() {
    let temp = crate::test_support::tempdir().unwrap();
    let graphs = temp.path().join("fabric/graphs");
    let project = graphs.join(ProjectId::from_bytes([1; 16]).to_string());
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("graph-g-lock.json"), b"checkpoint bytes").unwrap();
    std::fs::create_dir(project.join("graph-g-lock.lock")).unwrap();

    let result = super::journal::preflight_store(temp.path());

    assert!(result.is_err(), "nonregular graph lock passed preflight");
    assert!(project.join("graph-g-lock.json").exists());
    assert!(project.join("graph-g-lock.lock").is_dir());
}

/// Every older envelope is upgraded through the same runtime validation, for
/// both stored fixtures and each park reason, without a stale ask deadline.
#[test]
fn older_checkpoint_fixtures_migrate_to_runtime_invariants() {
    use provenant_records::graph::ParkReason;
    let fixtures = [
        serde_json::to_value(stored_fixture()).unwrap(),
        serde_json::from_str(include_str!("../fixtures/graph-checkpoint.json")).unwrap(),
    ];
    let reasons = [
        ParkReason::LoopExhausted,
        ParkReason::LadderExhausted,
        ParkReason::NoCommit,
        ParkReason::UncommittedEdits,
        ParkReason::CiUnavailable,
        ParkReason::Conflict,
        ParkReason::ReviewEvidence,
        ParkReason::OperationError,
    ];
    for fixture in fixtures {
        for version in 2..CHECKPOINT_SCHEMA_VERSION {
            for reason in std::iter::once(None).chain(reasons.iter().copied().map(Some)) {
                let mut value = fixture.clone();
                value["schema_version"] = version.into();
                value["checkpoint"]["asks"] = serde_json::json!([{"ask_id":"legacy"}]);
                value["checkpoint"]["wake_at"] =
                    serde_json::to_value(provenant_core::WallTime::from_micros(1).unwrap())
                        .unwrap();
                value["checkpoint"]["nodes"][0]["delivery_review_disposition"] = serde_json::json!({
                    "operation_id":"op", "head":"a".repeat(40), "reason":"review",
                    "request_id":"hrq-1", "answer_id":"hra-1"
                });
                if let Some(reason) = reason {
                    value["execution"]["document"]["schema_version"] = 2.into();
                    value["execution"]["document"]["queue"] =
                        serde_json::to_value(QueueKnobs::default()).unwrap();
                    let document: GraphDocument =
                        serde_json::from_value(value["execution"]["document"].clone()).unwrap();
                    value["checkpoint"]["plan_digest"] = fixture_plan_digest(&document).into();
                    value["checkpoint"]["nodes"][0]["state"] = "running".into();
                    value["checkpoint"]["nodes"][0]["attempts"] = serde_json::json!([]);
                    value["checkpoint"]["nodes"][0]["delivery_park"] = serde_json::json!({
                        "transition_id":"park", "attempt_ref":null, "reason":reason,
                        "handoff":"inspect", "head":null, "evidence":[],
                        "request_id":"hrq-1", "operation_id":"park"
                    });
                }
                value["digest"] = CanonicalV1::record_digest(
                    "fabric-graph-checkpoint",
                    2,
                    &(&value["checkpoint"], &value["execution"]),
                )
                .unwrap()
                .to_string()
                .into();
                let bytes = CanonicalV1::bytes(&value).unwrap();
                let migrated = journal::migrate_checkpoint_bytes(bytes.as_bytes())
                    .unwrap_or_else(|error| panic!("version {version}, park {reason:?}: {error}"));
                let stored = decode_checkpoint(&migrated, "g-test").unwrap();
                stored.validated_view().unwrap();
                let document = &stored.execution.document;
                let limits = plans::generous();
                let (base, _) = validate_replay_plan(document, &limits).unwrap();
                let digest = plan_digest(&base).unwrap().to_string();
                let expanded = plans::expand(
                    document,
                    &stored.checkpoint.extensions,
                    &stored.checkpoint.expansions,
                    &limits,
                )
                .unwrap();
                let (plan, _) = validate_flat_plan(&expanded, &limits).unwrap();
                validate_checkpoint::<Infallible, JournalError>(
                    document,
                    &stored.checkpoint,
                    &plan,
                    &digest,
                )
                .unwrap();
                if let Some(reason) = reason {
                    assert_eq!(
                        stored.checkpoint.nodes[0]
                            .delivery_park
                            .as_ref()
                            .unwrap()
                            .transition_id,
                        "park"
                    );
                    assert_eq!(
                        stored.checkpoint.nodes[0].state,
                        if reason == ParkReason::CiUnavailable {
                            NodeState::Running
                        } else {
                            NodeState::Blocked
                        }
                    );
                }
                assert_eq!(stored.checkpoint.wake_at, None);
            }
        }
    }
}

/// A sealed plan with a decide node cannot decode once the kind is retired, and
/// its digest binds the plan, so the cut-over keeps its bytes and names it.
#[test]
fn v4_checkpoint_with_a_decide_node_is_named_and_left_byte_identical() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 5).unwrap();
    drop(FileJournal::open(&root, project, "g-test", budget, &cancel, &clock).unwrap());
    let path = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string())
        .join("graph-g-test.json");

    let mut value = serde_json::to_value(stored_fixture()).unwrap();
    value["schema_version"] = 4.into();
    value["execution"]["document"]["nodes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id":"choose", "kind":"decide", "access":"read_only",
            "decide":{"on_unanswered":"block_dependants", "question":"Ship?",
                "options":[{"id":"ship","label":"Ship"},{"id":"hold","label":"Hold"}]}
        }));
    value["digest"] = CanonicalV1::record_digest(
        "fabric-graph-checkpoint",
        2,
        &(&value["checkpoint"], &value["execution"]),
    )
    .unwrap()
    .to_string()
    .into();
    let bytes = CanonicalV1::bytes(&value).unwrap().as_bytes().to_vec();
    std::fs::write(&path, &bytes).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let migration = migrate_store(root.as_path()).unwrap();
    assert!(migration.changed.is_empty(), "{migration:?}");
    assert_eq!(
        migration.unverified,
        vec![format!("{project}/graph-g-test.json")]
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

/// Records a 2.10 host wrote: an attempt refused with the retired
/// `handoff_refused` cause, and a handoff whose write-scope source is the
/// retired policy string. Both shapes come from a real 2.10 store.
#[test]
fn v3_checkpoint_cut_over_reads_2_10_causes_and_write_scope_sources() {
    let mut value = serde_json::to_value(stored_fixture()).unwrap();
    value["schema_version"] = 3.into();
    let node = &mut value["checkpoint"]["nodes"][0];
    node["attempts"] = serde_json::json!([{"attempt_ref":"11111111111111111111111111111111/22222222222222222222222222222222","input_cap":262144,"input_cap_source":"default","input_manifest":{"applied_route":null,"dependencies":[],"dependencies_omitted":0,"graph_review_base":null,"inputs":[],"integration_base":null,"integration_source":null,"omitted":0,"review_base":null,"schema_version":1,"source_commit":null,"source_producer":null,"writer_head":null},"key":{"attempt":1,"graph_id":"smoke-verify-52567-1","node_id":"task--read","route_index":0},"launch_actor":"33333333333333333333333333333333","launched":false,"outcome":{"preparation_refused":"handoff_refused"},"route":{"alias":"junior"},"settled":1,"state":"terminal","stop":"launch_handoff_refused","usage":{"cost_micro_usd":null,"cost_partial":true,"outcome":"rejected","template":"task","tier":"junior","tokens":null,"tokens_partial":true,"wall_time_seconds":null}}]);
    node["attempts"][0]["key"]["graph_id"] = "g-test".into();
    node["attempts"][0]["key"]["node_id"] = node["id"].clone();
    node["outputs"] = serde_json::json!({"commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","findings":[],"findings_available":false,"handoff":{"decisions":[],"note":"done","remaining":[],"schema_version":2,"spec_concerns":[],"status":"done","verify":[],"write_scope":{"base":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","code":"WRITE_SCOPE","head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","kind":"full","out_of_scope_paths":[],"schema_version":1,"source":"compiled_default","strength":"warn"}},"schema_version":2,"spec_concern_count":0,"spec_concerns":[],"warnings":[]});
    // Intermediate steps stay raw; the cut-over reads the result once in
    // current types, so assert on that typed read.
    let migrated = migrate(3, CHECKPOINT_SCHEMA_VERSION, value).unwrap();
    let stored: StoredCheckpoint = serde_json::from_value(migrated).unwrap();
    let migrated = serde_json::to_value(stored).unwrap();
    let node = &migrated["checkpoint"]["nodes"][0];
    assert_eq!(
        node["attempts"][0]["outcome"]["preparation_refused"],
        "launch_handoff_refused"
    );
    assert_eq!(
        node["outputs"]["handoff"]["write_scope"]["source"],
        serde_json::json!({"layer": "default"})
    );
}

/// The strict reader is what makes a mixed-version deployment transient: an
/// old binary sees a newer store and refuses instead of guessing a shape.
#[test]
fn a_newer_store_version_is_refused_by_the_reader() {
    let mut value = serde_json::to_value(stored_fixture()).unwrap();
    value["schema_version"] = (CHECKPOINT_SCHEMA_VERSION + 1).into();
    let bytes = CanonicalV1::bytes(&value).unwrap().as_bytes().to_vec();
    assert!(decode_checkpoint(&bytes, "g-test").is_err());
}

#[path = "journal_ask_state_tests.rs"]
mod ask_state_migration;
#[path = "journal_cutover_isolation_tests.rs"]
mod cutover_isolation;
#[path = "journal_migration_view_tests.rs"]
mod migration_views;

/// The install receipt records the graph cut-over by an id naming the schema
/// version it migrates to, so a version bump is never matched by the receipt
/// of an earlier cut-over.
#[test]
fn graph_store_cutover_id_names_the_current_schema_version() {
    assert!(
        GRAPH_STORE_CUTOVER_ID.ends_with(&format!("-v{CHECKPOINT_SCHEMA_VERSION}")),
        "{GRAPH_STORE_CUTOVER_ID}"
    );
}

#[test]
fn checkpoint_collection_keeps_graphs_when_attempts_outlive_the_run_database() {
    let temp = crate::test_support::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let inputs = provenant_test_support::root_inputs(&base).unwrap();
    let root = StateRoot::resolve(&inputs, &SystemPathResolver).unwrap();
    let project = ProjectId::from_bytes([1; 16]);
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let directory = root
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let checkpoint = directory.join("graph-g-old.json");
    std::fs::write(&checkpoint, b"not a checkpoint").unwrap();
    std::fs::set_permissions(&checkpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
    std::fs::File::options()
        .write(true)
        .open(&checkpoint)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
    // An attempt record with no run database to prove it released the graph.
    std::fs::create_dir_all(
        root.as_path()
            .join("attempts/0123456789abcdef0123456789abcdef"),
    )
    .unwrap();

    let now_ns = i128::from(clock.wall_now().unwrap().as_micros()) * 1_000;
    collect_terminal(&root, project, now_ns, &cancel, &clock).unwrap();
    assert!(checkpoint.exists(), "unproven references keep the graph");
}
