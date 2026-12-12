#[test]
#[ignore = "manual quota timer CPU profile with a configured no-probe account"]
#[allow(clippy::disallowed_methods)]
#[allow(
    clippy::print_stderr,
    reason = "this ignored test prints its CPU report"
)]
fn quota_tick_idle_timer_cpu_with_fake_model_listing_provider()
-> Result<(), Box<dyn std::error::Error>> {
    const TEST: &str = "fabric::peer_tests::quota_tick_profile_tests::quota_tick_idle_timer_cpu_with_fake_model_listing_provider";
    if std::env::var_os("PROVENANT_PROFILE_FAKE_PROVIDER_CHILD").is_none() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let fake_bin = temp.path().join("fake-bin");
        std::fs::create_dir(&fake_bin)?;
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o700))?;
        let fake_codex = fake_bin.join("codex");
        let provider_script = if std::env::var_os("PROVENANT_PROFILE_REAL_CODEX").is_some() {
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$MODEL_LIST_LOG\"\nexec \"$PROVENANT_PROFILE_REAL_CODEX\" \"$@\"\n"
        } else {
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$MODEL_LIST_LOG\"\nprintf '%s\\n' '{\"models\":[{\"slug\":\"gpt-6.2-sol\",\"supported_reasoning_levels\":[{\"effort\":\"high\"}]}]}'\n"
        };
        std::fs::write(&fake_codex, provider_script)?;
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o700))?;
        let log = temp.path().join("model-list.log");
        let path = format!("{}:/usr/bin:/bin", fake_bin.display());
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST, "--ignored", "--nocapture"])
            .env_remove(provenant_core::consumer_env::LANE_DEPTH)
            .env_remove(provenant_core::consumer_env::PARENT_ATTEMPT_ID)
            .env_remove(provenant_core::STATE_DIRECTORY_ENV)
            .env_remove(provenant_core::RUN_STATE_DIRECTORY_ENV)
            .env("PATH", path)
            .env("MODEL_LIST_LOG", &log)
            .env("PROVENANT_PROFILE_FAKE_PROVIDER_CHILD", "1")
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "child stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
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

    use provenant_core::Clock;
    use provenant_quota::{AccountScope, ProbeCapture, ProbeFailure, QuotaError, QuotaProbePlan};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;
    let model_log_base =
        std::path::PathBuf::from(std::env::var_os("MODEL_LIST_LOG").ok_or("model listing log")?);
    let baseline_log = model_log_base.with_file_name("model-list-baseline.log");
    let after_log = model_log_base.with_file_name("model-list-after.log");

    struct Effects(std::sync::atomic::AtomicUsize);
    impl provenant_quota::QuotaEffects for Effects {
        fn accounts(&self) -> Result<Vec<AccountScope>, QuotaError> {
            Ok(vec![AccountScope {
                extra: Default::default(),
                adapter: "codex".into(),
                account_key: "codex-profile".into(),
                label: "fixture".into(),
            }])
        }
        fn capture(
            &self,
            _: &QuotaProbePlan,
            _: Option<&provenant_quota::AccountRecord>,
        ) -> Result<ProbeCapture, ProbeFailure> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ProbeFailure::Disabled)
        }
    }

    let rig = crate::worktree_tests::support::TestRig::new()?;
    let account_directory = rig.root.join("codex-profile");
    std::fs::create_dir(&account_directory)?;
    let scope = AccountScope {
        extra: Default::default(),
        adapter: "codex".into(),
        account_key: "codex-profile".into(),
        label: "fixture".into(),
    };
    let now = provenant_os::clock::SystemClock::new()
        .wall_now()?
        .as_timestamp()
        .as_second();
    std::fs::write(
        rig.state.join("config.toml"),
        format!(
            "schema_version=1\n[domains.accounts.entries.codex-profile]\nadapter='codex'\nlabel='fixture'\nkey='codex-profile'\ndirectory='{}'\n",
            account_directory.display()
        ),
    )?;
    let quota_directory = rig.state.join("quota").join("codex-profile");
    std::fs::create_dir_all(&quota_directory)?;
    std::fs::set_permissions(
        rig.state.join("quota"),
        std::fs::Permissions::from_mode(0o700),
    )?;
    std::fs::set_permissions(&quota_directory, std::fs::Permissions::from_mode(0o700))?;
    let record = serde_json::json!({
        "schema_version": 1,
        "account": scope,
        "revision": 0,
        "snapshot": null,
        "allowance": {},
        "claim": null,
        "last_attempt_unix_seconds": now,
        "backoff_until_unix_seconds": null,
        "failures": 0,
        "last_error": null,
        "auth_verified_unix_seconds": null,
        "auth_state": null,
        "credential_metadata": [],
        "auth_retry_pending": false,
        "refusals": [],
        "cleared_refusals": [],
        "capacity_cooldowns": []
    });
    let record_path = quota_directory.join("codex.json");
    std::fs::write(&record_path, serde_json::to_vec(&record)?)?;
    std::fs::set_permissions(&record_path, std::fs::Permissions::from_mode(0o600))?;

    let baseline_state = rig.root.join("quota-baseline-state");
    let after_state = rig.root.join("quota-after-state");
    let in_process_state = rig.root.join("quota-in-process-state");
    super::tick_profile_tests::copy_store(&rig.state, &baseline_state)?;
    super::tick_profile_tests::copy_store(&rig.state, &after_state)?;
    super::tick_profile_tests::copy_store(&rig.state, &in_process_state)?;
    let baseline_binary = std::env::var_os("PROVENANT_PROFILE_BASELINE_BIN")
        .map(std::path::PathBuf::from)
        .ok_or("set PROVENANT_PROFILE_BASELINE_BIN to the baseline executable")?;
    let after_binary = std::env::var_os("PROVENANT_PROFILE_AFTER_BIN")
        .map(std::path::PathBuf::from)
        .ok_or("set PROVENANT_PROFILE_AFTER_BIN to the current release executable")?;
    let run = |binary: &std::path::Path, state: &std::path::Path, model_log: &std::path::Path| {
        let output = std::process::Command::new(binary)
            .arg("--state-dir")
            .arg(state)
            .args(["quota", "tick", "--trigger", "timer", "--json"])
            .env("MODEL_LIST_LOG", model_log)
            .output()?;
        assert!(
            output.status.success(),
            "quota tick exited {:?}; stdout={} stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok::<_, Box<dyn std::error::Error>>(output)
    };
    let baseline_version = std::process::Command::new(&baseline_binary)
        .arg("--version")
        .output()?;
    assert!(
        baseline_version.status.success(),
        "baseline version query failed"
    );
    let after_version = std::process::Command::new(&after_binary)
        .arg("--version")
        .output()?;
    assert!(
        after_version.status.success(),
        "current version query failed"
    );
    let _ = run(&baseline_binary, &baseline_state, &baseline_log)?;
    let _ = run(&after_binary, &after_state, &after_log)?;
    let mut baseline_samples = Vec::new();
    for _ in 0..4 {
        let cpu_before = provenant_os::sys::resources::cpu_millis();
        let started = Instant::now();
        let _ = run(&baseline_binary, &baseline_state, &baseline_log)?;
        baseline_samples.push((
            provenant_os::sys::resources::cpu_millis().saturating_sub(cpu_before),
            started.elapsed().as_micros(),
        ));
    }

    let after_roots = crate::roots::child(&rig.home, &rig.assets, in_process_state.clone())?;
    let globals = provenant_cli::Globals {
        state_dir: Some(in_process_state),
        ..Default::default()
    };
    let effects = Effects(std::sync::atomic::AtomicUsize::new(0));
    let command = provenant_cli::quota::Quota::Tick {
        adapter: provenant_cli::quota::Filter { adapter: None },
        trigger: provenant_cli::quota::Trigger::Timer,
        power: provenant_cli::quota::Power::Ac,
    };
    let status = provenant_cli::quota::run(
        command,
        &globals,
        &after_roots,
        provenant_providers::REGISTRY,
        &effects,
        |_| {
            provenant_records::AbsolutePath::new(&rig.root.join("quota-report.json"))
                .map_err(std::io::Error::other)
        },
    );
    assert_eq!(status, 0, "current in-process quota timer tick failed");
    assert_eq!(effects.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    let inherited_invocations = std::fs::read_to_string(&model_log_base).unwrap_or_default();
    assert!(
        inherited_invocations.is_empty(),
        "current in-process idle timer used the inherited model-list log: {inherited_invocations:?}"
    );
    let mut after_samples = Vec::new();
    for _ in 0..4 {
        let cpu_before = provenant_os::sys::resources::cpu_millis();
        let started = Instant::now();
        let _ = run(&after_binary, &after_state, &after_log)?;
        after_samples.push((
            provenant_os::sys::resources::cpu_millis().saturating_sub(cpu_before),
            started.elapsed().as_micros(),
        ));
    }
    let baseline_invocations = std::fs::read_to_string(&baseline_log)?;
    let baseline_args: Vec<_> = baseline_invocations.lines().collect();
    let after_invocations = std::fs::read_to_string(&after_log).unwrap_or_default();
    let after_args: Vec<_> = after_invocations.lines().collect();
    assert_eq!(
        baseline_args, ["debug models"; 5],
        "baseline should list once per timer tick"
    );
    assert!(
        after_args.is_empty(),
        "current idle timer listed models: {after_args:?}"
    );
    use std::io::Write;
    writeln!(
        std::io::stderr().lock(),
        "quota idle timer configured codex account, no probe; baseline={} cpu_ms/wall_us={baseline_samples:?} after_release={} cpu_ms/wall_us={after_samples:?} in_process_probe_count={} baseline_model-list-args={baseline_args:?} after_model-list-args={after_args:?}",
        String::from_utf8_lossy(&baseline_version.stdout).trim(),
        String::from_utf8_lossy(&after_version.stdout).trim(),
        effects.0.load(std::sync::atomic::Ordering::SeqCst),
    )?;
    Ok(())
}
