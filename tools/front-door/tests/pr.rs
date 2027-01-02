mod support;
use provenant_test_support::fake_forge;
use sha2::Digest;
use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};
use support::{Result, TestRig, code};

const HEAD: &str = "1111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222";
const MERGE: &str = "3333333333333333333333333333333333333333";

fn rig() -> Result<TestRig> {
    let mut rig = TestRig::new()?;
    support::configure_fake_forge_ports(&rig.state, &rig.project, &std::env::current_exe()?)?;
    let bin = rig.root.join("bin");
    fs::create_dir(&bin)?;
    let gh = bin.join("gh");
    // Keep execution in the lane build cache, including in confined writers.
    std::os::unix::fs::symlink(std::env::current_exe()?, &gh)?;
    let (_, path) = rig
        .env
        .iter_mut()
        .find(|(key, _)| key == "PATH")
        .ok_or("PATH")?;
    *path = format!("{}:/usr/bin:/bin", bin.display()).into();
    fs::write(
        rig.project.join("head.json"),
        format!(r#"{{"headRefOid":"{HEAD}"}}"#),
    )?;
    fs::write(
        rig.project.join("checks.json"),
        r#"[{"name":"ci-status","bucket":"pass"},{"name":"optional","bucket":"skipping"}]"#,
    )?;
    // The fake forge has no reviews or target to read, so land on CI alone.
    fs::write(
        rig.state.join("config.toml"),
        "schema_version = 1\n[domains.pr.land]\napproval_tier = 'none'\n",
    )?;
    Ok(rig)
}

/// Declare `check` as the base branch's required status check, for the
/// landing-gate rigs whose gate definition names it.
fn require_check(rig: &TestRig, check: &str) -> Result {
    fake_forge::require_checks(&rig.project, check)?;
    Ok(())
}

fn write_graphql_response(rig: &TestRig, response: serde_json::Value) -> Result {
    fs::write(
        rig.project.join("graphql-response.json"),
        serde_json::to_vec(&response)?,
    )?;
    Ok(())
}
fn fixture_git(rig: &TestRig, args: &[&str]) -> Result<String> {
    let git = provenant_os::git::resolve_git_executable(None).ok_or("native Git executable")?;
    let output = rig.execute(&git, args, None)?;
    assert_eq!(
        code(&output),
        0,
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    Ok(String::from_utf8(output.stdout.bytes)?.trim().to_owned())
}

/// A real PR with local and remote refs for the landing repository adapter.
fn live_pr_origin(rig: &TestRig) -> Result<String> {
    fixture_git(rig, &["branch", "-M", "main"])?;
    fixture_git(rig, &["config", "user.name", "Fixture"])?;
    fixture_git(rig, &["config", "user.email", "fixture@example.invalid"])?;
    fixture_git(rig, &["config", "maintenance.auto", "false"])?;
    fixture_git(rig, &["config", "gc.auto", "0"])?;
    fs::write(rig.project.join("base.txt"), "base\n")?;
    fixture_git(rig, &["add", "base.txt"])?;
    fixture_git(rig, &["commit", "-qm", "base"])?;
    let base = fixture_git(rig, &["rev-parse", "HEAD"])?;

    let origin = rig.root.join("origin.git");
    let origin = origin.to_str().ok_or("origin path")?;
    fixture_git(
        rig,
        &["init", "-q", "--bare", "--initial-branch=main", origin],
    )?;
    fixture_git(rig, &["remote", "add", "origin", origin])?;
    fixture_git(rig, &["push", "-q", "--set-upstream", "origin", "main"])?;
    fixture_git(rig, &["checkout", "-q", "-b", "feature"])?;
    fs::write(rig.project.join("feature.txt"), "feature\n")?;
    fixture_git(rig, &["add", "feature.txt"])?;
    fixture_git(rig, &["commit", "-qm", "feature"])?;
    let head = fixture_git(rig, &["rev-parse", "HEAD"])?;
    fixture_git(rig, &["push", "-q", "origin", "feature"])?;

    fs::write(
        rig.project.join("head.json"),
        serde_json::to_vec(&serde_json::json!({"headRefOid": head}))?,
    )?;
    fs::write(rig.project.join("base-sha"), &base)?;
    fs::write(rig.project.join("live-pr"), "")?;
    fs::write(
        rig.project.join(".git/info/exclude"),
        "/head.json\n/checks.json\n/base-sha\n/live-pr\n/gh-calls\n/head-read\n/head-seq\n/merge-args\n/merged\n/merge-*\n/reviews.json\n/.worktrees/\n",
    )?;
    let refs = fixture_git(rig, &["ls-remote", "--heads", "origin"])?;
    assert!(
        refs.lines()
            .any(|line| line.starts_with(&format!("{base}\trefs/heads/main"))),
        "{refs}"
    );
    assert!(
        refs.lines()
            .any(|line| line.starts_with(&format!("{head}\trefs/heads/feature"))),
        "{refs}"
    );
    Ok(head)
}

fn bind_sync_project(rig: &TestRig) -> Result {
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let common = fs::canonicalize(rig.project.join(".git"))?;
    provenant_config::bind_project(
        &roots,
        provenant_config::ProjectLocation::from_verified_primary_checkout(
            common,
            fs::canonicalize(&rig.project)?,
        )?,
    )?;
    Ok(())
}

fn branch_worktree_path(rig: &TestRig, branch: &str) -> Result<std::path::PathBuf> {
    let listing = fixture_git(rig, &["worktree", "list", "--porcelain"])?;
    let target = format!("branch refs/heads/{branch}");
    let mut current = None;
    for line in listing.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(std::path::PathBuf::from(path));
        }
        if line == target {
            return current.ok_or_else(|| "branch worktree has no path".into());
        }
    }
    Err(format!("branch worktree {branch} was not found").into())
}

fn prepare_conflicted_sync(
    rig: &TestRig,
) -> Result<(String, std::path::PathBuf, provenant_os::exec::ExecOutcome)> {
    live_pr_origin(rig)?;
    fixture_git(rig, &["checkout", "main"])?;
    fs::write(rig.project.join("base.txt"), "base changed upstream\n")?;
    fixture_git(rig, &["add", "base.txt"])?;
    fixture_git(rig, &["commit", "-qm", "advance base"])?;
    fixture_git(rig, &["push", "-q", "origin", "main"])?;
    let base = fixture_git(rig, &["rev-parse", "HEAD"])?;
    fs::write(rig.project.join("base-sha"), base)?;
    fixture_git(rig, &["checkout", "feature"])?;
    fs::write(rig.project.join("base.txt"), "base changed in PR\n")?;
    fixture_git(rig, &["add", "base.txt"])?;
    fixture_git(rig, &["commit", "-qm", "change base file"])?;
    let head = fixture_git(rig, &["rev-parse", "HEAD"])?;
    fixture_git(rig, &["push", "-q", "origin", "feature"])?;
    fs::write(
        rig.project.join("head.json"),
        serde_json::to_vec(&serde_json::json!({"headRefOid": head}))?,
    )?;
    fixture_git(rig, &["checkout", "main"])?;
    let worktree = rig.project.join(".worktrees/feature");
    fs::create_dir_all(worktree.parent().ok_or("worktree parent")?)?;
    fixture_git(
        rig,
        &[
            "worktree",
            "add",
            worktree.to_str().ok_or("worktree path")?,
            "feature",
        ],
    )?;
    bind_sync_project(rig)?;
    let output = rig.command(&["pr", "sync", "1668", "--no-lane"])?;
    assert_ne!(code(&output), 0, "conflict must fail sync");
    Ok((head, branch_worktree_path(rig, "feature")?, output))
}

fn resolve_conflicted_sync(rig: &TestRig, worktree: &Path) -> Result<String> {
    let git = provenant_os::git::resolve_git_executable(None).ok_or("native Git executable")?;
    let worktree = worktree.to_string_lossy().into_owned();
    let merge = rig.execute(
        &git,
        &[
            "-C",
            &worktree,
            "merge",
            "--no-edit",
            "--no-ff",
            "refs/provenant/pr-sync/1668/base",
        ],
        None,
    )?;
    assert_ne!(code(&merge), 0, "fixture merge should conflict");
    let worktree_path = Path::new(&worktree);
    fs::write(worktree_path.join("base.txt"), "resolved conflict\n")?;
    fixture_git(rig, &["-C", &worktree, "add", "base.txt"])?;
    fixture_git(
        rig,
        &["-C", &worktree, "commit", "-qm", "resolve sync conflict"],
    )?;
    fixture_git(rig, &["-C", &worktree, "rev-parse", "HEAD"])
}

fn merge(rig: &TestRig) -> Result<provenant_os::exec::ExecOutcome> {
    // CI the observer cannot read or settle stays pending to the wait bound,
    // so a rig that expects a refusal bounds that wait.
    rig.command(&["land", "1668", "--head", HEAD, "--wait=2s", "--json"])
}
fn no_merge(rig: &TestRig) -> Result {
    assert!(!rig.project.join("merge-args").exists());
    let calls = fs::read_to_string(rig.project.join("gh-calls"))?;
    assert!(!calls.contains("pr merge"), "{calls}");
    Ok(())
}

/// Moved from the retired `pr watch` integration test: the single PR wait
/// still reads CI through the observer and never merges.
fn wait_pr_reports_the_observed_head_and_passes() -> Result {
    let rig = self::rig()?;
    require_check(&rig, "ci-status")?;
    let output = rig.command(&["wait", "--pr", "1668", "--timeout", "30s", "--json"])?;
    assert_eq!(code(&output), 0, "{:?}", output);
    let value: serde_json::Value = String::from_utf8(output.stdout.bytes)?
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .next_back()
        .ok_or("wait emitted no JSON record")?;
    assert_eq!(value["data"]["targets"][0]["target"], "#1668", "{value}");
    assert_eq!(
        value["data"]["targets"][0]["settle"], "succeeded",
        "{value}"
    );
    assert_eq!(value["data"]["targets"][0]["data"]["head"], HEAD, "{value}");
    let calls = fs::read_to_string(rig.project.join("gh-calls"))?;
    assert!(
        calls.contains(&format!("commits/{HEAD}/check-runs")),
        "{calls}"
    );
    assert!(!calls.contains("pr checks"), "{calls}");
    no_merge(&rig)
}

/// Regression (#4205): with no required checks configured, a head whose
/// every check has concluded settles instead of staying pending until the
/// timeout. The rig's default checks are a pass and a concluded skip, and
/// no required set is declared.
fn wait_pr_settles_when_every_check_concluded_without_a_required_set() -> Result {
    let rig = self::rig()?;
    let output = rig.command(&["wait", "--pr", "1668", "--timeout", "30s", "--json"])?;
    assert_eq!(code(&output), 0, "{:?}", output);
    let value: serde_json::Value = String::from_utf8(output.stdout.bytes)?
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .next_back()
        .ok_or("wait emitted no JSON record")?;
    assert_eq!(
        value["data"]["targets"][0]["settle"], "succeeded",
        "{value}"
    );
    assert_eq!(value["data"]["targets"][0]["data"]["head"], HEAD, "{value}");
    assert_eq!(value["data"]["timed_out"], false, "{value}");
    no_merge(&rig)
}

/// A green head with no Actions run yet stays pending through the grace period,
/// and settles once the period is over or a run is seen.
// Spec: docs/specs/cli.md#ci-observations
fn wait_pr_holds_a_green_head_until_actions_runs_exist_or_the_grace_ends() -> Result {
    let rig = self::rig()?;
    require_check(&rig, "ci-status")?;
    fs::write(rig.project.join("no-actions-runs"), "")?;
    let held = rig.command(&["wait", "--pr", "1668", "--timeout", "3s", "--json"])?;
    let held_text = String::from_utf8(held.stdout.bytes.clone())?;
    let held_value: serde_json::Value = held_text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .next_back()
        .ok_or("held wait emitted no JSON record")?;
    assert_ne!(code(&held), 0, "{held_text}");
    assert_eq!(held_value["data"]["timed_out"], true, "{held_value}");
    assert_eq!(
        held_value["data"]["targets"][0]["settle"], "pending",
        "{held_value}"
    );
    assert_eq!(
        held_value["data"]["targets"][0]["data"]["actions_grace"], true,
        "{held_value}"
    );

    // With no grace period the same head settles on its checks alone.
    fs::write(
        rig.state.join("config.toml"),
        "schema_version = 1\n[domains.pr.land]\napproval_tier = 'none'\n[domains.wait]\nactions_grace_seconds = 0\n",
    )?;
    let settled = rig.command(&["wait", "--pr", "1668", "--timeout", "30s", "--json"])?;
    assert_eq!(code(&settled), 0, "{settled:?}");
    let settled_value: serde_json::Value = String::from_utf8(settled.stdout.bytes)?
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .next_back()
        .ok_or("settled wait emitted no JSON record")?;
    assert_eq!(
        settled_value["data"]["targets"][0]["settle"], "succeeded",
        "{settled_value}"
    );
    no_merge(&rig)
}

/// A wait pinned to `--head` cannot verdict the previous head's failed checks.
/// The fake forge reports the stale head first (with failing checks) and the
/// new head on the next process, where the passing verdict arrives.
/// Run `wait --pr 1668` and return its exit code and the one target.
fn wait_target(rig: &TestRig, extra: &[&str]) -> Result<(i64, serde_json::Value)> {
    let mut args = vec!["wait", "--pr", "1668", "--json"];
    args.extend_from_slice(extra);
    let output = rig.command(&args)?;
    let text = String::from_utf8(output.stdout.bytes.clone())?;
    let record: serde_json::Value = text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .next_back()
        .ok_or("wait emitted no JSON record")?;
    Ok((code(&output), record["data"]["targets"][0].clone()))
}

fn wait_pr_until_merged_succeeds_on_a_merge_and_names_what_landed() -> Result {
    let rig = self::rig()?;
    // A failing check does not answer whether the pull request merged.
    fs::write(
        rig.project.join("checks.json"),
        r#"[{"name":"ci-status","bucket":"fail"}]"#,
    )?;
    let (open, target) = wait_target(&rig, &["--until", "merged", "--timeout", "2s"])?;
    assert_eq!(
        (open, &target["settle"]),
        (124, &"pending".into()),
        "{target}"
    );

    fs::write(rig.project.join("merged"), "")?;
    let (exit, target) = wait_target(&rig, &["--until", "merged"])?;
    assert_eq!(exit, 0, "{target}");
    assert_eq!(target["data"]["state"], "merged", "{target}");
    assert_eq!(target["data"]["head"], HEAD, "{target}");
    assert_eq!(target["data"]["merge_commit"], MERGE, "{target}");

    let (refused, _) = wait_target(&rig, &["--until", "merged", "--head", HEAD])?;
    assert_eq!(refused, 2);
    Ok(())
}

fn wait_pr_until_merged_fails_on_a_close_without_a_merge() -> Result {
    let rig = self::rig()?;
    fs::write(rig.project.join("closed"), "")?;
    let (exit, target) = wait_target(&rig, &["--until", "merged"])?;
    assert_eq!(exit, 1, "{target}");
    assert_eq!(target["data"]["state"], "closed", "{target}");
    assert!(target["data"]["merge_commit"].is_null(), "{target}");
    Ok(())
}

fn wait_pr_until_merged_reports_a_head_pushed_just_before_the_merge() -> Result {
    let rig = self::rig()?;
    fs::write(rig.project.join("head-seq"), format!("{HEAD}\n{OTHER}"))?;
    fs::write(rig.project.join("merge-after-read"), "")?;
    let (exit, target) = wait_target(&rig, &["--until", "merged"])?;
    assert_eq!(exit, 0, "{target}");
    assert_eq!(target["data"]["head"], OTHER, "{target}");
    Ok(())
}

/// Run `wait --pr 1668` and return the exit code and the record.
fn wait_record(rig: &TestRig, extra: &[&str]) -> Result<(i64, serde_json::Value)> {
    let mut args = vec!["wait", "--pr", "1668", "--json"];
    args.extend_from_slice(extra);
    let output = rig.command(&args)?;
    let text = String::from_utf8(output.stdout.bytes.clone())?;
    let record = text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .next_back()
        .ok_or("wait emitted no JSON record")?;
    Ok((code(&output), record))
}

fn wait_pr_until_merged_ends_at_once_when_the_repository_lookup_fails() -> Result {
    for (status, error) in [
        ("401", "FORGE_CONTEXT_UNRESOLVED"),
        ("429", "FORGE_QUOTA_EXHAUSTED"),
    ] {
        let rig = self::rig()?;
        fs::write(rig.project.join("repository-http"), status)?;
        let (exit, record) = wait_record(&rig, &["--until", "merged"])?;
        assert_ne!(exit, 124, "{record}");
        assert_ne!(exit, 0, "{record}");
        assert_eq!(record["error"]["code"], error, "{record}");
    }
    Ok(())
}

fn wait_pr_until_merged_ends_at_once_when_the_pull_read_is_refused() -> Result {
    for status in ["401", "403", "404"] {
        let rig = self::rig()?;
        fs::write(rig.project.join("pull-http"), status)?;
        let (exit, target) = wait_target(&rig, &["--until", "merged"])?;
        assert_eq!(exit, 1, "{target}");
        assert!(
            target["line"]
                .as_str()
                .is_some_and(|line| line.contains(status)),
            "{target}"
        );
    }
    Ok(())
}

fn wait_pr_until_merged_rides_out_a_server_error() -> Result {
    let rig = self::rig()?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version = 1\n[domains.wait]\npr_interval_ms = 100\n",
    )?;
    fs::write(rig.project.join("pull-http"), "502")?;
    fs::write(rig.project.join("merged"), "")?;
    let (exit, target) = wait_target(&rig, &["--until", "merged"])?;
    assert_eq!(exit, 0, "{target}");

    // A wait that expires on it names the cause.
    // The default interval is longer than the timeout, so 502 is the last read.
    fs::write(rig.state.join("config.toml"), "schema_version = 1\n")?;
    fs::write(rig.project.join("pull-http"), "502")?;
    let (expired, last) = wait_record(&rig, &["--until", "merged", "--timeout", "2s"])?;
    assert_eq!(expired, 124, "{last}");
    assert!(
        last["data"]["targets"][0]["line"]
            .as_str()
            .is_some_and(|line| line.contains("502")),
        "{last}"
    );
    Ok(())
}

fn wait_pr_until_merged_fails_when_the_pull_request_changes_identity() -> Result {
    let rig = self::rig()?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version = 1\n[domains.wait]\npr_interval_ms = 100\n",
    )?;
    fs::write(rig.project.join("replace-after-read"), "")?;
    let (exit, target) = wait_target(&rig, &["--until", "merged", "--timeout", "20s"])?;
    assert_eq!(exit, 1, "{target}");
    assert!(
        target["data"]["cause"]
            .as_str()
            .is_some_and(|cause| cause.contains("different pull request")),
        "{target}"
    );
    Ok(())
}

fn wait_pr_suggestion_keeps_an_explicit_project() -> Result {
    let mut rig = self::rig()?;
    let spaced = rig.root.join("my project");
    fs::rename(&rig.project, &spaced)?;
    rig.project = spaced;
    support::configure_fake_forge_ports(&rig.state, &rig.project, &std::env::current_exe()?)?;
    let project = fs::canonicalize(&rig.project)?;
    let project = project.to_str().ok_or("project path")?;
    let flags = ["--until", "merged", "--timeout", "2s"];
    let mut args = vec!["--project", project];
    args.extend_from_slice(&flags);
    let (_, record) = wait_record(&rig, &args)?;
    let next = record["next"][0]["argv"].clone();
    assert_eq!(
        next,
        serde_json::json!([
            "provenant",
            "--state-dir",
            rig.state.to_str().ok_or("state path")?,
            "--project",
            project,
            "wait",
            "--pr",
            "1668",
            "--until",
            "merged"
        ]),
        "{record}"
    );
    // The suggestion is accepted as written and names the same project.
    let mut replay: Vec<&str> = next
        .as_array()
        .ok_or("argv")?
        .iter()
        // The rig supplies the same --state-dir itself.
        .skip(3)
        .filter_map(serde_json::Value::as_str)
        .collect();
    replay.extend(["--timeout", "2s", "--json"]);
    let output = rig.command(&replay)?;
    assert_eq!(code(&output), 124);
    Ok(())
}

fn wait_pr_suggests_commands_that_parse() -> Result {
    let rig = self::rig()?;
    require_check(&rig, "ci-status")?;
    fs::write(
        rig.project.join("checks.json"),
        r#"[{"name":"ci-status","bucket":"pending"}]"#,
    )?;
    let flags: [&[&str]; 4] = [
        &["--until", "merged"],
        &["--until", "complete"],
        &["--head", HEAD],
        &["--pr-head-policy", "follow_latest"],
    ];
    for extra in flags {
        let mut args = extra.to_vec();
        args.extend_from_slice(&["--timeout", "2s"]);
        let (exit, record) = wait_record(&rig, &args)?;
        assert_eq!(exit, 124, "{record}");
        let next: Vec<&str> = record["next"][0]["argv"]
            .as_array()
            .ok_or("no next command")?
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        // The rig passes --state-dir, so the suggestion carries it.
        let state = rig.state.to_str().ok_or("state path")?;
        let mut expected = vec!["provenant", "--state-dir", state, "wait", "--pr", "1668"];
        expected.extend_from_slice(extra);
        assert_eq!(next, expected, "{record}");
    }
    // Once settled, the next command reads the pull request.
    fs::write(rig.project.join("merged"), "")?;
    let (_, record) = wait_record(&rig, &["--until", "merged"])?;
    let next = &record["next"][0]["argv"];
    assert_eq!(
        next,
        &serde_json::json!([
            "provenant",
            "--state-dir",
            rig.state.to_str().ok_or("state path")?,
            "pr",
            "status",
            "1668"
        ]),
        "{record}"
    );
    let status = rig.command(&["pr", "status", "1668"])?;
    assert_eq!(code(&status), 0);
    Ok(())
}

fn wait_pr_head_ignores_the_stale_head_then_settles_on_the_new_one() -> Result {
    let rig = self::rig()?;
    require_check(&rig, "ci-status")?;
    fs::write(
        rig.project.join("checks.json"),
        r#"[{"name":"ci-status","bucket":"fail"}]"#,
    )?;
    fs::write(
        rig.project.join("checks-1669.json"),
        r#"[{"name":"ci-status","bucket":"pass"}]"#,
    )?;
    fs::write(rig.project.join("head-seq"), format!("{HEAD}\n{OTHER}"))?;

    // GitHub still reports the stale head with failing checks. Pinned to the
    // new SHA, the wait must stay pending and name the head it watches.
    let stale = rig.command(&[
        "wait",
        "--pr",
        "1668",
        "--head",
        OTHER,
        "--timeout",
        "5s",
        "--json",
    ])?;
    let stale_text = String::from_utf8(stale.stdout.bytes.clone())?;
    let stale_value: serde_json::Value = stale_text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .next_back()
        .ok_or("pinned wait emitted no JSON record")?;
    assert_ne!(
        code(&stale),
        0,
        "stale head produced a verdict: {stale_text}"
    );
    assert_eq!(stale_value["data"]["timed_out"], true, "{stale_value}");
    assert_eq!(
        stale_value["data"]["targets"][0]["settle"], "pending",
        "{stale_value}"
    );
    assert_eq!(
        stale_value["data"]["targets"][0]["data"]["awaiting"], OTHER,
        "{stale_value}"
    );
    assert!(
        stale_text.contains(&format!("head={OTHER}")),
        "{stale_text}"
    );
    // The observer holds a moved head pending without consulting checks for
    // either commit: the stale head's checks cannot decide the pinned one.
    assert!(
        !fs::read_to_string(rig.project.join("gh-calls"))?
            .contains(&format!("commits/{HEAD}/check-runs")),
        "the stale head's checks were read"
    );

    // GitHub now reports the pinned head; its passing checks settle the wait.
    fs::write(rig.project.join("gh-calls"), "")?;
    let current = rig.command(&[
        "wait",
        "--pr",
        "1668",
        "--head",
        OTHER,
        "--timeout",
        "5s",
        "--json",
    ])?;
    let current_text = String::from_utf8(current.stdout.bytes.clone())?;
    let current_value: serde_json::Value = current_text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .next_back()
        .ok_or("settled wait emitted no JSON record")?;
    assert_eq!(code(&current), 0, "{current_text}");
    assert_eq!(
        current_value["data"]["targets"][0]["settle"], "succeeded",
        "{current_value}"
    );
    assert_eq!(
        current_value["data"]["targets"][0]["data"]["head"], OTHER,
        "{current_value}"
    );
    assert!(
        current_text.contains(&format!("head={OTHER}")),
        "{current_text}"
    );
    assert!(
        fs::read_to_string(rig.project.join("gh-calls"))?
            .contains(&format!("commits/{OTHER}/check-runs")),
        "the pinned head's checks were not read"
    );
    no_merge(&rig)
}

fn land_refuses_unpassed_missing_and_malformed_checks() -> Result {
    for bucket in ["fail", "cancel", "unknown", "malformed"] {
        let rig = self::rig()?;
        let checks = match bucket {
            "malformed" => "invalid json".into(),
            _ => format!(r#"[{{"name":"ci-status","bucket":"{bucket}"}}]"#),
        };
        fs::write(rig.project.join("checks.json"), checks)?;
        require_check(&rig, "ci-status")?;
        assert_ne!(code(&merge(&rig)?), 0, "{bucket}");
        no_merge(&rig)?;
    }
    Ok(())
}

fn land_refuses_head_changes_before_and_after_checks() -> Result {
    for changed_before in [false, true] {
        let rig = self::rig()?;
        if changed_before {
            fs::write(
                rig.project.join("head.json"),
                format!(r#"{{"headRefOid":"{OTHER}"}}"#),
            )?;
        } else {
            fs::write(rig.project.join("move-head"), "")?;
        }
        assert_ne!(code(&merge(&rig)?), 0);
        no_merge(&rig)?;
        if changed_before {
            assert!(!fs::read_to_string(rig.project.join("gh-calls"))?.contains("pr checks"));
        }
    }
    Ok(())
}

fn merge_calls(rig: &TestRig) -> Result<usize> {
    Ok(fs::read_to_string(rig.project.join("gh-calls"))?
        .lines()
        .filter(|line| line.contains("--method PUT"))
        .count())
}

// Spec: docs/specs/cli.md#merge-guard
fn rest_merge_refusal(flag: &str, cause: &str, expected_message: &str) -> Result {
    let rig = self::rig()?;
    let head = live_pr_origin(&rig)?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[domains.pr.land]\napproval_tier='none'\npublish='rest_ordered'\n",
    )?;
    fs::write(rig.project.join(flag), "")?;
    let output = rig.command(&["land", "1668", "--head", &head, "--json"])?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_ne!(code(&output), 0, "{report}");
    assert_eq!(report["error"]["code"], "LAND_REFUSED", "{report}");
    assert_eq!(report["status"], "refused", "{report}");
    assert_eq!(report["data"]["merged"], false, "{report}");
    assert_eq!(report["data"]["steps"], serde_json::json!([]));
    assert_eq!(report["error"]["cause"], cause, "{report}");
    assert!(
        report["next"][0]["why"]
            .as_str()
            .is_some_and(|why| !why.is_empty()),
        "{report}"
    );
    assert!(
        report["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains(expected_message)),
        "{report}"
    );
    assert_eq!(merge_calls(&rig)?, 1);
    assert!(!rig.project.join("merged").exists());
    Ok(())
}

fn land_refuses_a_rest_merge_409_as_head_moved() -> Result {
    rest_merge_refusal("merge-conflict", "HEAD_MOVED", "pull request head moved")
}

fn land_refuses_a_rest_merge_405_with_a_next_step() -> Result {
    rest_merge_refusal("merge-not-allowed", "MERGE_NOT_ALLOWED", "not mergeable")
}

// Spec: docs/specs/cli.md#merge-guard
fn land_refuses_a_rest_merge_405_carrying_github_message() -> Result {
    let rig = self::rig()?;
    let head = live_pr_origin(&rig)?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[domains.pr.land]\napproval_tier='none'\npublish='rest_ordered'\n",
    )?;
    fs::write(rig.project.join("merge-not-allowed"), "")?;
    fs::write(
        rig.project.join("merge-refusal-message"),
        "Pull Request is still a draft",
    )?;
    let output = rig.command(&["land", "1668", "--head", &head, "--json"])?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_ne!(code(&output), 0, "{report}");
    assert_eq!(report["error"]["code"], "LAND_REFUSED", "{report}");
    assert_eq!(report["error"]["cause"], "MERGE_NOT_ALLOWED", "{report}");
    assert!(
        report["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("Pull Request is still a draft")),
        "{report}"
    );
    assert_eq!(merge_calls(&rig)?, 1);
    assert!(!rig.project.join("merged").exists());
    Ok(())
}

// Spec: docs/specs/cli.md#merge-guard
fn land_refuses_a_draft_pull_request_before_gate_step() -> Result {
    let rig = self::rig()?;
    let head = live_pr_origin(&rig)?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[domains.pr.land]\napproval_tier='none'\npublish='rest_ordered'\n",
    )?;
    fs::write(rig.project.join("draft"), "")?;
    let output = rig.command(&["land", "1668", "--head", &head, "--json"])?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_ne!(code(&output), 0, "{report}");
    assert_eq!(report["error"]["code"], "LAND_REFUSED", "{report}");
    assert_eq!(report["status"], "refused", "{report}");
    assert_eq!(report["data"]["merged"], false, "{report}");
    assert_eq!(report["data"]["steps"], serde_json::json!([]));
    assert_eq!(report["error"]["cause"], "PR_DRAFT", "{report}");
    assert_eq!(report["next"][0]["why"], "gh pr ready 1668", "{report}");
    assert!(
        report["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("draft")),
        "{report}"
    );
    assert_eq!(merge_calls(&rig)?, 0);
    assert!(!rig.project.join("merged").exists());
    let gh_calls = fs::read_to_string(rig.project.join("gh-calls"))?;
    assert!(!gh_calls.contains("pr checks"));
    assert!(!gh_calls.contains("/check-runs"));
    assert!(!gh_calls.contains("/statuses"));

    let output_human = rig.command(&["land", "1668", "--head", &head])?;
    let text = String::from_utf8_lossy(&output_human.stderr.bytes);
    assert!(
        text.contains("draft"),
        "expected draft diagnostic on stderr: {text}"
    );
    assert!(
        text.contains("next: gh pr ready 1668"),
        "expected next-step line in output: {text}"
    );
    Ok(())
}

fn land_plain_singleton_uses_batch_driver() -> Result {
    let rig = self::rig()?;
    live_pr_origin(&rig)?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version = 1\n[domains.pr.land]\napproval_tier = 'carry'\nbatch_wait_seconds = 0\n",
    )?;
    let output = rig.command(&["land", "1668", "--json"])?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_ne!(code(&output), 0, "an unapproved PR must not land");
    assert_eq!(report["data"]["outcomes"]["1668"], "excluded", "{report}");
    assert_eq!(report["error"]["code"], "LAND_REFUSED", "{report}");
    assert!(!rig.project.join("merge-args").exists());
    Ok(())
}

fn land_explains_poll_and_budget_sources() -> Result {
    let rig = self::rig()?;
    let show = |args: &[&str]| -> Result<serde_json::Value> {
        let output = rig.command(args)?;
        assert_eq!(code(&output), 0);
        Ok(serde_json::from_slice(&output.stdout.bytes)?)
    };
    let default = show(&["land", "1668", "--explain", "--json"])?;
    assert_eq!(
        default["data"]["fields"]["poll_seconds"]["value"],
        provenant_cli::domains::LandSettings::default().poll_seconds
    );
    // One layer vocabulary names every setting's source; a shipped default is
    // reported as `default`, not the retired `bundled` spelling. A CLI flag is
    // the `launch` layer, not a retired `invocation` spelling.
    assert_eq!(
        default["data"]["fields"]["poll_seconds"]["layer"],
        "default"
    );
    fs::write(
        rig.state.join("config.toml"),
        "schema_version = 1\n[domains.pr.land]\npoll_seconds = 45\npublish_settle_seconds = 0\ncandidate_ref_prefix = 'custom/'\n",
    )?;
    let config = show(&["land", "1668", "--explain", "--json"])?;
    assert_eq!(config["data"]["fields"]["poll_seconds"]["value"], 45);
    assert_eq!(config["data"]["fields"]["poll_seconds"]["layer"], "host");
    assert!(
        config["data"]["warnings"][0]
            .as_str()
            .unwrap_or_default()
            .contains("CI trigger")
    );
    assert!(
        config["data"]["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|warning| warning
                .as_str()
                .unwrap_or_default()
                .contains("disables the in-flight")))
    );
    let cli = show(&[
        "land",
        "1668",
        "--explain",
        "--poll",
        "7",
        "--wait=90s",
        "--json",
    ])?;
    assert_eq!(cli["data"]["fields"]["poll_seconds"]["value"], 7);
    assert_eq!(cli["data"]["fields"]["poll_seconds"]["layer"], "launch");
    assert_eq!(cli["data"]["ci_patience_seconds"], 90);
    assert_eq!(cli["data"]["ci_patience_source"], "--wait");
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let binding = provenant_config::bind_project(
        &roots,
        provenant_config::ProjectLocation::new(fs::canonicalize(rig.project.join(".git"))?)?,
    )?;
    fs::write(
        rig.state.join("config.toml"),
        format!(
            "schema_version=1\n[domains.pr.land.projects.\"{}\"]\npoll_seconds=21\n[domains.pr.land.tiers.crucial]\npoll_seconds=12\n[domains.run.projects.\"{}\"]\nreview_exempt=['docs/']\n",
            binding.project_id(),
            binding.project_id()
        ),
    )?;
    let project = show(&["land", "--explain", "--json"])?;
    assert_eq!(project["data"]["fields"]["poll_seconds"]["value"], 21);
    assert_eq!(
        project["data"]["fields"]["poll_seconds"]["layer"],
        "host_project"
    );
    let tier = show(&["land", "--explain", "--tier", "crucial", "--json"])?;
    assert_eq!(tier["data"]["fields"]["poll_seconds"]["value"], 12);
    assert_eq!(tier["data"]["fields"]["poll_seconds"]["layer"], "tier");
    assert_eq!(
        project["data"]["resolved_plan"]["provenance"]["review_scope"]["project"],
        binding.project_id().to_string()
    );
    assert_eq!(
        project["data"]["resolved_plan"]["provenance"]["review_scope"]["exempt_patterns"],
        serde_json::json!(["docs/"])
    );
    Ok(())
}

fn pr_external_failures_and_invalid_arguments_fail_closed() -> Result {
    for flag in ["checks-fail", "merge-fail"] {
        let rig = self::rig()?;
        fs::write(rig.project.join(flag), "")?;
        let output = merge(&rig)?;
        assert_ne!(code(&output), 0, "{flag}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
        assert_eq!(report["data"]["merged"], false);
        if flag == "checks-fail" {
            no_merge(&rig)?;
        }
    }
    let rig = self::rig()?;
    for args in [
        vec!["pr", "merge", "1668"],
        vec!["pr", "merge", "1668", "--head", "abc"],
        vec!["pr", "land", "1668"],
        vec!["pr", "land", "1668", "--head", "abc"],
        vec!["pr", "land", "0", "--head", HEAD],
        vec!["land", "0"],
        vec!["land", "1668", "--head"],
        vec!["pr", "sync", "0"],
    ] {
        assert_eq!(code(&rig.command(&args)?), 2, "{args:?}");
    }
    assert!(!rig.project.join("gh-calls").exists());
    // A short name is valid syntax; it fails when it names no commit here.
    let output = rig.command(&["land", "1668", "--head", "abc"])?;
    assert_eq!(code(&output), 1, "{output:?}");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout.bytes),
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    assert!(text.contains("cannot resolve --head abc"), "{text}");
    assert!(!rig.project.join("gh-calls").exists());
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[domains.run]\nreview_exempt=false\n",
    )?;
    let config_refusal = rig.command(&["land", "1668", "--explain", "--json"])?;
    assert_ne!(code(&config_refusal), 0, "{config_refusal:?}");
    let refusal: serde_json::Value = serde_json::from_slice(&config_refusal.stdout.bytes)?;
    assert_eq!(refusal["error"]["code"], "LAND_POLICY", "{refusal}");
    assert!(!rig.project.join("gh-calls").exists());
    Ok(())
}

fn pr_sync_command_accepts_multiple_numbers_and_no_lane_flag() -> Result {
    let rig = self::rig()?;
    let output = rig.command(&["pr", "sync", "1668", "1669", "--no-lane"])?;
    assert_ne!(
        code(&output),
        2,
        "valid pr sync syntax was rejected: {output:?}"
    );
    Ok(())
}

fn pr_sync_merges_base_pushes_and_records_repository_scoped_carry() -> Result {
    let rig = self::rig()?;
    let approved = live_pr_origin(&rig)?;
    fixture_git(&rig, &["checkout", "main"])?;
    fs::write(rig.project.join("upstream.txt"), "advance the base\n")?;
    fixture_git(&rig, &["add", "upstream.txt"])?;
    fixture_git(&rig, &["commit", "-qm", "advance base"])?;
    fixture_git(&rig, &["push", "-q", "origin", "main"])?;
    let base = fixture_git(&rig, &["rev-parse", "HEAD"])?;
    fs::write(rig.project.join("base-sha"), &base)?;
    fixture_git(&rig, &["checkout", "feature"])?;
    fs::write(
        rig.project.join("reviews.json"),
        serde_json::to_vec(&serde_json::json!([[{
            "id": 7,
            "user": {"login": "reviewer"},
            "state": "APPROVED",
            "commit_id": approved.clone()
        }]]))?,
    )?;
    bind_sync_project(&rig)?;
    let output = rig.command(&["pr", "sync", "1668"])?;
    assert_eq!(code(&output), 0, "{output:?}");
    let origin = rig.root.join("origin.git");
    let pushed = fixture_git(
        &rig,
        &[
            "--git-dir",
            origin.to_str().ok_or("origin path")?,
            "rev-parse",
            "refs/heads/feature",
        ],
    )?;
    assert_ne!(pushed, approved, "sync must push a merge commit");
    let parents = fixture_git(&rig, &["rev-list", "--parents", "-n", "1", &pushed])?;
    assert!(parents.split_whitespace().any(|parent| parent == approved));
    assert!(parents.split_whitespace().any(|parent| parent == base));
    let receipts = fs::read_dir(rig.state.join("landing/approval-carry"))?;
    let repo_key = sha2::Sha256::digest(b"owner/repo")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let prefix = format!("{repo_key}-1668-");
    let receipt = receipts
        .filter_map(std::result::Result::ok)
        .find(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .ok_or("sync approval carry receipt")?;
    let receipt: serde_json::Value = serde_json::from_slice(&fs::read(receipt.path())?)?;
    assert_eq!(receipt["repository"], "owner/repo");
    assert_eq!(receipt["approved_head"], approved);
    assert_eq!(receipt["current_head"], pushed);
    assert_eq!(receipt["base_head"], base);
    fs::write(
        rig.project.join("head.json"),
        serde_json::to_vec(&serde_json::json!({"headRefOid": pushed}))?,
    )?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[domains.pr.land]\napproval_tier='carry'\napproval_carry=['clean_merge']\npublish='rest_ordered'\n",
    )?;
    let landed = rig.command(&["land", "1668", "--json"])?;
    assert_eq!(
        code(&landed),
        0,
        "{}",
        String::from_utf8_lossy(&landed.stdout.bytes)
    );
    let landed: serde_json::Value = serde_json::from_slice(&landed.stdout.bytes)?;
    assert_eq!(landed["data"]["merged"], true, "{landed}");
    assert!(
        landed["data"]["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|warning| warning
                .as_str()
                .unwrap_or_default()
                .contains("carried independent approval"))),
        "{landed}"
    );
    Ok(())
}

fn pr_sync_conflict_aborts_cleanly_and_reports_repair_command() -> Result {
    let rig = self::rig()?;
    let (_head, worktree, output_no_lane) = prepare_conflicted_sync(&rig)?;
    let text_no_lane = format!(
        "{}{}",
        String::from_utf8_lossy(&output_no_lane.stdout.bytes),
        String::from_utf8_lossy(&output_no_lane.stderr.bytes)
    );
    assert!(text_no_lane.contains("base.txt"), "{text_no_lane}");
    assert!(
        text_no_lane.contains("provenant run implement --worktree"),
        "{text_no_lane}"
    );

    let output_default = rig.command(&["pr", "sync", "1668"])?;
    assert_ne!(code(&output_default), 0, "conflict must fail sync");
    let text_default = format!(
        "{}{}",
        String::from_utf8_lossy(&output_default.stdout.bytes),
        String::from_utf8_lossy(&output_default.stderr.bytes)
    );
    assert!(text_default.contains("base.txt"), "{text_default}");
    assert!(
        text_default.contains("implement lane launched for"),
        "{text_default}"
    );
    let git = provenant_os::git::resolve_git_executable(None).ok_or("native Git executable")?;
    let worktree = worktree.to_string_lossy().into_owned();
    let merge_head = rig.execute(
        &git,
        &["-C", &worktree, "rev-parse", "--verify", "-q", "MERGE_HEAD"],
        None,
    )?;
    assert_ne!(code(&merge_head), 0, "worktree MERGE_HEAD must be absent");
    assert!(fixture_git(&rig, &["-C", &worktree, "status", "--porcelain"])?.is_empty());
    Ok(())
}

fn pr_sync_retry_pushes_the_recorded_merge_and_rejects_later_movement() -> Result {
    let rig = self::rig()?;
    let (_head, worktree, _conflict) = prepare_conflicted_sync(&rig)?;
    let resolution = resolve_conflicted_sync(&rig, &worktree)?;
    let retried = rig.command(&["pr", "sync", "1668", "--no-lane"])?;
    assert_eq!(code(&retried), 0, "{retried:?}");
    let remote = fixture_git(&rig, &["ls-remote", "origin", "refs/heads/feature"])?;
    assert!(remote.starts_with(&format!("{resolution}\t")), "{remote}");
    assert!(
        !rig.state.join("landing/approval-carry").exists(),
        "a manually resolved conflict must not create clean-merge approval carry"
    );

    let rig = self::rig()?;
    let (head, worktree, _conflict) = prepare_conflicted_sync(&rig)?;
    resolve_conflicted_sync(&rig, &worktree)?;
    let worktree = worktree.to_string_lossy().into_owned();
    fs::write(
        Path::new(&worktree).join("unrelated.txt"),
        "later movement\n",
    )?;
    fixture_git(&rig, &["-C", &worktree, "add", "unrelated.txt"])?;
    fixture_git(
        &rig,
        &[
            "-C",
            &worktree,
            "commit",
            "-qm",
            "unrelated movement after repair",
        ],
    )?;
    let refused = rig.command(&["pr", "sync", "1668", "--no-lane"])?;
    assert_ne!(code(&refused), 0, "later branch movement must fail sync");
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout.bytes),
        String::from_utf8_lossy(&refused.stderr.bytes)
    );
    assert!(
        message.contains("moved outside its recorded conflict repair"),
        "{message}"
    );
    let remote = fixture_git(&rig, &["ls-remote", "origin", "refs/heads/feature"])?;
    assert!(remote.starts_with(&format!("{head}\t")), "{remote}");

    let mut rig = self::rig()?;
    let (_head, worktree, _conflict) = prepare_conflicted_sync(&rig)?;
    resolve_conflicted_sync(&rig, &worktree)?;
    let ancestor = fixture_git(
        &rig,
        &[
            "-C",
            worktree.to_str().ok_or("worktree path")?,
            "rev-parse",
            "HEAD^1^1",
        ],
    )?;
    let origin = rig.root.join("origin.git");
    let hooks = rig.root.join("git-hooks");
    fs::create_dir(&hooks)?;
    let hook = hooks.join("pre-push");
    let marker = rig.root.join("pre-push-ran");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ngit --git-dir='{}' update-ref refs/heads/feature '{}'\nprintf ran > '{}'\n",
            origin.display(),
            ancestor,
            marker.display()
        ),
    )?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
    let (_, hook_path) = rig
        .env
        .iter_mut()
        .find(|(key, _)| key == "GIT_CONFIG_VALUE_1")
        .ok_or("fixture Git hooks setting")?;
    *hook_path = hooks.clone().into_os_string();
    let raced = rig.command(&["pr", "sync", "1668", "--no-lane"])?;
    assert!(marker.exists(), "pre-push hook did not run: {raced:?}");
    assert_ne!(code(&raced), 0, "remote movement during push must fail");
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&raced.stdout.bytes),
        String::from_utf8_lossy(&raced.stderr.bytes)
    );
    assert!(
        message.contains("push of synchronised pull request branch failed"),
        "{message}"
    );
    let remote = fixture_git(&rig, &["ls-remote", "origin", "refs/heads/feature"])?;
    assert!(remote.starts_with(&format!("{ancestor}\t")), "{remote}");
    Ok(())
}

fn pr_status_prints_one_compact_line_per_pull_request() -> Result {
    let rig = self::rig()?;
    let checks = |entries: Vec<serde_json::Value>| serde_json::json!({"contexts":{"totalCount":entries.len(),"nodes":entries}});
    write_graphql_response(
        &rig,
        serde_json::json!({"data":{"repository":{
            "a00": {
                "number":1668,"state":"OPEN","headRefOid":HEAD,"isDraft":false,
                "mergeStateStatus":"CLEAN","reviewDecision":"APPROVED",
                "url":"https://github.com/owner/repo/pull/1668",
                "statusCheckRollup":checks(vec![
                    serde_json::json!({"__typename":"CheckRun","name":"ci-status","status":"COMPLETED","conclusion":"SUCCESS"}),
                    serde_json::json!({"__typename":"CheckRun","name":"optional","status":"COMPLETED","conclusion":"SKIPPED"})
                ])
            },
            "a01": {
                "number":1669,"state":"OPEN","headRefOid":OTHER,"isDraft":true,
                "mergeStateStatus":"BLOCKED","reviewDecision":"",
                "url":"https://github.com/owner/repo/pull/1669",
                "statusCheckRollup":checks(vec![
                    serde_json::json!({"__typename":"CheckRun","name":"pass","status":"COMPLETED","conclusion":"SUCCESS"}),
                    serde_json::json!({"__typename":"CheckRun","name":"skip","status":"COMPLETED","conclusion":"SKIPPED"}),
                    serde_json::json!({"__typename":"CheckRun","name":"pending","status":"IN_PROGRESS"}),
                    serde_json::json!({"__typename":"CheckRun","name":"fail","status":"COMPLETED","conclusion":"FAILURE"})
                ])
            }
        }}}),
    )?;
    // Only a required check can fail a pull request's CI.
    require_check(&rig, "ci-status\nfail")?;
    // The observer reads each head's checks itself: serve the second pull
    // request the checks its rollup reports.
    fs::write(
        rig.project.join("checks-1669.json"),
        r#"[{"name":"ci-status","bucket":"pass"},{"name":"skip","bucket":"skipping"},{"name":"pending","bucket":"pending"},{"name":"fail","bucket":"fail"}]"#,
    )?;
    let output = rig.command(&["pr", "status", "1668", "1669"])?;
    assert_eq!(code(&output), 0, "{output:?}");
    let text = String::from_utf8(output.stdout.bytes)?;
    assert!(text.starts_with("2 PRs:"), "{text}");
    assert!(
        text.lines().any(|line| {
            line.starts_with("next: ") && line.ends_with("provenant ci failures pr 1669")
        }),
        "{text}"
    );
    let line = text
        .lines()
        .find(|line| line.starts_with("#1669 "))
        .ok_or("missing PR")?;
    for part in [
        "checks=2/4",
        "fail=1",
        "pending=1",
        "merge=blocked",
        "draft",
    ] {
        assert!(line.contains(part), "{line}");
    }
    let output = rig.command(&["pr", "status", "1668", "1669", "--full"])?;
    assert_eq!(code(&output), 0, "{output:?}");
    Ok(())
}

fn pr_status_keeps_facts_when_check_data_is_unavailable() -> Result {
    for fail_checks in [false, true] {
        let rig = self::rig()?;
        fs::write(
            rig.project.join("status-1668.json"),
            format!(
                r#"{{"state":"OPEN","headRefOid":"{HEAD}","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","isDraft":false}}"#
            ),
        )?;
        fs::write(rig.project.join("graphql-fail"), "")?;
        if fail_checks {
            fs::write(rig.project.join("checks-fail"), "")?;
        } else {
            // Empty check data is unavailable, rather than a passing result.
            fs::write(rig.project.join("checks.json"), "[]")?;
        }
        let output = rig.command(&["pr", "status", "1668", "--json"])?;
        assert_eq!(code(&output), 0, "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
        assert_eq!(report["data"][0]["head"], HEAD);
        assert!(report["data"][0]["checks_total"].is_null());
        assert_eq!(report["data"][0]["merge"], "clean");
        let output = rig.command(&["pr", "status", "1668"])?;
        assert!(String::from_utf8(output.stdout.bytes)?.contains("checks=unavailable"));
        no_merge(&rig)?;
    }
    Ok(())
}

fn pr_status_preserves_partial_results() -> Result {
    let rig = self::rig()?;
    write_graphql_response(
        &rig,
        serde_json::json!({"data":{"repository":{
            "a00": {"number":1668,"state":"OPEN","headRefOid":HEAD,"isDraft":false,
                "mergeStateStatus":"CLEAN","reviewDecision":"APPROVED",
                "url":"https://github.com/owner/repo/pull/1668",
                "statusCheckRollup":{"contexts":{"totalCount":1,"nodes":[
                    {"__typename":"CheckRun","name":"ci-status","status":"COMPLETED","conclusion":"SUCCESS"}
                ]}}},
            "a01": null
        }}}),
    )?;
    let output = rig.command(&["pr", "status", "1668", "9999", "--json"])?;
    assert_eq!(code(&output), 0, "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_eq!(report["data"][0]["head"], HEAD);
    assert_eq!(report["data"][1]["state"], "UNAVAILABLE");
    assert!(report["data"][1]["error"].is_string());
    Ok(())
}

fn ci_failures_pr_batch_returns_one_entry_per_pr_with_one_batched_read() -> Result {
    let rig = self::rig()?;
    let output = rig.command(&["ci", "failures", "pr", "1", "2", "--json"])?;
    assert_eq!(code(&output), 0, "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    let data = report["data"].as_array().ok_or("data array")?;
    assert_eq!(data.len(), 2);
    assert_eq!(data[0]["pr"], 1);
    assert_eq!(data[1]["pr"], 2);

    let gh_calls = fs::read_to_string(rig.project.join("gh-calls"))?;
    let graphql_calls = gh_calls
        .lines()
        .filter(|line| line.contains("graphql"))
        .count();
    assert_eq!(
        graphql_calls, 1,
        "expected exactly 1 batched GraphQL read, but got:\n{gh_calls}"
    );
    Ok(())
}

fn ci_failures_flag_form_accepts_multiple_prs_with_one_batched_read() -> Result {
    let rig = self::rig()?;
    let output = rig.command(&["ci", "failures", "--pr", "1", "--pr", "2", "--json"])?;
    assert_eq!(code(&output), 0, "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    let data = report["data"].as_array().ok_or("data array")?;
    assert_eq!(data.len(), 2);
    assert_eq!(data[0]["pr"], 1);
    assert_eq!(data[1]["pr"], 2);

    let gh_calls = fs::read_to_string(rig.project.join("gh-calls"))?;
    let graphql_calls = gh_calls
        .lines()
        .filter(|line| line.contains("graphql"))
        .count();
    assert_eq!(
        graphql_calls, 1,
        "expected exactly 1 batched GraphQL read, but got:\n{gh_calls}"
    );
    Ok(())
}

fn normalise_repo_api_argument(argument: &str) -> Option<String> {
    let mut segments = argument.splitn(4, '/');
    let resource = segments.next()?;
    let owner = segments.next()?;
    let repository = segments.next()?;
    if resource != "repos"
        || !matches!(
            (owner, repository),
            ("owner", "repo") | ("{owner}", "{repo}")
        )
    {
        return None;
    }
    Some(match segments.next() {
        Some(suffix) => format!("repos/{{owner}}/{{repo}}/{suffix}"),
        None => "repos/{owner}/{repo}".into(),
    })
}

/// Compare API operations after removing HTTP transport flags and canonicalising
/// the repository identity used by this fixture.
fn normalise_api_call(args: &[String]) -> Result<String> {
    if args.first().map(String::as_str) != Some("api") {
        return Ok(args.join(" "));
    }
    let mut operation = Vec::with_capacity(args.len());
    let mut arguments = args.iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--include" => {}
            "-H" => {
                arguments.next().ok_or("missing API header")?;
            }
            _ => operation
                .push(normalise_repo_api_argument(argument).unwrap_or_else(|| argument.to_owned())),
        }
    }
    Ok(operation.join(" "))
}

// The fake gh executable's stdout and stderr are its wire protocol.
#[allow(clippy::disallowed_methods)]
fn fake_gh(args: &[String]) -> Result<u8> {
    let call = args.join(" ");
    // Real gh rejects JSON fields it does not have; so does this fake.
    if let Some(at) = args.iter().position(|arg| arg == "--json") {
        let known: &[&str] = match (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str),
        ) {
            (Some("pr"), Some("view" | "list")) => &[
                "baseRefName",
                "baseRefOid",
                "headRefName",
                "headRefOid",
                "headRepository",
                "headRepositoryOwner",
                "isCrossRepository",
                "isDraft",
                "mergeCommit",
                "mergeStateStatus",
                "mergeable",
                "mergedAt",
                "number",
                "reviewDecision",
                "state",
                "title",
                "url",
            ],
            (Some("pr"), Some("checks")) => &[
                "bucket",
                "completedAt",
                "description",
                "event",
                "link",
                "name",
                "startedAt",
                "state",
                "workflow",
            ],
            (Some("repo"), Some("view")) => {
                &["defaultBranchRef", "name", "nameWithOwner", "owner", "url"]
            }
            _ => &[],
        };
        for field in args
            .get(at + 1)
            .map(String::as_str)
            .unwrap_or("")
            .split(',')
        {
            if !known.is_empty() && !known.contains(&field) {
                let _ = writeln!(io::stderr(), "Unknown JSON field: {field:?}");
                return Ok(1);
            }
        }
    }
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("gh-calls")?,
        "{call}"
    )?;
    let normalised = normalise_api_call(args)?;
    match normalised.as_str() {
        "repo view --json nameWithOwner" => {
            io::stdout().write_all(br#"{"nameWithOwner":"owner/repo"}"#)?;
        }
        value if value.starts_with("api graphql -f query=") => {
            if Path::new("graphql-fail").exists() {
                writeln!(io::stderr(), "gh: HTTP 500: fixture GraphQL failure")?;
                return Ok(1);
            }
            if Path::new("graphql-response.json").exists() {
                let response: serde_json::Value =
                    serde_json::from_slice(&fs::read("graphql-response.json")?)?;
                let bytes = serde_json::to_vec(&response)?;
                io::stdout().write_all(b"HTTP/2 200\r\n\r\n")?;
                io::stdout().write_all(&bytes)?;
                return Ok(0);
            }
            let body = serde_json::json!({
                "data": {
                    "repository": {
                        "a00": {
                            "number": 1,
                            "state": "OPEN",
                            "headRefOid": HEAD,
                            "isDraft": false,
                            "mergeStateStatus": "CLEAN",
                            "reviewDecision": "APPROVED",
                            "url": "https://github.com/owner/repo/pull/1",
                            "statusCheckRollup": {
                                "contexts": {
                                    "totalCount": 0,
                                    "nodes": []
                                }
                            }
                        },
                        "a01": {
                            "number": 2,
                            "state": "OPEN",
                            "headRefOid": OTHER,
                            "isDraft": false,
                            "mergeStateStatus": "CLEAN",
                            "reviewDecision": "APPROVED",
                            "url": "https://github.com/owner/repo/pull/2",
                            "statusCheckRollup": {
                                "contexts": {
                                    "totalCount": 0,
                                    "nodes": []
                                }
                            }
                        }
                    }
                }
            });
            let bytes = serde_json::to_vec(&body)?;
            io::stdout().write_all(b"HTTP/2 200\r\n\r\n")?;
            io::stdout().write_all(&bytes)?;
        }
        "api repos/{owner}/{repo}" => {
            if let Ok(status) = fs::read_to_string("repository-http") {
                writeln!(
                    io::stdout(),
                    "HTTP/2 {status}\r\nretry-after: 600\r\n\r\n{{}}"
                )?;
                writeln!(io::stderr(), "HTTP error")?;
                return Ok(1);
            }
            io::stdout().write_all(br#"{"default_branch":"main","html_url":"https://github.com/owner/repo","full_name":"owner/repo","owner":{"login":"owner"}}"#)?;
        }
        "api --paginate --slurp repos/{owner}/{repo}/pulls/1668/reviews?per_page=100" => {
            if Path::new("reviews.json").exists() {
                io::stdout().write_all(&fs::read("reviews.json")?)?;
            } else {
                io::stdout().write_all(b"[[]]")?;
            }
        }
        "api repos/{owner}/{repo}/pulls/1668" => {
            if Path::new("read-fail-after-merge").exists() && Path::new("merge-args").exists() {
                writeln!(io::stderr(), "HTTP 502 Bad Gateway")?;
                return Ok(1);
            }
            let head_value: serde_json::Value = serde_json::from_slice(&fs::read("head.json")?)?;
            let next = if Path::new("head-seq").exists() {
                let seq = fs::read_to_string("head-seq")?;
                let mut lines = seq.lines();
                let next = lines.next().unwrap_or(HEAD).to_owned();
                let rest: Vec<&str> = lines.collect();
                if !rest.is_empty() {
                    fs::write("head-seq", rest.join("\n"))?;
                }
                next
            } else if Path::new("head-read").exists() && Path::new("move-head").exists() {
                OTHER.to_owned()
            } else {
                head_value["headRefOid"].as_str().unwrap_or(HEAD).to_owned()
            };
            fs::write("head-read", "")?;
            let merged = Path::new("merged").exists()
                || (Path::new("merge-after-read").exists() && next == OTHER);
            let closed = merged || Path::new("closed").exists();
            let mergeable = match head_value["mergeable"].as_str() {
                Some("CONFLICTING") => Some(false),
                Some("UNKNOWN") => None,
                _ => Some(true),
            };
            let base = if Path::new("live-pr").exists() {
                fs::read_to_string("base-sha")?
            } else {
                HEAD.to_owned()
            };
            let draft =
                Path::new("draft").exists() || head_value["isDraft"].as_bool().unwrap_or(false);
            // A merge wait meets these one reading at a time.
            if let Ok(statuses) = fs::read_to_string("pull-http") {
                let mut statuses = statuses.lines();
                if let Some(status) = statuses.next() {
                    fs::write("pull-http", statuses.collect::<Vec<_>>().join("\n"))?;
                    writeln!(io::stdout(), "HTTP/2 {status}\r\n\r\n{{}}")?;
                    writeln!(io::stderr(), "HTTP {status}")?;
                    return Ok(1);
                }
            }
            let id = if Path::new("head-read-twice").exists() {
                2
            } else {
                1
            };
            if Path::new("replace-after-read").exists() {
                fs::write("head-read-twice", "")?;
            }
            let body = serde_json::json!({"id":id,"state":if closed {"closed"} else {"open"}, "head":{"sha":next,"ref":"feature","repo":{"full_name":"owner/repo"}}, "base":{"sha":base,"ref":"main","repo":{"full_name":"owner/repo"}}, "mergeable":mergeable,"mergeable_state":"clean","merged_at":if merged {Some("2020-01-01T00:00:00Z")} else {None},"merge_commit_sha":if merged {Some(MERGE)} else {None},"title":"fixture","user":{"login":"fixture-author"},"draft":draft,"html_url":"https://github.com/owner/repo/pull/1668"});
            io::stdout().write_all(&serde_json::to_vec(&body)?)?;
        }
        // A second pull request, for batch status: it sits on the other head.
        "api repos/{owner}/{repo}/pulls/1669" => {
            let body = serde_json::json!({"state":"open","head":{"sha":OTHER,"ref":"second","repo":{"full_name":"owner/repo"}},"base":{"sha":HEAD,"ref":"main","repo":{"full_name":"owner/repo"}},"mergeable":null,"mergeable_state":"blocked","merged_at":null,"merge_commit_sha":null,"title":"fixture","user":{"login":"fixture-author"},"draft":true,"html_url":"https://github.com/owner/repo/pull/1669"});
            io::stdout().write_all(&serde_json::to_vec(&body)?)?;
        }
        value if value.contains("repos/{owner}/{repo}/rules/branches/main") => {
            // No ruleset: an empty page of rules (array of pages when slurped).
            let body = if value.contains("--slurp") {
                "[[]]"
            } else {
                "[]"
            };
            io::stdout().write_all(body.as_bytes())?;
        }
        value
            if value.contains("repos/{owner}/{repo}/branches/main")
                && !value.contains("/protection") =>
        {
            let contexts = fake_forge::required_checks(Path::new("."));
            let body = fake_forge::branch_read("main", &contexts);
            io::stdout().write_all(&serde_json::to_vec(&body)?)?;
        }
        "pr view 1668 --json headRefOid" | "pr view 1668 --json headRefOid,mergeable" => {
            if Path::new("head-seq").exists() {
                // One head per read, the last one repeating: scripted head movement.
                let seq = fs::read_to_string("head-seq")?;
                let mut lines = seq.lines();
                let next = lines.next().unwrap_or(HEAD).to_owned();
                let rest: Vec<&str> = lines.collect();
                if !rest.is_empty() {
                    fs::write("head-seq", rest.join("\n"))?;
                }
                write!(io::stdout(), "{{\"headRefOid\":\"{next}\"}}")?;
            } else if Path::new("head-read").exists() && Path::new("move-head").exists() {
                write!(io::stdout(), "{{\"headRefOid\":\"{OTHER}\"}}")?;
            } else {
                io::stdout().write_all(&fs::read("head.json")?)?;
            }
            fs::write("head-read", "")?;
        }
        "pr view 1668 --json state,baseRefName,headRefName,isCrossRepository,title,mergeCommit,mergedAt" =>
        {
            let state = if Path::new("merged").exists() {
                "MERGED"
            } else {
                "OPEN"
            };
            write!(
                io::stdout(),
                r#"{{"state":"{state}","baseRefName":"main","headRefName":"feature","isCrossRepository":false}}"#
            )?;
        }
        "pr view 1668 --json baseRefName,url" => {
            io::stdout().write_all(
                br#"{"baseRefName":"main","url":"https://github.com/owner/repo/pull/1668"}"#,
            )?;
        }
        value if value.starts_with("api repos/{owner}/{repo}/git/commits/") => {
            let commit = value.rsplit('/').next().ok_or("commit")?;
            let tree = if Path::new("live-pr").exists() {
                let git = provenant_os::git::resolve_git_executable(None)
                    .ok_or("native Git executable")?;
                let output = provenant_os::fixture::git_command_at(git)
                    .current_dir(".")
                    .args(["rev-parse", &format!("{commit}^{{tree}}")])
                    .output()?;
                if !output.status.success() {
                    return Err("cannot resolve live PR commit tree".into());
                }
                String::from_utf8(output.stdout)?.trim().to_owned()
            } else {
                OTHER.to_owned()
            };
            let body = serde_json::json!({"tree":{"sha":tree}});
            io::stdout().write_all(&serde_json::to_vec(&body)?)?;
        }
        "api repos/{owner}/{repo}/branches/main" => {
            if Path::new("rate-read-once").exists() {
                fs::remove_file("rate-read-once")?;
                writeln!(io::stdout(), "HTTP/2 429\r\nretry-after: 0\r\n\r\n{{}}")?;
                writeln!(io::stderr(), "HTTP 429")?;
                return Ok(1);
            }
            if Path::new("ruleset-only").exists() {
                io::stdout().write_all(br#"{"protected":true}"#)?;
            } else {
                io::stdout().write_all(br#"{"protected":false}"#)?;
            }
        }
        "api repos/{owner}/{repo}/branches/main/protection" => {
            // The CI observer reads the required set from classic protection.
            let contexts = fake_forge::required_checks(Path::new("."));
            if let Some(body) = fake_forge::protection_read(&contexts) {
                io::stdout().write_all(b"HTTP/2.0 200 OK\r\n\r\n")?;
                io::stdout().write_all(&serde_json::to_vec(&body)?)?;
                return Ok(0);
            }
            io::stdout().write_all(b"HTTP/2.0 404 Not Found\r\n\r\n")?;
            if Path::new("protection-404").exists() {
                io::stdout().write_all(br#"{"message":"Not Found","status":"404"}"#)?;
            } else {
                io::stdout().write_all(br#"{"message":"Branch not protected","status":"404"}"#)?;
            }
            writeln!(io::stderr(), "gh: Not Found (HTTP 404)")?;
            return Ok(1);
        }
        "api --paginate --slurp repos/{owner}/{repo}/rules/branches/main?per_page=100" => {
            if Path::new("rules-fail").exists() {
                return Ok(1);
            }
            if Path::new("required.json").exists() {
                io::stdout().write_all(&fs::read("required.json")?)?;
            } else {
                io::stdout().write_all(b"[[]]")?;
            }
        }
        // The CI observer reads one page per request, with response headers.
        value
            if value.starts_with("api repos/{owner}/{repo}/commits/")
                && value.contains("/statuses?per_page=100&page=") =>
        {
            let page: usize = value.rsplit("&page=").next().ok_or("page")?.parse()?;
            let pages: Vec<serde_json::Value> = if Path::new("statuses.json").exists() {
                serde_json::from_slice(&fs::read("statuses.json")?)?
            } else {
                Vec::new()
            };
            io::stdout().write_all(b"HTTP/2.0 200 OK\r\n\r\n")?;
            let body = pages
                .get(page - 1)
                .cloned()
                .unwrap_or_else(|| serde_json::json!([]));
            io::stdout().write_all(&serde_json::to_vec(&body)?)?;
        }
        // Actions runs for a head. By default the head has one finished run;
        // `no-actions-runs` is a push whose workflow has not started yet.
        value if value.starts_with("api repos/{owner}/{repo}/actions/runs?head_sha=") => {
            io::stdout().write_all(b"HTTP/2.0 200 OK\r\n\r\n")?;
            let runs = if Path::new("no-actions-runs").exists() {
                serde_json::json!([])
            } else {
                serde_json::json!([{"status":"completed","conclusion":"success"}])
            };
            io::stdout().write_all(&serde_json::to_vec(
                &serde_json::json!({"total_count":runs.as_array().map_or(0, Vec::len),"workflow_runs":runs}),
            )?)?;
        }
        value
            if value.starts_with("api repos/{owner}/{repo}/commits/")
                && value.contains("/check-runs?per_page=100&filter=latest&page=") =>
        {
            let commit = value
                .split("/commits/")
                .nth(1)
                .and_then(|part| part.split('/').next())
                .ok_or("check commit")?;
            if Path::new("live-pr").exists() {
                let live_head: serde_json::Value = serde_json::from_slice(&fs::read("head.json")?)?;
                let base = fs::read_to_string("base-sha")?;
                let head = live_head["headRefOid"].as_str().ok_or("head")?;
                if commit != head && commit != base {
                    // Landing checks its synthetic merge candidate, not only
                    // the PR head. Bind its parents to this fixture's subject.
                    provenant_core::GitOid::parse(commit)?;
                    let parents = provenant_os::fixture::run_git(
                        &std::env::current_dir()?,
                        &["show", "-s", "--format=%P", commit],
                    )?;
                    let parents = std::str::from_utf8(&parents)?;
                    assert_eq!(
                        parents.split_whitespace().collect::<Vec<_>>(),
                        [base.as_str(), head],
                        "{value}"
                    );
                }
            } else {
                assert!(commit == HEAD || commit == OTHER, "{value}");
            }
            let page: usize = value.rsplit("&page=").next().ok_or("page")?.parse()?;
            if Path::new("checks-fail").exists() {
                io::stdout().write_all(b"HTTP/2.0 404 Not Found\r\n\r\n{}")?;
                return Ok(1);
            }
            if Path::new("flaky").exists() {
                fs::remove_file("flaky")?;
                io::stdout().write_all(b"HTTP/2.0 502 Bad Gateway\r\n\r\n{}")?;
                writeln!(io::stderr(), "gh: HTTP 502: Bad Gateway")?;
                return Ok(1);
            }
            io::stdout().write_all(b"HTTP/2.0 200 OK\r\n\r\n")?;
            let file = if commit == OTHER && Path::new("checks-1669.json").exists() {
                "checks-1669.json"
            } else {
                "checks.json"
            };
            let raw = fs::read(file)?;
            let Some(checks) = serde_json::from_slice::<Vec<serde_json::Value>>(&raw)
                .ok()
                .filter(|checks| checks.iter().all(|check| check.get("check_runs").is_none()))
            else {
                // Literal pages, served one per request.
                let pages: Vec<serde_json::Value> = serde_json::from_slice(&raw)?;
                let body = pages
                    .get(page - 1)
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({"check_runs":[]}));
                io::stdout().write_all(&serde_json::to_vec(&body)?)?;
                return Ok(0);
            };
            let runs: Vec<_> = checks.iter().enumerate().map(|(index, check)| {
                let (status, conclusion) = match check["bucket"].as_str().unwrap_or_default() {
                    "pass" => ("completed", "success"), "skipping" => ("completed", "skipped"),
                    "pending" => ("in_progress", ""), "fail" => ("completed", "failure"),
                    "cancel" => ("completed", "cancelled"), _ => ("unknown", ""),
                };
                let name = check["name"].as_str().map(str::to_owned).unwrap_or_else(|| format!("check-{index}"));
                // A far-future registration is a check that has only just appeared.
                let started = if Path::new("fresh-checks").exists() { "2999-01-01T00:00:00Z" } else { "2020-01-01T00:00:00Z" };
                let mut run = serde_json::json!({"name":name,"head_sha":commit,"status":status,"conclusion":conclusion,"started_at":started});
                if let Some(app) = check["app"].as_u64() { run["app"] = serde_json::json!({"id":app}); }
                run
            }).collect();
            io::stdout().write_all(&serde_json::to_vec(
                &serde_json::json!({"check_runs":runs}),
            )?)?;
            if file == "checks.json" && Path::new("checks-next.json").exists() {
                fs::rename("checks-next.json", "checks.json")?;
            }
        }
        "pr checks 1668 --json bucket" | "pr checks 1668 --json name,bucket" => {
            if Path::new("checks-fail").exists() {
                return Ok(8);
            }
            let checks = fs::read("checks.json")?;
            io::stdout().write_all(&checks)?;
            if Path::new("checks-next.json").exists() {
                fs::rename("checks-next.json", "checks.json")?;
            }
            if String::from_utf8_lossy(&checks).contains("pending") {
                return Ok(8);
            }
        }
        "pr checks 1669 --json name,bucket" => {
            // Like gh: the JSON still prints, and pending or failing checks exit non-zero.
            let checks = fs::read_to_string("checks-1669.json")?;
            write!(io::stdout(), "{checks}")?;
            return Ok(if checks.contains("pending") { 8 } else { 0 });
        }
        value
            if value.starts_with("pr view ")
                && value.ends_with(
                    "--json state,headRefOid,mergeStateStatus,reviewDecision,isDraft,url",
                ) =>
        {
            let path = format!("status-{}.json", args[2]);
            let mut view: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
            view["url"] = format!("https://github.com/owner/repo/pull/{}", args[2]).into();
            io::stdout().write_all(&serde_json::to_vec(&view)?)?;
            let next = format!("status-{}.next.json", args[2]);
            if Path::new(&next).exists() {
                fs::rename(next, path)?;
            }
        }
        value if value.starts_with("api --method PUT repos/{owner}/{repo}/pulls/1668/merge ") => {
            fs::write("merge-args", args.join("\n") + "\n")?;
            for (flag, status) in [("merge-conflict", 409), ("merge-not-allowed", 405)] {
                if Path::new(flag).exists() {
                    let body = if Path::new("merge-refusal-message").exists() {
                        let msg = fs::read_to_string("merge-refusal-message")?;
                        format!(r#"{{"message":"{}","status":"{}"}}"#, msg.trim(), status)
                    } else {
                        "{}".to_owned()
                    };
                    writeln!(
                        io::stdout(),
                        "HTTP/2 {status}\r\nX-RateLimit-Remaining: 0\r\n\r\n{body}"
                    )?;
                    writeln!(io::stderr(), "HTTP {status}")?;
                    return Ok(1);
                }
            }
            if Path::new("rate-once").exists() || Path::new("rate-always").exists() {
                // A secondary limit sends Retry-After; an exhausted primary
                // window sends a zero remaining count and its reset instead.
                let headers = if Path::new("rate-once").exists() {
                    fs::remove_file("rate-once")?;
                    "HTTP/2 429\r\nRetry-After: 0\r\nX-RateLimit-Reset: 4102444800"
                } else {
                    "HTTP/2 403\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 4102444800"
                };
                writeln!(io::stdout(), "{headers}\r\n\r\n{{}}")?;
                writeln!(io::stderr(), "API rate limit exceeded")?;
                return Ok(1);
            }
            if Path::new("merge-fail").exists() {
                return Ok(1);
            }
            // A queued merge has not happened yet; anything else has.
            if !Path::new("merge-queue").exists() {
                fs::write("merged", "")?;
            }
            if Path::new("merge-delay").exists() {
                // GitHub merged, but the response consumes the remaining budget.
                #[allow(clippy::disallowed_methods)] // Bound fixture lifetime if cleanup fails.
                std::thread::park_timeout(std::time::Duration::from_secs(120));
            }
            if Path::new("merge-timeout").exists() {
                // The merge took effect, but the reply was lost.
                writeln!(io::stderr(), "gh: HTTP 502: Bad Gateway")?;
                return Ok(1);
            }
            let sha = if Path::new("head.json").exists() {
                let head_value: serde_json::Value =
                    serde_json::from_slice(&fs::read("head.json")?)?;
                head_value["headRefOid"].as_str().unwrap_or(HEAD).to_owned()
            } else {
                HEAD.to_owned()
            };
            write!(
                io::stdout(),
                "{{\"merged\":{},\"sha\":\"{sha}\"}}",
                !Path::new("merge-queue").exists()
            )?;
        }
        _ => return Err(format!("unexpected gh arguments: {call}").into()),
    }
    Ok(0)
}

// A harness=false target: main reports fixture and test failures on stderr.
#[allow(clippy::disallowed_methods)]
fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "--forge-port") {
        return match support::fake_forge_port(&args) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                let _ = writeln!(io::stderr(), "fake forge port: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let result = if args
        .first()
        .is_some_and(|arg| matches!(arg.as_str(), "pr" | "api" | "repo"))
    {
        fake_gh(&args)
    } else {
        type Test = (&'static str, fn() -> Result);
        let tests: &[Test] = &[
            (
                "pr_status_preserves_partial_results",
                pr_status_preserves_partial_results,
            ),
            (
                "wait_pr_reports_the_observed_head_and_passes",
                wait_pr_reports_the_observed_head_and_passes,
            ),
            (
                "wait_pr_settles_when_every_check_concluded_without_a_required_set",
                wait_pr_settles_when_every_check_concluded_without_a_required_set,
            ),
            (
                "wait_pr_holds_a_green_head_until_actions_runs_exist_or_the_grace_ends",
                wait_pr_holds_a_green_head_until_actions_runs_exist_or_the_grace_ends,
            ),
            (
                "wait_pr_until_merged_succeeds_on_a_merge_and_names_what_landed",
                wait_pr_until_merged_succeeds_on_a_merge_and_names_what_landed,
            ),
            (
                "wait_pr_until_merged_fails_on_a_close_without_a_merge",
                wait_pr_until_merged_fails_on_a_close_without_a_merge,
            ),
            (
                "wait_pr_until_merged_reports_a_head_pushed_just_before_the_merge",
                wait_pr_until_merged_reports_a_head_pushed_just_before_the_merge,
            ),
            (
                "wait_pr_until_merged_ends_at_once_when_the_repository_lookup_fails",
                wait_pr_until_merged_ends_at_once_when_the_repository_lookup_fails,
            ),
            (
                "wait_pr_until_merged_ends_at_once_when_the_pull_read_is_refused",
                wait_pr_until_merged_ends_at_once_when_the_pull_read_is_refused,
            ),
            (
                "wait_pr_until_merged_rides_out_a_server_error",
                wait_pr_until_merged_rides_out_a_server_error,
            ),
            (
                "wait_pr_until_merged_fails_when_the_pull_request_changes_identity",
                wait_pr_until_merged_fails_when_the_pull_request_changes_identity,
            ),
            (
                "wait_pr_suggestion_keeps_an_explicit_project",
                wait_pr_suggestion_keeps_an_explicit_project,
            ),
            (
                "wait_pr_suggests_commands_that_parse",
                wait_pr_suggests_commands_that_parse,
            ),
            (
                "wait_pr_head_ignores_the_stale_head_then_settles_on_the_new_one",
                wait_pr_head_ignores_the_stale_head_then_settles_on_the_new_one,
            ),
            (
                "land_refuses_unpassed_missing_and_malformed_checks",
                land_refuses_unpassed_missing_and_malformed_checks,
            ),
            (
                "land_refuses_head_changes_before_and_after_checks",
                land_refuses_head_changes_before_and_after_checks,
            ),
            (
                "land_plain_singleton_uses_batch_driver",
                land_plain_singleton_uses_batch_driver,
            ),
            (
                "land_explains_poll_and_budget_sources",
                land_explains_poll_and_budget_sources,
            ),
            (
                "land_refuses_a_rest_merge_409_as_head_moved",
                land_refuses_a_rest_merge_409_as_head_moved,
            ),
            (
                "land_refuses_a_rest_merge_405_with_a_next_step",
                land_refuses_a_rest_merge_405_with_a_next_step,
            ),
            (
                "land_refuses_a_rest_merge_405_carrying_github_message",
                land_refuses_a_rest_merge_405_carrying_github_message,
            ),
            (
                "land_refuses_a_draft_pull_request_before_gate_step",
                land_refuses_a_draft_pull_request_before_gate_step,
            ),
            (
                "pr_external_failures_and_invalid_arguments_fail_closed",
                pr_external_failures_and_invalid_arguments_fail_closed,
            ),
            (
                "pr_sync_command_accepts_multiple_numbers_and_no_lane_flag",
                pr_sync_command_accepts_multiple_numbers_and_no_lane_flag,
            ),
            (
                "pr_sync_merges_base_pushes_and_records_repository_scoped_carry",
                pr_sync_merges_base_pushes_and_records_repository_scoped_carry,
            ),
            (
                "pr_sync_conflict_aborts_cleanly_and_reports_repair_command",
                pr_sync_conflict_aborts_cleanly_and_reports_repair_command,
            ),
            (
                "pr_sync_retry_pushes_the_recorded_merge_and_rejects_later_movement",
                pr_sync_retry_pushes_the_recorded_merge_and_rejects_later_movement,
            ),
            (
                "pr_status_prints_one_compact_line_per_pull_request",
                pr_status_prints_one_compact_line_per_pull_request,
            ),
            (
                "pr_status_keeps_facts_when_check_data_is_unavailable",
                pr_status_keeps_facts_when_check_data_is_unavailable,
            ),
            (
                "ci_failures_pr_batch_returns_one_entry_per_pr_with_one_batched_read",
                ci_failures_pr_batch_returns_one_entry_per_pr_with_one_batched_read,
            ),
            (
                "ci_failures_flag_form_accepts_multiple_prs_with_one_batched_read",
                ci_failures_flag_form_accepts_multiple_prs_with_one_batched_read,
            ),
        ];
        provenant_supervisor::fixture::run_libtest(
            &args.iter().map(Into::into).collect::<Vec<_>>(),
            &tests.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            |name| {
                let (_, test) = tests
                    .iter()
                    .find(|(candidate, _)| *candidate == name)
                    .ok_or_else(|| io::Error::other("unknown PR test"))?;
                test().map_err(|error| io::Error::other(error.to_string()))
            },
        )
        .map(|()| 0)
        .map_err(Into::into)
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let _ = writeln!(io::stderr(), "{error}");
            ExitCode::FAILURE
        }
    }
}
