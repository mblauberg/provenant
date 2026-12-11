use crate::support;
use std::{fs, path::Path};
use support::{Result, TestRig, code};

fn recording(name: &str) -> Result<Vec<u8>> {
    Ok(fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/external/hooks/claude")
            .join(name),
    )?)
}

#[test]
fn recorded_claude_lane_events_use_native_protocol_and_stay_quiet() -> Result {
    let mut rig = TestRig::new()?;
    // Exercise the lane's pinned Git and private temporary directory too.
    let declared = rig.lane_project()?;
    rig.env.push(declared);
    rig.env
        .push((provenant_core::consumer_env::LANE_DEPTH.into(), "1".into()));
    publish_checkpoint(&rig)?;
    let fixtures = [
        (
            provenant_records::HookAction::PreCompact,
            "pre-compact.json",
        ),
        (provenant_records::HookAction::Compact, "compact.json"),
    ];
    let claude = provenant_records::Harness::Claude.spec();
    let install = claude.install.ok_or("Claude install declaration")?;
    for (action, file) in fixtures {
        let event = install
            .hook_events
            .iter()
            .find_map(|declared| match declared {
                provenant_records::HookEvent::Supported {
                    action: declared_action,
                    event,
                    ..
                } if *declared_action == action => Some(*event),
                _ => None,
            })
            .ok_or("recorded action has no native Claude event")?;
        let mut input: serde_json::Value = serde_json::from_slice(&recording(file)?)?;
        assert_eq!(input["hook_event_name"], event);
        input["cwd"] = rig.project.to_str().ok_or("project path")?.into();
        let command = action.command();
        let output = rig.execute(
            Path::new(env!("CARGO_BIN_EXE_provenant")),
            &["hook", "claude", command],
            Some(&serde_json::to_vec(&input)?),
        )?;
        assert_eq!(code(&output), 0, "{command}: {:?}", output.stderr.bytes);
        match action {
            provenant_records::HookAction::PreCompact | provenant_records::HookAction::Compact => {
                assert!(
                    output.stdout.bytes.is_empty(),
                    "{command}: {:?}",
                    output.stdout.bytes
                );
                assert!(
                    output.stderr.bytes.is_empty(),
                    "{command}: {:?}",
                    output.stderr.bytes
                );
            }
            _ => return Err("fixture table contains an unrelated hook action".into()),
        }
        assert!(output.stdout.bytes.len() <= 8192);
    }
    rig.assert_v1_root_untouched()
}

#[test]
fn recorded_claude_chair_compaction_events_emit_guidance_without_legacy_state() -> Result {
    let mut rig = TestRig::new()?;
    rig.env
        .push((provenant_core::consumer_env::LANE_DEPTH.into(), "0".into()));
    publish_checkpoint(&rig)?;
    let fixtures = [
        (
            provenant_records::HookAction::PreCompact,
            "pre-compact.json",
        ),
        (provenant_records::HookAction::Compact, "compact.json"),
    ];
    let claude = provenant_records::Harness::Claude.spec();
    let install = claude.install.ok_or("Claude install declaration")?;
    for (action, file) in fixtures {
        let event = install
            .hook_events
            .iter()
            .find_map(|declared| match declared {
                provenant_records::HookEvent::Supported {
                    action: declared_action,
                    event,
                    ..
                } if *declared_action == action => Some(*event),
                _ => None,
            })
            .ok_or("recorded action has no native Claude event")?;
        let mut input: serde_json::Value = serde_json::from_slice(&recording(file)?)?;
        assert_eq!(input["hook_event_name"], event);
        input["cwd"] = rig.project.to_str().ok_or("project path")?.into();
        let command = action.command();
        let output = rig.execute(
            Path::new(env!("CARGO_BIN_EXE_provenant")),
            &["hook", "claude", command],
            Some(&serde_json::to_vec(&input)?),
        )?;
        assert_eq!(code(&output), 0, "{command}: {:?}", output.stderr.bytes);
        match action {
            provenant_records::HookAction::PreCompact => {
                // Claude takes plain PreCompact stdout as summary instructions.
                let text = std::str::from_utf8(&output.stdout.bytes)?;
                assert!(text.contains("Write an Intent section"));
            }
            provenant_records::HookAction::Compact => {
                let value: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
                let context = value["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .ok_or("context")?;
                assert!(context.contains("recorded-session"));
                assert!(context.contains("Checkpoint present"));
                assert!(context.contains("checkpoint fixture: retain originating authority"));
            }
            _ => return Err("fixture table contains an unrelated hook action".into()),
        }
        assert!(output.stdout.bytes.len() <= 8192);
    }
    rig.assert_v1_root_untouched()
}

#[test]
fn session_start_reports_linked_worktree_in_native_context() -> Result {
    let rig = TestRig::new()?;
    let git = provenant_os::git::git_executable().ok_or("Git unavailable")?;
    let commit = rig.execute(&git, &["commit", "--allow-empty", "-qm", "fixture"], None)?;
    assert_eq!(code(&commit), 0);
    let lane = rig.root.join("hook-lane");
    let added = rig.execute(
        &git,
        &[
            "worktree",
            "add",
            "-qb",
            "hook-lane",
            lane.to_str().ok_or("worktree path")?,
        ],
        None,
    )?;
    assert_eq!(code(&added), 0);
    publish_checkpoint(&rig)?;
    let mut input: serde_json::Value = serde_json::from_slice(&recording("compact.json")?)?;
    input["cwd"] = rig.project.to_str().ok_or("project path")?.into();
    input["source"] = "startup".into();
    let output = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &["hook", "claude", "session-start"],
        Some(&serde_json::to_vec(&input)?),
    )?;
    assert_eq!(code(&output), 0);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    let context = json["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .ok_or("context")?;
    assert!(context.contains("hook-lane"), "{context}");
    Ok(())
}

fn git(rig: &TestRig, args: &[&str]) -> Result<String> {
    let output = rig.execute(
        &provenant_os::git::git_executable().ok_or("Git unavailable")?,
        args,
        None,
    )?;
    assert_eq!(
        code(&output),
        0,
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    Ok(String::from_utf8(output.stdout.bytes)?.trim().into())
}
fn commit(rig: &TestRig, message: &str, content: &str) -> Result<String> {
    fs::write(rig.project.join("file"), content)?;
    git(rig, &["add", "file"])?;
    git(
        rig,
        &["-c", "commit.gpgsign=false", "commit", "-qm", message],
    )?;
    git(rig, &["rev-parse", "HEAD"])
}
#[test]
fn pre_push_refuses_boundary_updates_and_warns_about_conflict_markers() -> Result {
    for format in ["sha1", "sha256"] {
        check_push_policy(&TestRig::with_object_format(&std::env::temp_dir(), format)?)?;
    }
    Ok(())
}
#[test]
fn pre_push_abstains_on_unrecognised_updates() -> Result {
    let rig = TestRig::new()?;
    let output = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &["hook", "git", "pre-push", "origin", "fixture"],
        Some(b"not a push update\n"),
    )?;
    assert_eq!(code(&output), 0);
    assert!(output.stdout.bytes.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr.bytes).contains("skipped"));
    Ok(())
}
#[test]
fn pre_push_refuses_non_fast_forward_to_remote_default_alias() -> Result {
    let rig = TestRig::new()?;
    git(&rig, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    let first = commit(&rig, "initial", "initial\n")?;
    let second = commit(&rig, "second", "second\n")?;
    let remote = rig.root.join("remote.git");
    let remote = remote.to_str().ok_or("remote path")?;
    git(&rig, &["init", "--bare", remote])?;
    git(&rig, &["push", remote, "main:main"])?;
    git(
        &rig,
        &[
            "--git-dir",
            remote,
            "symbolic-ref",
            "HEAD",
            "refs/heads/main",
        ],
    )?;
    git(
        &rig,
        &[
            "--git-dir",
            remote,
            "symbolic-ref",
            "refs/heads/alias",
            "refs/heads/main",
        ],
    )?;
    git(&rig, &["remote", "add", "origin", remote])?;
    for (destination, expected) in [("alias", 1), ("topic", 0)] {
        let input = format!("refs/heads/main {first} refs/heads/{destination} {second}\n");
        let output = rig.execute(
            Path::new(env!("CARGO_BIN_EXE_provenant")),
            &["hook", "git", "pre-push", "origin", "fixture"],
            Some(input.as_bytes()),
        )?;
        assert_eq!(
            code(&output),
            expected,
            "{}",
            String::from_utf8_lossy(&output.stderr.bytes)
        );
    }
    Ok(())
}
#[test]
fn pre_push_local_gate_resolves_config_and_refuses_enforce() -> Result {
    let rig = TestRig::new()?;
    prepare_gate_repo(&rig)?;
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let binding = provenant_config::bind_project(
        &roots,
        provenant_config::ProjectLocation::new(fs::canonicalize(rig.project.join(".git"))?)?,
    )?;
    let config = rig.state.join("config.toml");
    let head = git(&rig, &["rev-parse", "HEAD"])?;
    let input = format!("refs/heads/main {head} refs/heads/main {head}\n");
    let run = || {
        rig.execute(
            Path::new(env!("CARGO_BIN_EXE_provenant")),
            &["hook", "git", "pre-push", "origin", "fixture"],
            Some(input.as_bytes()),
        )
    };
    fs::write(
        &config,
        format!(
            "schema_version=1\n[domains.pr.land.local_gate]\nmode='warn'\ncommands=['exit 17']\n[domains.pr.land.projects.\"{}\".local_gate]\nmode='enforce'\n",
            binding.project_id()
        ),
    )?;
    let output = run()?;
    let stderr = String::from_utf8_lossy(&output.stderr.bytes);
    assert_eq!(code(&output), 1, "{stderr}");
    assert!(
        stderr.contains("exit 17") && stderr.contains("exit status 17"),
        "{stderr}"
    );

    fs::write(
        &config,
        "schema_version=1\n[domains.pr.land.local_gate]\nmode='warn'\ncommands=['exit 17']\n",
    )?;
    let output = run()?;
    let stderr = String::from_utf8_lossy(&output.stderr.bytes);
    assert_eq!(code(&output), 0, "{stderr}");
    assert!(
        stderr.contains("exit 17") && stderr.contains("exit status 17"),
        "{stderr}"
    );

    // Unreadable configuration never blocks the push, but the operator is told
    // that policy fell back to compiled defaults.
    fs::write(&config, "schema_version = [")?;
    let output = run()?;
    let stderr = String::from_utf8_lossy(&output.stderr.bytes);
    assert_eq!(code(&output), 0, "{stderr}");
    assert!(
        stderr.contains("policy settings unavailable") && stderr.contains("compiled defaults"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn pre_push_enforce_refuses_unavailable_project_binding() -> Result {
    let rig = TestRig::new()?;
    prepare_gate_repo(&rig)?;
    let head = git(&rig, &["rev-parse", "HEAD"])?;
    let input = format!("refs/heads/main {head} refs/heads/main {head}\n");
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[domains.pr.land.local_gate]\nmode='enforce'\ncommands=['true']\n",
    )?;
    fs::write(rig.state.join("projects"), "not a directory")?;
    let output = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &["hook", "git", "pre-push", "origin", "fixture"],
        Some(input.as_bytes()),
    )?;
    assert_eq!(
        code(&output),
        1,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr.bytes).contains("local gate settings unavailable")
    );
    Ok(())
}

fn prepare_gate_repo(rig: &TestRig) -> Result {
    git(rig, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    commit(rig, "initial", "initial\n")?;
    git(
        rig,
        &[
            "remote",
            "add",
            "origin",
            rig.project.to_str().ok_or("project")?,
        ],
    )?;
    Ok(())
}

fn check_push_policy(rig: &TestRig) -> Result {
    git(rig, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    let first = commit(rig, "initial", "initial\n")?;
    let second = commit(rig, "second", "second\n")?;
    git(
        rig,
        &[
            "remote",
            "add",
            "origin",
            rig.project.to_str().ok_or("project")?,
        ],
    )?;
    git(
        rig,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/stale",
        ],
    )?;
    let zero = "0".repeat(first.len());
    let cases = [
        (
            format!("(delete) {zero} refs/heads/main {second}\n"),
            1,
            "deleting the default branch is refused; delete a topic branch instead, for example `git push origin --delete my-topic`",
        ),
        (
            format!("refs/heads/main {first} refs/heads/main {second}\n"),
            1,
            "non-fast-forward update to the default branch is refused; lanes.history.default_branch_rewrite = refuse (source: default)",
        ),
        (
            format!("refs/heads/topic {first} refs/heads/topic {second}\n"),
            0,
            "",
        ),
        (
            format!("refs/heads/main {second} refs/heads/main {first}\n"),
            0,
            "",
        ),
    ];
    for (input, status, reason) in cases {
        let output = rig.execute(
            Path::new(env!("CARGO_BIN_EXE_provenant")),
            &["hook", "git", "pre-push", "origin", "fixture"],
            Some(input.as_bytes()),
        )?;
        assert_eq!(
            code(&output),
            status,
            "{}",
            String::from_utf8_lossy(&output.stderr.bytes)
        );
        assert!(output.stdout.bytes.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr.bytes).contains(reason),
            "{reason}: {}",
            String::from_utf8_lossy(&output.stderr.bytes)
        );
    }
    let conflict = commit(rig, "conflict", "<<<<<<< HEAD\nleft\n>>>>>>> topic\n")?;
    let input = format!("refs/heads/main {conflict} refs/heads/topic {second}\n");
    let output = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &["hook", "git", "pre-push", "origin", "fixture"],
        Some(input.as_bytes()),
    )?;
    assert_eq!(code(&output), 0);
    // The typed emitter prints `warning: <message>`; the hook's own prefix is
    // now part of the warning message, not a second warning prefix.
    // Spec: docs/specs/cli.md#warnings-are-typed-values
    assert!(
        String::from_utf8_lossy(&output.stderr.bytes)
            .contains("warning: pre-push: conflict markers in pushed commits"),
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    let config_path = rig.state.join("config.toml");
    let original = fs::read_to_string(&config_path)?;
    fs::write(
        &config_path,
        format!("{original}\n[knobs]\n'lanes.history.conflict_markers' = 'off'\n"),
    )?;
    let output = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &["hook", "git", "pre-push", "origin", "fixture"],
        Some(input.as_bytes()),
    )?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    fs::write(
        &config_path,
        format!("{original}\n[knobs]\n'lanes.history.conflict_markers' = 'refuse'\n"),
    )?;
    let output = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &["hook", "git", "pre-push", "origin", "fixture"],
        Some(input.as_bytes()),
    )?;
    assert_ne!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr.bytes)
            .contains("lanes.history.conflict_markers = refuse")
    );
    fs::write(&config_path, original)?;
    git(rig, &["update-ref", "refs/remotes/origin/main", &conflict])?;
    let fixed = commit(rig, "resolved", "resolved\n")?;
    let input = format!("refs/heads/main {fixed} refs/heads/topic {zero}\n");
    let output = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &["hook", "git", "pre-push", "origin", "fixture"],
        Some(input.as_bytes()),
    )?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    assert!(output.stdout.bytes.is_empty());
    let linked = rig.root.join("linked");
    git(
        rig,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().ok_or("linked")?,
            "HEAD",
        ],
    )?;
    let input = format!("HEAD {fixed} refs/heads/main {conflict}\n");
    let output = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &[
            "--project",
            linked.to_str().ok_or("linked")?,
            "hook",
            "git",
            "pre-push",
            "origin",
            "fixture",
        ],
        Some(input.as_bytes()),
    )?;
    assert_eq!(code(&output), 1);
    assert!(String::from_utf8_lossy(&output.stderr.bytes).contains("linked worktree"));
    Ok(())
}

#[test]
fn unreadable_and_stalled_input_records_a_failure_without_a_decision() -> Result {
    let rig = TestRig::new()?;
    let fifo = rig.root.join("hook-input");
    let made = rig.execute(
        Path::new("/usr/bin/mkfifo"),
        &[fifo.to_str().ok_or("fifo")?],
        None,
    )?;
    assert_eq!(code(&made), 0);
    for script in [
        "exec \"$1\" hook claude pre-compact <&-",
        "exec 3<>\"$2\"; exec \"$1\" hook claude pre-compact <\"$2\"",
    ] {
        let output = rig.execute(
            Path::new("/bin/sh"),
            &[
                "-c",
                script,
                "fixture",
                env!("CARGO_BIN_EXE_provenant"),
                fifo.to_str().ok_or("fifo")?,
            ],
            None,
        )?;
        // A hook that cannot read its input records a failure and abstains:
        // it must never emit a provider response for input it did not read.
        assert_eq!(code(&output), 0);
        assert!(output.stdout.bytes.is_empty(), "{output:?}");
        assert!(!output.stderr.bytes.is_empty(), "{output:?}");
    }
    Ok(())
}

/// A hook that fails inside Provenant still exits 0, but the cause and elapsed
/// time survive under the state dir for the operator.
#[test]
fn internal_hook_failure_leaves_a_record_and_a_normal_hook_does_not() -> Result {
    let rig = TestRig::new()?;
    let state = rig.state.to_str().ok_or("state path")?;
    let output = rig.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &["--state-dir", state, "hook", "claude", "pre-compact"],
        Some(b"{"),
    )?;
    assert_eq!(code(&output), 0);
    let bytes = fs::read(rig.state.join("hooks/diagnostics/failures.jsonl"))?;
    let record: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(record["action"], "pre-compact");
    assert_eq!(record["event"], "PreCompact");
    assert_eq!(
        record["cause"],
        "checkpoint unavailable: invalid hook input"
    );
    assert!(record["duration_ms"].is_u64());
    assert!(record["at"].is_string());

    let mut clean = TestRig::new()?;
    clean
        .env
        .push((provenant_core::consumer_env::LANE_DEPTH.into(), "1".into()));
    let output = clean.execute(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &[
            "--state-dir",
            clean.state.to_str().ok_or("state path")?,
            "hook",
            "claude",
            "pre-compact",
        ],
        Some(&recording("pre-compact.json")?),
    )?;
    assert_eq!(code(&output), 0, "{output:?}");
    assert!(
        fs::metadata(clean.state.join("hooks/diagnostics/failures.jsonl")).is_err(),
        "a skipped hook is not a failure"
    );
    Ok(())
}

fn publish_checkpoint(rig: &TestRig) -> Result {
    use provenant_core::{CancelToken, Clock, RootInputs, WaitBudget};
    use provenant_os::clock::SystemClock;

    use provenant_workflow::session::{HostSessionId, SessionStore};
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(&rig.state)?;
    fs::set_permissions(&rig.state, fs::Permissions::from_mode(0o700))?;
    let mut inputs = RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let common = fs::canonicalize(rig.project.join(".git"))?;
    let binding =
        provenant_config::bind_project(&roots, provenant_config::ProjectLocation::new(common)?)?;
    let clock = SystemClock::new();
    let store = SessionStore::new(
        roots.state,
        binding.project_id(),
        HostSessionId::parse("recorded-session")?,
    );
    store.save(
        b"checkpoint fixture: retain originating authority",
        WaitBudget::cli(clock.mono_now(), 1)?,
        &CancelToken::new(),
        &clock,
    )?;
    Ok(())
}
