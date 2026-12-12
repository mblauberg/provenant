pub(super) fn copy_store(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir(destination)?;
    std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o700))?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_store(&source_path, &destination_path)?;
        } else {
            std::fs::copy(&source_path, &destination_path)?;
        }
    }
    Ok(())
}

#[test]
#[ignore = "manual whole-tick CPU profile at graph scale"]
#[allow(clippy::disallowed_methods)]
#[allow(
    clippy::print_stderr,
    reason = "this ignored test prints its CPU report"
)]
fn whole_tick_cpu_at_two_thousand_settled_and_five_live_graphs()
-> Result<(), Box<dyn std::error::Error>> {
    const TEST: &str = "fabric::peer_tests::tick_profile_tests::whole_tick_cpu_at_two_thousand_settled_and_five_live_graphs";
    if provenant_cli::fabric::in_lane() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST, "--ignored", "--nocapture"])
            .env_remove(provenant_core::consumer_env::LANE_DEPTH)
            .env_remove(provenant_core::consumer_env::PARENT_ATTEMPT_ID)
            .env_remove(provenant_core::STATE_DIRECTORY_ENV)
            .env_remove(provenant_core::RUN_STATE_DIRECTORY_ENV)
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.lines().any(|line| line == "running 1 test"),
            "{stdout}"
        );
        use std::io::Write;
        std::io::stderr().lock().write_all(stdout.as_bytes())?;
        std::io::stderr().lock().write_all(&output.stderr)?;
        return Ok(());
    }

    use provenant_core::{CancelToken, Clock, WaitBudget};
    use provenant_fabric_runtime::graph::{self, GraphJournal};
    use provenant_os::clock::SystemClock;
    use std::time::Instant;

    let rig = crate::worktree_tests::support::TestRig::new()?;
    let roots = crate::roots::child(&rig.home, &rig.assets, rig.state.clone())?;
    let common = rig.project.join(".git").canonicalize()?;
    let binding =
        provenant_config::bind_project(&roots, provenant_config::ProjectLocation::new(common)?)?;
    let project = binding.project_id();
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 30)?;
    let now = clock.wall_now()?;
    let seed_id = "scale-seed";
    let seed_document: graph::GraphDocument = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "graph_id": seed_id,
        "nodes": [{
            "id": "gate",
            "kind": "gate",
            "access": "read_only",
            "condition": {"type": "budget"}
        }]
    }))?;
    let seed_digest = graph::graph_plan_digest(&seed_document)?.to_string();
    let seed_checkpoint: graph::GraphCheckpoint = serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "graph_id": seed_id,
        "plan_digest": seed_digest,
        "nodes": [{"id": "gate", "state": "pending", "worktree": null, "attempts": []}]
    }))?;
    let seed_execution = graph::GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: None,
        directory: rig.project.clone(),
        document: seed_document.clone(),
    };
    let mut journal =
        graph::FileJournal::open(&roots.state, project, seed_id, budget, &cancel, &clock)?;
    journal.bind(seed_execution)?;
    journal.save(&seed_checkpoint)?;
    drop(journal);

    let resolved = crate::roots::Resolved {
        assets: rig.assets.clone(),
        home: rig.home.clone(),
        project: rig.project.clone(),
        roots: roots.clone(),
        claude_config: None,
        codex_home: None,
    };
    let seeded = crate::fabric::tick_graphs(
        &resolved,
        now,
        &super::FreeWorkers,
        provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(u64::MAX)),
    )?;
    assert_eq!(
        seeded.advanced, 1,
        "gate fixture must settle the seed graph"
    );
    let mut terminal = graph::FileJournal::read_checkpoint(&roots.state, project, seed_id)?
        .ok_or("settled seed checkpoint missing")?;
    let mut execution = graph::FileJournal::execution(&roots.state, project, seed_id)?
        .ok_or("seed execution missing")?;
    let graph_directory = roots
        .state
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    let stored_seed: serde_json::Value = serde_json::from_slice(&std::fs::read(
        graph_directory.join(format!("graph-{seed_id}.json")),
    )?)?;
    let stored_version = stored_seed["schema_version"]
        .as_u64()
        .ok_or("checkpoint schema")?;

    for number in 0..2_000 {
        let id = format!("settled-{number:04}");
        terminal.graph_id = id.clone();
        execution.document.graph_id = id.clone();
        terminal.plan_digest = graph::graph_plan_digest(&execution.document)?.to_string();
        let digest = graph::checkpoint_digest(&terminal, &execution)?.to_string();
        let envelope = serde_json::json!({
            "schema_version": stored_version,
            "digest": digest,
            "checkpoint": terminal,
            "execution": execution
        });
        std::fs::write(
            graph_directory.join(format!("graph-{id}.json")),
            serde_json::to_vec(&envelope)?,
        )?;
    }

    let future = now.checked_add(provenant_core::DurationMicros::from_seconds(3_600)?)?;
    let tick_directory =
        provenant_config::private_directory(&roots.state.as_path().join("tick"), true)?;
    crate::tick::publish(
        &tick_directory,
        "cadence.json",
        "tick-cadence",
        &serde_json::json!({ "next_gc_at": future }),
    )?;
    for number in 0..5 {
        let id = format!("live-{number}");
        let mut document = seed_document.clone();
        document.graph_id = id.clone();
        let plan_digest = graph::graph_plan_digest(&document)?.to_string();
        let checkpoint: graph::GraphCheckpoint = serde_json::from_value(serde_json::json!({
            "schema_version": 2,
            "graph_id": id,
            "plan_digest": plan_digest,
            "wake_at": future,
            "nodes": [{"id": "gate", "state": "pending", "worktree": null, "attempts": []}]
        }))?;
        let execution = graph::GraphExecution {
            peer_origin_context: None,
            peer_submission_digest: None,
            requester_path: None,
            extra: Default::default(),
            bases: None,
            directory: rig.project.clone(),
            document,
        };
        let mut journal = graph::FileJournal::open(
            &roots.state,
            project,
            &checkpoint.graph_id,
            budget,
            &cancel,
            &clock,
        )?;
        journal.bind(execution)?;
        journal.save(&checkpoint)?;
        drop(journal);
    }
    assert_eq!(
        graph::FileJournal::pending_graph_ids(&roots.state, project)?.len(),
        5
    );

    graph::take_checkpoint_read_ids();
    let before = crate::fabric::tick_graphs(
        &resolved,
        clock.wall_now()?,
        &super::FreeWorkers,
        provenant_core::Deadline::at(provenant_core::MonoTime::from_micros(u64::MAX)),
    )?;
    assert!(before.errors.is_empty(), "{:?}", before.errors);
    let reads = graph::take_checkpoint_read_ids();
    let read_ids: std::collections::BTreeSet<_> = reads.into_iter().collect();
    let expected_ids: std::collections::BTreeSet<_> =
        (0..5).map(|number| format!("live-{number}")).collect();
    assert_eq!(
        read_ids, expected_ids,
        "only live checkpoints should be decoded"
    );

    let baseline_state = rig.root.join("baseline-state");
    let after_state = rig.root.join("after-state");
    copy_store(&rig.state, &baseline_state)?;
    copy_store(&rig.state, &after_state)?;
    graph::capture_checkpoint_reads("settled-");
    assert!(
        graph::FileJournal::read_checkpoint_for_tick(&roots.state, project, "settled-0000")?
            .is_some()
    );
    let known_reads = graph::finish_checkpoint_read_capture();
    assert_eq!(known_reads.len(), 1);
    assert_eq!(known_reads[0], "settled-0000");
    let globals = provenant_cli::Globals {
        state_dir: Some(after_state.clone()),
        ..Default::default()
    };
    static WORKERS: super::FreeWorkers = super::FreeWorkers;
    let baseline_binary = std::env::var_os("PROVENANT_PROFILE_BASELINE_BIN")
        .map(std::path::PathBuf::from)
        .ok_or("set PROVENANT_PROFILE_BASELINE_BIN to the baseline executable")?;
    let version = std::process::Command::new(&baseline_binary)
        .arg("--version")
        .output()?;
    assert!(version.status.success(), "baseline version query failed");
    let run_baseline = |state: &std::path::Path| -> Result<(), Box<dyn std::error::Error>> {
        let output = std::process::Command::new(&baseline_binary)
            .arg("--state-dir")
            .arg(state)
            .args(["tick", "--json"])
            .output()?;
        assert!(
            output.status.success(),
            "baseline tick failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    run_baseline(&baseline_state)?;
    let mut baseline_samples = Vec::new();
    for _ in 0..3 {
        let cpu_before = provenant_os::sys::resources::cpu_millis();
        let started = Instant::now();
        run_baseline(&baseline_state)?;
        baseline_samples.push((
            provenant_os::sys::resources::cpu_millis().saturating_sub(cpu_before),
            started.elapsed().as_micros(),
        ));
    }
    graph::capture_checkpoint_reads("settled-");
    let warmup_status = crate::tick::run_selected(&globals, &WORKERS, &[]);
    let reads = graph::finish_checkpoint_read_capture();
    assert_eq!(warmup_status, 0, "current tick warmup failed");
    assert!(
        reads.is_empty(),
        "whole tick decoded settled checkpoints: {reads:?}"
    );
    let mut after_samples = Vec::new();
    for _ in 0..3 {
        let cpu_before = provenant_os::sys::resources::cpu_millis();
        let started = Instant::now();
        graph::capture_checkpoint_reads("settled-");
        let status = crate::tick::run_selected(&globals, &WORKERS, &[]);
        let reads = graph::finish_checkpoint_read_capture();
        after_samples.push((
            provenant_os::sys::resources::cpu_millis().saturating_sub(cpu_before),
            started.elapsed().as_micros(),
            status,
        ));
        assert_eq!(status, 0, "current tick iteration failed");
        assert!(
            reads.is_empty(),
            "whole tick decoded settled checkpoints: {reads:?}"
        );
    }
    eprintln!(
        "whole tick fixture settled=2000 live=5 baseline={} cpu_ms/wall_us={baseline_samples:?} current_source={} cpu_ms/wall_us/status={after_samples:?}",
        String::from_utf8_lossy(&version.stdout).trim(),
        env!("CARGO_PKG_VERSION"),
    );
    Ok(())
}
