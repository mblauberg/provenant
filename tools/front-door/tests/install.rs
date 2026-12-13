use crate::support;
// Exercise the binary-only tick rendering seam without registering a real service.
#[path = "../src/tick_agent.rs"]
#[allow(dead_code)]
mod tick_agent;
use provenant_config::{Release, ReleaseSmoke};
use provenant_core::CancelToken;
use provenant_records::{CommandResult, Outcome, SourceInput, VersionInfo, source_digest};

use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use support::{Result, TestRig, code};

/// Executables of the bundled app: the console and the menu helper, both launched from `Contents/MacOS`.
const APP_EXECUTABLES: [&str; 2] = ["Contents/MacOS/provenant-console", MENU_EXECUTABLE];
const MENU_EXECUTABLE: &str = "Contents/MacOS/quota-menubar";
const STALE_LOGIN_ITEM: &str = "Contents/Library/LoginItems/Provenant Menu.app";

// Emulate the helper protocol for installer failure injection; the native
// RENAME_SWAP implementation is exercised by the Swift Menu tests.
const APP_FIXTURE: &str = "#!/bin/sh\nif [ \"$1\" = --swap-path ]; then\n  mv \"$2\" \"$2.swap\" && mv \"$3\" \"$2\" && mv \"$2.swap\" \"$3\" || exit $?\n  if [ -n \"${PROVENANT_TEST_SWAP_SIGNAL:-}\" ] && [ ! -f \"$PROVENANT_TEST_SWAP_SIGNAL\" ]; then\n    touch \"$PROVENANT_TEST_SWAP_SIGNAL\"; kill -TERM \"$PPID\"\n  fi\n  exit 0\nfi\nexit 0\n";

struct FixtureSmoke(VersionInfo);

impl ReleaseSmoke for FixtureSmoke {
    fn check(&self, _: &Release, _: &CancelToken) -> io::Result<VersionInfo> {
        Ok(self.0.clone())
    }
}
fn staged(rig: &TestRig) -> Result<PathBuf> {
    staged_named(rig, "staged", b"synthetic release")
}
fn staged_named(rig: &TestRig, name: &str, identity: &[u8]) -> Result<PathBuf> {
    staged_binary(rig, name, identity, None, env!("CARGO_PKG_VERSION"))
}
fn staged_named_with_package_version(
    rig: &TestRig,
    name: &str,
    identity: &[u8],
    package_version: &str,
) -> Result<PathBuf> {
    staged_binary(rig, name, identity, None, package_version)
}

fn staged_binary(
    rig: &TestRig,
    name: &str,
    identity: &[u8],
    signed_binary: Option<&Path>,
    package_version: &str,
) -> Result<PathBuf> {
    let stage = rig.root.join(name);
    fs::create_dir_all(stage.join("bin"))?;
    fs::create_dir_all(stage.join("skills/example"))?;
    let skill = b"---\nname: example\ndescription: fixture\n---\n";
    let mut asset_bytes = vec![0];
    asset_bytes.extend(skill);
    let installer = fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh"))?;
    let mut installer_bytes = vec![0];
    installer_bytes.extend(&installer);
    let version = VersionInfo {
        extra: Default::default(),
        source_digest: source_digest(&[SourceInput {
            name: "fixture.rs",
            bytes: identity,
        }])?,
        asset_digest: source_digest(&[
            SourceInput {
                name: "skills/example/SKILL.md",
                bytes: &asset_bytes,
            },
            SourceInput {
                name: "scripts/install.sh",
                bytes: &installer_bytes,
            },
        ])?,
        target: env!("PROVENANT_TARGET_TRIPLE").into(),
        toolchain: "fixture-toolchain".into(),
        record_schema_version: 1,
        config_schema_version: provenant_config::CONFIG_SCHEMA_VERSION,
    };
    let mut data = serde_json::to_value(&version)?;
    data.as_object_mut()
        .ok_or("version object")?
        .insert("package_version".into(), package_version.into());
    let version_json = serde_json::to_string(&CommandResult::new("version", Outcome::Ok, data))?;
    let help_json = serde_json::to_string(&CommandResult::new(
        "help",
        Outcome::Ok,
        serde_json::json!({"commands":[]}),
    ))?;
    // A fake release executable, never a provider or a real harness. Its two
    // stdout envelopes exercise the actual bounded production smoke path.
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n--version) printf '%s\\n' '{version_json}' ;;\n--help|help) printf '%s\\n' '{help_json}' ;;\ninstall) printf '%s\\n' handoff > \"$TMPDIR/provenant-fixture-candidate-exec\"; PROVENANT_FIXTURE_CANDIDATE_REENTRY=1 exec '{candidate}' \"$@\" ;;\n--state-dir|uninstall|upgrade|check) PROVENANT_FIXTURE_CANDIDATE_REENTRY=1 exec '{candidate}' \"$@\" ;;\n*) exit 2 ;;\nesac\n",
        candidate = env!("CARGO_BIN_EXE_provenant").replace('\'', "'\\''")
    );
    let binary = stage.join("bin/provenant");
    fs::write(&binary, script)?;
    if let Some(signed_binary) = signed_binary {
        fs::copy(signed_binary, &binary)?;
    }
    fs::set_permissions(binary, fs::Permissions::from_mode(0o755))?;
    let path = stage.join("skills/example/SKILL.md");
    fs::write(&path, skill)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    fs::create_dir_all(stage.join("scripts"))?;
    fs::write(stage.join("scripts/install.sh"), installer)?;
    fs::set_permissions(
        stage.join("scripts/install.sh"),
        fs::Permissions::from_mode(0o600),
    )?;
    provenant_config::package_release(
        &stage,
        &version,
        &FixtureSmoke(version.clone()),
        &CancelToken::new(),
    )?;
    Ok(stage)
}

#[test]
fn tick_upgrade_keeps_stable_program_path_and_valid_signature() -> Result {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    use provenant_core::{Clock, WaitBudget};
    struct Reporter;
    impl provenant_config::InstallReporter for Reporter {
        fn preview(&mut self, _: &[provenant_config::Action]) -> io::Result<()> {
            Ok(())
        }
    }
    let rig = TestRig::new()?;
    let roots = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone())
        .resolve(&provenant_os::fs::SystemPathResolver)?;
    let mut targets = provenant_config::Targets::new(
        roots,
        &rig.home,
        &[provenant_records::Harness::Codex],
        std::sync::Arc::new(provenant_records::policy::Policy::default()),
    );
    let program = targets.bin_dir.join("provenant");
    targets.tick_agent = Some(tick_agent::render(
        &program,
        targets.roots.state.as_path(),
        "/usr/bin:/bin".as_ref(),
    )?);
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = CancelToken::new();
    let context = provenant_config::InstallContext {
        clock: &clock,
        cancel: &cancel,
        budget: WaitBudget::cli(clock.mono_now(), 30)?,
    };
    // Signed Mach-O stand-ins exercise actual binary publication and replacement.
    // Config owns those writes; no launchctl operation or ambient user agent is invoked.
    for (name, source) in [
        ("first-signed", "/usr/bin/true"),
        ("next-signed", "/bin/echo"),
    ] {
        let stage = staged_binary(
            &rig,
            name,
            name.as_bytes(),
            Some(Path::new(source)),
            env!("CARGO_PKG_VERSION"),
        )?;
        let release = Release::read(&stage, env!("PROVENANT_TARGET_TRIPLE"))?;
        let manifest = release.manifest();
        let smoke = FixtureSmoke(VersionInfo {
            extra: Default::default(),
            source_digest: manifest.source_digest,
            asset_digest: manifest.asset_digest,
            target: manifest.target.clone(),
            toolchain: manifest.toolchain.clone(),
            record_schema_version: 1,
            config_schema_version: 1,
        });
        provenant_config::plan_and_install(
            &release,
            &targets,
            &context,
            &mut Reporter,
            &smoke,
            false,
        )?;
        assert_eq!(fs::read(&program)?, fs::read(source)?);
        let plist = tick_agent::plist(&rig.home);
        let extracted = rig.execute_os(
            Path::new("/usr/bin/plutil"),
            &[
                "-extract".into(),
                "ProgramArguments.0".into(),
                "raw".into(),
                "-o".into(),
                "-".into(),
                plist.into(),
            ],
            None,
        )?;
        assert_eq!(code(&extracted), 0, "{extracted:?}");
        assert_eq!(
            String::from_utf8(extracted.stdout.bytes)?.trim(),
            program.to_str().ok_or("program path")?
        );
        let verified = rig.execute_os(
            Path::new("/usr/bin/codesign"),
            &["--verify".into(), program.clone().into()],
            None,
        )?;
        assert_eq!(code(&verified), 0, "{verified:?}");
    }
    Ok(())
}
fn args(stage: &Path, dry: bool) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        "install".into(),
        "--source".into(),
        stage.into(),
        "--harness".into(),
        "codex".into(),
        "--json".into(),
    ];
    if dry {
        args.push("--dry-run".into());
    }
    args
}

fn inspect_installed(rig: &TestRig, stage: &Path) -> Result<provenant_config::InstallInspection> {
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.environment_state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let targets = provenant_config::Targets::new(
        roots,
        &rig.home,
        &[provenant_records::Harness::Claude],
        std::sync::Arc::new(provenant_records::policy::Policy::default()),
    );
    let release = Release::read(stage, env!("PROVENANT_TARGET_TRIPLE"))?;
    let manifest = release.manifest();
    let smoke = FixtureSmoke(VersionInfo {
        extra: Default::default(),
        source_digest: manifest.source_digest,
        asset_digest: manifest.asset_digest,
        target: manifest.target.clone(),
        toolchain: manifest.toolchain.clone(),
        record_schema_version: 1,
        config_schema_version: 1,
    });
    Ok(provenant_config::inspect_install(
        &targets,
        Some(&release),
        env!("PROVENANT_TARGET_TRIPLE"),
        &smoke,
        &CancelToken::new(),
    )?)
}
#[test]
fn home_rename_with_flag_or_config_bin_preserves_old_paths() -> Result {
    use provenant_records::{InstallReceipt, Limits};
    use std::os::unix::fs::symlink;
    enum Canary {
        Link(PathBuf),
        File(Vec<u8>, fs::Permissions),
    }
    // Staged smoke executables must live under a lane's executable build root.
    let executable = std::env::current_exe()?;
    let fixture_root = executable.parent().ok_or("test executable parent")?;
    for (bin_setting, state_in_home) in [
        ("flag-external", true),
        ("flag-home", true),
        ("config-home", true),
        ("config-home", false),
    ] {
        let mut rig = TestRig::in_directory(fixture_root)?;
        if state_in_home {
            rig.state = rig.home.join(provenant_core::DEFAULT_STATE_SUFFIX);
        }
        rig.env.retain(|(key, _)| {
            !matches!(key.to_str(), Some("CODEX_HOME" | "CLAUDE_CONFIG_DIR"))
                && !(state_in_home && key == "PROVENANT_STATE_DIR")
        });
        let bin_dir = match bin_setting {
            "flag-external" => rig.root.join("global-bin"),
            "flag-home" => rig.home.join("bin"),
            _ => rig.home.join("tools/bin"),
        };
        let stage = staged(&rig)?;
        let mut install_args = args(&stage, false);
        if bin_setting == "config-home" {
            fs::create_dir_all(&rig.state)?;
            fs::write(
                rig.state.join("config.toml"),
                format!(
                    "schema_version=1\n[install]\nbin_dir={}\n",
                    toml_edit::Value::from(bin_dir.to_str().ok_or("bin dir")?)
                ),
            )?;
        } else {
            install_args.extend(["--bin-dir".into(), bin_dir.into_os_string()]);
        }
        let binary = Path::new(env!("CARGO_BIN_EXE_provenant"));
        let installed = rig.execute_os(binary, &install_args, None)?;
        assert_eq!(
            code(&installed),
            0,
            "{bin_setting}: {}",
            String::from_utf8_lossy(&installed.stdout.bytes)
        );
        let receipt: InstallReceipt = provenant_records::decode(
            fs::read(rig.state.join("install/receipt.json"))?.as_slice(),
            Limits::CONFIG,
        )?;
        let mut canaries = Vec::new();
        for entry in &receipt.entries {
            let path = entry.path.to_path_buf()?;
            if path.starts_with(&rig.home) {
                let metadata = fs::symlink_metadata(&path)?;
                let value = if metadata.file_type().is_symlink() {
                    Canary::Link(fs::read_link(&path)?)
                } else {
                    Canary::File(fs::read(&path)?, metadata.permissions())
                };
                canaries.push((path, value));
            }
        }
        let old_home = rig.home.clone();
        let moved_home = rig.root.join("home-moved");
        fs::rename(&old_home, &moved_home)?;
        for (path, value) in &canaries {
            fs::create_dir_all(path.parent().ok_or("canary parent")?)?;
            match value {
                Canary::Link(target) => symlink(target, path)?,
                Canary::File(bytes, mode) => {
                    fs::write(path, bytes)?;
                    fs::set_permissions(path, mode.clone())?;
                }
            }
        }
        let old_release_binary = old_home
            .join(provenant_core::DEFAULT_STATE_SUFFIX)
            .join("releases")
            .join(receipt.source_digest.to_string())
            .join("bin/provenant");
        if state_in_home {
            fs::create_dir_all(old_release_binary.parent().ok_or("release parent")?)?;
            fs::write(&old_release_binary, b"old release canary\n")?;
        }
        rig.home = moved_home.clone();
        if state_in_home {
            rig.state = moved_home.join(provenant_core::DEFAULT_STATE_SUFFIX);
        }
        // Doctor receives unresolved HOME and does not load install config.
        let alias = rig.root.join("home-alias");
        symlink(&moved_home, &alias)?;
        for (key, value) in &mut rig.env {
            if key == "HOME" {
                *value = alias.clone().into_os_string();
            }
        }
        let checked = rig.execute(binary, &["check", "install", "--json"], None)?;
        let checked: serde_json::Value = serde_json::from_slice(&checked.stdout.bytes)?;
        assert!(checked["error"].is_null(), "{bin_setting}: {checked}");
        assert!(
            !checked["data"]["findings"]
                .as_array()
                .ok_or("check findings")?
                .iter()
                .any(|row| row["rule"] == "install.invalid"),
            "{bin_setting}: {checked}"
        );
        // Uninstall has no --bin-dir flag; the config path still names old HOME.
        let uninstall_args = ["uninstall", "--harness", "codex", "--json"];
        let removed = rig.execute(binary, &uninstall_args, None)?;
        assert_eq!(code(&removed), 0, "{bin_setting}: {removed:?}");
        let removed: serde_json::Value = serde_json::from_slice(&removed.stdout.bytes)?;
        assert_eq!(removed["status"], "ok");
        assert!(
            removed["data"]["outcome"]["findings"]
                .as_array()
                .ok_or("findings")?
                .iter()
                .any(|finding| finding["rule"] == "relocated_stale_entry")
        );
        for (path, value) in &canaries {
            match value {
                Canary::Link(target) => assert_eq!(fs::read_link(path)?, *target),
                Canary::File(bytes, mode) => {
                    assert_eq!(fs::read(path)?, *bytes);
                    assert_eq!(fs::metadata(path)?.permissions().mode(), mode.mode());
                }
            }
        }
        if state_in_home {
            assert_eq!(fs::read(old_release_binary)?, b"old release canary\n");
        }
    }
    Ok(())
}

#[test]
fn check_install_source_failures_keep_the_typed_outcome() -> Result {
    let rig = TestRig::new()?.without_state()?;
    let stage = staged(&rig)?;
    let missing = rig.root.join("missing-release");
    fs::write(stage.join("release.json"), "{invalid")?;
    for (source, expected_status, expected_code) in [
        (&missing, "refused", "INSTALL_REFUSED"),
        (&stage, "invalid", "INSTALL_INVALID"),
    ] {
        let output = rig.execute_os(
            Path::new(env!("CARGO_BIN_EXE_provenant")),
            &[
                "check".into(),
                "install".into(),
                "--source".into(),
                source.into(),
                "--json".into(),
            ],
            None,
        )?;
        let value: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
        assert_eq!(value["status"], expected_status);
        assert_eq!(value["error"]["code"], expected_code);
        assert_ne!(code(&output), 0);
    }
    assert!(!rig.state.exists());
    rig.assert_v1_root_untouched()
}

#[test]
fn install_source_accepts_candidate_package_version_bound_to_manifest() -> Result {
    let rig = TestRig::new()?;
    let candidate_version = format!("{}+candidate", env!("CARGO_PKG_VERSION"));
    assert_ne!(candidate_version, env!("CARGO_PKG_VERSION"));
    let stage = staged_named_with_package_version(
        &rig,
        "candidate-version",
        b"candidate version bound by staged inventory",
        &candidate_version,
    )?;
    let output = rig.execute_os(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &args(&stage, false),
        None,
    )?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_eq!(code(&output), 0, "{report}");
    assert_eq!(report["status"], "ok", "{report}");
    Ok(())
}

#[test]
fn install_source_reports_the_smoke_check_cause() -> Result {
    let rig = TestRig::new()?;
    let stage = staged_named_with_package_version(&rig, "bad-smoke-envelope", b"bad envelope", "")?;
    let output = rig.execute_os(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &args(&stage, false),
        None,
    )?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_ne!(code(&output), 0, "{report}");
    assert!(
        report["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("release version identity envelope differs")),
        "{report}"
    );
    assert!(!rig.state.join("install/receipt.json").exists());
    Ok(())
}

#[test]
fn managed_install_prunes_releases_beyond_the_two_previous() -> Result {
    let rig = TestRig::new()?;
    let stage = staged(&rig)?;
    let binary = Path::new(env!("CARGO_BIN_EXE_provenant"));
    let first = rig.execute_os(binary, &args(&stage, false), None)?;
    assert_eq!(code(&first), 0, "{first:?}");
    let receipt: provenant_records::InstallReceipt = provenant_records::decode(
        fs::read(rig.state.join("install/receipt.json"))?.as_slice(),
        provenant_records::Limits::CONFIG,
    )?;
    let releases = rig.state.join("releases");
    let older: Vec<_> = (1..=4).map(|n| format!("{n:064x}")).collect();
    for (index, name) in older.iter().enumerate() {
        let path = releases.join(name);
        fs::create_dir_all(&path)?;
        fs::write(path.join("release.json"), b"managed release")?;
        let file = fs::File::open(&path)?;
        file.set_times(fs::FileTimes::new().set_modified(
            std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_700_000_000 - (index as u64 + 1) * 86_400),
        ))?;
    }

    let second = rig.execute_os(binary, &args(&stage, false), None)?;
    assert_eq!(code(&second), 0, "{second:?}");
    assert!(releases.join(receipt.source_digest.to_string()).exists());
    assert!(releases.join(&older[0]).exists());
    assert!(releases.join(&older[1]).exists());
    assert!(!releases.join(&older[2]).exists());
    assert!(!releases.join(&older[3]).exists());
    Ok(())
}

#[test]
fn install_resolves_source_through_symlinked_temp_ancestor() -> Result {
    let rig = TestRig::new()?;
    let stage = staged(&rig)?;
    let alias = rig.root.join("source-alias");
    std::os::unix::fs::symlink(&rig.root, &alias)?;
    let aliased_stage = alias.join(stage.file_name().ok_or("stage name")?);
    assert_eq!(fs::canonicalize(&aliased_stage)?, stage);
    let binary = Path::new(env!("CARGO_BIN_EXE_provenant"));
    let result = rig.execute_os(binary, &args(&aliased_stage, true), None)?;
    assert_eq!(
        code(&result),
        0,
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&result.stdout.bytes),
        String::from_utf8_lossy(&result.stderr.bytes)
    );
    Ok(())
}

#[test]
fn real_install_check_uninstall_use_only_the_isolated_home() -> Result {
    let rig = TestRig::new()?.without_state()?;
    let stage = staged(&rig)?;
    let binary = Path::new(env!("CARGO_BIN_EXE_provenant"));
    let dry = rig.execute_os(binary, &args(&stage, true), None)?;
    assert_eq!(
        code(&dry),
        0,
        "{}",
        String::from_utf8_lossy(&dry.stderr.bytes)
    );
    assert!(!rig.state.exists());
    assert!(dry.stderr.bytes.is_empty());
    let preview: serde_json::Value = serde_json::from_slice(&dry.stdout.bytes)?;
    let action_count = preview["data"]["outcome"]["actions"]
        .as_array()
        .ok_or("JSON action list")?
        .len();
    assert!(action_count > 0);
    let mut human_args = args(&stage, true);
    human_args.retain(|arg| arg != "--json");
    let human = rig.execute_os(binary, &human_args, None)?;
    assert_eq!(code(&human), 0);
    let human_stdout = String::from_utf8_lossy(&human.stdout.bytes);
    assert!(human_stdout.contains("links"));
    assert!(human_stdout.contains("hooks"));
    assert!(!human_stdout.trim_start().starts_with('{'));
    assert!(!String::from_utf8_lossy(&human.stderr.bytes).contains("\"kind\":\"actions\""));
    fs::create_dir_all(&rig.state)?;
    fs::write(
        rig.state.join("config.toml"),
        // Sections other commands write must not block installation.
        "schema_version=1\n[domains.fabric]\nclient_label=\"install-fixture\"\n[domains.accounts]\n",
    )?;
    let installed = rig.execute_os(binary, &args(&stage, false), None)?;
    assert_eq!(
        code(&installed),
        0,
        "{}",
        String::from_utf8_lossy(&installed.stderr.bytes)
    );
    let checked = rig.command(&["check", "install", "--json"])?;
    assert_eq!(
        code(&checked),
        0,
        "{}",
        String::from_utf8_lossy(&checked.stdout.bytes)
    );
    let reapplied = rig.execute_os(binary, &args(&stage, false), None)?;
    assert_eq!(code(&reapplied), 0);
    let result: serde_json::Value = serde_json::from_slice(&reapplied.stdout.bytes)?;
    assert_eq!(result["data"]["outcome"]["actions"], serde_json::json!([]));
    let mut human_reapply_args = args(&stage, false);
    human_reapply_args.retain(|arg| arg != "--json");
    let human_reapply = rig.execute_os(binary, &human_reapply_args, None)?;
    assert_eq!(code(&human_reapply), 0);
    let human_reapply = String::from_utf8_lossy(&human_reapply.stdout.bytes);
    assert!(
        human_reapply.contains("0 changes (0 links, 0 hooks)"),
        "{human_reapply}"
    );
    let removed = rig.command(&["uninstall", "--harness", "codex", "--json"])?;
    assert_eq!(
        code(&removed),
        0,
        "{}",
        String::from_utf8_lossy(&removed.stderr.bytes)
    );
    assert!(!rig.root.join("codex/skills/example").exists());
    assert!(rig.home.join(".local/bin/provenant").is_symlink());
    rig.assert_v1_root_untouched()
}

#[test]
fn external_claude_config_without_home_move_keeps_ownership() -> Result {
    let executable = std::env::current_exe()?;
    let rig = TestRig::in_directory(executable.parent().ok_or("test executable parent")?)?;
    let first = staged(&rig)?;
    let second = staged_named(&rig, "new-release", b"new release")?;
    let config = rig.root.join("claude");
    assert!(!config.starts_with(&rig.home));
    for (stage, hooks) in [(&first, true), (&second, false)] {
        let mut args = vec![
            "install",
            "--source",
            stage.to_str().ok_or("stage")?,
            "--harness",
            "claude",
            "--json",
        ];
        if hooks {
            args.extend(["--hooks", "on"]);
        }
        let installed = rig.command(&args)?;
        assert_eq!(
            code(&installed),
            0,
            "{}",
            String::from_utf8_lossy(&installed.stdout.bytes)
        );
        let checked = rig.command(&["check", "install", "--json"])?;
        let report: serde_json::Value = serde_json::from_slice(&checked.stdout.bytes)?;
        assert_eq!(code(&checked), 0, "{report}");
        assert_eq!(report["data"]["findings"], serde_json::json!([]));
        let receipt: provenant_records::InstallReceipt = provenant_records::decode(
            fs::read(rig.state.join("install/receipt.json"))?.as_slice(),
            provenant_records::Limits::CONFIG,
        )?;
        for selector in ["skill", "hook:"] {
            assert!(receipt.entries.iter().any(|entry| {
                entry.harness == Some(provenant_records::Harness::Claude)
                    && entry.selector.starts_with(selector)
            }));
        }
        assert!(config.join("skills/example").is_symlink());
        assert!(fs::read_to_string(config.join("settings.json"))?.contains("'hook' 'claude'"));
    }
    let removed = rig.command(&["uninstall", "--harness", "claude", "--json"])?;
    assert_eq!(code(&removed), 0, "{removed:?}");
    let report: serde_json::Value = serde_json::from_slice(&removed.stdout.bytes)?;
    assert_eq!(report["data"]["outcome"]["findings"], serde_json::json!([]));
    assert!(fs::symlink_metadata(config.join("skills/example")).is_err());
    assert!(!fs::read_to_string(config.join("settings.json"))?.contains("'hook' 'claude'"));
    rig.assert_v1_root_untouched()
}

#[test]
fn hook_ownership_survives_upgrade_without_flags_and_explicit_off_removes_it() -> Result {
    let executable = std::env::current_exe()?;
    let fixture_root = executable.parent().ok_or("test executable parent")?;
    for (explicit_off, modified) in [(false, false), (true, false), (true, true)] {
        let rig = TestRig::in_directory(fixture_root)?;
        let first = staged(&rig)?;
        let second = staged_named(&rig, "new-release", b"new release")?;
        let output = rig.command(&[
            "install",
            "--source",
            first.to_str().ok_or("first")?,
            "--harness",
            "claude",
            "--hooks",
            "on",
            "--json",
        ])?;
        assert_eq!(
            code(&output),
            0,
            "{}",
            String::from_utf8_lossy(&output.stdout.bytes)
        );
        let settings = rig.root.join("claude/settings.json");
        let before = fs::read(&settings)?;
        let output = rig.command(&[
            "install",
            "--source",
            second.to_str().ok_or("second")?,
            "--harness",
            "claude",
            "--json",
        ])?;
        assert_eq!(
            code(&output),
            0,
            "{}",
            String::from_utf8_lossy(&output.stdout.bytes)
        );
        assert_eq!(fs::read(&settings)?, before);
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(rig.state.join("install/receipt.json"))?)?;
        assert!(
            receipt["entries"]
                .as_array()
                .ok_or("entries")?
                .iter()
                .any(|entry| entry["selector"]
                    .as_str()
                    .is_some_and(|selector| selector.starts_with("hook:")))
        );
        assert!(fs::read_to_string(&settings)?.contains("'hook' 'claude' 'pre-compact'"));
        if explicit_off {
            let moved = rig.root.join("new-bin");
            let output = rig.command(&[
                "install",
                "--source",
                second.to_str().ok_or("second")?,
                "--harness",
                "claude",
                "--bin-dir",
                moved.to_str().ok_or("bin")?,
                "--json",
            ])?;
            assert_eq!(
                code(&output),
                0,
                "{}",
                String::from_utf8_lossy(&output.stdout.bytes)
            );
            assert!(
                fs::read_to_string(&settings)?
                    .contains(moved.join("provenant").to_str().ok_or("binary")?)
            );
            if modified {
                let mut document: serde_json::Value =
                    serde_json::from_slice(&fs::read(&settings)?)?;
                document["hooks"]["PreCompact"][0]["hooks"][0]["timeout"] = serde_json::json!(123);
                fs::write(&settings, serde_json::to_vec(&document)?)?;
            }
            let output = rig.command(&[
                "install",
                "--source",
                second.to_str().ok_or("second")?,
                "--harness",
                "claude",
                "--hooks",
                "off",
                "--bin-dir",
                moved.to_str().ok_or("bin")?,
                "--json",
            ])?;
            assert_eq!(
                code(&output),
                0,
                "{}",
                String::from_utf8_lossy(&output.stdout.bytes)
            );
            if modified {
                let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
                assert!(
                    report["data"]["outcome"]["findings"]
                        .as_array()
                        .ok_or("findings")?
                        .iter()
                        .any(|finding| finding["rule"] == "relinquished_modified_entry")
                );
            }
        } else {
            let checked = inspect_installed(&rig, &second)?;
            assert!(checked.error.is_none());
            assert!(checked.findings.is_empty());
            let output = rig.command(&["uninstall", "--harness", "claude", "--json"])?;
            assert_eq!(
                code(&output),
                0,
                "{}",
                String::from_utf8_lossy(&output.stdout.bytes)
            );
        }
        let retained = fs::read_to_string(&settings)?;
        if modified {
            assert!(retained.contains("'hook' 'claude' 'pre-compact'"));
            assert!(retained.contains("123"));
            assert!(!retained.contains("'hook' 'claude' 'session-start'"));
        } else {
            assert!(!retained.contains("'hook' 'claude'"));
        }
        rig.assert_v1_root_untouched()?;
    }
    Ok(())
}

#[test]
fn unknown_install_flag_is_rejected_without_writes() -> Result {
    let rig = TestRig::new()?.without_state()?;
    let stage = staged(&rig)?;
    let mut install_args = args(&stage, false);
    install_args.extend([
        "--unknown-install-option".into(),
        rig.project.clone().into_os_string(),
    ]);
    let output = rig.execute_os(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &install_args,
        None,
    )?;
    assert_ne!(code(&output), 0);
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout.bytes),
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    assert!(message.contains("--unknown-install-option"), "{message}");
    assert!(!rig.state.exists());
    rig.assert_v1_root_untouched()
}

#[test]
fn bare_install_detects_clis_and_claude_directories_then_replays_receipt() -> Result {
    let mut rig = TestRig::new()?.without_state()?;
    rig.env
        .retain(|(key, _)| !matches!(key.to_str(), Some("CODEX_HOME" | "CLAUDE_CONFIG_DIR")));
    let path = rig.root.join("detected-bin");
    fs::create_dir(&path)?;
    for cli in ["claude", "codex", "cursor-agent", "agy", "opencode"] {
        let file = path.join(cli);
        fs::write(&file, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o755))?;
    }
    for label in ["work", "personal"] {
        fs::create_dir(rig.home.join(format!(".claude-{label}")))?;
    }
    fs::write(rig.home.join(".claude-not-a-directory"), "ignore")?;
    for (key, value) in &mut rig.env {
        if key == "PATH" {
            *value = format!("{}:/usr/bin:/bin", path.display()).into();
        }
    }
    let first = staged(&rig)?;
    let second = staged_named(&rig, "new-release", b"upgrade")?;
    let install = |stage: &Path, dry: bool| -> Result<_> {
        let mut arguments = vec![
            "install".into(),
            "--source".into(),
            stage.into(),
            "--json".into(),
        ];
        arguments.extend(["--hooks".into(), "on".into()]);
        if dry {
            arguments.push("--dry-run".into());
        }
        rig.execute_os(Path::new(env!("CARGO_BIN_EXE_provenant")), &arguments, None)
    };
    let dry = install(&first, true)?;
    assert_eq!(code(&dry), 0, "{dry:?}");
    assert!(!rig.state.exists());
    let conflict = rig.home.join(".config/opencode/opencode.jsonc");
    fs::create_dir_all(conflict.parent().ok_or("config parent")?)?;
    std::os::unix::fs::symlink(rig.home.join("foreign-config"), &conflict)?;
    let refused = install(&first, false)?;
    assert_ne!(code(&refused), 0);
    assert!(!rig.state.join("install/receipt.json").exists());
    fs::remove_file(conflict)?;
    let installed = install(&first, false)?;
    assert_eq!(code(&installed), 0, "{installed:?}");
    let receipt_path = rig.state.join("install/receipt.json");
    let before: provenant_records::InstallReceipt = provenant_records::decode(
        &*fs::read(&receipt_path)?,
        provenant_records::Limits::CONFIG,
    )?;
    assert_eq!(before.harnesses.len(), 5);
    assert_eq!(before.harness_targets.len(), 7);
    for label in ["work", "personal"] {
        let expected = rig.home.join(format!(".claude-{label}/skills"));
        assert!(
            before.harness_targets.iter().any(|target| target
                .skills_dir
                .to_path_buf()
                .ok()
                .as_deref()
                == Some(expected.as_path()))
        );
    }
    fs::create_dir(rig.home.join(".claude-added-later"))?;
    let upgraded = install(&second, false)?;
    assert_eq!(code(&upgraded), 0, "{upgraded:?}");
    let after: provenant_records::InstallReceipt =
        provenant_records::decode(&*fs::read(receipt_path)?, provenant_records::Limits::CONFIG)?;
    assert_eq!(after.harness_targets, before.harness_targets);
    assert_ne!(after.source_digest, before.source_digest);
    assert!(!rig.home.join(".claude-added-later/skills").exists());
    let checked = rig.command(&["check", "install", "--json"])?;
    assert_eq!(code(&checked), 0, "{checked:?}");
    Ok(())
}

#[test]
fn bare_install_preserves_recorded_custom_paths() -> Result {
    let rig = TestRig::new()?.without_state()?;
    let stage = staged(&rig)?;
    let bin = rig.root.join("custom-bin");
    let installed = rig.command(&[
        "install",
        "--source",
        stage.to_str().ok_or("stage")?,
        "--harness",
        "codex",
        "--bin-dir",
        bin.to_str().ok_or("bin")?,
        "--json",
    ])?;
    assert_eq!(code(&installed), 0, "{installed:?}");
    let upgraded = rig.command(&[
        "install",
        "--source",
        stage.to_str().ok_or("stage")?,
        "--json",
    ])?;
    assert_eq!(code(&upgraded), 0, "{upgraded:?}");
    let receipt: provenant_records::InstallReceipt = provenant_records::decode(
        &*fs::read(rig.state.join("install/receipt.json"))?,
        provenant_records::Limits::CONFIG,
    )?;
    assert_eq!(receipt.bin_dir.to_path_buf()?, bin);
    assert_eq!(receipt.harness_targets.len(), 1);
    assert_eq!(
        receipt.harness_targets[0].skills_dir.to_path_buf()?,
        rig.root.join("codex/skills")
    );
    Ok(())
}
#[test]
fn bootstrap_truncated_pipe_runs_nothing() -> Result {
    let mut rig = TestRig::new()?;
    let temporary = rig.root.join("temporary");
    fs::create_dir(&temporary)?;
    rig.env.push(("TMPDIR".into(), temporary.clone().into()));
    let script =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh"))?;
    let truncated = script.split("instruction_count=0").next().ok_or("script")?;
    let _ = rig.execute_os(
        Path::new("/bin/sh"),
        &["-s".into(), "--".into(), "--yes".into()],
        Some(truncated.as_bytes()),
    )?;
    assert_eq!(fs::read_dir(temporary)?.count(), 0);
    Ok(())
}

#[test]
fn bootstrap_help_and_unsupported_hosts_need_no_download() -> Result {
    let mut rig = TestRig::new()?;
    let fake_bin = rig.root.join("fake-bin");
    fs::create_dir(&fake_bin)?;
    let uname = fake_bin.join("uname");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
    for (key, value) in &mut rig.env {
        if key == "PATH" {
            *value = format!("{}:/usr/bin:/bin", fake_bin.display()).into();
        }
    }
    for (system, architecture) in [("Darwin", "x86_64"), ("Linux", "aarch64")] {
        fs::write(
            &uname,
            format!(
                "#!/bin/sh\ncase \"$1\" in -s) echo {system} ;; -m) echo {architecture} ;; esac\n"
            ),
        )?;
        fs::set_permissions(&uname, fs::Permissions::from_mode(0o755))?;
        let help = rig.execute_os(
            Path::new("/bin/sh"),
            &[script.clone().into(), "--help".into()],
            None,
        )?;
        assert_eq!(code(&help), 0);
        assert!(String::from_utf8(help.stdout.bytes)?.contains("--upgrade"));
        let failed = rig.execute_os(
            Path::new("/bin/sh"),
            &[script.clone().into(), "--yes".into()],
            None,
        )?;
        assert_eq!(code(&failed), 4, "{failed:?}");
        assert_eq!(
            failed.stderr.bytes,
            b"only macOS arm64 release packages are published; use --source\n"
        );
    }
    Ok(())
}

/// Reports the published release platform so the download path runs on any CI host.
fn fake_supported_uname(fake_bin: &Path) -> Result {
    let uname = fake_bin.join("uname");
    fs::write(
        &uname,
        "#!/bin/sh\ncase \"$1\" in -s) echo Darwin ;; -m) echo arm64 ;; esac\n",
    )?;
    fs::set_permissions(&uname, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

struct BootstrapFixture {
    rig: TestRig,
    fixtures: PathBuf,
    fake_bin: PathBuf,
    recorded: PathBuf,
    args: Vec<std::ffi::OsString>,
    guided_args: Vec<std::ffi::OsString>,
}

impl BootstrapFixture {
    fn new() -> Result<Self> {
        let mut rig = TestRig::new()?;
        let fixtures = rig.root.join("downloads");
        let fake_bin = rig.root.join("fake-bin");
        let release = rig.root.join("package");
        fs::create_dir_all(&fixtures)?;
        fs::create_dir_all(&fake_bin)?;
        fs::create_dir_all(release.join("bin"))?;
        fs::create_dir_all(release.join("instructions"))?;
        fs::write(
            release.join("instructions/AGENTS.md"),
            "fixture instructions\n",
        )?;
        let recorded = rig.root.join("installed-args");
        let executable = release.join("bin/provenant");
        fs::write(
            &executable,
            format!(
                r#"#!/bin/sh
if IFS= read -r unexpected; then exit 91; fi
printf '%s\n' "$@" >> '{}'
if [ "${{PROVENANT_TEST_ACCOUNT_FAILURE:-}}" = 1 ]; then
    [ "${{CLAUDE_CONFIG_DIR##*/}}" != .claude-work ] || exit 17
    printf '%s\n' published > "$HOME/published-instructions"
    ln -s "$HOME/published-instructions" "$CLAUDE_CONFIG_DIR/CLAUDE.md"
    mkdir -p "$PROVENANT_STATE_DIR/install"
    printf '%s\n' published > "$PROVENANT_STATE_DIR/install/receipt.json"
fi
"#,
                recorded.display()
            ),
        )?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
        let archive = fixtures.join("package.tar.gz");
        let tar = rig.execute_os(
            Path::new("/usr/bin/tar"),
            &[
                "-czf".into(),
                archive.clone().into(),
                "-C".into(),
                release.into(),
                ".".into(),
            ],
            None,
        )?;
        assert_eq!(code(&tar), 0);
        let hash = rig.execute_os(
            Path::new("/usr/bin/shasum"),
            &["-a".into(), "256".into(), archive.clone().into()],
            None,
        )?;
        assert_eq!(code(&hash), 0);
        let digest = String::from_utf8(hash.stdout.bytes)?
            .split_whitespace()
            .next()
            .ok_or("hash")?
            .to_owned();
        fs::write(
            fixtures.join("checksum"),
            format!("{digest}  package.tar.gz\n"),
        )?;
        let app_fixture = fixtures.join("apps");
        for binary in APP_EXECUTABLES {
            let path = app_fixture.join("Provenant Console.app").join(binary);
            fs::create_dir_all(path.parent().ok_or("app executable parent")?)?;
            fs::write(&path, APP_FIXTURE)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        let apps_archive = fixtures.join("provenant-apps-aarch64-apple-darwin.tar.gz");
        let tar = rig.execute_os(
            Path::new("/usr/bin/tar"),
            &[
                "-czf".into(),
                apps_archive.clone().into(),
                "-C".into(),
                app_fixture.into(),
                ".".into(),
            ],
            None,
        )?;
        assert_eq!(code(&tar), 0);
        let hash = rig.execute_os(
            Path::new("/usr/bin/shasum"),
            &["-a".into(), "256".into(), apps_archive.clone().into()],
            None,
        )?;
        let apps_digest = String::from_utf8(hash.stdout.bytes)?
            .split_whitespace()
            .next()
            .ok_or("apps archive hash")?
            .to_owned();
        fs::write(
            fixtures.join("apps-checksum"),
            format!("{apps_digest}  provenant-apps-aarch64-apple-darwin.tar.gz\n"),
        )?;
        let curl = fake_bin.join("curl");
        fs::write(
            &curl,
            format!(
                r#"#!/bin/sh
out=
format=
url=
resume=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out=$2; shift 2 ;;
    -w) format=$2; shift 2 ;;
    -C|-) resume=1; shift ;;
    --proto|--retry|--retry-delay) shift 2 ;;
    -*) shift ;;
    *) url=$1; shift ;;
  esac
done
case "$url" in
  */provenant-apps-aarch64-apple-darwin.tar.gz.sha256)
    [ "${{PROVENANT_TEST_APPS_AVAILABLE:-}}" = 1 ] || {{ printf '%s' 404; exit 0; }}
    cp '{fixtures}/apps-checksum' "$out" ;;
  */provenant-apps-aarch64-apple-darwin.tar.gz)
    [ "${{PROVENANT_TEST_APPS_AVAILABLE:-}}" = 1 ] || {{ printf '%s' 404; exit 0; }}
    cp '{fixtures}/provenant-apps-aarch64-apple-darwin.tar.gz' "$out"
    [ -z "${{format:-}}" ] || printf '%s' 200 ;;
  */provenant-aarch64-apple-darwin.tar.gz.sha256) cp '{fixtures}/checksum' "$out"; [ "${{format:-}}" != '%{{http_code}}' ] || printf '%s' 200 ;;
  */provenant-aarch64-apple-darwin.tar.gz)
    # A dropped stream leaves a partial file behind, as a cut HTTP/2 body does.
    if [ -n "${{PROVENANT_TEST_DROP_PACKAGE:-}}" ] || {{ [ -n "${{PROVENANT_TEST_DROP_ONCE:-}}" ] && [ ! -f '{fixtures}/dropped' ]; }}; then
      [ -z "${{PROVENANT_TEST_DROP_ONCE:-}}" ] || : > '{fixtures}/dropped'
      head -c 64 '{fixtures}/package.tar.gz' > "$out"
      tries=$(cat '{fixtures}/attempts' 2>/dev/null || printf 0)
      printf '%s\n' "$((tries + 1))" > '{fixtures}/attempts'
      exit 22
    fi
    size=0
    [ -f "$out" ] && size=$(wc -c < "$out" | tr -d '[:space:]')
    total=$(wc -c < '{fixtures}/package.tar.gz' | tr -d '[:space:]')
    if [ "$resume" = 1 ] && [ "$size" -gt 0 ] && [ "$size" -lt "$total" ]; then
      : > '{fixtures}/resumed'
      tail -c +$((size + 1)) '{fixtures}/package.tar.gz' >> "$out"
    else
      cp '{fixtures}/package.tar.gz' "$out"
    fi
    [ "${{format:-}}" != '%{{http_code}}' ] || printf '%s' 200 ;;
  *) [ "${{format:-}}" != '%{{http_code}}' ] || printf '%s' 404 ;;
esac
"#,
                fixtures = fixtures.display(),
            ),
        )?;
        fs::set_permissions(curl, fs::Permissions::from_mode(0o755))?;
        fake_supported_uname(&fake_bin)?;
        for (key, value) in &mut rig.env {
            if key == "PATH" {
                *value = format!("{}:/usr/bin:/bin", fake_bin.display()).into();
            }
        }
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../install.sh")
            .canonicalize()?;
        let args = vec![
            script.clone().into_os_string(),
            "--yes".into(),
            "--tag".into(),
            "v1.2.3".into(),
        ];
        let guided_args = vec![script.into_os_string(), "--tag".into(), "v1.2.3".into()];
        Ok(Self {
            rig,
            fixtures,
            fake_bin,
            recorded,
            args,
            guided_args,
        })
    }
}

/// A dropped package stream must be resumed, not restarted: the fake curl
/// leaves a partial file on the first call, then only completes it when the
/// installer reissues the fetch with `-C -` and the partial file still present.
#[test]
fn installer_resumes_a_dropped_release_download() -> Result {
    let BootstrapFixture {
        mut rig,
        args,
        fixtures,
        ..
    } = BootstrapFixture::new()?;
    rig.env
        .push(("PROVENANT_TEST_DROP_ONCE".into(), "1".into()));
    let result = rig.execute_os(Path::new("/bin/sh"), &args, None)?;
    assert_eq!(
        code(&result),
        0,
        "{}",
        String::from_utf8_lossy(&result.stderr.bytes)
    );
    assert!(
        fixtures.join("resumed").exists(),
        "the partial package must be resumed with -C -, not restarted"
    );
    assert_eq!(fs::read_to_string(fixtures.join("attempts"))?.trim(), "1");
    Ok(())
}

/// A permanently dropped package stream must fail in bounded time with a
/// bytes/elapsed report, rather than looping forever or silently accepting a
/// partial archive.
#[test]
fn installer_bounds_a_dropped_release_download_and_reports_bytes() -> Result {
    let BootstrapFixture {
        mut rig,
        args,
        fixtures,
        ..
    } = BootstrapFixture::new()?;
    rig.env
        .push(("PROVENANT_TEST_DROP_PACKAGE".into(), "1".into()));
    let result = rig.execute_os(Path::new("/bin/sh"), &args, None)?;
    assert_eq!(code(&result), 4, "{result:?}");
    let error = String::from_utf8_lossy(&result.stderr.bytes);
    assert!(
        error.contains("Cannot download release package after 3 attempts"),
        "{error}"
    );
    assert!(error.contains("received 64 bytes in"), "{error}");
    assert_eq!(
        fs::read_to_string(fixtures.join("attempts"))?.trim(),
        "3",
        "the bounded helper must stop after three attempts"
    );
    assert!(!fixtures.join("resumed").exists());
    Ok(())
}

#[test]
fn installer_pins_release_and_preserves_account_state_on_failure() -> Result {
    let BootstrapFixture {
        mut rig,
        fake_bin,
        recorded,
        args,
        guided_args,
        ..
    } = BootstrapFixture::new()?;

    let result = rig.execute_os(Path::new("/bin/sh"), &args, None)?;
    assert_eq!(
        code(&result),
        0,
        "{}",
        String::from_utf8_lossy(&result.stderr.bytes)
    );
    let installed = fs::read_to_string(&recorded)?;
    assert!(installed.contains("install\n--source\n"));
    assert!(!installed.contains("--harness"));
    // A curl | sh invocation must not infer a checkout tag, and children must
    // not consume shell input after the final main call.
    let git = fake_bin.join("git");
    let git_called = rig.root.join("git-called");
    fs::write(
        &git,
        format!("#!/bin/sh\ntouch '{}'\nexit 92\n", git_called.display()),
    )?;
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755))?;
    let mut piped_script = fs::read(&args[0])?;
    piped_script.extend_from_slice(b"printf '%s\\n' PIPE_COMPLETE\n");
    let piped = rig.execute_os(
        Path::new("/bin/sh"),
        &["-s".into(), "--".into(), "--yes".into()],
        Some(&piped_script),
    )?;
    assert_eq!(code(&piped), 0, "{piped:?}");
    assert!(piped.stdout.bytes.ends_with(b"PIPE_COMPLETE\n"));
    assert!(!git_called.exists());
    fs::remove_file(&recorded)?;
    rig.env.push(("PROVENANT_INSTALL_TTY".into(), "1".into()));
    let codex = rig.root.join("codex/AGENTS.md");
    fs::write(&codex, "keep my instructions\n")?;
    let cancelled = rig.execute_os(Path::new("/bin/sh"), &guided_args, Some(b"n\ny\nn\nn\nn\n"))?;
    assert_eq!(code(&cancelled), 2);
    assert_eq!(fs::read_to_string(&codex)?, "keep my instructions\n");
    let guided = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"n\ny\nn\nn\nn\nappend\n"),
    )?;
    assert_eq!(
        code(&guided),
        0,
        "{}",
        String::from_utf8_lossy(&guided.stderr.bytes)
    );
    assert_eq!(
        fs::read_to_string(&codex)?,
        "keep my instructions\n\nfixture instructions\n"
    );
    assert!(fs::read_to_string(&recorded)?.contains("--harness\ncodex\n"));
    fs::remove_file(&recorded)?;
    fs::create_dir_all(rig.state.join("install"))?;
    fs::write(rig.state.join("install/receipt.json"), "fixture receipt")?;
    let rerun = rig.execute_os(Path::new("/bin/sh"), &guided_args, None)?;
    assert_eq!(
        code(&rerun),
        0,
        "{}",
        String::from_utf8_lossy(&rerun.stderr.bytes)
    );
    assert!(!fs::read_to_string(&recorded)?.contains("--harness"));
    fs::remove_file(&recorded)?;
    fs::remove_file(rig.state.join("install/receipt.json"))?;
    let account = rig.home.join(".claude-work");
    fs::create_dir(&account)?;
    for (key, value) in &mut rig.env {
        if key == "CLAUDE_CONFIG_DIR" {
            *value = account.clone().into_os_string();
        }
    }
    let account_setup = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"y\nn\nn\nn\nn\nskip\nn\nn\n"),
    )?;
    assert_eq!(
        code(&account_setup),
        0,
        "{}",
        String::from_utf8_lossy(&account_setup.stderr.bytes)
    );
    fs::remove_file(&recorded)?;
    // Preserve the first install's published links and receipt if a later
    // account fails after replace selections.
    let primary = rig.root.join("claude");
    for (key, value) in &mut rig.env {
        if key == "CLAUDE_CONFIG_DIR" {
            *value = primary.clone().into_os_string();
        }
    }
    fs::write(primary.join("CLAUDE.md"), "original primary\n")?;
    fs::write(account.join("CLAUDE.md"), "original account\n")?;
    rig.env
        .push(("PROVENANT_TEST_ACCOUNT_FAILURE".into(), "1".into()));
    let failed_account = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"y\nn\nn\nn\nn\nreplace\nreplace\nn\nn\n"),
    )?;
    assert_eq!(code(&failed_account), 17, "{failed_account:?}");
    assert_eq!(
        fs::read_link(primary.join("CLAUDE.md"))?,
        rig.home.join("published-instructions")
    );
    assert_eq!(
        fs::read_to_string(rig.state.join("install/receipt.json"))?,
        "published\n"
    );
    assert!(!account.join("CLAUDE.md").exists());
    fs::remove_file(&recorded)?;
    Ok(())
}

#[test]
fn installer_upgrade_app_failure_warns_and_exits_zero() -> Result {
    let BootstrapFixture {
        mut rig,
        fake_bin,
        args,
        ..
    } = BootstrapFixture::new()?;
    // An upgrade needs a receipt; the fake release binary records the rest.
    fs::create_dir_all(rig.state.join("install"))?;
    fs::write(rig.state.join("install/receipt.json"), "{}\n")?;
    let installed_app = rig.home.join("Applications/Provenant Console.app");
    fs::create_dir_all(&installed_app)?;
    fs::write(installed_app.join("old-build"), "stale")?;
    rig.env
        .push(("PROVENANT_TEST_APPS_AVAILABLE".into(), "1".into()));
    let mv = fake_bin.join("mv");
    fs::write(
        &mv,
        format!(
            "#!/bin/sh\ncase \"$1\" in */.provenant-retained.*/*) if [ ! -f '{0}' ]; then touch '{0}'; exit 1; fi ;; esac\nexec /bin/mv \"$@\"\n",
            rig.root.join("upgrade-mv-failed-once").display()
        ),
    )?;
    fs::set_permissions(&mv, fs::Permissions::from_mode(0o755))?;
    let mut argv = args.clone();
    argv.insert(1, "--upgrade".into());
    let result = rig.execute_os(Path::new("/bin/sh"), &argv, None)?;
    assert_eq!(
        code(&result),
        0,
        "{}",
        String::from_utf8_lossy(&result.stderr.bytes)
    );
    let stdout = String::from_utf8_lossy(&result.stdout.bytes);
    assert!(
        stdout.contains("Warning: Could not atomically swap"),
        "{stdout}"
    );
    // The failed swap is rolled back and the CLI install stands.
    assert!(installed_app.join("old-build").exists());
    Ok(())
}

#[test]
fn installer_app_recovery_preserves_the_existing_app_and_agent() -> Result {
    let BootstrapFixture {
        mut rig,
        fixtures,
        fake_bin,
        recorded,
        args,
        guided_args,
    } = BootstrapFixture::new()?;
    let baseline = rig.execute_os(Path::new("/bin/sh"), &args, None)?;
    assert_eq!(code(&baseline), 0, "{baseline:?}");
    fs::remove_file(&recorded)?;
    rig.env.push(("PROVENANT_INSTALL_TTY".into(), "1".into()));
    let codex = rig.root.join("codex/AGENTS.md");
    fs::create_dir_all(codex.parent().ok_or("instructions parent")?)?;
    fs::write(&codex, "keep my instructions\n\nfixture instructions\n")?;
    rig.env
        .retain(|(key, _)| key != "PROVENANT_TEST_ACCOUNT_FAILURE");
    rig.env
        .push(("PROVENANT_TEST_APPS_AVAILABLE".into(), "1".into()));
    let installed_app = rig.home.join("Applications/Provenant Console.app");
    fs::create_dir_all(&installed_app)?;
    fs::write(installed_app.join("old-build"), "preserve this app")?;
    let instructions_before_app_failure = fs::read_to_string(&codex)?;
    let mv = fake_bin.join("mv");
    fs::write(
        &mv,
        format!(
            "#!/bin/sh\ncase \"$1\" in */.provenant-retained.*/*) if [ ! -f '{0}' ]; then touch '{0}'; exit 1; fi ;; esac\nexec /bin/mv \"$@\"\n",
            rig.root.join("direct-install-mv-failed-once").display()
        ),
    )?;
    fs::set_permissions(&mv, fs::Permissions::from_mode(0o755))?;
    let failed_app_swap = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"n\ny\nn\nn\nn\nappend\n"),
    )?;
    assert_eq!(code(&failed_app_swap), 4, "{failed_app_swap:?}");
    assert!(installed_app.join("old-build").exists());
    assert_eq!(
        fs::read_to_string(&codex)?,
        format!("{instructions_before_app_failure}\nfixture instructions\n")
    );
    assert!(fs::read_dir(rig.home.join("Applications"))?.all(|entry| {
        entry.is_ok_and(|entry| {
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".provenant-retained.")
        })
    }));
    fs::remove_file(&recorded)?;
    fs::remove_file(&mv)?;
    let signal_marker = rig.root.join("swap-signalled");
    rig.env.push((
        "PROVENANT_TEST_SWAP_SIGNAL".into(),
        signal_marker.into_os_string(),
    ));
    let interrupted = rig.execute_os(Path::new("/bin/sh"), &args, None)?;
    assert_eq!(code(&interrupted), 143, "{interrupted:?}");
    assert!(installed_app.join("old-build").exists());
    rig.env
        .retain(|(key, _)| key != "PROVENANT_TEST_SWAP_SIGNAL");
    let agent = rig
        .home
        .join("Library/LaunchAgents/dev.provenant.quota-menubar.plist");
    fs::create_dir_all(agent.parent().ok_or("LaunchAgent parent")?)?;
    fs::write(&agent, "fake LaunchAgent")?;
    let plutil = fake_bin.join("plutil");
    fs::write(&plutil, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&plutil, fs::Permissions::from_mode(0o755))?;
    let launchctl = fake_bin.join("launchctl");
    fs::write(
        &launchctl,
        "#!/bin/sh\n[ \"$1\" != print ] || exit 19\nexit 0\n",
    )?;
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o755))?;
    let failed_restart = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"n\ny\nn\nn\nn\nappend\n"),
    )?;
    assert_eq!(code(&failed_restart), 4, "{failed_restart:?}");
    assert!(installed_app.join("old-build").exists());
    assert!(fs::read_dir(rig.home.join("Applications"))?.all(|entry| {
        entry.is_ok_and(|entry| {
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".provenant-retained.")
        })
    }));
    let cp = fake_bin.join("cp");
    fs::write(
        &cp,
        "#!/bin/sh\ncase \"$3\" in */agent.plist.tmp) printf partial > \"$3\"; exit 1 ;; esac\nexec /bin/cp \"$@\"\n",
    )?;
    fs::set_permissions(&cp, fs::Permissions::from_mode(0o755))?;
    let failed_copy = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"n\ny\nn\nn\nn\nn\nappend\n"),
    )?;
    assert_eq!(code(&failed_copy), 4, "{failed_copy:?}");
    assert_eq!(fs::read_to_string(&agent)?, "fake LaunchAgent");
    assert!(installed_app.join("old-build").exists());
    fs::write(
        &cp,
        "#!/bin/sh\ncase \"$2\" in */agent.plist) exit 1 ;; esac\nexec /bin/cp \"$@\"\n",
    )?;
    fs::set_permissions(&cp, fs::Permissions::from_mode(0o755))?;
    let failed_restore = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"n\ny\nn\nn\nn\nappend\n"),
    )?;
    assert_eq!(code(&failed_restore), 4, "{failed_restore:?}");
    assert!(!installed_app.join("old-build").exists());
    let retained = fs::read_dir(rig.home.join("Applications"))?
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".provenant-retained.")
        })
        .ok_or("retained staging directory")?
        .path();
    assert_eq!(
        fs::read_to_string(retained.join("agent.plist"))?,
        "fake LaunchAgent"
    );
    assert!(!agent.exists());
    fs::copy(retained.join("agent.plist"), &agent)?;
    fs::remove_file(cp)?;
    fs::remove_dir_all(&installed_app)?;
    fs::rename(retained.join("Provenant Console.app"), &installed_app)?;
    fs::remove_dir_all(retained)?;
    fs::write(
        &plutil,
        "#!/bin/sh\ncase \"$1:$2\" in -replace:ProgramArguments) : > \"$4\" ;; -insert:ProgramArguments.0) printf '%s' \"$4\" > \"$5\" ;; -extract:ProgramArguments.0) cat \"$6\" ;; *) exit 1 ;; esac\n",
    )?;
    fs::write(&launchctl, "#!/bin/sh\nexit 0\n")?;
    // The retained app still carries both executables after the rollback.
    for binary in APP_EXECUTABLES {
        let path = installed_app.join(binary);
        fs::create_dir_all(path.parent().ok_or("legacy executable parent")?)?;
        fs::write(&path, APP_FIXTURE)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    let rm = fake_bin.join("rm");
    fs::write(
        &rm,
        "#!/bin/sh\ncase \"$2\" in */.provenant-retained.*/Provenant\\ Console.app) exit 1 ;; esac\nexec /bin/rm \"$@\"\n",
    )?;
    fs::set_permissions(&rm, fs::Permissions::from_mode(0o755))?;
    let retained_backup = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"n\ny\nn\nn\nn\nn\nappend\n"),
    )?;
    assert_eq!(code(&retained_backup), 0, "{retained_backup:?}");
    assert!(!installed_app.join("old-build").exists());
    assert!(fs::read_to_string(&agent)?.contains("quota-menubar"));
    let retained = fs::read_dir(rig.home.join("Applications"))?
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".provenant-retained.")
        })
        .ok_or("retained staging directory")?
        .path();
    assert_eq!(
        fs::read_to_string(retained.join("agent.plist"))?,
        "fake LaunchAgent"
    );
    assert!(retained.join("Provenant Console.app/old-build").exists());
    fs::remove_file(rm)?;
    fs::write(&agent, "legacy agent")?;
    let next_upgrade = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"n\ny\nn\nn\nn\nn\nappend\n"),
    )?;
    assert_eq!(code(&next_upgrade), 0, "{next_upgrade:?}");
    assert!(fs::read_to_string(&agent)?.contains(MENU_EXECUTABLE));
    fs::remove_dir_all(retained)?;
    fs::remove_file(&recorded)?;
    // A failed install whose swap-back and plist quarantine both fail must still
    // report the retained recovery copies and leave the agent stopped.
    fs::write(&agent, "legacy agent")?;
    fs::write(installed_app.join("old-build"), "preserve this app")?;
    let restart_failed = rig.root.join("restart-failed");
    let booted_out = rig.root.join("booted-out");
    fs::write(
        &launchctl,
        format!(
            "#!/bin/sh\ncase \"$1\" in print) touch '{}'; exit 19 ;; bootout) touch '{}' ;; esac\nexit 0\n",
            restart_failed.display(),
            booted_out.display()
        ),
    )?;
    let mv = fake_bin.join("mv");
    let rm = fake_bin.join("rm");
    fs::write(
        &mv,
        format!(
            "#!/bin/sh\ncase \"$1\" in */.provenant-retained.*/*) [ ! -f '{}' ] || exit 1 ;; esac\ncase \"$2\" in */LaunchAgents/*.plist) exit 1 ;; esac\nexec /bin/mv \"$@\"\n",
            restart_failed.display()
        ),
    )?;
    fs::write(
        &rm,
        "#!/bin/sh\ncase \"$2\" in */LaunchAgents/*.plist) exit 1 ;; esac\nexec /bin/rm \"$@\"\n",
    )?;
    for tool in [&mv, &rm] {
        fs::set_permissions(tool, fs::Permissions::from_mode(0o755))?;
    }
    let unquarantined = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"n\ny\nn\nn\nn\nn\nappend\n"),
    )?;
    assert_eq!(code(&unquarantined), 4, "{unquarantined:?}");
    let retained = fs::read_dir(rig.home.join("Applications"))?
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".provenant-retained.")
        })
        .ok_or("retained staging directory")?
        .path();
    assert!(booted_out.exists());
    assert_eq!(
        fs::read_to_string(retained.join("agent.plist"))?,
        "legacy agent"
    );
    assert!(retained.join("Provenant Console.app/old-build").exists());
    assert_eq!(fs::read_to_string(&agent)?, "legacy agent");
    fs::remove_file(&rm)?;
    fs::write(&launchctl, "#!/bin/sh\nexit 0\n")?;
    fs::remove_dir_all(retained)?;
    fs::remove_file(&recorded)?;
    // If the plist backup copy fails after the swap and the swap-back fails too,
    // the live plist is the only copy and must survive even when it cannot be moved.
    fs::write(&agent, "only copy")?;
    fs::write(installed_app.join("old-build"), "preserve this app")?;
    let backup_failed = rig.root.join("backup-copy-failed");
    let cp = fake_bin.join("cp");
    fs::write(
        &cp,
        format!(
            "#!/bin/sh\ncase \"$3\" in */agent.plist.tmp) touch '{}'; exit 1 ;; esac\nexec /bin/cp \"$@\"\n",
            backup_failed.display()
        ),
    )?;
    fs::write(
        &mv,
        format!(
            "#!/bin/sh\ncase \"$1\" in */.provenant-retained.*/*) [ ! -f '{}' ] || exit 1 ;; esac\ncase \"$2\" in */LaunchAgents/*.plist) exit 1 ;; esac\nexec /bin/mv \"$@\"\n",
            backup_failed.display()
        ),
    )?;
    fs::set_permissions(&cp, fs::Permissions::from_mode(0o755))?;
    let no_backup = rig.execute_os(
        Path::new("/bin/sh"),
        &guided_args,
        Some(b"n\ny\nn\nn\nn\nn\nappend\n"),
    )?;
    assert_eq!(code(&no_backup), 4, "{no_backup:?}");
    let retained = fs::read_dir(rig.home.join("Applications"))?
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".provenant-retained.")
        })
        .ok_or("retained staging directory")?
        .path();
    assert!(retained.join("Provenant Console.app/old-build").exists());
    assert_eq!(fs::read_to_string(&agent)?, "only copy");
    fs::remove_file(&mv)?;
    fs::remove_file(&cp)?;
    fs::remove_dir_all(retained)?;
    fs::remove_file(&recorded)?;
    fs::remove_file(agent)?;
    fs::remove_file(plutil)?;
    fs::remove_file(launchctl)?;
    rig.env
        .retain(|(key, _)| key != "PROVENANT_TEST_APPS_AVAILABLE");
    fs::write(
        fixtures.join("checksum"),
        format!("{}  package.tar.gz\n", "0".repeat(64)),
    )?;
    let result = rig.execute_os(Path::new("/bin/sh"), &args, None)?;
    assert_eq!(code(&result), 4);
    assert!(!recorded.exists());
    Ok(())
}

#[test]
fn bootstrap_source_build_requires_consent_and_cleans_its_target() -> Result {
    let mut rig = TestRig::new()?;
    let source = rig.root.join("source");
    fs::create_dir_all(source.join("tools/front-door"))?;
    fs::write(
        source.join("tools/front-door/rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.99.1\"\n",
    )?;
    let fake_bin = rig.root.join("fake-bin");
    fs::create_dir(&fake_bin)?;
    let record = rig.root.join("build-target");
    for (name, content) in [
        (
            "rustup",
            "#!/bin/sh\nif IFS= read -r unexpected; then exit 91; fi\n[ \"$1\" != run ]\n"
                .to_owned(),
        ),
        (
            "cargo",
            format!(
                r#"#!/bin/sh
[ "$CARGO_TARGET_DIR" = "$CARGO_BUILD_BUILD_DIR" ] || exit 90
if IFS= read -r unexpected; then exit 91; fi
printf '%s\n' "$CARGO_TARGET_DIR" > '{}'
[ "$1" = run ] || exit 0
shift
[ "$1" = --release ] || exit 92
shift
[ "$1" = --locked ] || exit 92
shift
[ "$1" = --bin ] || exit 92
shift
[ "$1" = package-release ] || exit 92
shift
[ "$1" = -- ] || exit 92
while [ "$1" != --out ]; do shift; done
mkdir -p "$2/bin"
printf '#!/bin/sh\nexit 0\n' > "$2/bin/provenant"
chmod +x "$2/bin/provenant"
"#,
                record.display()
            ),
        ),
    ] {
        let file = fake_bin.join(name);
        fs::write(&file, content)?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o755))?;
    }
    for (key, value) in &mut rig.env {
        if key == "PATH" {
            *value = format!("{}:/usr/bin:/bin", fake_bin.display()).into();
        }
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
    let mut args = vec![
        script.into_os_string(),
        "--source".into(),
        source.into_os_string(),
    ];
    let declined = rig.execute_os(Path::new("/bin/sh"), &args, None)?;
    assert_eq!(code(&declined), 3);
    assert!(!record.exists());
    args.push("--yes".into());
    let mut input = fs::read(&args[0])?;
    input.extend_from_slice(b"printf '%s\\n' SOURCE_COMPLETE\n");
    let mut piped_args = vec!["-s".into(), "--".into()];
    piped_args.extend_from_slice(&args[1..]);
    let built = rig.execute_os(Path::new("/bin/sh"), &piped_args, Some(&input))?;
    assert_eq!(
        code(&built),
        0,
        "{}",
        String::from_utf8_lossy(&built.stderr.bytes)
    );
    let target = fs::read_to_string(record)?;
    assert_eq!(
        built.stdout.bytes,
        b"Warning: This checkout has no bundled app archive; the app is left as-is and may be behind the CLI.\nSOURCE_COMPLETE\n"
    );
    assert!(
        !Path::new(target.trim())
            .parent()
            .ok_or("target parent")?
            .exists()
    );
    Ok(())
}

#[test]
fn upgrade_requires_a_receipt_before_download_or_build() -> Result {
    let rig = TestRig::new()?.without_state()?;
    let result = rig.command(&["upgrade", "--json"])?;
    let value: serde_json::Value = serde_json::from_slice(&result.stdout.bytes)?;
    assert_eq!(code(&result), 2, "{value}");
    assert_eq!(value["command"], "upgrade");
    assert_eq!(value["error"]["code"], "UPGRADE_RECEIPT");
    assert!(!rig.state.exists());
    Ok(())
}

/// Archives `dir` as a gzip tarball at `archive` and returns its sha256.
fn tar_digest(rig: &TestRig, dir: PathBuf, archive: &Path) -> Result<String> {
    let tar = rig.execute_os(
        Path::new("/usr/bin/tar"),
        &[
            "-czf".into(),
            archive.into(),
            "-C".into(),
            dir.into(),
            ".".into(),
        ],
        None,
    )?;
    assert_eq!(code(&tar), 0);
    file_digest(rig, archive)
}

fn file_digest(rig: &TestRig, file: &Path) -> Result<String> {
    let hash = rig.execute_os(
        Path::new("/usr/bin/shasum"),
        &["-a".into(), "256".into(), file.into()],
        None,
    )?;
    Ok(String::from_utf8(hash.stdout.bytes)?
        .split_whitespace()
        .next()
        .ok_or("digest")?
        .to_owned())
}

/// One installed release plus fake network, launchd and peer tools. Each
/// upgrade scenario builds its own, so scenarios run in parallel and never
/// inherit each other's state.
struct UpgradeRig {
    rig: TestRig,
    first: PathBuf,
    home: PathBuf,
    installed_app: PathBuf,
    agent: PathBuf,
    fake_bin: PathBuf,
    launch_log: PathBuf,
    curl_log: PathBuf,
    ssh_args: PathBuf,
}

impl UpgradeRig {
    fn new() -> Result<Self> {
        let mut rig = TestRig::new()?;
        let first = staged(&rig)?;
        let second = staged_named(&rig, "next-release", b"upgraded release")?;
        let installed = rig.command(&[
            "install",
            "--source",
            first.to_str().ok_or("stage")?,
            "--harness",
            "codex",
            "--json",
        ])?;
        assert_eq!(code(&installed), 0);
        let archive = rig.root.join("package.tar.gz");
        let digest = tar_digest(&rig, second, &archive)?;
        let apps = rig.root.join("apps");
        for binary in APP_EXECUTABLES {
            let path = apps.join("Provenant Console.app").join(binary);
            fs::create_dir_all(path.parent().ok_or("app executable parent")?)?;
            fs::write(&path, APP_FIXTURE)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        let apps_archive = rig.root.join("apps.tar.gz");
        let apps_digest = tar_digest(&rig, apps, &apps_archive)?;
        let invalid_apps_archive = rig.root.join("invalid-apps.tar.gz");
        fs::write(&invalid_apps_archive, b"not a gzip archive")?;
        let invalid_apps_digest = file_digest(&rig, &invalid_apps_archive)?;
        let incomplete_apps = rig.root.join("incomplete-apps");
        let incomplete_binary =
            incomplete_apps.join("Provenant Console.app/Contents/MacOS/provenant-console");
        fs::create_dir_all(incomplete_binary.parent().ok_or("incomplete app parent")?)?;
        fs::write(&incomplete_binary, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&incomplete_binary, fs::Permissions::from_mode(0o755))?;
        let incomplete_apps_archive = rig.root.join("incomplete-apps.tar.gz");
        let incomplete_apps_digest = tar_digest(&rig, incomplete_apps, &incomplete_apps_archive)?;
        let invalid_apps_archive_path = invalid_apps_archive.display().to_string();
        let incomplete_apps_archive_path = incomplete_apps_archive.display().to_string();
        let home = rig
            .env
            .iter()
            .find(|(key, _)| key == "HOME")
            .ok_or("HOME")?
            .1
            .clone();
        let home = PathBuf::from(home);
        let installed_app = home.join("Applications/Provenant Console.app");
        fs::create_dir_all(&installed_app)?;
        fs::write(installed_app.join("old-build"), "stale")?;
        let agent = home.join("Library/LaunchAgents/dev.provenant.quota-menubar.plist");
        fs::create_dir_all(agent.parent().ok_or("agent parent")?)?;
        if cfg!(target_os = "macos") {
            let old_arguments = "<string>/old/build/quota-menubar</string>".repeat(32);
            fs::write(
                &agent,
                format!(
                    r#"<?xml version="1.0"?><plist version="1.0"><dict><key>Label</key><string>dev.provenant.quota-menubar</string><key>ProgramArguments</key><array>{old_arguments}<string>--kept</string></array></dict></plist>"#
                ),
            )?;
        }
        let fake_bin = rig.root.join("fake-bin");
        fs::create_dir(&fake_bin)?;
        let launch_log = rig.root.join("launchctl-log");
        let launchctl = fake_bin.join("launchctl");
        fs::write(
            &launchctl,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{0}'\nif [ \"$1\" = bootstrap ] && [ -n \"${{PROVENANT_TEST_BOOTSTRAP_FAIL:-}}\" ]; then exit 5; fi\nif [ \"$1\" = bootstrap ] && [ ! -f '{0}.bootstrapped' ]; then touch '{0}.bootstrapped'; exit 5; fi\nif [ \"$1\" = print ] && [ -n \"${{PROVENANT_TEST_MENU_LOGIN_ITEM:-}}\" ]; then printf 'application.dev.provenant.menu.1234 = {{\\n'; fi\n",
                launch_log.display(),
            ),
        )?;
        fs::set_permissions(launchctl, fs::Permissions::from_mode(0o755))?;
        let ssh = fake_bin.join("ssh");
        let ssh_args = rig.root.join("ssh-args");
        fs::write(
            &ssh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\ncat >/dev/null\ncase \"$*\" in\n  *worker.example*)\n    case \"$*\" in\n      *--preflight-only*)\n        if [ -n \"${{PROVENANT_TEST_PEER_PREFLIGHT_OFFLINE:-}}\" ]; then printf '%s\\n' 'ssh: connect to host worker.example port 22: Connection timed out' >&2; exit 255; fi\n        if [ -n \"${{PROVENANT_TEST_PEER_REFUSE:-}}\" ]; then printf '%s\\n' 'remote upgrade preflight refused' >&2; exit 17; fi\n        exit 0 ;;\n      *)\n        if [ -n \"${{PROVENANT_TEST_PEER_DROP_DURING_APPLY:-}}\" ]; then printf '%s\\n' 'ssh: connect to host worker.example port 22: Connection timed out' >&2; exit 255; fi\n        exit 17 ;;\n    esac ;;\n  *worker2.example*)\n    if [ -n \"${{PROVENANT_TEST_SECOND_PEER_SUCCESS:-}}\" ]; then exit 0; fi\n    exit 17 ;;\nesac\nexit 17\n",
                ssh_args.display()
            ),
        )?;
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755))?;
        fs::write(
            rig.state.join("config.toml"),
            format!(
                "schema_version=1\n[domains.fabric]\nssh_executable={:?}\n[domains.fabric.peers.worker]\nhost='{}'\ndestination='worker.example'\n",
                ssh.to_str().ok_or("ssh")?,
                provenant_core::HostId::from_bytes([1; 16])
            ),
        )?;
        let curl = fake_bin.join("curl");
        let curl_log = rig.root.join("curl-log");
        let checksum_marker = rig.root.join("checksum-dropped");
        fs::write(
            &curl,
            format!(
                r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out=$2; shift 2 ;;
    -w) format=$2; shift 2 ;;
    *) url=$1; shift ;;
  esac
done
printf '%s\n' "$url" >> '{2}'
case "$url" in
  */releases/latest)
    case "$format" in
      *url_effective*) printf '%s' 'https://github.com/mblauberg/provenant/releases/tag/v9.8.7' ;;
      *) printf '%s\n' '{{"tag_name":"v9.8.7"}}' ;;
    esac ;;
  */download/v9.8.7/provenant-apps-aarch64-apple-darwin.tar.gz.sha256)
    [ "${{PROVENANT_TEST_APPS_CHECKSUM_FAIL:-}}" != 1 ] || exit 22
    checksum=${{PROVENANT_TEST_APPS_CHECKSUM:-{apps_digest}}}
    [ "${{PROVENANT_TEST_APPS_BAD_TAR:-}}" != 1 ] || checksum='{invalid_apps_digest}'
    [ "${{PROVENANT_TEST_APPS_INCOMPLETE:-}}" != 1 ] || checksum='{incomplete_apps_digest}'
    printf '%s\n' "$checksum" > "$out" ;;
  */download/v9.8.7/provenant-apps-aarch64-apple-darwin.tar.gz)
    if [ "${{PROVENANT_TEST_MISSING_APPS:-}}" = 1 ]; then printf '%s' 404; exit 0; fi
    if [ -n "${{PROVENANT_TEST_APPS_STATUS:-}}" ]; then printf '%s' "$PROVENANT_TEST_APPS_STATUS"; exit 0; fi
    [ "${{PROVENANT_TEST_APPS_BAD_TAR:-}}" != 1 ] || {{ cp '{invalid_apps_archive_path}' "$out"; printf '%s' 200; exit 0; }}
    [ "${{PROVENANT_TEST_APPS_INCOMPLETE:-}}" != 1 ] || {{ cp '{incomplete_apps_archive_path}' "$out"; printf '%s' 200; exit 0; }}
    cp '{}' "$out"
    [ -z "${{format:-}}" ] || printf '%s' 200 ;;
  */download/v9.8.7/*.sha256)
    if [ -n "${{PROVENANT_TEST_DROP_CHECKSUM_ONCE:-}}" ] && [ ! -f '{checksum_marker}' ]; then
      : > '{checksum_marker}'
      printf 'partial\n' > "$out"
      exit 22
    fi
    printf '%s  package.tar.gz\n' "${{PROVENANT_TEST_CHECKSUM:-{digest}}}" > "$out" ;;
  */download/v9.8.7/*.tar.gz) cp '{}' "$out"; [ -z "${{format:-}}" ] || printf '%s' 200 ;;
  *) exit 99 ;;
esac
"#,
                apps_archive.display(),
                archive.display(),
                curl_log.display(),
                checksum_marker = checksum_marker.display()
            ),
        )?;
        fs::set_permissions(curl, fs::Permissions::from_mode(0o755))?;
        fake_supported_uname(&fake_bin)?;
        for (key, value) in &mut rig.env {
            if key == "PATH" {
                *value = format!("{}:/usr/bin:/bin", fake_bin.display()).into();
            }
        }
        Ok(Self {
            rig,
            first,
            home,
            installed_app,
            agent,
            fake_bin,
            launch_log,
            curl_log,
            ssh_args,
        })
    }

    fn set_env(&mut self, key: &str, value: &str) {
        self.rig.env.push((key.into(), value.into()));
    }

    fn add_peer(&self, name: &str, destination: &str, host: provenant_core::HostId) -> Result<()> {
        use std::io::Write as _;

        let mut config = fs::OpenOptions::new()
            .append(true)
            .open(self.rig.state.join("config.toml"))?;
        writeln!(
            config,
            "[domains.fabric.peers.{name}]\nhost='{host}'\ndestination='{destination}'"
        )?;
        Ok(())
    }

    /// Runs `provenant upgrade` and decodes its JSON report.
    fn upgrade(
        &self,
        args: &[&str],
    ) -> Result<(provenant_os::exec::ExecOutcome, serde_json::Value)> {
        let mut argv = vec!["upgrade"];
        argv.extend_from_slice(args);
        argv.push("--json");
        let outcome = self.rig.command(&argv)?;
        let value = serde_json::from_slice(&outcome.stdout.bytes)?;
        Ok((outcome, value))
    }

    fn receipt(&self) -> Result<provenant_records::InstallReceipt> {
        Ok(provenant_records::decode(
            fs::read(self.rig.state.join("install/receipt.json"))?.as_slice(),
            provenant_records::Limits::CONFIG,
        )?)
    }

    /// Whether the committed receipt still names the originally installed release.
    fn receipt_is_first_release(&self) -> Result<bool> {
        let first = Release::read(&self.first, env!("PROVENANT_TARGET_TRIPLE"))?;
        Ok(self.receipt()?.source_digest == first.manifest().source_digest)
    }

    fn fetched_artifacts(&self) -> Result<Vec<String>> {
        Ok(fs::read_to_string(&self.curl_log)?
            .lines()
            .filter(|url| url.contains("/download/"))
            .map(str::to_owned)
            .collect())
    }

    fn assert_old_app_untouched(&self) {
        assert!(self.installed_app.join("old-build").exists());
        assert!(!self.installed_app.join(MENU_EXECUTABLE).exists());
    }
}

/// The embedded upgrade script's checksum fetch must use the same bounded
/// retry as its package fetch: one dropped stream cannot fail the peer upgrade.
#[test]
fn upgrade_retries_a_dropped_release_checksum() -> Result {
    let mut rig = UpgradeRig::new()?;
    rig.set_env("PROVENANT_TEST_DROP_CHECKSUM_ONCE", "1");
    let (outcome, report) = rig.upgrade(&[])?;
    // Local host upgrades; the configured Fabric peer still fails by design.
    assert_eq!(report["data"]["hosts"][0]["success"], true, "{report}");
    assert_ne!(code(&outcome), 0, "{report}");
    let log = fs::read_to_string(&rig.curl_log)?;
    let fetches = log
        .lines()
        .filter(|line| line.contains("/download/v9.8.7/") && line.ends_with(".sha256"))
        .filter(|line| !line.contains("provenant-apps-"))
        .count();
    assert!(fetches >= 2, "the dropped checksum must be retried: {log}");
    Ok(())
}

#[test]
fn upgrade_rejects_release_checksum_mismatch_and_keeps_the_installed_release() -> Result {
    let mut rig = UpgradeRig::new()?;
    rig.set_env("PROVENANT_TEST_CHECKSUM", &"0".repeat(64));
    let (outcome, value) = rig.upgrade(&["--host", "all"])?;
    assert_ne!(code(&outcome), 0, "{value}");
    assert_eq!(value["data"]["hosts"][0]["success"], false, "{value}");
    assert!(rig.receipt_is_first_release()?);
    rig.assert_old_app_untouched();
    Ok(())
}

/// A bundled-app failure warns but leaves the installed app, agent and the
/// rest of the upgrade alone: app refresh is best effort, not a hard gate.
fn assert_app_fetch_failure_warns_and_keeps_installed_app(key: &str, value: &str) -> Result {
    let mut rig = UpgradeRig::new()?;
    rig.set_env(key, value);
    let (outcome, report) = rig.upgrade(&[])?;
    // The local host still upgrades the CLI; only the app refresh is skipped.
    assert_eq!(report["data"]["hosts"][0]["success"], true, "{report}");
    assert!(
        report["data"]["hosts"][0]["output"]
            .as_str()
            .is_some_and(|output| output.contains("Warning: ")),
        "{report}"
    );
    // The configured Fabric peer fails by design in this rig.
    assert_ne!(code(&outcome), 0, "{report}");
    rig.assert_old_app_untouched();
    assert!(!rig.receipt_is_first_release()?);
    assert!(!rig.launch_log.exists());
    Ok(())
}

#[test]
fn upgrade_app_checksum_mismatch_warns_and_keeps_installed_app() -> Result {
    assert_app_fetch_failure_warns_and_keeps_installed_app(
        "PROVENANT_TEST_APPS_CHECKSUM",
        &"0".repeat(64),
    )
}

#[test]
fn upgrade_app_unavailable_warns_and_keeps_installed_app() -> Result {
    assert_app_fetch_failure_warns_and_keeps_installed_app("PROVENANT_TEST_APPS_STATUS", "503")
}

#[test]
fn upgrade_app_checksum_download_failure_warns_and_keeps_installed_app() -> Result {
    assert_app_fetch_failure_warns_and_keeps_installed_app("PROVENANT_TEST_APPS_CHECKSUM_FAIL", "1")
}

#[test]
fn upgrade_app_bad_archive_warns_and_keeps_installed_app() -> Result {
    assert_app_fetch_failure_warns_and_keeps_installed_app("PROVENANT_TEST_APPS_BAD_TAR", "1")
}

#[test]
fn upgrade_app_missing_executable_warns_and_keeps_installed_app() -> Result {
    assert_app_fetch_failure_warns_and_keeps_installed_app("PROVENANT_TEST_APPS_INCOMPLETE", "1")
}

#[test]
fn upgrade_app_swap_failure_warns_and_keeps_installed_app_without_a_retained_copy() -> Result {
    let rig = UpgradeRig::new()?;
    let mv = rig.fake_bin.join("mv");
    fs::write(
        &mv,
        format!(
            "#!/bin/sh\ncase \"$1\" in */.provenant-retained.*/*) if [ ! -f '{0}' ]; then touch '{0}'; exit 1; fi ;; esac\nexec /bin/mv \"$@\"\n",
            rig.rig.root.join("mv-failed-once").display()
        ),
    )?;
    fs::set_permissions(&mv, fs::Permissions::from_mode(0o755))?;
    let (outcome, value) = rig.upgrade(&[])?;
    // The peer still fails by design; the local host keeps the CLI success.
    assert_ne!(code(&outcome), 0, "{value}");
    assert_eq!(value["data"]["hosts"][0]["success"], true, "{value}");
    assert!(
        value["data"]["hosts"][0]["output"]
            .as_str()
            .is_some_and(|output| output.contains("Warning: Could not atomically swap")),
        "{value}"
    );
    rig.assert_old_app_untouched();
    // The release itself was applied; only the app swap failed and resumes.
    assert!(!rig.receipt_is_first_release()?);
    assert!(fs::read_dir(rig.home.join("Applications"))?.all(|entry| {
        entry.is_ok_and(|entry| {
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".provenant-retained.")
        })
    }));
    Ok(())
}

#[test]
fn upgrade_agent_restart_failure_warns_and_rolls_back_app_and_agent() -> Result {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let mut rig = UpgradeRig::new()?;
    let before_plist = fs::read_to_string(&rig.agent)?;
    rig.set_env("PROVENANT_TEST_BOOTSTRAP_FAIL", "1");
    let (outcome, value) = rig.upgrade(&[])?;
    // The peer still fails by design; the local host keeps the CLI success.
    assert_ne!(code(&outcome), 0, "{value}");
    assert_eq!(value["data"]["hosts"][0]["success"], true, "{value}");
    assert!(
        value["data"]["hosts"][0]["output"]
            .as_str()
            .is_some_and(|output| output.contains("Warning: Could not restart")),
        "{value}"
    );
    assert_eq!(fs::read_to_string(&rig.agent)?, before_plist);
    rig.assert_old_app_untouched();
    Ok(())
}

#[test]
fn upgrade_peer_preflight_refusal_changes_nothing() -> Result {
    let mut rig = UpgradeRig::new()?;
    rig.set_env("PROVENANT_TEST_PEER_REFUSE", "1");
    let before = snapshot(&rig.rig.state)?;
    let (outcome, value) = rig.upgrade(&["--host", "all"])?;
    assert_eq!(value["data"]["hosts"][0]["host"], "worker", "{value}");
    assert_eq!(value["data"]["hosts"][0]["success"], false, "{value}");
    assert_ne!(code(&outcome), 0);
    assert_eq!(snapshot(&rig.rig.state)?, before);
    assert!(rig.receipt_is_first_release()?);
    rig.assert_old_app_untouched();
    Ok(())
}

#[test]
fn upgrade_offline_peer_is_pending_while_local_install_succeeds() -> Result {
    let mut rig = UpgradeRig::new()?;
    rig.set_env("PROVENANT_TEST_PEER_PREFLIGHT_OFFLINE", "1");
    let (outcome, report) = rig.upgrade(&["--host", "all"])?;

    assert_eq!(code(&outcome), 0, "{report}");
    let hosts = report["data"]["hosts"].as_array().ok_or("hosts")?;
    assert_eq!(hosts[0]["host"], "local", "{report}");
    assert_eq!(hosts[0]["success"], true, "{report}");
    assert_eq!(hosts[1]["host"], "worker", "{report}");
    assert_eq!(hosts[1]["success"], false, "{report}");
    assert_eq!(hosts[1]["pending"], true, "{report}");
    let warnings = report["warnings"].as_array().ok_or("warnings")?;
    let warning = warnings
        .iter()
        .find(|warning| warning["code"] == "PEER_UNREACHABLE")
        .ok_or("peer unreachable warning")?;
    assert_eq!(
        warning["next"][0]["argv"],
        serde_json::json!([
            "provenant",
            "upgrade",
            "--host",
            "worker",
            "--tag",
            "v9.8.7"
        ]),
        "{report}"
    );
    assert!(!rig.receipt_is_first_release()?);
    Ok(())
}

#[test]
fn upgrade_continues_to_reachable_peers_after_one_drops_offline() -> Result {
    let mut rig = UpgradeRig::new()?;
    rig.add_peer(
        "worker2",
        "worker2.example",
        provenant_core::HostId::from_bytes([2; 16]),
    )?;
    rig.set_env("PROVENANT_TEST_PEER_DROP_DURING_APPLY", "1");
    rig.set_env("PROVENANT_TEST_SECOND_PEER_SUCCESS", "1");
    let (outcome, report) = rig.upgrade(&["--host", "all", "--tag", "v9.8.7"])?;
    assert!(!fs::read_to_string(&rig.curl_log)?.contains("/releases/latest"));

    assert_eq!(code(&outcome), 0, "{report}");
    let hosts = report["data"]["hosts"].as_array().ok_or("hosts")?;
    assert_eq!(hosts.len(), 3, "{report}");
    assert_eq!(hosts[0]["host"], "local", "{report}");
    assert_eq!(hosts[0]["success"], true, "{report}");
    assert_eq!(hosts[1]["host"], "worker", "{report}");
    assert_eq!(hosts[1]["pending"], true, "{report}");
    assert_eq!(hosts[2]["host"], "worker2", "{report}");
    assert_eq!(hosts[2]["success"], true, "{report}");
    let retry = report["warnings"]
        .as_array()
        .ok_or("warnings")?
        .iter()
        .find(|warning| warning["code"] == "PEER_UNREACHABLE")
        .ok_or("peer unreachable warning")?;
    assert_eq!(
        retry["next"][0]["argv"],
        serde_json::json!([
            "provenant",
            "upgrade",
            "--host",
            "worker",
            "--tag",
            "v9.8.7"
        ])
    );
    let arguments = fs::read_to_string(&rig.ssh_args)?;
    assert!(
        arguments.split("-T\n").any(|call| {
            call.lines().any(|argument| argument == "worker2.example")
                && !call.trim_end().ends_with("--preflight-only </dev/null")
        }),
        "the reachable peer should receive an install command"
    );
    assert!(!rig.receipt_is_first_release()?);
    Ok(())
}

#[test]
fn upgrade_pins_one_release_replays_settings_and_reports_peer_failure() -> Result {
    let rig = UpgradeRig::new()?;
    let (outcome, value) = rig.upgrade(&["--host", "all"])?;
    assert_eq!(value["data"]["hosts"][0]["host"], "local", "{value}");
    assert_eq!(value["data"]["hosts"][0]["success"], true, "{value}");
    assert_eq!(value["data"]["hosts"][1]["host"], "worker", "{value}");
    assert_eq!(value["data"]["hosts"][1]["success"], false, "{value}");
    assert_ne!(code(&outcome), 0);
    let arguments: Vec<String> = fs::read_to_string(&rig.ssh_args)?
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        arguments
            .iter()
            .any(|argument| argument == "worker.example")
    );
    assert!(
        arguments
            .iter()
            .any(|argument| argument == "-oBatchMode=yes")
    );
    let remote_command = arguments
        .iter()
        .find(|argument| argument.contains("--tag"))
        .ok_or("peer install command")?;
    let words: Vec<_> = remote_command
        .split_whitespace()
        .map(|word| word.trim_matches('\''))
        .collect();
    assert!(
        words
            .windows(2)
            .any(|pair| pair[0] == "--tag" && pair[1] == "v9.8.7")
    );
    // Preflight and apply may each fetch artifacts. Every fetch must stay
    // pinned, and the app archive must always have its checksum available.
    let artifacts = rig.fetched_artifacts()?;
    assert!(!artifacts.is_empty());
    assert!(
        artifacts
            .iter()
            .all(|url| url.contains("/download/v9.8.7/"))
    );
    for artifact in [
        "provenant-apps-aarch64-apple-darwin.tar.gz",
        "provenant-apps-aarch64-apple-darwin.tar.gz.sha256",
    ] {
        assert!(artifacts.iter().any(|url| url.ends_with(artifact)));
    }
    assert!(!rig.installed_app.join("old-build").exists());
    assert!(
        rig.installed_app
            .join("Contents/MacOS/provenant-console")
            .is_file()
    );
    assert!(rig.installed_app.join(MENU_EXECUTABLE).is_file());
    if cfg!(target_os = "macos") {
        let agent_path = rig.agent.to_str().ok_or("agent")?;
        let helper_executable = rig.installed_app.join(MENU_EXECUTABLE);
        let helper_path = helper_executable.to_str().ok_or("agent path")?;
        let arguments = rig.rig.execute_os(
            Path::new("/usr/bin/plutil"),
            &[
                "-extract".into(),
                "ProgramArguments".into(),
                "json".into(),
                "-o".into(),
                "-".into(),
                agent_path.into(),
            ],
            None,
        )?;
        assert_eq!(code(&arguments), 0);
        let arguments: Vec<String> = serde_json::from_slice(&arguments.stdout.bytes)?;
        assert_eq!(arguments, vec![helper_path]);
        let launches = fs::read_to_string(&rig.launch_log)?;
        let actions: std::collections::BTreeSet<_> = launches
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        assert!(
            ["bootout", "bootstrap", "kickstart"]
                .iter()
                .all(|action| actions.contains(action))
        );
        assert!(launches.lines().any(|line| line.contains(agent_path)));
    }
    let receipt = rig.receipt()?;
    assert_eq!(receipt.harnesses, vec![provenant_records::Harness::Codex]);
    assert_eq!(
        receipt.harness_targets[0].skills_dir.to_path_buf()?,
        rig.rig.root.join("codex/skills")
    );
    assert!(!rig.receipt_is_first_release()?);
    Ok(())
}

#[test]
fn upgrade_to_a_release_without_an_app_archive_keeps_the_migrated_app_and_agent() -> Result {
    let mut rig = UpgradeRig::new()?;
    // The configured peer is upgraded too and fails by design, so judge the local host.
    let (_, value) = rig.upgrade(&[])?;
    assert_eq!(value["data"]["hosts"][0]["host"], "local", "{value}");
    assert_eq!(value["data"]["hosts"][0]["success"], true, "{value}");
    rig.set_env("PROVENANT_TEST_MISSING_APPS", "1");
    let (_, older_value) = rig.upgrade(&[])?;
    assert_eq!(
        older_value["data"]["hosts"][0]["host"], "local",
        "{older_value}"
    );
    assert_eq!(
        older_value["data"]["hosts"][0]["success"], true,
        "{older_value}"
    );
    assert!(rig.installed_app.join(MENU_EXECUTABLE).is_file());
    if cfg!(target_os = "macos") {
        // A repeated upgrade leaves the already-migrated agent pointing at the same helper.
        let again = fs::read_to_string(&rig.agent)?;
        assert_eq!(again.matches(MENU_EXECUTABLE).count(), 1, "{again}");
    }
    Ok(())
}

#[test]
fn upgrade_unregisters_the_old_menu_login_item_and_keeps_one_launch_path() -> Result {
    let mut rig = UpgradeRig::new()?;
    let stale = rig.installed_app.join(STALE_LOGIN_ITEM);
    fs::create_dir_all(&stale)?;
    rig.set_env("PROVENANT_TEST_MENU_LOGIN_ITEM", "1");
    let (_, value) = rig.upgrade(&[])?;
    assert_eq!(value["data"]["hosts"][0]["host"], "local", "{value}");
    assert_eq!(value["data"]["hosts"][0]["success"], true, "{value}");
    assert!(!stale.exists());
    assert!(rig.installed_app.join(MENU_EXECUTABLE).is_file());
    let launches = fs::read_to_string(&rig.launch_log)?;
    assert!(
        launches.lines().any(|line| {
            line.starts_with("bootout gui/") && line.contains("application.dev.provenant.menu.")
        }),
        "{launches}"
    );
    if cfg!(target_os = "macos") {
        let arguments = rig.rig.execute_os(
            Path::new("/usr/bin/plutil"),
            &[
                "-extract".into(),
                "ProgramArguments".into(),
                "json".into(),
                "-o".into(),
                "-".into(),
                rig.agent.clone().into_os_string(),
            ],
            None,
        )?;
        assert_eq!(code(&arguments), 0);
        let arguments: Vec<String> = serde_json::from_slice(&arguments.stdout.bytes)?;
        assert_eq!(
            arguments,
            vec![
                rig.installed_app
                    .join(MENU_EXECUTABLE)
                    .to_str()
                    .ok_or("helper path")?
            ]
        );
    }
    // With no refreshed app, install still removes a leftover bundle from a kept
    // app that already runs the helper: its agent no longer points into it.
    rig.set_env("PROVENANT_TEST_MISSING_APPS", "1");
    fs::create_dir_all(&stale)?;
    let (_, older_value) = rig.upgrade(&[])?;
    assert_eq!(
        older_value["data"]["hosts"][0]["success"], true,
        "{older_value}"
    );
    assert!(!stale.exists());
    Ok(())
}

#[test]
fn upgrade_without_a_refreshed_app_keeps_the_login_item_when_the_app_has_no_helper() -> Result {
    let mut rig = UpgradeRig::new()?;
    // No new app asset and an app that predates Contents/MacOS: its LaunchAgent
    // may still point into the nested bundle, so that bundle must stay launchable.
    rig.set_env("PROVENANT_TEST_MISSING_APPS", "1");
    rig.set_env("PROVENANT_TEST_MENU_LOGIN_ITEM", "1");
    let stale = rig.installed_app.join(STALE_LOGIN_ITEM);
    fs::create_dir_all(&stale)?;
    let (_, value) = rig.upgrade(&[])?;
    assert_eq!(value["data"]["hosts"][0]["host"], "local", "{value}");
    assert_eq!(value["data"]["hosts"][0]["success"], true, "{value}");
    assert!(stale.exists());
    assert!(!rig.installed_app.join(MENU_EXECUTABLE).exists());
    // Neither the bundle nor its launchd registration may be touched.
    assert!(!rig.launch_log.exists());
    Ok(())
}

#[test]
fn check_install_warns_on_a_leftover_menu_login_item() -> Result {
    let executable = std::env::current_exe()?;
    let rig = TestRig::in_directory(executable.parent().ok_or("test executable parent")?)?;
    let stage = staged(&rig)?;
    let installed = rig.command(&[
        "install",
        "--source",
        stage.to_str().ok_or("stage")?,
        "--harness",
        "codex",
        "--json",
    ])?;
    assert_eq!(code(&installed), 0, "{installed:?}");
    let stale = rig
        .home
        .join("Applications/Provenant Console.app")
        .join(STALE_LOGIN_ITEM);
    fs::create_dir_all(&stale)?;
    let (status, checked) = run_json(&rig, &["check", "install"])?;
    assert_eq!(status, 0, "{checked}");
    // Spec: docs/specs/cli.md#warnings-are-typed-values
    let warnings = checked["warnings"].as_array().ok_or("envelope warnings")?;
    assert!(
        warnings.iter().any(|warning| warning["message"]
            .as_str()
            .is_some_and(|text| text.contains("login item"))),
        "{warnings:?}"
    );
    Ok(())
}

#[test]
fn installer_warns_about_default_bundle_for_custom_apps_dir_with_trailing_slash() -> Result {
    let mut rig = TestRig::new()?;
    let stage = staged(&rig)?;
    let stale = rig.home.join("Applications/Provenant Console.app");
    fs::create_dir_all(&stale)?;
    let custom = rig.root.join("custom-apps");
    fs::create_dir_all(&custom)?;
    rig.env.push((
        "PROVENANT_APPS_DIR".into(),
        format!("{}/", custom.display()).into(),
    ));
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
    let result = rig.execute_os(
        Path::new("/bin/sh"),
        &[
            script.into_os_string(),
            "--source".into(),
            stage.into_os_string(),
            "--yes".into(),
        ],
        None,
    )?;
    let output = String::from_utf8_lossy(&result.stderr.bytes);
    assert!(output.contains("a Provenant app remains at"), "{output}");
    assert!(
        output.contains("PROVENANT_APPS_DIR installs to"),
        "{output}"
    );
    Ok(())
}

#[test]
fn source_upgrade_builds_tracked_files_on_each_host() -> Result {
    let mut rig = TestRig::new()?;
    let peer = TestRig::new()?;
    let first = staged(&rig)?;
    let second = staged_named(&rig, "next-release", b"source upgrade")?;
    for host in [&rig, &peer] {
        let installed = host.command(&[
            "install",
            "--source",
            first.to_str().ok_or("stage")?,
            "--harness",
            "codex",
            "--json",
        ])?;
        assert_eq!(code(&installed), 0);
    }
    let source = rig.root.join("source");
    fs::create_dir_all(source.join("tools/front-door"))?;
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh"),
        source.join("install.sh"),
    )?;
    fs::write(
        source.join("tools/front-door/rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.99.1\"\n",
    )?;
    for command in [vec!["init", "-q"], vec!["add", "."]] {
        let mut args = vec!["-C", source.to_str().ok_or("source")?];
        args.extend(command);
        let git = provenant_os::git::git_executable().ok_or("git")?;
        let result = rig.execute(&git, &args, None)?;
        assert_eq!(
            code(&result),
            0,
            "{}",
            String::from_utf8_lossy(&result.stderr.bytes)
        );
    }
    fs::write(source.join("untracked-canary"), "do not transfer")?;
    let fake_bin = rig.root.join("fake-bin");
    fs::create_dir(&fake_bin)?;
    let archive = rig.root.join("sent-source.tar.gz");
    std::os::unix::fs::symlink(
        provenant_os::git::git_executable().ok_or("git")?,
        fake_bin.join("git"),
    )?;
    for (name, content) in [
        ("rustup", "#!/bin/sh\nexit 0\n".to_owned()),
        (
            "cargo",
            format!(
                "#!/bin/sh\n[ \"$1\" = run ] || exit 0\nwhile [ \"$1\" != --out ]; do shift; done\ncp -Rp '{}' \"$2\"\n",
                second.display()
            ),
        ),
        (
            "ssh",
            format!(
                r#"#!/bin/sh
for last do :; done
cat > '{}'
exec env HOME='{}' PROVENANT_STATE_DIR='{}' CODEX_HOME='{}' CLAUDE_CONFIG_DIR='{}' /bin/sh -c "$last" < '{}'
"#,
                archive.display(),
                peer.home.display(),
                peer.state.display(),
                peer.root.join("codex").display(),
                peer.root.join("claude").display(),
                archive.display()
            ),
        ),
    ] {
        let file = fake_bin.join(name);
        fs::write(&file, content)?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o755))?;
    }
    fs::write(
        rig.state.join("config.toml"),
        format!(
            "schema_version=1\n[domains.fabric]\nssh_executable={:?}\n[domains.fabric.peers.worker]\nhost='{}'\ndestination='worker.example'\n",
            fake_bin.join("ssh").to_str().ok_or("ssh")?,
            provenant_core::HostId::from_bytes([1; 16])
        ),
    )?;
    for (key, value) in &mut rig.env {
        if key == "PATH" {
            *value = format!("{}:/usr/bin:/bin", fake_bin.display()).into();
        }
    }
    let upgraded = rig.command(&[
        "upgrade",
        "--from-source",
        source.to_str().ok_or("source")?,
        "--json",
    ])?;
    let value: serde_json::Value = serde_json::from_slice(&upgraded.stdout.bytes)?;
    assert_eq!(code(&upgraded), 0, "{value}");
    assert_eq!(value["data"]["hosts"][0]["success"], true);
    assert_eq!(value["data"]["hosts"][1]["success"], true);
    let listing = rig.execute_os(
        Path::new("/usr/bin/tar"),
        &["-tzf".into(), archive.into()],
        None,
    )?;
    let listing = String::from_utf8(listing.stdout.bytes)?;
    assert!(listing.contains("install.sh"));
    assert!(!listing.contains("untracked-canary"));
    for host in [&rig, &peer] {
        let receipt: provenant_records::InstallReceipt = provenant_records::decode(
            fs::read(host.state.join("install/receipt.json"))?.as_slice(),
            provenant_records::Limits::CONFIG,
        )?;
        assert_eq!(
            receipt.source_digest,
            Release::read(&second, env!("PROVENANT_TARGET_TRIPLE"))?
                .manifest()
                .source_digest
        );
        assert_eq!(receipt.harnesses, vec![provenant_records::Harness::Codex]);
    }
    Ok(())
}

#[test]
#[allow(clippy::print_stderr)]
fn install_compacts_routine_output_and_keeps_json_actions_once() -> Result {
    let executable = std::env::current_exe()?;
    let rig = TestRig::in_directory(executable.parent().ok_or("test executable parent")?)?;
    let stage = staged(&rig)?;
    let preview = rig.execute_os(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &args(&stage, true),
        None,
    )?;
    assert_eq!(code(&preview), 0);
    let mut human_args = args(&stage, true);
    human_args.retain(|arg| arg != "--json");
    let human = rig.execute_os(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &human_args,
        None,
    )?;
    assert_eq!(code(&human), 0);
    let applied = rig.execute_os(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &args(&stage, false),
        None,
    )?;
    assert_eq!(
        code(&applied),
        0,
        "{}",
        String::from_utf8_lossy(&applied.stderr.bytes)
    );
    let report: serde_json::Value = serde_json::from_slice(&applied.stdout.bytes)?;
    let text = String::from_utf8(human.stdout.bytes.clone())?;
    assert!(
        human.stdout.bytes.len() < preview.stdout.bytes.len(),
        "{text}"
    );
    for line in text.lines() {
        assert!(!line.trim_start().starts_with("action:"), "{line}");
    }
    assert!(
        report["data"]["outcome"]["actions"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    );
    assert!(report["data"].get("completed").is_none());
    assert!(report["data"].get("remaining").is_none());
    assert!(report["data"].get("disk_guard_agent").is_none());
    Ok(())
}

#[test]
fn invalid_install_home_names_the_repair() -> Result {
    let mut rig = TestRig::new()?;
    let stage = staged(&rig)?;
    let file = rig.root.join("home-file");
    fs::write(&file, "not a directory")?;
    for invalid in [
        PathBuf::from("relative-home"),
        rig.root.join("missing-home"),
        file,
    ] {
        for (key, value) in &mut rig.env {
            if key == "HOME" {
                *value = invalid.clone().into_os_string();
            }
        }
        let output = rig.execute_os(
            Path::new(env!("CARGO_BIN_EXE_provenant")),
            &args(&stage, true),
            None,
        )?;
        let value: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
        assert_eq!(value["status"], "invalid", "{value}");
        assert_eq!(value["error"]["code"], "HOME", "{value}");
        assert!(
            value["next"][0]["why"]
                .as_str()
                .is_some_and(|why| !why.is_empty())
        );
    }
    Ok(())
}

fn run_json(rig: &TestRig, args: &[&str]) -> Result<(i64, serde_json::Value)> {
    let mut arguments = args.to_vec();
    arguments.push("--json");
    let output = rig.command(&arguments)?;
    let value = serde_json::from_slice(&output.stdout.bytes).map_err(|error| {
        format!(
            "{args:?}: {error}: {} {}",
            String::from_utf8_lossy(&output.stdout.bytes),
            String::from_utf8_lossy(&output.stderr.bytes)
        )
    })?;
    Ok((code(&output), value))
}

/// The managed hooks of a Claude settings file, ignoring everything user-owned.
fn managed_hooks(settings: &Path) -> Result<serde_json::Value> {
    let document: serde_json::Value = serde_json::from_slice(&fs::read(settings)?)?;
    Ok(document["hooks"].clone())
}

/// A fixture `claude` whose sign-in status names its config directory.
fn fake_claude(rig: &mut TestRig) -> Result {
    let bin = rig.root.join("claude-bin");
    fs::create_dir_all(&bin)?;
    let claude = bin.join("claude");
    fs::write(
        &claude,
        "#!/bin/sh\nprintf '{\"loggedIn\":true,\"email\":\"%s@example.test\"}\\n' \"${CLAUDE_CONFIG_DIR##*/}\"\n",
    )?;
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o700))?;
    rig.env.retain(|(key, _)| key != "PATH");
    rig.env.push((
        "PATH".into(),
        format!("{}:/usr/bin:/bin", bin.display()).into(),
    ));
    Ok(())
}

#[test]
fn install_and_upgrade_leave_every_registered_account_identical() -> Result {
    let executable = std::env::current_exe()?;
    let rig = TestRig::in_directory(executable.parent().ok_or("test executable parent")?)?;
    let first = staged(&rig)?;
    let second = staged_named(&rig, "new-release", b"new release")?;
    let claude = [
        rig.root.join("claude"),
        rig.home.join(".claude-work"),
        rig.home.join(".claude-pro"),
    ];
    let codex = [rig.root.join("codex"), rig.home.join(".codex-alt")];
    for directory in claude.iter().chain(&codex).skip(1) {
        fs::create_dir_all(directory)?;
    }
    support::register_account(&rig, "claude", "work", "work-key", &claude[1])?;
    support::register_account(&rig, "claude", "pro", "pro-key", &claude[2])?;
    support::register_account(&rig, "codex", "alt", "alt-key", &codex[1])?;
    // User-owned content and credentials sit beside the managed entries.
    fs::write(
        claude[2].join("settings.json"),
        "{\n  \"model\": \"opus\",\n  \"env\": {\"KEPT\": \"1\"}\n}\n",
    )?;
    fs::write(claude[1].join(".credentials.json"), b"fixture credential")?;

    let installed = rig.command(&[
        "install",
        "--source",
        first.to_str().ok_or("first")?,
        "--harness",
        "claude",
        "--harness",
        "codex",
        "--hooks",
        "on",
        "--json",
    ])?;
    assert_eq!(code(&installed), 0, "{installed:?}");
    let identical = |release: &Path| -> Result {
        let reference = managed_hooks(&claude[0].join("settings.json"))?;
        assert!(reference["PreCompact"].is_array(), "{reference}");
        for directory in &claude {
            let link = fs::read_link(directory.join("skills/example"))?;
            assert!(link.starts_with(release), "{directory:?}: {link:?}");
            assert_eq!(managed_hooks(&directory.join("settings.json"))?, reference);
        }
        for directory in &codex {
            assert!(fs::read_link(directory.join("skills/example"))?.starts_with(release));
        }
        Ok(())
    };
    let release_of = |stage: &Path| -> Result<PathBuf> {
        let digest = Release::read(stage, env!("PROVENANT_TARGET_TRIPLE"))?
            .manifest()
            .source_digest;
        Ok(provenant_config::release_root(&rig.state, digest))
    };
    identical(&release_of(&first)?)?;
    let (status, checked) = run_json(&rig, &["check", "install"])?;
    assert_eq!(status, 0, "{checked}");

    // Without flags, an upgrade reuses the receipt and still reaches every account.
    let upgraded = rig.command(&[
        "install",
        "--source",
        second.to_str().ok_or("second")?,
        "--json",
    ])?;
    assert_eq!(code(&upgraded), 0, "{upgraded:?}");
    identical(&release_of(&second)?)?;
    let (status, checked) = run_json(&rig, &["check", "install"])?;
    assert_eq!(status, 0, "{checked}");

    let kept: serde_json::Value =
        serde_json::from_slice(&fs::read(claude[2].join("settings.json"))?)?;
    assert_eq!(kept["model"], "opus");
    assert_eq!(kept["env"]["KEPT"], "1");
    assert_eq!(
        fs::read(claude[1].join(".credentials.json"))?,
        b"fixture credential"
    );
    rig.assert_v1_root_untouched()
}

#[test]
fn check_install_reports_drift_per_account_and_accounts_sync_repairs_it() -> Result {
    let executable = std::env::current_exe()?;
    let rig = TestRig::in_directory(executable.parent().ok_or("test executable parent")?)?;
    let stage = staged(&rig)?;
    let work = rig.home.join(".claude-work");
    let pro = rig.home.join(".claude-pro");
    for directory in [&work, &pro] {
        fs::create_dir_all(directory)?;
    }
    support::register_account(&rig, "claude", "work", "work-key", &work)?;
    support::register_account(&rig, "claude", "pro", "pro-key", &pro)?;
    let installed = rig.command(&[
        "install",
        "--source",
        stage.to_str().ok_or("stage")?,
        "--harness",
        "claude",
        "--hooks",
        "on",
        "--json",
    ])?;
    assert_eq!(code(&installed), 0, "{installed:?}");
    let (status, listed) = run_json(&rig, &["accounts", "list"])?;
    assert_eq!(status, 0, "{listed}");
    assert!(
        listed["data"]["sync"]
            .as_array()
            .ok_or("sync")?
            .iter()
            .all(|account| account["state"] == "synced"),
        "{listed}"
    );

    // One account loses a skill link; the other loses its managed hooks.
    fs::remove_file(work.join("skills/example"))?;
    let settings = pro.join("settings.json");
    let hooks = managed_hooks(&settings)?;
    fs::write(&settings, "{\"model\": \"opus\"}\n")?;
    let (status, checked) = run_json(&rig, &["check", "install"])?;
    assert_ne!(status, 0, "{checked}");
    let messages: Vec<_> = checked["data"]["findings"]
        .as_array()
        .ok_or("findings")?
        .iter()
        .filter_map(|finding| finding["message"].as_str())
        .collect();
    assert!(
        messages.iter().any(|m| m.contains("account work (claude)")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("account pro (claude)")),
        "{messages:?}"
    );
    let (_, listed) = run_json(&rig, &["accounts", "list"])?;
    let states: Vec<_> = listed["data"]["sync"]
        .as_array()
        .ok_or("sync")?
        .iter()
        .map(|account| {
            (
                account["label"].as_str().unwrap_or(""),
                account["state"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert!(states.contains(&("work", "drift")), "{states:?}");
    assert!(states.contains(&("pro", "drift")), "{states:?}");

    let (status, doctor) = run_json(&rig, &["hosts", "doctor"])?;
    assert_eq!(status, 0, "{doctor}");
    let managed: Vec<_> = doctor["data"]["managed"]
        .as_array()
        .ok_or("managed")?
        .iter()
        .map(|row| {
            (
                row["label"].as_str().unwrap_or(""),
                row["state"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert!(managed.contains(&("work", "drift")), "{managed:?}");
    assert!(managed.contains(&("pro", "drift")), "{managed:?}");

    let (status, preview) = run_json(&rig, &["accounts", "sync", "--dry-run"])?;
    assert_eq!(status, 0, "{preview}");
    assert!(fs::symlink_metadata(work.join("skills/example")).is_err());

    let (status, synced) = run_json(&rig, &["accounts", "sync"])?;
    assert_eq!(status, 0, "{synced}");
    assert!(fs::symlink_metadata(work.join("skills/example")).is_ok());
    // Removing every managed hook is the account's own choice and sticks.
    assert!(hooks["PreCompact"].is_array());
    assert!(managed_hooks(&settings)?.is_null());
    let repaired: serde_json::Value = serde_json::from_slice(&fs::read(&settings)?)?;
    assert_eq!(repaired["model"], "opus");
    let (status, checked) = run_json(&rig, &["check", "install"])?;
    assert_eq!(status, 0, "{checked}");
    let (_, listed) = run_json(&rig, &["accounts", "list"])?;
    assert!(
        listed["data"]["sync"]
            .as_array()
            .ok_or("sync")?
            .iter()
            .all(|account| account["state"] == "synced"),
        "{listed}"
    );
    let (_, doctor) = run_json(&rig, &["hosts", "doctor"])?;
    assert!(
        doctor["data"]["managed"]
            .as_array()
            .ok_or("managed")?
            .iter()
            .all(|row| row["state"] == "synced"),
        "{doctor}"
    );
    Ok(())
}

#[test]
fn accounts_sync_without_an_install_names_the_missing_receipt() -> Result {
    let rig = TestRig::new()?;
    let (status, value) = run_json(&rig, &["accounts", "sync"])?;
    assert_ne!(status, 0);
    assert_eq!(value["status"], "invalid", "{value}");
    assert_eq!(value["error"]["code"], "SYNC_RECEIPT", "{value}");
    Ok(())
}

#[test]
fn registering_an_account_installs_managed_content_when_an_install_exists() -> Result {
    let executable = std::env::current_exe()?;
    let mut rig = TestRig::in_directory(executable.parent().ok_or("test executable parent")?)?;
    fake_claude(&mut rig)?;
    let stage = staged(&rig)?;
    let early = rig.home.join(".claude-early");
    let late = rig.home.join(".claude-late");
    for directory in [&early, &late] {
        fs::create_dir_all(directory)?;
    }
    let register = |label: &str, directory: &Path| -> Result<serde_json::Value> {
        let (status, value) = run_json(
            &rig,
            &[
                "accounts",
                "register",
                label,
                "--adapter",
                "claude",
                "--directory",
                directory.to_str().ok_or("directory")?,
            ],
        )?;
        assert_eq!(status, 0, "{value}");
        Ok(value)
    };
    // Nothing is installed yet, so registration only records the account.
    let value = register("early", &early)?;
    assert_eq!(
        value["data"]["sync"]["skipped"], "no install receipt",
        "{value}"
    );
    assert!(!early.join("skills").exists());

    let installed = rig.command(&[
        "install",
        "--source",
        stage.to_str().ok_or("stage")?,
        "--harness",
        "claude",
        "--hooks",
        "on",
        "--json",
    ])?;
    assert_eq!(code(&installed), 0, "{installed:?}");
    assert!(fs::symlink_metadata(early.join("skills/example")).is_ok());

    let value = register("late", &late)?;
    assert!(
        value["data"]["sync"]["changes"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "{value}"
    );
    assert!(fs::symlink_metadata(late.join("skills/example")).is_ok());
    assert_eq!(
        managed_hooks(&late.join("settings.json"))?,
        managed_hooks(&rig.root.join("claude/settings.json"))?
    );
    let (status, checked) = run_json(&rig, &["check", "install"])?;
    assert_eq!(status, 0, "{checked}");
    Ok(())
}

fn write_accounts_section(rig: &TestRig, edit: impl FnOnce(&mut toml_edit::Table)) -> Result {
    let config = rig.state.join("config.toml");
    let mut doc: toml_edit::DocumentMut = fs::read_to_string(&config)?.parse()?;
    let accounts = doc["domains"]["accounts"]
        .as_table_mut()
        .ok_or("accounts")?;
    edit(accounts);
    fs::write(config, doc.to_string())?;
    Ok(())
}

fn finding_details(value: &serde_json::Value, rule: &str) -> Vec<String> {
    value["data"]["outcome"]["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|finding| finding["rule"] == rule)
        .filter_map(|finding| finding["detail"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn shared_settings_sync_conflict_adopt_force_and_refusal() -> Result {
    let executable = std::env::current_exe()?;
    let rig = TestRig::in_directory(executable.parent().ok_or("test executable parent")?)?;
    let stage = staged(&rig)?;
    let work = rig.home.join(".claude-work");
    let pro = rig.home.join(".claude-pro");
    for directory in [&work, &pro] {
        fs::create_dir_all(directory)?;
    }
    support::register_account(&rig, "claude", "work", "work-key", &work)?;
    support::register_account(&rig, "claude", "pro", "pro-key", &pro)?;
    let source = rig.root.join("source-settings.json");
    let write_source = |style: &str| -> Result {
        fs::write(
            &source,
            format!(
                "{{\"outputStyle\": \"{style}\", \"permissions\": {{\"allow\": [\"Bash(ls)\"]}}, \"model\": \"opus\"}}\n"
            ),
        )?;
        Ok(())
    };
    write_source("terse")?;
    write_accounts_section(&rig, |accounts| {
        let mut shared = toml_edit::Table::new();
        shared["source"] = toml_edit::value(source.to_str().unwrap_or_default());
        accounts["shared_settings"] = toml_edit::Item::Table(shared);
    })?;
    fs::write(
        pro.join(".claude.json"),
        "{\"oauthAccount\": {\"emailAddress\": \"x@example.test\"}}\n",
    )?;
    let identity_before = fs::read(pro.join(".claude.json"))?;
    let installed = rig.command(&[
        "install",
        "--source",
        stage.to_str().ok_or("stage")?,
        "--harness",
        "claude",
        "--json",
    ])?;
    assert_eq!(code(&installed), 0, "{installed:?}");
    let style = |directory: &Path| -> Result<serde_json::Value> {
        Ok(serde_json::from_slice::<serde_json::Value>(&fs::read(
            directory.join("settings.json"),
        )?)?)
    };
    for directory in [&work, &pro] {
        let settings = style(directory)?;
        assert_eq!(settings["outputStyle"], "terse");
        assert_eq!(settings["permissions"]["allow"][0], "Bash(ls)");
        assert!(
            settings.get("model").is_none(),
            "unlisted keys are not synced"
        );
    }
    // Identity fields are never synced: `.claude.json` is left as it was.
    assert_eq!(fs::read(pro.join(".claude.json"))?, identity_before);
    let (status, checked) = run_json(&rig, &["check", "install"])?;
    assert_eq!(status, 0, "{checked}");

    // A local edit survives a source change and is reported by account and key.
    let edited = fs::read_to_string(pro.join("settings.json"))?.replace("terse", "mine");
    fs::write(pro.join("settings.json"), edited)?;
    write_source("formal")?;
    let (status, checked) = run_json(&rig, &["check", "install"])?;
    assert_ne!(status, 0, "{checked}");
    assert!(
        checked.to_string().contains("account pro key outputStyle"),
        "{checked}"
    );
    let (status, synced) = run_json(&rig, &["accounts", "sync"])?;
    assert_eq!(status, 0, "{synced}");
    assert_eq!(
        finding_details(&synced, "settings_conflict"),
        ["account pro key outputStyle"]
    );
    assert_eq!(style(&pro)?["outputStyle"], "mine");
    assert_eq!(style(&work)?["outputStyle"], "formal");

    // Adopting pulls the account's value into the source and the other accounts.
    let (status, adopted) = run_json(&rig, &["accounts", "sync", "--adopt", "pro"])?;
    assert_eq!(status, 0, "{adopted}");
    assert!(fs::read_to_string(&source)?.contains("\"outputStyle\": \"mine\""));
    assert_eq!(style(&work)?["outputStyle"], "mine");
    assert!(finding_details(&adopted, "settings_conflict").is_empty());

    // Forcing overwrites the edit with the source's value.
    let edited = fs::read_to_string(pro.join("settings.json"))?.replace("mine", "again");
    fs::write(pro.join("settings.json"), edited)?;
    write_source("final")?;
    let (status, forced) = run_json(&rig, &["accounts", "sync", "--force-settings"])?;
    assert_eq!(status, 0, "{forced}");
    assert_eq!(style(&pro)?["outputStyle"], "final");
    assert_eq!(style(&work)?["outputStyle"], "final");
    let (status, checked) = run_json(&rig, &["check", "install"])?;
    assert_eq!(status, 0, "{checked}");

    // Identity keys are refused, and a configuration defect never blocks removal.
    write_accounts_section(&rig, |accounts| {
        let mut keys = toml_edit::Array::new();
        keys.push("outputStyle");
        keys.push("apiKeyHelper");
        accounts["shared_settings"]["keys"] = toml_edit::value(keys);
    })?;
    let (status, refused) = run_json(&rig, &["accounts", "sync"])?;
    assert_ne!(status, 0, "{refused}");
    assert_eq!(
        refused["error"]["code"],
        provenant_config::shared_settings::NEVER_SYNCED_CODE
    );
    for command in [&["accounts", "list"][..], &["route", "list"][..]] {
        let (status, refused) = run_json(&rig, command)?;
        assert_ne!(status, 0, "{command:?}: {refused}");
        assert_eq!(
            refused["error"]["code"],
            provenant_config::shared_settings::NEVER_SYNCED_CODE,
            "{command:?}: {refused}"
        );
    }
    write_accounts_section(&rig, |accounts| {
        let mut keys = toml_edit::Array::new();
        keys.push("env");
        accounts["shared_settings"]["keys"] = toml_edit::value(keys);
    })?;
    fs::write(
        &source,
        r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"TOKEN_SENTINEL"}}"#,
    )?;
    let (status, refused) = run_json(&rig, &["accounts", "sync"])?;
    assert_ne!(status, 0, "{refused}");
    assert_eq!(
        refused["error"]["code"],
        provenant_config::shared_settings::NEVER_SYNCED_CODE
    );
    assert!(!refused.to_string().contains("TOKEN_SENTINEL"));
    write_accounts_section(&rig, |accounts| {
        let mut keys = toml_edit::Array::new();
        keys.push("apiKeyHelper");
        accounts["shared_settings"]["keys"] = toml_edit::value(keys);
    })?;
    let (status, removed) = run_json(&rig, &["uninstall", "--harness", "claude"])?;
    assert_eq!(status, 0, "{removed}");
    assert_eq!(removed["status"], "ok");
    // Removal succeeds despite invalid sync configuration and selects the
    // matching recorded target via CLAUDE_CONFIG_DIR.
    assert!(fs::symlink_metadata(rig.root.join("claude/skills/example")).is_err());
    Ok(())
}

#[test]
fn an_unregistered_account_is_orphaned_not_synced_and_prune_removes_it() -> Result {
    let executable = std::env::current_exe()?;
    let rig = TestRig::in_directory(executable.parent().ok_or("test executable parent")?)?;
    let stage = staged(&rig)?;
    let work = rig.home.join(".claude-work");
    let pro = rig.home.join(".claude-pro");
    for directory in [&work, &pro] {
        fs::create_dir_all(directory)?;
    }
    support::register_account(&rig, "claude", "work", "work-key", &work)?;
    support::register_account(&rig, "claude", "pro", "pro-key", &pro)?;
    let installed = rig.command(&[
        "install",
        "--source",
        stage.to_str().ok_or("stage")?,
        "--harness",
        "claude",
        "--hooks",
        "on",
        "--json",
    ])?;
    assert_eq!(code(&installed), 0, "{installed:?}");
    write_accounts_section(&rig, |accounts| {
        if let Some(entries) = accounts["entries"].as_table_mut() {
            entries.remove("claude-pro");
        }
    })?;
    fs::remove_file(pro.join("skills/example"))?;
    let (status, synced) = run_json(&rig, &["accounts", "sync"])?;
    assert_eq!(status, 0, "{synced}");
    assert!(has_finding(&synced, "orphaned_account"), "{synced}");
    assert!(
        fs::symlink_metadata(pro.join("skills/example")).is_err(),
        "an orphan is reported, not synced"
    );
    let pruned = rig.command(&["accounts", "sync", "--prune-orphans", "--json"])?;
    assert_eq!(code(&pruned), 0, "{pruned:?}");
    let pruned: serde_json::Value = serde_json::from_slice(&pruned.stdout.bytes)?;
    assert_eq!(pruned["status"], "ok");
    assert!(managed_hooks(&pro.join("settings.json"))?.is_null());
    assert!(fs::symlink_metadata(work.join("skills/example")).is_ok());
    assert!(!managed_hooks(&work.join("settings.json"))?.is_null());
    Ok(())
}

fn has_finding(value: &serde_json::Value, rule: &str) -> bool {
    value["data"]["outcome"]["findings"]
        .as_array()
        .is_some_and(|findings| findings.iter().any(|finding| finding["rule"] == rule))
}

fn snapshot(root: &Path) -> Result<std::collections::BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.file_name().is_some_and(|name| name != "usage.jsonl") {
                // usage.jsonl is the per-command telemetry every verb appends to.
                files.insert(path.clone(), fs::read(&path)?);
            }
        }
    }
    Ok(files)
}

#[test]
fn first_install_at_a_fresh_root_copies_only_1x_configuration() -> Result {
    let mut rig = TestRig::new()?;
    rig.state = rig.home.join(provenant_core::DEFAULT_STATE_SUFFIX);
    rig.env.retain(|(key, _)| key != "PROVENANT_STATE_DIR");
    let legacy = rig.home.join(provenant_core::LEGACY_V1_STATE_SUFFIX);
    fs::create_dir_all(legacy.join("runs/run-from-1x"))?;
    fs::write(
        legacy.join("config.toml"),
        "schema_version=1\n[gc]\nfree_floor='1B'\n",
    )?;
    fs::write(legacy.join("host-id"), [b'a'; 32])?;
    fs::set_permissions(legacy.join("host-id"), fs::Permissions::from_mode(0o600))?;
    fs::write(legacy.join("run.sqlite3"), b"1.x run state")?;
    fs::write(legacy.join("runs/run-from-1x/result.md"), b"1.x result")?;
    let before = snapshot(&legacy)?;
    let stage = staged(&rig)?;
    let binary = Path::new(env!("CARGO_BIN_EXE_provenant"));
    let install = |dry| -> Result<serde_json::Value> {
        let output = rig.execute_os(binary, &args(&stage, dry), None)?;
        assert_eq!(code(&output), 0, "{output:?}");
        Ok(serde_json::from_slice(&output.stdout.bytes)?)
    };

    // A dry run names the copy and writes nothing.
    let preview = install(true)?;
    assert_eq!(preview["data"]["state_copy"]["copied"], false);
    assert!(!rig.state.exists());

    let installed = install(false)?;
    let copy = &installed["data"]["state_copy"];
    assert_eq!(copy["copied"], true);
    assert_eq!(copy["from"], legacy.to_str().ok_or("legacy path")?);
    assert_eq!(copy["to"], rig.state.to_str().ok_or("state path")?);
    assert_eq!(
        fs::read(rig.state.join("host-id"))?,
        fs::read(legacy.join("host-id"))?
    );
    assert!(rig.state.join("config.toml").is_file());
    // Run state never crosses, and the 1.x root is byte-identical.
    assert!(!rig.state.join("runs/run-from-1x").exists());
    assert_ne!(
        fs::read(rig.state.join("run.sqlite3")).ok().as_deref(),
        Some(&b"1.x run state"[..])
    );
    assert_eq!(snapshot(&legacy)?, before);

    // An existing root is left alone: a later install copies nothing.
    let edited = "schema_version=1\n[gc]\nfree_floor='2B'\n";
    fs::write(rig.state.join("config.toml"), edited)?;
    let again = install(false)?;
    assert!(again["data"]["state_copy"].is_null());
    assert_eq!(fs::read_to_string(rig.state.join("config.toml"))?, edited);
    assert_eq!(snapshot(&legacy)?, before);
    Ok(())
}

#[test]
fn failed_first_install_verification_leaves_v2_unpublished() -> Result {
    let mut rig = TestRig::new()?;
    rig.state = rig.home.join(provenant_core::DEFAULT_STATE_SUFFIX);
    rig.env.retain(|(key, _)| key != "PROVENANT_STATE_DIR");
    let legacy = rig.home.join(provenant_core::LEGACY_V1_STATE_SUFFIX);
    fs::create_dir_all(&legacy)?;
    fs::write(legacy.join("config.toml"), "schema_version=1\n")?;
    let before = snapshot(&legacy)?;
    let bad_binary = rig.root.join("fails-smoke");
    fs::write(&bad_binary, b"#!/bin/sh\nexit 23\n")?;
    fs::set_permissions(&bad_binary, fs::Permissions::from_mode(0o755))?;
    // Package a coherent inventory whose executable then fails the real smoke
    // check. This exercises install's staged verification, not corrupt bytes.
    let stage = staged_binary(
        &rig,
        "fails-verification",
        b"bad smoke",
        Some(&bad_binary),
        env!("CARGO_PKG_VERSION"),
    )?;
    let output = rig.execute_os(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &args(&stage, false),
        None,
    )?;
    assert_ne!(code(&output), 0, "{output:?}");
    assert!(!rig.state.exists());
    assert_eq!(snapshot(&legacy)?, before);
    Ok(())
}

#[test]
fn candidate_reentry_keeps_install_preflight_before_publication() -> Result {
    if provenant_os::fs::effective_uid() == 0 {
        return Ok(());
    }
    let rig = TestRig::new()?;
    let stage = staged(&rig)?;
    fs::File::create(rig.state.join("run.sqlite3"))?;
    provenant_run::lease_migrate::migrate_database(&rig.state)?;
    let marker = rig.root.join("provenant-fixture-candidate-exec");
    assert!(!marker.exists());

    fs::set_permissions(&rig.state, fs::Permissions::from_mode(0o500))?;
    let result = rig.execute_os(
        Path::new(env!("CARGO_BIN_EXE_provenant")),
        &args(&stage, false),
        None,
    );
    fs::set_permissions(&rig.state, fs::Permissions::from_mode(0o700))?;
    let output = result?;

    let report: serde_json::Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_ne!(code(&output), 0, "{report}");
    assert_eq!(report["error"]["code"], "UPGRADE_MIGRATION_FAILED");
    assert!(marker.is_file(), "candidate was not executed after smoke");
    assert!(!rig.home.join(".local/bin/provenant").exists());
    assert!(!rig.state.join("install/receipt.json").exists());
    let db = provenant_sqlite::open_connection(&rig.state.join("run.sqlite3"), true)?;
    assert_eq!(
        provenant_sqlite::stored_version(&db)?,
        provenant_run::RUN_STORE_SCHEMA_VERSION
    );
    Ok(())
}
