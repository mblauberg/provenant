#[allow(unused_imports)]
use super::*;
#[allow(unused_imports)] // The custom worktree driver includes this module without libtest.
use provenant_fabric_runtime::graph;

#[test]
fn tick_advances_due_and_cancelled_graphs_and_skips_future_and_busy_graphs()
-> Result<(), Box<dyn std::error::Error>> {
    if host_test(
        "fabric::peer_tests::tick_tests::tick_advances_due_and_cancelled_graphs_and_skips_future_and_busy_graphs",
    )? {
        return Ok(());
    }
    use provenant_fabric_runtime::graph::{self, GraphJournal};
    let rig = crate::worktree_tests::support::TestRig::new()?;
    let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
    let context = Context::open(roots.clone(), &rig.home, &rig.project)?;
    let project = context.identity.project;
    let clock = SystemClock;
    let now = clock.wall_now()?;
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 10)?;
    let future = now.checked_add(provenant_core::DurationMicros::from_seconds(3600)?)?;
    for id in ["a-busy", "b-due", "c-future", "d-cancelled"] {
        let document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
            "schema_version":1, "graph_id":id,
            "nodes":[{"id":"choose","kind":"gate","access":"read_only",
                "condition":{"type":"budget"}}]
        }))?;
        let plan_digest = graph::graph_plan_digest(&document)?.to_string();
        let mut checkpoint: graph::GraphCheckpoint = serde_json::from_value(serde_json::json!({
            "schema_version":2, "graph_id":id, "plan_digest":plan_digest,
            "wake_at": (id == "c-future").then_some(future),
            "nodes":[{"id":"choose","state":"pending","worktree":null,"attempts":[]}]
        }))?;
        let mut journal =
            graph::FileJournal::open(&roots.state, project, id, budget, &cancel, &clock)?;
        journal.bind(graph::GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: None,
            directory: rig.project.clone(),
            document: document.clone(),
        })?;
        if id == "d-cancelled" {
            checkpoint.cancelled = true;
        }
        journal.save(&checkpoint)?;
    }
    let busy = graph::FileJournal::open(&roots.state, project, "a-busy", budget, &cancel, &clock)?;
    let resolved = crate::roots::Resolved {
        assets: rig.project.clone(),
        home: rig.home.clone(),
        project: rig.project.clone(),
        roots: roots.clone(),
        claude_config: None,
        codex_home: None,
    };
    let report = tick_graphs(
        &resolved,
        now,
        &FreeWorkers,
        provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(u64::MAX)),
    )?;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.advanced, 2);
    let due = graph::FileJournal::read_checkpoint(&roots.state, project, "b-due")?
        .ok_or("missing due graph")?;
    assert_eq!(due.nodes[0].state, graph::NodeState::Succeeded);
    assert_eq!(
        due.nodes[0]
            .outputs
            .as_ref()
            .and_then(|outputs| outputs.verdict.as_deref()),
        Some("PASS")
    );
    assert!(due.wake_at.is_none());
    let cancelled = graph::FileJournal::read_checkpoint(&roots.state, project, "d-cancelled")?
        .ok_or("missing cancelled graph")?;
    assert_eq!(cancelled.nodes[0].state, graph::NodeState::Skipped);
    assert_eq!(
        cancelled.nodes[0].skip_reason.as_deref(),
        Some("graph cancelled")
    );
    for id in ["a-busy", "c-future"] {
        let checkpoint = graph::FileJournal::read_checkpoint(&roots.state, project, id)?
            .ok_or("missing graph")?;
        assert_eq!(checkpoint.nodes[0].state, graph::NodeState::Pending);
    }
    // Restart picks up a previously busy journal once its existing owner exits.
    drop(busy);
    let next = tick_graphs(
        &resolved,
        clock.wall_now()?,
        &FreeWorkers,
        provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(u64::MAX)),
    )?;
    assert!(next.errors.is_empty(), "{:?}", next.errors);
    assert_eq!(next.advanced, 1);
    let idle = tick_graphs(
        &resolved,
        clock.wall_now()?,
        &FreeWorkers,
        provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(u64::MAX)),
    )?;
    assert_eq!(idle.advanced, 0);
    assert!(idle.errors.is_empty());
    Ok(())
}

/// Seed a graph that still carries a queued steer, so tick discovers it.
fn seed_pending_steer_graph(
    roots: &provenant_core::Roots,
    project: provenant_core::ProjectId,
    id: &str,
    node_state: &str,
    worktree: &std::path::Path,
    attempt_host: Option<provenant_core::HostId>,
) -> Result<(), Box<dyn std::error::Error>> {
    use provenant_fabric_runtime::graph::{self, GraphJournal, NodeState};

    let document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version":1, "graph_id":id,
        "nodes":[{"id":"choose","access":"read_only","prompt":"work",
            "route":{"adapter":"fixture","model":"fixture/model"}}]
    }))?;
    let plan_digest = graph::graph_plan_digest(&document)?.to_string();
    let launch_actor = provenant_core::ActorId::from_bytes([2; 16]);
    let attempts = if node_state == "blocked" {
        serde_json::json!([{
            "key":{"graph_id":id,"node_id":"choose","route_index":0,"attempt":1},
            "launched":true,
            "route":{"adapter":"fixture","model":"fixture/model"},
            "state":"running",
            "attempt_ref":format!("{}/17", attempt_host.expect("blocked test host")),
            "outcome":null,
            "launch_actor":launch_actor.to_string(),
            "input_manifest":{
                "schema_version":1,
                "source_commit":null,
                "review_base":null,
                "integration_base":null,
                "applied_route":null,
                "inputs":[],
                "omitted":0
            }
        }])
    } else {
        serde_json::json!([])
    };
    let mut checkpoint: graph::GraphCheckpoint = serde_json::from_value(serde_json::json!({
        "schema_version":2, "graph_id":id, "plan_digest":plan_digest,
        "nodes":[{"id":"choose","state":node_state,"worktree":null,"attempts":attempts,
            "advance_code": (node_state == "blocked").then_some("observation_refused"),
            "advance_note": (node_state == "blocked").then_some("fixture observation refusal")}]
    }))?;
    let launch_operation = checkpoint.nodes[0]
        .attempts
        .first()
        .map(|attempt| {
            super::super::graph_execution::graph_operation("graph-attempt-operation", &attempt.key)
        })
        .transpose()?
        .unwrap_or(provenant_core::OperationId::parse("seed-launch")?);
    // A queued steer keeps the graph pending after all nodes have settled.
    let work_key = provenant_records::WorkKey::new(project, id, "choose", 1)?;
    let operation = provenant_core::OperationId::parse("seed-steer")?;
    let requester_host = attempt_host.unwrap_or(provenant_core::HostId::from_bytes([1; 16]));
    let requester_actor =
        provenant_fabric_runtime::identity::Address::new(requester_host, "chair")?.actor;
    checkpoint
        .pending_steers
        .enqueue(
            operation.to_string(),
            graph::PendingGraphSteer {
                operation_id: operation,
                caller_operation_id: None,
                work_key: work_key.clone(),
                graph_context: provenant_fabric_runtime::control::GraphSteerContext {
                    launch_actor,
                    launch_operation,
                    origin_work_key: work_key,
                },
                requester_host,
                requester_agent: "chair".into(),
                requester_actor,
                text: "continue".into(),
                now: false,
                refusal: None,
            },
        )
        .map_err(|_| "seed pending steer")?;
    let clock = SystemClock;
    let cancel = CancelToken::new();
    let mut journal = graph::FileJournal::open(
        &roots.state,
        project,
        id,
        WaitBudget::cli(clock.mono_now(), 10)?,
        &cancel,
        &clock,
    )?;
    journal.bind(graph::GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: None,
        directory: worktree.to_owned(),
        document,
    })?;
    journal.save(&checkpoint)?;
    let expected: NodeState = serde_json::from_value(serde_json::json!(node_state))?;
    assert_eq!(checkpoint.nodes[0].state, expected);
    Ok(())
}

#[test]
fn tick_refuses_steer_for_blocked_node_with_nonterminal_attempt()
-> Result<(), Box<dyn std::error::Error>> {
    if host_test(
        "fabric::peer_tests::tick_tests::tick_refuses_steer_for_blocked_node_with_nonterminal_attempt",
    )? {
        return Ok(());
    }
    let rig = crate::worktree_tests::support::TestRig::new()?;
    let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
    let context = Context::open(roots.clone(), &rig.home, &rig.project)?;
    let project = context.identity.project;
    // A pause must not hold a settled graph idle with its steer pending.
    for (id, paused) in [("blocked-steer", false), ("paused-steer", true)] {
        seed_pending_steer_graph(
            &roots,
            project,
            id,
            "blocked",
            &rig.project,
            Some(context.identity.host),
        )?;
        if paused {
            let clock = SystemClock;
            let cancel = CancelToken::new();
            let mut journal = graph::FileJournal::open(
                &roots.state,
                project,
                id,
                WaitBudget::cli(clock.mono_now(), 10)?,
                &cancel,
                &clock,
            )?;
            let mut checkpoint = graph::GraphJournal::load(&mut journal, id)?.ok_or("seeded graph")?;
            checkpoint.set_pause(
                provenant_records::pause::PauseCause::BudgetExceeded,
                "fixture pause",
            );
            graph::GraphJournal::save(&mut journal, &checkpoint)?;
        }
    }
    let resolved = crate::roots::Resolved {
        assets: rig.project.clone(),
        home: rig.home.clone(),
        project: rig.project.clone(),
        roots: roots.clone(),
        claude_config: None,
        codex_home: None,
    };
    let report = tick_graphs(
        &resolved,
        SystemClock.wall_now()?,
        &FreeWorkers,
        provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(u64::MAX)),
    )?;
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    for id in ["blocked-steer", "paused-steer"] {
    let checkpoint = graph::FileJournal::read_checkpoint(&roots.state, project, id)?
        .ok_or("blocked graph")?;
    let node = &checkpoint.nodes[0];
    assert_eq!(node.state, graph::NodeState::Blocked);
    assert_eq!(node.attempts.len(), 1, "the tick did not relaunch the node");
    assert_eq!(node.attempts[0].state, graph::AttemptState::Running);
    let expected_attempt_ref = format!("{}/17", context.identity.host);
    assert_eq!(
        node.attempts[0].attempt_ref.as_deref(),
        Some(expected_attempt_ref.as_str())
    );
    let queued = checkpoint
        .pending_steers
        .get("seed-steer")
        .ok_or("refused steer remains inspectable")?;
    assert_eq!(
        queued.refusal,
        Some(graph::PendingSteerRefusal::TargetChanged),
        "settled graphs refuse the queued steer instead of delivering it"
    );
    assert_eq!(
        checkpoint.pending_steers.len(),
        1,
        "the steer was not delivered"
    );
    assert!(!checkpoint.pending_steers.has_pending(), "{id}");
    }
    Ok(())
}

#[test]
fn tick_auto_settles_finished_graphs_with_removed_worktrees()
-> Result<(), Box<dyn std::error::Error>> {
    if host_test(
        "fabric::peer_tests::tick_tests::tick_auto_settles_finished_graphs_with_removed_worktrees",
    )? {
        return Ok(());
    }
    let rig = crate::worktree_tests::support::TestRig::new()?;
    let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
    let context = Context::open(roots.clone(), &rig.home, &rig.project)?;
    let project = context.identity.project;
    let gone = rig.root.join("removed-worktree");
    seed_pending_steer_graph(&roots, project, "settled-ok", "succeeded", &gone, None)?;
    seed_pending_steer_graph(&roots, project, "settled-bad", "failed", &gone, None)?;
    let resolved = crate::roots::Resolved {
        assets: rig.project.clone(),
        home: rig.home.clone(),
        project: rig.project.clone(),
        roots: roots.clone(),
        claude_config: None,
        codex_home: None,
    };
    let clock = SystemClock;
    let report = tick_graphs(
        &resolved,
        clock.wall_now()?,
        &FreeWorkers,
        provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(u64::MAX)),
    )?;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
    assert!(
        report
            .warnings
            .iter()
            .all(|warning| warning.contains("worktree removed after settlement"))
    );

    let ok = graph::FileJournal::read_checkpoint(&roots.state, project, "settled-ok")?
        .ok_or("settled graph")?;
    assert!(!ok.cancelled);
    let ok_run = graph_snapshot(ok);
    assert_eq!(ok_run.status, graph::GraphStatus::Complete);
    assert_eq!(ok_run.outcome, Some(graph::GraphOutcome::Succeeded));

    let bad = graph::FileJournal::read_checkpoint(&roots.state, project, "settled-bad")?
        .ok_or("stopped graph")?;
    assert!(bad.cancelled);
    assert_eq!(
        bad.cancel_reason.as_deref(),
        Some("worktree removed after settlement")
    );
    let bad_run = graph_snapshot(bad);
    assert_eq!(bad_run.status, graph::GraphStatus::Cancelled);
    assert_eq!(bad_run.outcome, None);

    // Auto-settled graphs leave the pending set: no repeated warnings.
    let again = tick_graphs(
        &resolved,
        clock.wall_now()?,
        &FreeWorkers,
        provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(u64::MAX)),
    )?;
    assert!(again.errors.is_empty(), "{:?}", again.errors);
    assert!(again.warnings.is_empty(), "{:?}", again.warnings);
    Ok(())
}

#[test]
fn live_custody_lease_blocks_auto_settlement() -> Result<(), Box<dyn std::error::Error>> {
    if host_test("fabric::peer_tests::tick_tests::live_custody_lease_blocks_auto_settlement")? {
        return Ok(());
    }
    let rig = crate::worktree_tests::support::TestRig::new()?;
    let roots = crate::roots::child(&rig.home, &rig.project, rig.state.clone())?;
    let context = Context::open(roots.clone(), &rig.home, &rig.project)?;
    let project = context.identity.project;
    let gone = rig.root.join("removed-worktree-held");
    let id = "held-lease";
    seed_pending_steer_graph(&roots, project, id, "succeeded", &gone, None)?;

    let clock = SystemClock;
    let cancel = CancelToken::new();
    let call = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let ledger = provenant_fabric_store::HostStore::open(&roots.state, &call)?;
    ledger.acquire_custody(
        project,
        &provenant_records::custody::Subject::new(
            provenant_records::custody::SubjectKind::Graph,
            id,
        ),
        &provenant_records::custody::Holder::Chair {
            chair: provenant_cli::fabric::current_chair(&context)?,
        },
        provenant_records::custody::Origin::Provenant,
        &call,
    )?;
    drop(ledger);

    let resolved = crate::roots::Resolved {
        assets: rig.project.clone(),
        home: rig.home.clone(),
        project: rig.project.clone(),
        roots: roots.clone(),
        claude_config: None,
        codex_home: None,
    };
    let report = tick_graphs(
        &resolved,
        clock.wall_now()?,
        &FreeWorkers,
        provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(u64::MAX)),
    )?;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("worktree is missing")),
        "{:?}",
        report.warnings
    );
    let checkpoint =
        graph::FileJournal::read_checkpoint(&roots.state, project, id)?.ok_or("held graph")?;
    assert!(checkpoint.pending_steers.has_pending());
    assert!(!checkpoint.cancelled);
    Ok(())
}
