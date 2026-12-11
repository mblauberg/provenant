use super::*;

const INTEGRATION_BASE: &str = "4444444444444444444444444444444444444444";
const WRITER_HEAD: &str = "1111111111111111111111111111111111111111";
const WORKTREE: &str = "/tmp/provenant-migration-view";

fn legacy_bytes(stored: &mut StoredCheckpoint, version: u64) -> Vec<u8> {
    stored.schema_version = version;
    stored.digest = checkpoint_digest(&stored.checkpoint, &stored.execution)
        .unwrap()
        .to_string();
    let mut value = serde_json::to_value(stored).unwrap();
    value["digest"] = CanonicalV1::record_digest(
        "fabric-graph-checkpoint",
        2,
        &(&value["checkpoint"], &value["execution"]),
    )
    .unwrap()
    .to_string()
    .into();
    CanonicalV1::bytes(&value).unwrap().as_bytes().to_vec()
}

fn cancelled_record(parent_cancel: bool) -> StoredCheckpoint {
    let mut stored = stored_fixture();
    let progress = &mut stored.checkpoint.nodes[0];
    let attempt = &mut progress.attempts[0];
    attempt.state = AttemptState::Running;
    attempt.outcome = None;
    attempt.stop = None;
    attempt.settled = 0;
    attempt.launched = true;
    progress.state = NodeState::Skipped;
    progress.outputs = None;
    progress.cancelled_from = Some(NodeState::Running);
    progress.skip_reason = Some(if parent_cancel {
        "parent parent-node".into()
    } else {
        "graph cancelled".into()
    });
    stored.checkpoint.cancelled = !parent_cancel;
    stored
}

#[test]
fn old_graph_cancel_shapes_migrate_and_validate_as_their_live_view() {
    for parent_cancel in [false, true] {
        for version in 2..CHECKPOINT_SCHEMA_VERSION {
            let mut stored = cancelled_record(parent_cancel);
            let bytes = legacy_bytes(&mut stored, version);
            let migrated = journal::migrate_checkpoint_bytes(&bytes).unwrap_or_else(|error| {
                panic!("version {version}, parent={parent_cancel}: {error}")
            });
            let decoded = decode_checkpoint(&migrated, "g-test").unwrap_or_else(|error| {
                panic!("version {version}, parent={parent_cancel}: {error}")
            });
            let view = decoded.validated_view().unwrap_or_else(|error| {
                panic!("version {version}, parent={parent_cancel}: {error}")
            });

            assert_eq!(decoded.checkpoint.nodes[0].state, NodeState::Skipped);
            assert_eq!(
                decoded.checkpoint.nodes[0].cancelled_from,
                Some(NodeState::Running)
            );
            assert_eq!(view.nodes[0].state, NodeState::Running);
            assert_eq!(view.nodes[0].cancelled_from, None);
            assert_eq!(view.nodes[0].attempts[0].state, AttemptState::Running);
        }
    }
}

fn publication_record() -> StoredCheckpoint {
    let mut stored = stored_fixture();
    let mut document: GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "graph_id": "g-test",
        "delivery": "pr",
        "integration_branch": "main",
        "nodes": [
            {"id":"writer", "access":"worktree_write", "worktree":WORKTREE,
             "prompt":"write", "route":{"adapter":"fixture","model":"fixture/model"}},
            {"id":"hygiene", "kind":"hygiene", "access":"worktree_write",
             "worktree":WORKTREE, "depends_on":["writer"],
             "source":{"type":"node","node":"writer"}},
            {"id":"publish", "kind":"publish", "access":"worktree_write",
             "worktree":WORKTREE, "depends_on":["hygiene"],
             "source":{"type":"node","node":"hygiene"}}
        ]
    }))
    .unwrap();
    document.queue = Some(QueueKnobs::default());
    let limits = plans::generous();
    let digest = fixture_plan_digest(&document);
    let expanded = plans::expand(&document, &[], &[], &limits).unwrap();
    let (plan, positions) = validate_flat_plan(&expanded, &limits).unwrap();
    let integration = INTEGRATION_BASE.parse().unwrap();
    let bases = GraphBaseBinding::new(None, Some(integration));
    let mut checkpoint = transitions::initial_checkpoint(&document, &plan, digest, bases, None);

    let branch = "provenant/graph/test-publication";
    let source_head = WRITER_HEAD;
    let mut writer_attempt = stored.checkpoint.nodes[0].attempts[0].clone();
    writer_attempt.key.graph_id = document.graph_id.clone();
    writer_attempt.key.node_id = "writer".into();
    writer_attempt.route = plan.nodes[positions["writer"]].routes[0].clone();
    writer_attempt.state = AttemptState::Terminal;
    writer_attempt.attempt_ref =
        Some("11111111111111111111111111111111/22222222222222222222222222222222".into());
    writer_attempt.outcome = Some(GraphAttemptOutcome::Succeeded);
    writer_attempt.stop = None;
    writer_attempt.settled = 1;
    writer_attempt.launched = true;
    writer_attempt
        .input_manifest
        .as_mut()
        .unwrap()
        .source_commit = Some(source_head.into());
    let writer = &mut checkpoint.nodes[positions["writer"]];
    writer.state = NodeState::Succeeded;
    writer.writer_binding_pending = false;
    writer.writer_binding = Some(WriterWorktreeBinding {
        extra: Default::default(),
        carry_examined: false,
        carried_paths: Vec::new(),
        source_directory_identity: None,
        shared_worktree: None,
        worktree: WORKTREE.into(),
        head: source_head.into(),
    });
    writer.source_commit = Some(source_head.into());
    writer.attempts = vec![writer_attempt.clone()];
    writer.outputs = Some(NodeOutputs {
        branch: Some(branch.into()),
        schema_version: 2,
        commit: Some(source_head.into()),
        ..Default::default()
    });

    let clean = provenant_records::graph::HygieneOutcome {
        kind: provenant_records::graph::HygieneOutcomeKind::Clean,
        before_head: Some(source_head.into()),
        after_head: Some(source_head.into()),
        handoff: None,
    };
    let hygiene = &mut checkpoint.nodes[positions["hygiene"]];
    hygiene.state = NodeState::Succeeded;
    hygiene.writer_binding_pending = false;
    hygiene.source_commit = Some(source_head.into());
    hygiene.delivery_hygiene = Some(DeliveryHygieneProgress {
        operation_id: "hygiene-op".into(),
        input_head: source_head.into(),
        handoff: None,
        outcome: Some(clean.clone()),
    });
    hygiene.outputs = Some(NodeOutputs {
        branch: Some(branch.into()),
        schema_version: 2,
        commit: Some(source_head.into()),
        hygiene: Some(clean),
        ..Default::default()
    });

    let publish = &mut checkpoint.nodes[positions["publish"]];
    publish.state = NodeState::Running;
    publish.writer_binding_pending = false;
    publish.source_commit = Some(source_head.into());
    publish.delivery_publication = Some(DeliveryPublicationProgress {
        operation_id: "publish-op".into(),
        source_node: "writer".into(),
        source_key: writer_attempt.key.clone(),
        source_attempt: writer_attempt.attempt_ref.clone().unwrap(),
        writer_branch: branch.into(),
        input_head: source_head.into(),
        source_branch: "main".into(),
        integration_base: INTEGRATION_BASE.into(),
        expected_remote_head: None,
        ci_admission: None,
        ci_admission_wait: None,
        receipt: None,
        error: None,
    });

    stored.execution.document = document.clone();
    stored.execution.bases = bases;
    checkpoint.bases = None;
    stored.checkpoint = checkpoint;
    stored
}

#[test]
fn old_publication_intents_validate_against_execution_hydration() {
    for version in 2..CHECKPOINT_SCHEMA_VERSION {
        let mut stored = publication_record();
        let bytes = legacy_bytes(&mut stored, version);
        let migrated = journal::migrate_checkpoint_bytes(&bytes)
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        let decoded = decode_checkpoint(&migrated, "g-test")
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        let view = decoded
            .validated_view()
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        assert!(decoded.checkpoint.bases.is_some());
        assert_eq!(
            view.bases
                .and_then(|bases| bases.integration)
                .unwrap()
                .to_string(),
            INTEGRATION_BASE
        );
        assert!(
            view.nodes
                .iter()
                .any(|node| node.delivery_publication.is_some())
        );
    }
}

/// Spec: docs/specs/agent-native.md#310-store-migrations
/// Migration rewrites records at their schema locations only: a retained
/// extra value that looks like progress or a disposition survives unchanged.
#[test]
fn opaque_values_shaped_like_progress_survive_every_migration_step() {
    let opaque = serde_json::json!({
        "id": "lookalike",
        "state": "running",
        "attempts": [],
        "warnings": ["plain text stays plain"],
        "delivery_park": {"reason": "operation_error", "request_id": "kept"},
        "nested": {"delivery_review_disposition": {"request_id": "kept", "answer_id": "kept"}},
    });
    for version in 2..CHECKPOINT_SCHEMA_VERSION {
        let mut stored = stored_fixture();
        stored
            .checkpoint
            .extra
            .insert("x_opaque".into(), opaque.clone());
        let bytes = legacy_bytes(&mut stored, version);
        let migrated = journal::migrate_checkpoint_bytes(&bytes)
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        let value: serde_json::Value = serde_json::from_slice(&migrated).unwrap();
        assert_eq!(value["checkpoint"]["x_opaque"], opaque, "version {version}");
        decode_checkpoint(&migrated, "g-test")
            .unwrap()
            .validated_view()
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
    }
}
