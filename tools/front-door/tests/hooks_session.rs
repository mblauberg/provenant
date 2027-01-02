// Integration fixtures use real UTC timestamps in their filesystem records.
#![allow(clippy::disallowed_methods)]

//! Claude Code hooks that report and keep session state, and that route
//! worktree creation and removal through the worktree owner.
use crate::support;
use provenant_core::{CancelToken, Clock, ProjectId, RootInputs, WaitBudget};
use provenant_os::clock::SystemClock;
use provenant_workflow::session::{HostSessionId, SessionStore};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use support::{Result, TestRig, call, code, git, json_lines};

const BINARY: &str = env!("CARGO_BIN_EXE_provenant");

fn binding(rig: &TestRig) -> Result<(provenant_core::Roots, ProjectId)> {
    fs::create_dir_all(&rig.state)?;
    fs::set_permissions(&rig.state, fs::Permissions::from_mode(0o700))?;
    let mut inputs = RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let common = fs::canonicalize(rig.project.join(".git"))?;
    let bound =
        provenant_config::bind_project(&roots, provenant_config::ProjectLocation::new(common)?)?;
    Ok((roots, bound.project_id()))
}
fn store(rig: &TestRig, session: &str) -> Result<SessionStore> {
    let (roots, project) = binding(rig)?;
    Ok(SessionStore::new(
        roots.state,
        project,
        HostSessionId::parse(session)?,
    ))
}
fn save(store: &SessionStore, text: &str) -> Result {
    let clock = SystemClock::new();
    store.save(
        text.as_bytes(),
        WaitBudget::cli(clock.mono_now(), 1)?,
        &CancelToken::new(),
        &clock,
    )?;
    Ok(())
}
fn run_hook(rig: &TestRig, name: &str, input: &Value) -> Result<provenant_os::exec::ExecOutcome> {
    rig.execute(
        Path::new(BINARY),
        &["hook", "claude", name],
        Some(&serde_json::to_vec(input)?),
    )
}
fn start(rig: &TestRig, session: &str, source: &str) -> Value {
    json!({"hook_event_name":"SessionStart","session_id":session,"cwd":rig.project,"source":source})
}
fn context(output: &provenant_os::exec::ExecOutcome) -> Result<String> {
    let value: Value = serde_json::from_slice(&output.stdout.bytes)?;
    Ok(value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .ok_or("additionalContext")?
        .to_owned())
}
fn checkpoint_text(store: &SessionStore) -> Result<String> {
    Ok(store.read()?.ok_or("checkpoint missing")?.markdown)
}
/// One queued lane in the project's attempt store: its work key and attempt.
struct Lane {
    key: provenant_records::WorkKey,
    attempt: String,
}

fn create_lane(rig: &TestRig) -> Result<Lane> {
    create_numbered_lane(rig, 0)
}

fn create_numbered_lane(rig: &TestRig, seed: u8) -> Result<Lane> {
    use provenant_core::{ActorId, AttemptId, Digest, OperationId};
    use provenant_records::CanonicalV1;
    use provenant_run as run;
    let identity = rig.command(&["fabric", "identity", "--json"])?;
    assert_eq!(code(&identity), 0);
    let (roots, project_id) = binding(rig)?;
    let context = run::ExecutionContext {
        state_root: roots.state,
        project_id,
        actor_id: ActorId::from_bytes([1; 16]),
        read_prompts: false,
    };
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = run::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = run::RunStore::open(&context, &call)?;
    let attempt_id = AttemptId::from_bytes([seed + 4; 16]);
    let graph = format!("lane-{seed}");
    let record = store.create(
        &run::PreparedRun {
            attempt_id,
            operation_id: OperationId::parse(&format!("hook-lane-{seed}"))?,
            request: run::CanonicalRequest {
                extra: Default::default(),
                chair: None,
                fresh_continuation: None,
                schema_version: 1,
                task: run::TaskRequest {
                    limit_extensions: Default::default(),
                    context: Some(provenant_records::run::WorkContext {
                        graph_id: Some(graph),
                        node_id: Some("node".into()),
                        attempt: Some(1),
                        ..Default::default()
                    }),
                    extra: Default::default(),
                    build_heavy: false,
                    title: None,
                    base: None,
                    fixture: None,
                    head: None,
                    source_head: None,
                    base_ref: None,
                    profile: Default::default(),
                    prompt_digest: CanonicalV1::file_digest(b"existing lane"),
                    route: run::RequestedRoute::Named {
                        required_family: None,
                        extra: Default::default(),
                        name: "utility".into(),
                        effort: None,
                    },
                    account: None,
                    authority_digest: Digest::from_bytes([5; 32]),
                    writer: None,
                    deliver: None,
                    provider_timeout_seconds: 60,
                    delivery_id: None,
                    access: Default::default(),
                },
                parent: None,
                lane_depth: Some(1),
                parent_attempt: None,
            },
            prompt: "existing lane".into(),
            created_at: clock.wall_now()?,
        },
        &call,
    )?;
    // Keep the writer connection alive until the lane is read.
    std::mem::forget(store);
    Ok(Lane {
        key: record.key,
        attempt: attempt_id.to_string(),
    })
}

#[test]
fn session_start_warns_once_only_when_disk_is_below_headroom() -> Result {
    let mut rig = TestRig::new()?;
    binding(&rig)?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nfree_floor='1B'\ncritical_free='0B'\n",
    )?;
    for source in ["startup", "compact"] {
        let hook = if source == "compact" {
            "compact"
        } else {
            "session-start"
        };
        let output = run_hook(&rig, hook, &start(&rig, "disk-session", source))?;
        assert_eq!(code(&output), 0);
        assert!(!context(&output)?.contains("Disk pressure on "));
    }
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nfree_floor='18446744073709551615B'\ncritical_free='0B'\n",
    )?;
    for source in ["startup", "compact"] {
        let hook = if source == "compact" {
            "compact"
        } else {
            "session-start"
        };
        let output = run_hook(&rig, hook, &start(&rig, "disk-session", source))?;
        assert_eq!(code(&output), 0);
        let text = context(&output)?;
        let lines: Vec<_> = text
            .lines()
            .filter(|line| line.starts_with("Disk pressure on "))
            .collect();
        assert_eq!(lines.len(), 1, "{text}");
        if let Some(line) = lines.first() {
            assert!(line.contains("gc.free_floor"));
        }
    }
    for (hook, event) in [("pre-compact", "PreCompact"), ("stop", "Stop")] {
        let input = json!({"hook_event_name":event,"session_id":"disk-session","cwd":rig.project});
        let output = run_hook(&rig, hook, &input)?;
        assert_eq!(code(&output), 0);
        assert!(!String::from_utf8_lossy(&output.stdout.bytes).contains("Disk pressure on "));
        assert!(!String::from_utf8_lossy(&output.stderr.bytes).contains("Disk pressure on "));
    }
    let declared = rig.lane_project()?;
    rig.env.push(declared);
    rig.env.push(("PROVENANT_LANE_DEPTH".into(), "1".into()));
    for (hook, source) in [("session-start", "startup"), ("compact", "compact")] {
        let output = run_hook(&rig, hook, &start(&rig, "disk-session", source))?;
        assert_eq!(code(&output), 0);
        assert!(output.stdout.bytes.is_empty());
        assert!(output.stderr.bytes.is_empty());
    }
    Ok(())
}

#[test]
fn chair_session_hooks_are_silent_in_lanes() -> Result {
    let mut rig = TestRig::new()?;
    binding(&rig)?;

    // A chair session still receives its normal checkpoint context.
    let chair = run_hook(
        &rig,
        "session-start",
        &start(&rig, "chair-session", "startup"),
    )?;
    assert_eq!(code(&chair), 0);
    assert!(!chair.stdout.bytes.is_empty());

    // The lane marker is set by the launcher. All chair and checkpoint
    // lifecycle handlers must return quietly before reading or mutating state.
    let declared = rig.lane_project()?;
    rig.env.push(declared);
    rig.env
        .push((provenant_core::consumer_env::LANE_DEPTH.into(), "1".into()));
    let lane_hooks = [
        (
            "chair-start",
            json!({"hook_event_name":"SessionStart","session_id":"lane-session","cwd":rig.project}),
        ),
        ("session-start", start(&rig, "lane-session", "startup")),
        ("compact", start(&rig, "lane-session", "compact")),
        (
            "chair-prompt",
            json!({"hook_event_name":"UserPromptSubmit","session_id":"lane-session","cwd":rig.project,"prompt":"lane task"}),
        ),
        (
            "chair-stop",
            json!({"hook_event_name":"Stop","session_id":"lane-session","cwd":rig.project}),
        ),
        (
            "pre-compact",
            json!({"hook_event_name":"PreCompact","session_id":"lane-session","cwd":rig.project}),
        ),
        (
            "stop",
            json!({"hook_event_name":"Stop","session_id":"lane-session","cwd":rig.project}),
        ),
    ];
    for (hook, input) in lane_hooks {
        let output = run_hook(&rig, hook, &input)?;
        assert_eq!(code(&output), 0, "{hook}");
        assert!(output.stdout.bytes.is_empty(), "{hook}: {output:?}");
        assert!(output.stderr.bytes.is_empty(), "{hook}: {output:?}");
    }

    Ok(())
}

/// Run a hook beneath a stand-in for the harness, started with `arguments`.
fn run_hosted_hook(
    rig: &TestRig,
    host: &str,
    arguments: &[&str],
    hook: &str,
    input: &Value,
) -> Result<provenant_os::exec::ExecOutcome> {
    let program = stand_in(rig, host, &format!("'{BINARY}' hook {host} {hook}"))?;
    rig.execute(&program, arguments, Some(&serde_json::to_vec(input)?))
}

/// A program named `name` that runs `command` as its child.
fn stand_in(rig: &TestRig, name: &str, command: &str) -> Result<std::path::PathBuf> {
    let directory = rig.root.join("hosts");
    fs::create_dir_all(&directory)?;
    let program = directory.join(name);
    // The trailing command keeps the shell as the child's parent.
    fs::write(
        &program,
        format!("#!/bin/sh\n{command}\nstatus=$?\nexit $status\n"),
    )?;
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
    Ok(program)
}

/// A one-prompt run can start an interactive session under a name we do not
/// know. That session's chair keeps its text; the run's own hook, started
/// through a shell, stays silent.
#[test]
fn a_chair_nested_in_a_one_prompt_run_keeps_its_session_text() -> Result {
    let rig = TestRig::new()?;
    binding(&rig)?;
    let input = serde_json::to_vec(&start(&rig, "nested", "startup"))?;
    let hook = format!("'{BINARY}' hook codex session-start");
    let nested = stand_in(&rig, "codex-nightly", &hook)?;
    let shell = format!("/bin/sh -c \"{hook}; exit \\$?\"");
    for (command, expected) in [(format!("'{}'", nested.display()), true), (shell, false)] {
        let host = stand_in(&rig, "codex", &command)?;
        let output = rig.execute(&host, &["exec", "review this"], Some(&input))?;
        assert_eq!(code(&output), 0, "{command}: {output:?}");
        if expected {
            assert!(
                context(&output)?.contains("workflow session save"),
                "{command}: {output:?}"
            );
        } else {
            assert!(output.stdout.bytes.is_empty(), "{command}: {output:?}");
        }
    }
    Ok(())
}

// Spec: docs/specs/workflow.md#sessions
#[test]
fn chair_session_hooks_are_silent_in_one_prompt_runs() -> Result {
    let rig = TestRig::new()?;
    binding(&rig)?;
    for (host, arguments) in [
        ("claude", &["--resume", "earlier"][..]),
        ("codex", &[]),
        ("codex", &["--search", "exec", "review this"]),
    ] {
        let input = start(&rig, "chair-session", "startup");
        let output = run_hosted_hook(&rig, host, arguments, "session-start", &input)?;
        assert!(
            context(&output)?.contains("workflow session save"),
            "{host} {arguments:?}: {output:?}"
        );
    }
    let session = "one-prompt";
    let checkpoint = store(&rig, session)?;
    let event = |name: &str| json!({"hook_event_name":name,"session_id":session,"cwd":rig.project});
    for (host, argument) in [("claude", "-p"), ("codex", "exec")] {
        for (hook, input) in [
            ("session-start", start(&rig, session, "startup")),
            ("compact", start(&rig, session, "compact")),
            ("pre-compact", event("PreCompact")),
            ("stop", event("Stop")),
        ] {
            let output = run_hosted_hook(&rig, host, &[argument, "review this"], hook, &input)?;
            assert_eq!(code(&output), 0, "{host} {hook}");
            assert!(output.stdout.bytes.is_empty(), "{host} {hook}: {output:?}");
            assert!(output.stderr.bytes.is_empty(), "{host} {hook}: {output:?}");
        }
        assert!(checkpoint.read_autosave()?.is_none(), "{host}");
    }
    Ok(())
}

#[test]
fn restart_hook_reports_in_flight_lanes_and_prs_named_by_the_chair() -> Result {
    let rig = TestRig::new()?;
    let lane = create_lane(&rig)?;
    let key = lane.key.to_string();
    let checkpoint = store(&rig, "restart-session")?;
    save(
        &checkpoint,
        "Chair notes: delivered PR #7; user approved #1829 only.",
    )?;
    let output = run_hook(
        &rig,
        "session-start",
        &start(&rig, "restart-session", "resume"),
    )?;
    assert_eq!(code(&output), 0, "{:?}", output.stderr.bytes);
    assert!(output.stdout.bytes.len() <= 8192);
    let text = context(&output)?;
    assert!(text.contains("Lanes in flight (1"), "{text}");
    assert!(text.contains(&key), "{text}");
    assert!(text.contains("utility"), "{text}");
    // `pr status` may not exist yet, or may need GitHub; the PR is still named.
    assert!(text.contains("#7"), "{text}");
    assert!(text.contains("user approved #1829 only"), "{text}");
    Ok(())
}

#[test]
fn hints_from_a_hook_on_a_custom_store_carry_its_state_dir() -> Result {
    let rig = TestRig::new()?;
    // The rig's env resolves rig.state by default, so use a different store:
    // only a non-default --state-dir belongs in the rendered commands.
    let custom_state = rig.root.join("custom-state");
    provenant_os::fixture::private_state_dir(&custom_state)?;
    let mut inputs = RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(custom_state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let common = fs::canonicalize(rig.project.join(".git"))?;
    let bound =
        provenant_config::bind_project(&roots, provenant_config::ProjectLocation::new(common)?)?;
    let custom_store = SessionStore::new(
        roots.state,
        bound.project_id(),
        HostSessionId::parse("custom-session")?,
    );
    save(&custom_store, "Chair notes: delivered PR #7.")?;
    let state = custom_state.to_str().ok_or("state path is not UTF-8")?;
    let input = serde_json::to_vec(&start(&rig, "custom-session", "resume"))?;
    let output = rig.execute(
        Path::new(BINARY),
        &["--state-dir", state, "hook", "claude", "session-start"],
        Some(&input),
    )?;
    assert_eq!(code(&output), 0, "{:?}", output.stderr.bytes);
    assert!(output.stdout.bytes.len() <= 8192);
    let text = context(&output)?;
    let prefix = format!("provenant --state-dir '{state}'");
    assert!(
        text.contains(&format!(
            "Save: {prefix} workflow session save custom-session --file <checkpoint.md> --client claude"
        )),
        "{text}"
    );
    // A resume checkpoint prints a save hint; every runnable command it prints
    // must keep the same store scope the hook used.
    for line in text.lines().filter(|line| line.contains("provenant ")) {
        assert!(line.contains("--state-dir"), "{line}");
    }
    Ok(())
}

#[test]
fn hook_save_round_trips_from_a_non_git_project_directory() -> Result {
    let rig = TestRig::new()?;
    let project = rig.root.join("personal");
    fs::create_dir(&project)?;
    let mut inputs = RootInputs::new(rig.home.clone(), project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    provenant_config::bind_project(&roots, provenant_config::ProjectLocation::new(&project)?)?;
    let input = json!({
        "hook_event_name":"SessionStart",
        "session_id":"non-git-session",
        "cwd":project,
        "source":"startup"
    });
    let hook = run_hook(&rig, "session-start", &input)?;
    assert_eq!(code(&hook), 0, "{:?}", hook.stderr.bytes);
    let hook_context = context(&hook)?;
    // The formatter drops --project when it equals the environment default:
    // this hook's event cwd is the non-Git directory itself. The save hint is
    // still complete and runnable from there.
    assert!(
        hook_context.contains(
            "Save: provenant workflow session save non-git-session --file <checkpoint.md> --client claude"
        ),
        "{hook_context}"
    );
    assert!(!hook_context.contains("--project '"), "{hook_context}");

    let file = rig.root.join("checkpoint.md");
    fs::write(&file, "Chair notes from a non-Git directory.")?;
    let saved = std::process::Command::new(BINARY)
        .current_dir(&project)
        .env_clear()
        .envs(rig.env.iter().cloned())
        .args([
            "--state-dir",
            rig.state.to_str().ok_or("state path is not UTF-8")?,
            "--project",
            project.to_str().ok_or("project path is not UTF-8")?,
            "workflow",
            "session",
            "save",
            "non-git-session",
            "--file",
            file.to_str().ok_or("checkpoint path is not UTF-8")?,
            "--client",
            "claude",
        ])
        .output()?;
    assert!(
        saved.status.success(),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );

    let mut input = input;
    input["source"] = json!("resume");
    let restarted = run_hook(&rig, "session-start", &input)?;
    assert_eq!(code(&restarted), 0, "{:?}", restarted.stderr.bytes);
    assert!(context(&restarted)?.contains("Chair notes from a non-Git directory."));
    Ok(())
}

#[test]
fn a_damaged_autosave_leaves_the_chair_notes_visible_at_session_start() -> Result {
    let rig = TestRig::new()?;
    save(
        &store(&rig, "damaged-session")?,
        "Chair notes: user approved #1829 only.",
    )?;
    let directory = checkpoint_file(&rig, "damaged-session")?
        .parent()
        .map(Path::to_path_buf)
        .ok_or("session directory")?;
    fs::write(directory.join("autosave.md"), [0xff, 0xfe])?;
    let output = run_hook(
        &rig,
        "session-start",
        &start(&rig, "damaged-session", "resume"),
    )?;
    assert_eq!(code(&output), 0, "{:?}", output.stderr.bytes);
    assert!(output.stdout.bytes.len() <= 8192);
    let text = context(&output)?;
    assert!(text.contains("user approved #1829 only"), "{text}");
    assert!(text.contains("\nAutosave unavailable: "), "{text}");
    assert!(text.contains("Checkpoint present"), "{text}");
    Ok(())
}

#[test]
fn restart_hook_ignores_other_start_sources_and_bad_input() -> Result {
    let rig = TestRig::new()?;
    save(&store(&rig, "restart-session")?, "notes")?;
    // The declared command names the action; `Moment::accepts` lists the
    // sources that are supplemental metadata for a restart, `compact` among them.
    for input in [
        start(&rig, "restart-session", "other"),
        json!({"hook_event_name":"PreCompact","session_id":"restart-session","cwd":rig.project}),
        json!({"hook_event_name":"SessionStart","session_id":"BAD ID","cwd":rig.project,"source":"startup"}),
    ] {
        let output = run_hook(&rig, "session-start", &input)?;
        assert_eq!(code(&output), 0);
        assert!(output.stdout.bytes.is_empty(), "{input}");
    }
    Ok(())
}

fn autosave_text(store: &SessionStore) -> Result<String> {
    Ok(store.read_autosave()?.ok_or("autosave missing")?.markdown)
}
fn checkpoint_file(rig: &TestRig, session: &str) -> Result<PathBuf> {
    let (_, project) = binding(rig)?;
    Ok(rig.state.join(format!(
        "workflow/projects/{project}/sessions/{session}/checkpoint.md"
    )))
}

#[test]
fn autosave_never_writes_the_chair_file_and_output_shows_both_parts() -> Result {
    let rig = TestRig::new()?;
    let lane = create_lane(&rig)?.key.to_string();
    let checkpoint = store(&rig, "keep-session")?;
    let chair = "# Chair\nAuthority: user approved #1829 only. PR #9 is mine.\n\n\n";
    save(&checkpoint, chair)?;
    let file = checkpoint_file(&rig, "keep-session")?;
    let before = (fs::read(&file)?, fs::metadata(&file)?.modified()?);
    let input =
        json!({"hook_event_name":"PreCompact","session_id":"keep-session","cwd":rig.project});
    for _ in 0..2 {
        let output = run_hook(&rig, "pre-compact", &input)?;
        assert_eq!(code(&output), 0, "{:?}", output.stderr.bytes);
        // The chair's file is byte-identical and was never rewritten.
        assert_eq!(fs::read(&file)?, before.0);
        assert_eq!(fs::metadata(&file)?.modified()?, before.1);
        assert_eq!(checkpoint_text(&checkpoint)?, chair);
        let saved = autosave_text(&checkpoint)?;
        assert!(saved.contains(&lane), "{saved}");
    }
    // A chair who copied the saved state into their notes keeps it, too.
    let copied = format!("{chair}copy:\n{}", autosave_text(&checkpoint)?);
    save(&checkpoint, &copied)?;
    run_hook(&rig, "pre-compact", &input)?;
    assert_eq!(checkpoint_text(&checkpoint)?, copied);
    // The report carries the chair's notes before the saved state, bounded.
    let output = run_hook(&rig, "compact", &start(&rig, "keep-session", "compact"))?;
    assert!(output.stdout.bytes.len() <= 8192);
    let text = context(&output)?;
    let notes = text
        .find("Authority: user approved #1829 only")
        .ok_or("notes")?;
    let state = text.rfind(&lane).ok_or("state")?;
    assert!(notes < state, "{text}");
    // A chair save replaces only the chair's file; the autosave file stays.
    save(&checkpoint, "fresh notes")?;
    assert_eq!(checkpoint_text(&checkpoint)?, "fresh notes");
    assert!(autosave_text(&checkpoint)?.contains(&lane));
    Ok(())
}

#[test]
fn pre_compact_without_a_checkpoint_saves_state_and_says_notes_are_missing() -> Result {
    let rig = TestRig::new()?;
    binding(&rig)?;
    let checkpoint = store(&rig, "new-session")?;
    let input =
        json!({"hook_event_name":"PreCompact","session_id":"new-session","cwd":rig.project});
    let output = run_hook(&rig, "pre-compact", &input)?;
    assert_eq!(code(&output), 0);
    // Only the hook's file exists; the chair has no checkpoint.
    assert!(checkpoint.read()?.is_none());
    assert!(autosave_text(&checkpoint)?.starts_with("## Provenant session state"));
    let output = run_hook(&rig, "session-start", &start(&rig, "new-session", "resume"))?;
    let text = context(&output)?;
    assert!(text.contains("only automatically saved"), "{text}");
    assert!(
        text.contains("saving needed") || text.contains("still need saving"),
        "{text}"
    );
    Ok(())
}

#[test]
fn stop_hook_refreshes_only_an_existing_quiet_checkpoint() -> Result {
    let rig = TestRig::new()?;
    let checkpoint = store(&rig, "stop-session")?;
    let input = json!({"hook_event_name":"Stop","session_id":"stop-session","cwd":rig.project,"stop_hook_active":false});
    // No checkpoint: a session that never saved one does not get one.
    let output = run_hook(&rig, "stop", &input)?;
    assert_eq!(code(&output), 0);
    assert!(output.stdout.bytes.is_empty());
    assert!(checkpoint.read()?.is_none() && checkpoint.read_autosave()?.is_none());
    // A fresh checkpoint is left alone.
    save(&checkpoint, "notes")?;
    run_hook(&rig, "stop", &input)?;
    assert_eq!(checkpoint_text(&checkpoint)?, "notes");
    assert!(checkpoint.read_autosave()?.is_none());
    // A quiet one gets the state saved beside it, and the chair's file stays.
    let file = checkpoint_file(&rig, "stop-session")?;
    fs::File::options()
        .write(true)
        .open(&file)?
        .set_modified(SystemTime::now() - Duration::from_secs(20 * 60))?;
    let modified = fs::metadata(&file)?.modified()?;
    let output = run_hook(&rig, "stop", &input)?;
    assert_eq!(code(&output), 0);
    assert!(output.stdout.bytes.is_empty());
    assert_eq!(checkpoint_text(&checkpoint)?, "notes");
    assert_eq!(fs::metadata(&file)?.modified()?, modified);
    assert!(autosave_text(&checkpoint)?.contains("Auto-saved: "));
    Ok(())
}

#[test]
fn lane_sessions_report_but_never_write_checkpoint_state() -> Result {
    let mut rig = TestRig::new()?;
    let declared = rig.lane_project()?;
    rig.env.push(declared);
    rig.env
        .push((provenant_core::consumer_env::LANE_DEPTH.into(), "1".into()));
    let checkpoint = store(&rig, "lane-session")?;
    save(&checkpoint, "notes")?;
    let input =
        json!({"hook_event_name":"PreCompact","session_id":"lane-session","cwd":rig.project});
    let output = run_hook(&rig, "pre-compact", &input)?;
    assert_eq!(code(&output), 0);
    assert_eq!(checkpoint_text(&checkpoint)?, "notes");
    assert!(checkpoint.read_autosave()?.is_none());
    Ok(())
}

fn commit_file(rig: &TestRig) -> Result {
    fs::write(rig.project.join("file"), "one")?;
    git(rig, &["add", "file"])?;
    git(
        rig,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
    )?;
    Ok(())
}

#[test]
fn session_worktree_stream_reports_inventory_rows() -> Result {
    let rig = TestRig::new()?;
    commit_file(&rig)?;
    let linked = rig.root.join("streamed-worktree");
    git(
        &rig,
        &[
            "worktree",
            "add",
            "-qb",
            "streamed",
            linked.to_str().ok_or("path")?,
        ],
    )?;
    let output = rig.command(&["worktree", "session-list", "--json"])?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    let events = json_lines(&output.stdout.bytes)?;
    assert!(
        events
            .iter()
            .any(|event| { event["worktree"]["branch"] == "refs/heads/streamed" })
    );
    Ok(())
}

#[test]
fn session_lane_stream_reports_inventory_rows() -> Result {
    let rig = TestRig::new()?;
    let lane = create_lane(&rig)?;
    let output = rig.command(&["status", "--session-stream", "--json"])?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    let events = json_lines(&output.stdout.bytes)?;
    let row = events
        .iter()
        .find_map(|event| event.get("lane"))
        .ok_or("lane row")?;
    assert!(row["reason"].is_string(), "{row}");
    assert_eq!(row["key"], serde_json::to_value(&lane.key)?);
    assert_eq!(row["attempt_id"], lane.attempt);
    Ok(())
}

#[test]
fn session_lane_stream_reports_other_rows_when_one_is_unreadable() -> Result {
    let rig = TestRig::new()?;
    let bad = create_numbered_lane(&rig, 1)?;
    let good = create_numbered_lane(&rig, 2)?;
    let db = rusqlite::Connection::open(rig.state.join("run.sqlite3"))?;
    db.execute(
        "UPDATE attempts SET record=?1 WHERE id=?2",
        rusqlite::params![b"invalid".as_slice(), bad.attempt],
    )?;
    drop(db);
    let output = rig.command(&["status", "--session-stream", "--all", "--json"])?;
    assert_ne!(code(&output), 0, "{output:?}");
    let events = json_lines(&output.stdout.bytes)?;
    assert!(
        events
            .iter()
            .any(|event| event["lane"]["attempt_id"] == good.attempt),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| {
            event["lane"]["attempt_id"] == bad.attempt
                && event["lane"]["state"] == "unreadable"
                && event["lane"]["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("run.sqlite3"))
        }),
        "{events:?}"
    );
    Ok(())
}

#[test]
fn session_lane_stream_rejects_oversized_inventory_page() -> Result {
    let rig = TestRig::new()?;
    create_lane(&rig)?;
    let output = rig.command(&[
        "status",
        "--session-stream",
        "--all",
        "--limit",
        "500",
        "--json",
    ])?;
    assert_ne!(code(&output), 0, "{output:?}");
    let events = json_lines(&output.stdout.bytes)?;
    let diagnostic = format!("{events:?}");
    assert!(diagnostic.contains("--limit"), "{diagnostic}");
    assert!(diagnostic.contains("100"), "{diagnostic}");
    assert!(diagnostic.contains("--cursor"), "{diagnostic}");
    Ok(())
}

#[test]
fn session_lane_stream_cursor_preserves_each_inventory_order() -> Result {
    let rig = TestRig::new()?;
    let oldest = create_numbered_lane(&rig, 1)?;
    let newest = create_numbered_lane(&rig, 2)?;
    let read = |all: bool, cursor: Option<&str>| -> Result<Vec<Value>> {
        let mut args = vec!["status", "--session-stream", "--limit", "1", "--json"];
        if all {
            args.push("--all");
        }
        if let Some(cursor) = cursor {
            args.extend(["--cursor", cursor]);
        }
        let output = rig.command(&args)?;
        assert_eq!(
            code(&output),
            0,
            "{}",
            String::from_utf8_lossy(&output.stderr.bytes)
        );
        output
            .stdout
            .bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).map_err(Into::into))
            .collect()
    };
    for all in [false, true] {
        let first = read(all, None)?;
        assert_eq!(first[0]["total"], 1);
        let cursor = first[0]["next"].as_u64().ok_or("next cursor")?.to_string();
        let second = read(all, Some(&cursor))?;
        assert_eq!(second[0]["total"], 1);
        assert!(second[0]["next"].is_null());
        let first_id = first[1]["lane"]["attempt_id"]
            .as_str()
            .ok_or("first attempt")?;
        let second_id = second[1]["lane"]["attempt_id"]
            .as_str()
            .ok_or("second attempt")?;
        assert_ne!(first_id, second_id);
        let expected = if all {
            [&newest, &oldest]
        } else {
            [&oldest, &newest]
        };
        assert_eq!(
            [first_id.to_owned(), second_id.to_owned()],
            expected.map(|lane| lane.attempt.clone())
        );
    }
    Ok(())
}

fn worktree_input(rig: &TestRig, name: &str) -> Value {
    json!({"hook_event_name":"WorktreeCreate","session_id":"wt-session","cwd":rig.project,"name":name})
}
fn removal_input(rig: &TestRig, path: &Path) -> Value {
    json!({"hook_event_name":"WorktreeRemove","session_id":"wt-session","cwd":rig.project,"worktree_path":path})
}

#[test]
fn worktree_remove_distinguishes_missing_paths_from_other_errors() -> Result {
    let rig = TestRig::new()?;
    let missing = rig.project.join("missing");
    let gone = run_hook(&rig, "worktree-remove", &removal_input(&rig, &missing))?;
    assert_eq!(code(&gone), 0);

    let parent = rig.project.join("private-name");
    fs::write(&parent, "file")?;
    let output = run_hook(
        &rig,
        "worktree-remove",
        &removal_input(&rig, &parent.join("child")),
    )?;
    assert_eq!(code(&output), 2);
    let stderr = String::from_utf8(output.stderr.bytes)?;
    assert!(stderr.contains("NotADirectory"), "{stderr}");
    assert!(!stderr.contains("private-name"), "{stderr}");
    Ok(())
}

#[test]
fn worktree_hook_refuses_a_colliding_branch() -> Result {
    let rig = TestRig::new()?;
    commit_file(&rig)?;
    git(&rig, &["branch", "claude/Bright-fox"])?;
    let output = run_hook(&rig, "worktree-create", &worktree_input(&rig, "bright-fox"))?;
    assert_eq!(code(&output), 2);
    assert!(!rig.project.join(".worktrees/claude-bright-fox").exists());
    Ok(())
}

#[test]
fn worktree_hooks_create_and_remove_through_the_worktree_owner() -> Result {
    let rig = TestRig::new()?;
    commit_file(&rig)?;
    let output = run_hook(&rig, "worktree-create", &worktree_input(&rig, "bright-fox"))?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    let printed = String::from_utf8(output.stdout.bytes)?;
    // Only the path, then a newline, as the host reads it.
    assert_eq!(printed.lines().count(), 1, "{printed:?}");
    let path = PathBuf::from(printed.trim_end());
    assert!(path.is_absolute() && path.is_dir(), "{path:?}");
    assert!(path.ends_with(".worktrees/claude-bright-fox"), "{path:?}");
    // The owner lists it with the branch the hook chose.
    let listed = rig.command(&["--json", "worktree", "list"])?;
    let listed: Value = serde_json::from_slice(&listed.stdout.bytes)?;
    assert!(
        listed["data"]
            .as_array()
            .ok_or("list")?
            .iter()
            .any(|entry| entry["branch"] == "refs/heads/claude/bright-fox"),
        "{listed}"
    );
    // A reused name finds the same worktree rather than failing.
    let again = run_hook(&rig, "worktree-create", &worktree_input(&rig, "bright-fox"))?;
    assert_eq!(code(&again), 0);
    assert_eq!(
        String::from_utf8(again.stdout.bytes)?.trim_end(),
        printed.trim_end()
    );
    // Removal goes through the owner, which refuses dirty trees and keeps them.
    fs::write(path.join("scratch.txt"), "work")?;
    let refused = run_hook(&rig, "worktree-remove", &removal_input(&rig, &path))?;
    assert_eq!(code(&refused), 2);
    assert!(refused.stdout.bytes.is_empty());
    assert!(path.is_dir());
    fs::remove_file(path.join("scratch.txt"))?;
    let removed = run_hook(&rig, "worktree-remove", &removal_input(&rig, &path))?;
    assert_eq!(
        code(&removed),
        0,
        "{}",
        String::from_utf8_lossy(&removed.stderr.bytes)
    );
    assert!(!path.exists());
    // A path that is already gone is nothing to remove.
    let gone = run_hook(&rig, "worktree-remove", &removal_input(&rig, &path))?;
    assert_eq!(code(&gone), 0);
    Ok(())
}

#[test]
fn worktree_hooks_sanitise_bad_names_and_refuse_the_primary_and_foreign_paths() -> Result {
    let rig = TestRig::new()?;
    commit_file(&rig)?;
    // A name that is not a plain slug is rewritten to one with a warning, so
    // it can never escape the worktree directory or reach git as a flag.
    let names = [
        ("", "worktree"),
        ("../escape", "escape"),
        ("a/b", "a-b"),
        ("-flag", "flag"),
        ("has space", "has-space"),
    ];
    for (name, slug) in names {
        let output = run_hook(&rig, "worktree-create", &worktree_input(&rig, name))?;
        let stderr = String::from_utf8_lossy(&output.stderr.bytes).into_owned();
        assert_eq!(code(&output), 0, "{name:?}: {stderr}");
        assert!(stderr.contains("not a plain slug"), "{name:?}: {stderr}");
        let printed = String::from_utf8(output.stdout.bytes)?;
        let path = PathBuf::from(printed.trim_end());
        assert!(
            path.ends_with(format!(".worktrees/claude-{slug}")),
            "{name:?}: {path:?}"
        );
    }
    let worktrees = rig.project.join(".worktrees");
    assert_eq!(fs::read_dir(&worktrees)?.count(), names.len());
    let wrong_event = json!({"hook_event_name":"WorktreeRemove","cwd":rig.project,"name":"x"});
    let skipped = run_hook(&rig, "worktree-create", &wrong_event)?;
    assert_eq!(code(&skipped), 0);
    assert!(String::from_utf8_lossy(&skipped.stderr.bytes).contains("skipped"));
    let malformed = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &["hook", "claude", "worktree-create"],
        Some(b"{"),
    )?;
    assert_eq!(code(&malformed), 0);
    // Skipped and malformed inputs create nothing further.
    assert_eq!(fs::read_dir(&worktrees)?.count(), names.len());
    // The primary checkout and a directory the owner does not list stay put.
    let foreign = rig.root.join("foreign");
    fs::create_dir(&foreign)?;
    for path in [rig.project.clone(), foreign.clone()] {
        let output = run_hook(&rig, "worktree-remove", &removal_input(&rig, &path))?;
        assert_eq!(code(&output), 2, "{path:?}");
        assert!(path.is_dir());
    }
    Ok(())
}

// Spec: docs/specs/cli.md#worktree-hooks-respect-ownership
#[test]
fn worktree_create_refuses_a_reused_checkout_with_a_live_writer() -> Result {
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let rig = TestRig::new()?;
    commit_file(&rig)?;
    let path = made_tree(&rig, "occupied")?;
    // A process with its cwd inside the clean checkout makes its writer
    // `live`; a second create must not hand that checkout to Claude.
    let _child = Child(
        std::process::Command::new("/bin/sh")
            .args(["-c", "read line"])
            .current_dir(&path)
            .stdin(std::process::Stdio::piped())
            .spawn()?,
    );
    let output = run_hook(&rig, "worktree-create", &worktree_input(&rig, "occupied"))?;
    let stderr = String::from_utf8_lossy(&output.stderr.bytes).into_owned();
    assert_eq!(code(&output), 2, "{stderr}");
    assert!(
        stderr.contains("a writer is live or holds a lease in it"),
        "{stderr}"
    );
    assert!(output.stdout.bytes.is_empty());
    Ok(())
}

fn made_tree(rig: &TestRig, name: &str) -> Result<PathBuf> {
    let made = run_hook(rig, "worktree-create", &worktree_input(rig, name))?;
    assert_eq!(
        code(&made),
        0,
        "{}",
        String::from_utf8_lossy(&made.stderr.bytes)
    );
    Ok(PathBuf::from(
        String::from_utf8(made.stdout.bytes)?.trim_end(),
    ))
}

#[test]
fn worktree_remove_adopts_a_clean_idle_tree_without_a_hook_record() -> Result {
    let rig = TestRig::new()?;
    commit_file(&rig)?;
    let path = made_tree(&rig, "mine")?;
    let record = state_record(&rig)?;
    // Same tree, but with no state record: it reads as a person's own. A clean,
    // idle tree is adopted with a warning and removed; the owner still refuses
    // dirty, live-writer and primary trees (covered elsewhere).
    fs::remove_file(&record)?;
    let output = run_hook(&rig, "worktree-remove", &removal_input(&rig, &path))?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr.bytes).contains("warning: adopting clean worktree")
    );
    assert!(!path.exists());
    // A tree made by hand and listed by the owner is adopted and removed too.
    let hand = rig.project.join(".worktrees").join("by-hand");
    let hand = hand.to_str().ok_or("path")?;
    git(&rig, &["worktree", "add", "-q", "-b", "by-hand", hand])?;
    let output = run_hook(
        &rig,
        "worktree-remove",
        &removal_input(&rig, Path::new(hand)),
    )?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    // Both adoptions raise the same typed warning (code, subject and message),
    // so the per-change key recorded by the first one suppresses the second.
    let stderr = String::from_utf8_lossy(&output.stderr.bytes);
    assert!(
        !stderr.contains("warning: adopting clean worktree"),
        "{stderr}"
    );
    assert!(!Path::new(hand).is_dir());
    Ok(())
}

#[test]
fn worktree_remove_accepts_an_owned_tree_after_a_commit() -> Result {
    let rig = TestRig::new()?;
    commit_file(&rig)?;
    let path = made_tree(&rig, "moved")?;
    let path_str = path.to_str().ok_or("path")?;
    git(
        &rig,
        &[
            "-C",
            path_str,
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "more",
        ],
    )?;
    let output = run_hook(&rig, "worktree-remove", &removal_input(&rig, &path))?;
    // The owner may keep an unmerged branch, but the hook does not refuse it.
    assert_eq!(code(&output), 0);
    assert!(!path.exists());
    Ok(())
}

fn state_record(rig: &TestRig) -> Result<PathBuf> {
    let dir = rig.state.join("hooks").join("claude-worktrees");
    let mut records: Vec<_> = fs::read_dir(&dir)?
        .filter_map(std::result::Result::ok)
        .collect();
    assert_eq!(records.len(), 1, "{dir:?}");
    Ok(records.remove(0).path())
}

#[test]
fn ownership_records_a_creation_and_lost_records_are_adopted_with_a_warning() -> Result {
    // A recorded tree can be reused and removed; these state changes are the
    // ownership contract at the hook boundary.
    let rig = TestRig::new()?;
    commit_file(&rig)?;
    let path = made_tree(&rig, "owned")?;
    let record = state_record(&rig)?;
    let reused = run_hook(&rig, "worktree-create", &worktree_input(&rig, "owned"))?;
    assert_eq!(code(&reused), 0);
    assert_eq!(
        String::from_utf8(reused.stdout.bytes)?.trim_end(),
        path.to_string_lossy()
    );
    let removed = run_hook(&rig, "worktree-remove", &removal_input(&rig, &path))?;
    assert_eq!(code(&removed), 0);
    assert!(!record.exists());
    assert!(!path.exists());

    // A stale path, changed owner token or moved HEAD leaves the ownership
    // record no longer describing the tree. Ownership is a preference, not a
    // boundary: a clean, idle tree that lost its record is adopted with a
    // warning at the same path, not refused or duplicated.
    #[derive(Clone, Copy)]
    enum Alteration {
        RecreatedTree,
        ChangedToken,
        MovedHead,
    }
    for (name, alteration) in [
        ("stale", Alteration::RecreatedTree),
        ("token", Alteration::ChangedToken),
        ("moved", Alteration::MovedHead),
    ] {
        let rig = TestRig::new()?;
        commit_file(&rig)?;
        let path = made_tree(&rig, name)?;
        let record = state_record(&rig)?;
        match alteration {
            Alteration::RecreatedTree => {
                git(
                    &rig,
                    &[
                        "worktree",
                        "remove",
                        "--force",
                        path.to_str().ok_or("path")?,
                    ],
                )?;
                git(
                    &rig,
                    &[
                        "worktree",
                        "add",
                        "-q",
                        path.to_str().ok_or("path")?,
                        &format!("claude/{name}"),
                    ],
                )?;
            }
            Alteration::ChangedToken => {
                let mut value: Value = serde_json::from_slice(&fs::read(&record)?)?;
                value["token"] = json!("00000000000000000000000000000000");
                fs::write(&record, serde_json::to_vec(&value)?)?;
            }
            Alteration::MovedHead => {
                git(
                    &rig,
                    &[
                        "-C",
                        path.to_str().ok_or("path")?,
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-q",
                        "--allow-empty",
                        "-m",
                        "advance",
                    ],
                )?;
            }
        }
        let adopted = adopted_create(&rig, name)?;
        assert_eq!(adopted, path, "{name}");
        assert!(path.is_dir(), "{name}");
    }
    Ok(())
}

fn refused_create(rig: &TestRig, name: &str) -> Result {
    let output = run_hook(rig, "worktree-create", &worktree_input(rig, name))?;
    assert_eq!(code(&output), 2, "{name}");
    assert!(output.stdout.bytes.is_empty(), "{name}");
    Ok(())
}

/// A clean, idle tree is taken over with a warning naming the difference, and
/// its path is returned so the caller can use it rather than make a duplicate.
fn adopted_create(rig: &TestRig, name: &str) -> Result<PathBuf> {
    let output = run_hook(rig, "worktree-create", &worktree_input(rig, name))?;
    let stderr = String::from_utf8_lossy(&output.stderr.bytes).into_owned();
    assert_eq!(code(&output), 0, "{name}: {stderr}");
    assert!(
        stderr.contains("warning: adopting clean worktree"),
        "{name}: expected an adoption warning: {stderr}"
    );
    Ok(PathBuf::from(
        String::from_utf8(output.stdout.bytes)?.trim_end(),
    ))
}

#[test]
fn worktree_create_refuses_primary_and_dirty_but_adopts_unowned_or_misplaced_trees() -> Result {
    #[derive(Clone, Copy)]
    enum Candidate {
        PrimaryBranch,
        UnownedTree,
        MisplacedTree,
        DirtyOwnedTree,
    }
    for (name, candidate) in [
        ("primary-held", Candidate::PrimaryBranch),
        ("unowned", Candidate::UnownedTree),
        ("misplaced", Candidate::MisplacedTree),
        ("mine", Candidate::DirtyOwnedTree),
    ] {
        let rig = TestRig::new()?;
        commit_file(&rig)?;
        match candidate {
            Candidate::PrimaryBranch => {
                // The primary checkout is a real boundary and stays refused.
                git(&rig, &["checkout", "-q", "-b", "claude/primary-held"])?;
                refused_create(&rig, name)?;
                git(&rig, &["checkout", "-q", "-"])?;
            }
            Candidate::UnownedTree => {
                // A clean, idle tree without this hook's record is adopted with
                // a warning rather than refused for being unowned.
                let path = rig.project.join(".worktrees/claude-unowned");
                git(
                    &rig,
                    &[
                        "worktree",
                        "add",
                        "-q",
                        "-b",
                        "claude/unowned",
                        path.to_str().ok_or("path")?,
                    ],
                )?;
                assert_eq!(adopted_create(&rig, name)?, path);
                assert!(path.is_dir());
            }
            Candidate::MisplacedTree => {
                // Off-path is a preference, not a boundary: adopt with a warning.
                let path = rig.root.join("elsewhere");
                git(
                    &rig,
                    &[
                        "worktree",
                        "add",
                        "-q",
                        "-b",
                        "claude/misplaced",
                        path.to_str().ok_or("path")?,
                    ],
                )?;
                assert_eq!(adopted_create(&rig, name)?, path);
                assert!(path.is_dir());
            }
            Candidate::DirtyOwnedTree => {
                // Uncommitted files are a real boundary and stay refused.
                let path = made_tree(&rig, name)?;
                fs::write(path.join("scratch.txt"), "work")?;
                refused_create(&rig, name)?;
                assert_eq!(fs::read_to_string(path.join("scratch.txt"))?, "work");
            }
        }
    }
    Ok(())
}

// Spec: docs/specs/cli.md#worktree-hooks-respect-ownership
#[test]
fn worktree_create_reuses_an_off_path_tree_with_only_ignored_output() -> Result {
    let rig = TestRig::new()?;
    fs::write(rig.project.join(".gitignore"), "target/\n")?;
    git(&rig, &["add", ".gitignore"])?;
    commit_file(&rig)?;
    // An off-path checkout on the hook's branch makes `worktree create` fail,
    // so the hook's adoption path decides reuse. Ignored build output is not
    // uncommitted work and must not block that adoption.
    let path = rig.root.join("elsewhere-built");
    git(
        &rig,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "claude/built",
            path.to_str().ok_or("path")?,
        ],
    )?;
    fs::create_dir(path.join("target"))?;
    fs::write(path.join("target/out.o"), "object")?;
    let adopted = adopted_create(&rig, "built")?;
    assert_eq!(adopted, path);
    assert!(path.join("target/out.o").is_file());
    Ok(())
}

#[test]
fn worktree_remove_preserves_a_tree_with_ignored_output() -> Result {
    // Removal policy belongs to the worktree owner (#1816); ignored output
    // keeps this tree in place for its owner to handle.
    let rig = TestRig::new()?;
    fs::write(rig.project.join(".gitignore"), "target/\n")?;
    git(&rig, &["add", ".gitignore"])?;
    commit_file(&rig)?;
    let made = run_hook(&rig, "worktree-create", &worktree_input(&rig, "built"))?;
    assert_eq!(code(&made), 0);
    let path = PathBuf::from(String::from_utf8(made.stdout.bytes)?.trim_end());
    fs::create_dir(path.join("target"))?;
    fs::write(path.join("target/out.o"), "object")?;
    let refused = run_hook(&rig, "worktree-remove", &removal_input(&rig, &path))?;
    assert_eq!(code(&refused), 2);
    assert!(refused.stdout.bytes.is_empty());
    assert!(path.join("target/out.o").is_file());
    assert!(path.is_dir());
    Ok(())
}

/// A template-conformant save puts the grant in the typed standing record;
/// the next SessionStart hook restores it ahead of the prose. The grant must
/// be sourced and unexpired: warnings alone never grant authority.
#[test]
fn a_template_conformant_save_restores_its_grant_in_the_hook() -> Result {
    let rig = TestRig::new()?;
    binding(&rig)?;
    let file = rig.root.join("checkpoint.md");
    let checkpoint = "---\nprovenant_standing:\n  schema_version: 1\n  goal: \"Land the checkpoint work\"\n  grants:\n    - scope: \"Land lane pull requests after green CI\"\n      source: \"rule:GLOBAL-AGENTS.md#git\"\n      expires: none\n  obligations: []\n  waiting_on_owner: []\n---\n# Session checkpoint\n\n## Goal\nLand the checkpoint work.\n\n## Intent\nThe chair keeps the record current.\n\n## Plan\nSave again after each ruling.\n";
    std::fs::write(&file, checkpoint)?;
    let saved = call(
        &rig,
        &[
            "workflow",
            "session",
            "save",
            "grant-session",
            "--file",
            &file.to_string_lossy(),
        ],
        0,
    )?;
    assert!(
        saved["warnings"].as_array().ok_or("warnings")?.is_empty(),
        "{saved}"
    );
    let output = run_hook(
        &rig,
        "session-start",
        &start(&rig, "grant-session", "startup"),
    )?;
    assert_eq!(code(&output), 0);
    let text = context(&output)?;
    let standing = text.find("## Standing").ok_or("no restored standing")?;
    let grant = text
        .find("Land lane pull requests after green CI")
        .ok_or("no restored grant")?;
    assert!(standing < grant, "{text}");
    assert!(text.contains("rule:GLOBAL-AGENTS.md#git"), "{text}");
    // The raw typed record and the prose body are not duplicated as YAML.
    assert!(!text.contains("provenant_standing"), "{text}");
    Ok(())
}
