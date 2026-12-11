use super::*;
const HEAD: &str = "1111111111111111111111111111111111111111";
const WORKTREE: &str = "/tmp/provenant-ask-migration";

fn envelope_bytes(
    stored: &StoredCheckpoint,
    version: u64,
    mutate: impl FnOnce(&mut serde_json::Value),
) -> Vec<u8> {
    let mut value = serde_json::to_value(stored).unwrap();
    value["schema_version"] = version.into();
    mutate(&mut value);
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

fn stored_for_document(document: GraphDocument) -> StoredCheckpoint {
    let mut stored = stored_fixture();
    let limits = plans::generous();
    let (base, _) = validate_replay_plan(&document, &limits).unwrap();
    let digest = plan_digest(&base).unwrap().to_string();
    let expanded = plans::expand(&document, &[], &[], &limits).unwrap();
    let (plan, _) = validate_flat_plan(&expanded, &limits).unwrap();
    stored.checkpoint =
        transitions::initial_checkpoint(&document, &plan, digest, stored.execution.bases, None);
    stored.execution.document = document;
    stored.digest = checkpoint_digest(&stored.checkpoint, &stored.execution)
        .unwrap()
        .to_string();
    stored
}

fn rekey(progress: &mut NodeProgress, graph_id: &str, node: &PlannedNode) {
    progress.id = node.id.clone();
    progress.worktree = node.worktree.clone();
    progress.round = node.round.clone();
    progress.source_binding = node.source.clone();
    progress.children = node.composite_members.clone();
    progress.min_successful = node.composite.as_ref().and_then(|spec| spec.min_successful);
    for attempt in &mut progress.attempts {
        attempt.key.graph_id = graph_id.to_owned();
        attempt.key.node_id = node.id.clone();
        if let Some(route) = node.routes.get(usize::from(attempt.key.route_index)) {
            attempt.route = route.clone();
        }
    }
}

fn land_document() -> GraphDocument {
    serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "graph_id": "g-test",
        "nodes": [
            {"id":"writer", "access":"worktree_write", "worktree":WORKTREE,
             "delivery":"pr", "prompt":"write", "route":{"adapter":"fixture","model":"fixture/model"}},
            {"id":"ci", "kind":"gate", "access":"read_only", "depends_on":["writer"],
             "condition":{"type":"ci","target":"feature/x"}},
            {"id":"review", "access":"read_only", "prompt":"review", "depends_on":["writer","ci"],
             "route":{"adapter":"fixture","model":"fixture/model"}},
            {"id":"accepted", "kind":"gate", "access":"read_only", "depends_on":["review","ci"],
             "inputs":[{"node":"review","outputs":["verdict"]}],
             "condition":{"type":"verdict","expected":"VERDICT: PASS","threshold":"all"}},
            {"id":"land", "kind":"land", "access":"read_only", "depends_on":["accepted"],
             "land":{"node":"writer","tier":"routine"}},
            {"id":"consumer", "access":"read_only", "prompt":"summarise", "depends_on":["land"],
             "route":{"adapter":"fixture","model":"fixture/model"}}
        ]
    }))
    .unwrap()
}

fn land_record() -> LandRecord {
    serde_json::from_value(serde_json::json!({
        "tier":"routine", "policy":"chair", "policy_source":"default",
        "branch":"feature/x", "head":HEAD, "authorised_by":{"type":"chair"}
    }))
    .unwrap()
}

fn settled_reader() -> NodeProgress {
    let mut progress = stored_fixture().checkpoint.nodes.remove(0);
    progress.settled_dependency_snapshots.clear();
    progress
}

fn visit_progress(value: &mut serde_json::Value, visit: &mut impl FnMut(&mut serde_json::Value)) {
    match value {
        serde_json::Value::Object(object) => {
            if object.contains_key("id")
                && object.contains_key("state")
                && object.contains_key("attempts")
            {
                visit(value);
            }
            if let Some(object) = value.as_object_mut() {
                for nested in object.values_mut() {
                    visit_progress(nested, visit);
                }
            }
        }
        serde_json::Value::Array(values) => {
            for nested in values {
                visit_progress(nested, visit);
            }
        }
        _ => {}
    }
}

#[test]
fn land_ask_policy_rewrites_in_live_progress_and_a_dependency_snapshot() {
    let mut stored = stored_for_document(land_document());
    let limits = plans::generous();
    let (base, _) = validate_replay_plan(&stored.execution.document, &limits).unwrap();
    let expanded = plans::expand(&stored.execution.document, &[], &[], &limits).unwrap();
    let (plan, positions) = validate_flat_plan(&expanded, &limits).unwrap();
    let writer = &mut stored.checkpoint.nodes[positions["writer"]];
    writer.writer_binding_pending = true;
    let land = &mut stored.checkpoint.nodes[positions["land"]];
    land.state = NodeState::Succeeded;
    land.land = Some(land_record());
    land.outputs = Some(NodeOutputs {
        schema_version: 2,
        verdict: Some("LANDED".into()),
        ..Default::default()
    });
    let mut land_snapshot = land.clone();
    land_snapshot.settled_dependency_snapshots.clear();
    let consumer = &mut stored.checkpoint.nodes[positions["consumer"]];
    *consumer = settled_reader();
    rekey(consumer, "g-test", &plan.nodes[positions["consumer"]]);
    consumer
        .settled_dependency_snapshots
        .insert("land".into(), land_snapshot);
    stored.checkpoint.plan_digest = plan_digest(&base).unwrap().to_string();
    stored.digest = checkpoint_digest(&stored.checkpoint, &stored.execution)
        .unwrap()
        .to_string();

    for version in 2..CHECKPOINT_SCHEMA_VERSION {
        let bytes = envelope_bytes(&stored, version, |value| {
            visit_progress(&mut value["checkpoint"], &mut |progress| {
                if progress["land"].is_object() {
                    progress["land"]["policy"] = "ask".into();
                    progress["land"]["authorised_by"]["ask_id"] = "land.ask-1".into();
                }
            });
        });
        let migrated = journal::migrate_checkpoint_bytes(&bytes)
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        let decoded = decode_checkpoint(&migrated, "g-test").unwrap();
        decoded
            .validated_view()
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        let value: serde_json::Value = serde_json::from_slice(&migrated).unwrap();
        assert_eq!(
            value["checkpoint"]["nodes"][positions["land"]]["land"]["policy"],
            "chair"
        );
        assert!(value["checkpoint"]["nodes"][positions["consumer"]]["settled_dependency_snapshots"]["land"]["land"]["authorised_by"].get("ask_id").is_none());
    }
}

fn loop_document() -> GraphDocument {
    serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "graph_id": "g-test",
        "nodes": [
            {"id":"upstream", "kind":"gate", "access":"read_only",
             "condition":{"type":"budget"}},
            {"id":"cycle", "kind":"loop", "access":"read_only", "depends_on":["upstream"],
             "loop":{"max_rounds":1,"until":"approved","body":[
                {"id":"approved","kind":"gate","access":"read_only",
                 "condition":{"type":"budget"}}
             ]}},
            {"id":"consumer", "access":"read_only", "prompt":"summarise", "depends_on":["cycle"],
             "route":{"adapter":"fixture","model":"fixture/model"}}
        ]
    }))
    .unwrap()
}

#[test]
fn loop_ask_closed_cause_rewrites_in_live_progress_and_a_dependency_snapshot() {
    let mut stored = stored_for_document(loop_document());
    let limits = plans::generous();
    let expanded = plans::expand(&stored.execution.document, &[], &[], &limits).unwrap();
    let (plan, positions) = validate_flat_plan(&expanded, &limits).unwrap();
    stored.checkpoint.nodes[positions["upstream"]].state = NodeState::Blocked;
    let cycle = &mut stored.checkpoint.nodes[positions["cycle"]];
    cycle.state = NodeState::Blocked;
    cycle.loop_cause = Some(NodeDecisionCause::LoopPaused);
    cycle.loop_pause_code = Some("loop_paused".into());
    cycle.loop_pause = Some("chair closed the loop ask".into());
    let mut cycle_snapshot = cycle.clone();
    cycle_snapshot.settled_dependency_snapshots.clear();
    stored
        .checkpoint
        .set_pause(PauseCause::LoopPaused, "chair closed the loop ask");
    let consumer = &mut stored.checkpoint.nodes[positions["consumer"]];
    consumer.state = NodeState::Blocked;
    consumer
        .settled_dependency_snapshots
        .insert("cycle".into(), cycle_snapshot);
    stored.checkpoint.plan_digest = plan_digest(
        &validate_replay_plan(&stored.execution.document, &limits)
            .unwrap()
            .0,
    )
    .unwrap()
    .to_string();
    stored.digest = checkpoint_digest(&stored.checkpoint, &stored.execution)
        .unwrap()
        .to_string();

    for version in 2..CHECKPOINT_SCHEMA_VERSION {
        let bytes = envelope_bytes(&stored, version, |value| {
            visit_progress(&mut value["checkpoint"], &mut |progress| {
                if progress["loop_cause"].is_object() {
                    progress["loop_cause"] = serde_json::json!({"kind":"loop_ask_closed"});
                    progress["loop_pause_code"] = "loop_ask_closed".into();
                }
            });
        });
        let migrated = journal::migrate_checkpoint_bytes(&bytes)
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        let decoded = decode_checkpoint(&migrated, "g-test").unwrap();
        decoded
            .validated_view()
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        let value: serde_json::Value = serde_json::from_slice(&migrated).unwrap();
        assert_eq!(
            value["checkpoint"]["nodes"][positions["cycle"]]["loop_cause"]["kind"],
            "loop_paused"
        );
        assert_eq!(
            value["checkpoint"]["nodes"][positions["consumer"]]["settled_dependency_snapshots"]["cycle"]
                ["loop_pause_code"],
            "loop_paused"
        );
    }
}

#[test]
fn queue_answered_intent_migrates_to_pending_and_validates() {
    let mut stored = stored_fixture();
    let mut document = stored.execution.document.clone();
    document.schema_version = 2;
    document.queue = Some(QueueKnobs::default());
    let limits = plans::generous();
    let (base, _) = validate_replay_plan(&document, &limits).unwrap();
    stored.checkpoint.plan_digest = plan_digest(&base).unwrap().to_string();
    stored.execution.document = document;

    for version in 2..CHECKPOINT_SCHEMA_VERSION {
        let bytes = envelope_bytes(&stored, version, |value| {
            value["checkpoint"]["delivery_queue_controls"] = serde_json::json!({
                "intents": {"queue-op": {
                    "digest":"digest", "graph_id":"g-test", "target_node":null,
                    "retry_generations":{}, "gate_generations":{}, "payload":{},
                    "metadata":{"action":"accept","expected_revision":0,"operation_id":"queue-op"},
                    "phase":"answered", "request_id":"hrq-1", "answer_id":"hra-1"
                }}
            });
        });
        let migrated = journal::migrate_checkpoint_bytes(&bytes)
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        let decoded = decode_checkpoint(&migrated, "g-test").unwrap();
        decoded
            .validated_view()
            .unwrap_or_else(|error| panic!("version {version}: {error}"));
        let value: serde_json::Value = serde_json::from_slice(&migrated).unwrap();
        let intent = &value["checkpoint"]["delivery_queue_controls"]["intents"]["queue-op"];
        assert_eq!(intent["phase"], "pending");
        assert!(intent.get("request_id").is_none());
        assert!(intent.get("answer_id").is_none());
    }
}

fn recursive_fixture(mut stored: StoredCheckpoint) -> StoredCheckpoint {
    let mut document: serde_json::Value = serde_json::to_value(&stored.execution.document).unwrap();
    let original = document["nodes"][0].clone();
    document["nodes"] = serde_json::json!([
        original,
        {"id":"middle", "access":"read_only", "prompt":"middle", "depends_on":["reader"],
         "route":{"adapter":"fixture","model":"fixture/model"}},
        {"id":"consumer", "access":"read_only", "prompt":"consumer", "depends_on":["middle"],
         "route":{"adapter":"fixture","model":"fixture/model"}}
    ]);
    let document: GraphDocument = serde_json::from_value(document).unwrap();
    let limits = plans::generous();
    let (base, _) = validate_replay_plan(&document, &limits).unwrap();
    let digest = plan_digest(&base).unwrap().to_string();
    let expanded = plans::expand(&document, &[], &[], &limits).unwrap();
    let (plan, positions) = validate_flat_plan(&expanded, &limits).unwrap();
    let mut reader = stored.checkpoint.nodes.remove(0);
    reader.settled_dependency_snapshots.clear();
    rekey(&mut reader, "g-test", &plan.nodes[positions["reader"]]);
    let mut middle = reader.clone();
    rekey(&mut middle, "g-test", &plan.nodes[positions["middle"]]);
    middle
        .settled_dependency_snapshots
        .insert("reader".into(), reader.clone());
    let mut consumer = reader.clone();
    rekey(&mut consumer, "g-test", &plan.nodes[positions["consumer"]]);
    consumer
        .settled_dependency_snapshots
        .insert("reader".into(), reader.clone());
    consumer
        .settled_dependency_snapshots
        .insert("middle".into(), middle.clone());
    let mut checkpoint =
        transitions::initial_checkpoint(&document, &plan, digest, stored.execution.bases, None);
    checkpoint.nodes[positions["reader"]] = reader;
    checkpoint.nodes[positions["middle"]] = middle;
    checkpoint.nodes[positions["consumer"]] = consumer;
    stored.execution.document = document;
    stored.checkpoint = checkpoint;
    stored.digest = checkpoint_digest(&stored.checkpoint, &stored.execution)
        .unwrap()
        .to_string();
    stored
}

#[test]
fn warning_and_disposition_rewrites_cover_recursive_snapshots_for_legacy_fixtures() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/graph-checkpoint.json")).unwrap();
    let older = serde_json::from_value::<StoredCheckpoint>(fixture).unwrap();
    let fixtures = [
        recursive_fixture(stored_fixture()),
        recursive_fixture(older),
    ];

    for stored in fixtures {
        for version in 2..CHECKPOINT_SCHEMA_VERSION {
            let bytes = envelope_bytes(&stored, version, |value| {
                visit_progress(&mut value["checkpoint"], &mut |progress| {
                    progress["delivery_review_disposition"] = serde_json::json!({
                        "operation_id":"migration-test", "head":HEAD, "reason":"review",
                        "request_id":"hrq-1", "answer_id":"hra-1"
                    });
                    progress["warnings"] = if version < 4 {
                        serde_json::json!(["legacy note"])
                    } else {
                        serde_json::json!([{"code":"MIGRATION_TEST","message":"typed note","source":{"layer":"default"}}])
                    };
                });
            });
            let migrated = journal::migrate_checkpoint_bytes(&bytes)
                .unwrap_or_else(|error| panic!("version {version}: {error}"));
            let decoded = decode_checkpoint(&migrated, "g-test").unwrap();
            decoded
                .validated_view()
                .unwrap_or_else(|error| panic!("version {version}: {error}"));
            let value: serde_json::Value = serde_json::from_slice(&migrated).unwrap();
            let consumer = &value["checkpoint"]["nodes"][2];
            let nested_reader = &consumer["settled_dependency_snapshots"]["middle"]["settled_dependency_snapshots"]
                ["reader"];
            for progress in [
                consumer,
                &consumer["settled_dependency_snapshots"]["middle"],
                nested_reader,
            ] {
                assert!(
                    progress["delivery_review_disposition"]
                        .get("request_id")
                        .is_none()
                );
                assert!(
                    progress["delivery_review_disposition"]
                        .get("answer_id")
                        .is_none()
                );
                assert_eq!(
                    progress["warnings"][0]["code"],
                    if version < 4 {
                        "LEGACY_WARNING"
                    } else {
                        "MIGRATION_TEST"
                    }
                );
            }
        }
    }
}
