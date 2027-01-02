use super::*;

fn stranded_worktree_path(value: &Value) -> Result<PathBuf> {
    let wire = &value["data"]["path"];
    let root = wire["root"].as_str().ok_or("worktree path root")?;
    let relative = wire["relative"]["path"]
        .as_str()
        .ok_or("worktree relative path")?;
    Ok(Path::new(root).join(relative))
}

/// Spec: docs/specs/disk.md#dispatch-and-new-build-pressure
/// A natural checkpoint starts a bounded sweep only below the floor. The
/// free-space reading is injected, so this never depends on the host's disk.
pub(super) fn gc_floor_checkpoint_fires_below_floor_only() -> Result {
    let rig = repository()?;
    let workers = provenant_confinement::worktrees::SystemWorkerObserver;
    let checkpoint = |free: u64| {
        crate::gc_support::collect_below_floor(&rig.state, &rig.home, &workers, |_| Ok(free))
    };
    fs::write(
        rig.state.join("config.toml"),
        b"schema_version=1\n[gc]\nfree_floor='1B'\n",
    )?;
    assert!(
        !checkpoint(u64::MAX)?,
        "a healthy free-space reading must not sweep"
    );
    fs::write(
        rig.state.join("config.toml"),
        b"schema_version=1\n[gc]\nfree_floor='18446744073709551615B'\n",
    )?;
    assert!(checkpoint(0)?, "a below-floor reading must start a sweep");
    fs::write(
        rig.state.join("config.toml"),
        b"schema_version=1\n[gc]\nfree_floor='18446744073709551615B'\nschedule=false\n",
    )?;
    assert!(
        !checkpoint(0)?,
        "disabled scheduling must not start a sweep"
    );
    Ok(())
}

/// Spec: docs/specs/disk.md#floor-triggered-and-joined-sweeps
/// An explicit floor request joins a held sweep within the configured budget;
/// an expired join is a reported failure, never a successful empty collection.
pub(super) fn gc_free_floor_bounded_join_fails_when_sweep_is_held() -> Result {
    let rig = repository()?;
    fs::write(
        rig.state.join("config.toml"),
        b"schema_version=1\n[gc]\nsweep_budget='0'\nfree_floor='18446744073709551615B'\n",
    )?;
    let clock = provenant_os::clock::SystemClock::new();
    let crate::gc_sweep::Acquire::Held(_lease) =
        crate::gc_sweep::acquire(&rig.state, Duration::from_secs(30), &clock)?
    else {
        return Err("could not hold the sweep lease".into());
    };
    let output = command(
        &rig,
        &[
            "gc",
            "--apply",
            "--free-floor",
            "18446744073709551615B",
            "--json",
        ],
    )?;
    assert_ne!(
        code(&output),
        0,
        "a bounded join that expired must fail: {}",
        String::from_utf8_lossy(&output.stdout.bytes)
    );
    let value = json(&output)?;
    let message = value["error"]["message"]
        .as_str()
        .ok_or("gc failure message")?;
    assert!(message.contains("bounded wait"), "{message}");
    assert!(
        message.contains("this invocation collected nothing"),
        "{message}"
    );
    assert!(!message.contains("holder"), "{message}");
    Ok(())
}

/// Spec: docs/specs/disk.md#floor-triggered-and-joined-sweeps
/// Settlement runs its own collection before the floor checkpoint, and the
/// checkpoint starts a scheduled sweep with the injected below-floor reading.
/// The explicit home keeps that sweep inside the rig.
pub(super) fn gc_cleanup_below_floor_starts_a_sweep() -> Result {
    let fixture = crate::fabric::peer_tests::SettlementFixture::resumed()?;
    // Settlement sweeps from the state root it recorded; configure and
    // observe that root, not the rig's spelling of it.
    let state = fixture.settled.roots.state_root.clone();
    fs::write(
        state.join("config.toml"),
        b"schema_version=1\n[gc]\nfree_floor='18446744073709551615B'\n",
    )?;
    let request = serde_json::to_string(&(
        fixture.settled.clone(),
        None::<provenant_run::WriterDeliveryReceipt>,
    ))?;
    let before = fs::read_to_string(state.join("tick").join("gc-sweep-epoch"))
        .ok()
        .and_then(|epoch| epoch.trim().parse::<u64>().ok())
        .unwrap_or(0);
    // Drive the production entry point with the rig's installed environment;
    // no volume has u64::MAX bytes free, so the real measurement is below it.
    let cleanup = command(&fixture.rig, &["internal", "lane-cleanup", &request])?;
    assert_eq!(
        code(&cleanup),
        0,
        "{}",
        String::from_utf8_lossy(&cleanup.stderr.bytes)
    );
    assert!(
        !String::from_utf8_lossy(&cleanup.stderr.bytes).contains("did not complete"),
        "{}",
        String::from_utf8_lossy(&cleanup.stderr.bytes)
    );
    // A completed sweep clears its progress record; the sweep lease epoch is
    // the durable evidence that a sweep acquired the lease and ran.
    let epoch = fs::read_to_string(state.join("tick").join("gc-sweep-epoch"))?;
    assert!(
        epoch
            .trim()
            .parse::<u64>()
            .is_ok_and(|epoch| epoch > before),
        "sweep epoch did not advance past {before}: {epoch:?}"
    );
    Ok(())
}

pub(super) fn gc_keeps_and_names_stranded_work() -> Result {
    let rig = repository()?;
    let created = ok(
        &rig,
        &["worktree", "create", "fix/3650-stranded-work", "--json"],
    )?;
    let path = stranded_worktree_path(&created)?;
    let file = path.join("stranded.txt");
    fs::write(&file, "one\ntwo\nthree\n")?;
    let older = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(86_400))
        .ok_or("age arithmetic")?;
    fs::File::open(&file)?.set_modified(older)?;

    let report = ok(&rig, &["gc", "--apply", "--json"])?;
    assert!(path.is_dir(), "gc removed a stranded worktree");
    assert_eq!(fs::read_to_string(&file)?, "one\ntwo\nthree\n");
    let rows = report["data"]["stranded_work"]
        .as_array()
        .ok_or("gc has no stranded_work array")?;
    assert!(
        rows.iter().any(|row| {
            row["branch"] == "fix/3650-stranded-work"
                && row["issue"] == "#3650"
                && row["files"] == 1
                && row["lines"] == 3
                && row["age"] == "1d"
        }),
        "{report}"
    );

    let text_output = command(&rig, &["gc", "--apply"])?;
    assert_eq!(code(&text_output), 0);
    let text = String::from_utf8(text_output.stdout.bytes)?;
    assert!(text.contains("stranded work:"), "{text}");
    assert!(text.contains("#3650"), "{text}");
    assert!(text.contains("1 file, 3 lines, 1d old"), "{text}");
    Ok(())
}

fn mark_created_lane_as_managed(
    rig: &TestRig,
    roots: &provenant_core::Roots,
    path: &Path,
    branch: &str,
    base: provenant_core::GitOid,
    head: provenant_core::GitOid,
) -> Result {
    let clock = provenant_os::clock::SystemClock;
    let cancel = provenant_core::CancelToken::new();
    let created_at = clock.wall_now()?;
    let operation_id = format!("gc-fixture-{}", branch.replace('/', "-"))
        .parse::<provenant_core::OperationId>()?;
    provenant_confinement::worktrees::with_context(
        roots,
        &rig.home,
        &rig.project,
        &clock,
        &cancel,
        |context| {
            let tree = provenant_confinement::verify_worktree(context.repo, path)?;
            let reference = provenant_confinement::repo::GitRefName::branch(branch)
                .map_err(|_| provenant_confinement::worktrees::WorktreeError::InvalidRequest)?;
            let ledger = provenant_confinement::worktrees::RefLedger::for_context(context)?;
            let lineage = ledger.observe_local_branch(&reference, head, &clock, &cancel)?;
            if lineage.origin != provenant_records::custody::RefOrigin::Created {
                return Err(provenant_confinement::worktrees::WorktreeError::InvalidRequest);
            }
            let owner = provenant_confinement::worktrees::WorktreeOwner {
                attempt_id: None,
                operation_id: Some(operation_id),
                branch: branch.to_owned(),
                base: base.to_string(),
                host: provenant_core::HostId::from_bytes([1; 16]),
                created_at,
                origin: provenant_confinement::worktrees::WorktreeOrigin::Lane,
                label: None,
                reference: Some(lineage.ownership()),
            };
            provenant_confinement::worktrees::save_lane_owner_when_free(
                context, &tree, &owner, head, None, false, &cancel,
            )?;
            Ok(())
        },
    )?;
    Ok(())
}

fn commit_unlanded_lane(rig: &TestRig, path: &Path) -> Result<provenant_core::GitOid> {
    let file = path.join("gc-fixture-unlanded.txt");
    fs::write(&file, "unique unlanded lane work\n")?;
    let worktree = path.to_str().ok_or("worktree path")?;
    git(
        rig,
        &["-C", worktree, "add", "--", "gc-fixture-unlanded.txt"],
    )?;
    git(
        rig,
        &["-C", worktree, "commit", "-qm", "unlanded GC fixture"],
    )?;
    Ok(git(rig, &["-C", worktree, "rev-parse", "HEAD"])?.parse()?)
}

pub(super) fn gc_refuses_unbound_bare_projects() -> Result {
    for name in ["bare.git", ".git"] {
        let mut rig = repository()?;
        let container = rig.root.join("bare-container");
        fs::create_dir(&container)?;
        let bare = container.join(name);
        git(
            &rig,
            &[
                "clone",
                "--bare",
                "-q",
                rig.project.to_str().ok_or("path")?,
                bare.to_str().ok_or("path")?,
            ],
        )?;
        let linked = rig.root.join("bare-linked");
        git(
            &rig,
            &[
                "--git-dir",
                bare.to_str().ok_or("path")?,
                "worktree",
                "add",
                "-qb",
                "bare-linked",
                linked.to_str().ok_or("path")?,
            ],
        )?;
        let registration = git(
            &rig,
            &[
                "--git-dir",
                bare.to_str().ok_or("path")?,
                "worktree",
                "list",
                "--porcelain",
            ],
        )?;
        // The common configuration may get its bare identity from an
        // included file rather than from an entry in config itself.
        let included = rig.root.join("bare-include.conf");
        fs::write(&included, "[core]\n bare = true\n")?;
        git(
            &rig,
            &[
                "--git-dir",
                bare.to_str().ok_or("path")?,
                "config",
                "--unset",
                "core.bare",
            ],
        )?;
        rig.project = linked.clone();
        let missing = command(&rig, &["gc", "--apply", "--json"])?;
        assert_ne!(
            code(&missing),
            0,
            "unknown bare identity accepted as primary: {name}"
        );
        git(
            &rig,
            &[
                "--git-dir",
                bare.to_str().ok_or("path")?,
                "config",
                "--add",
                "include.path",
                included.to_str().ok_or("path")?,
            ],
        )?;
        let from_linked = command(&rig, &["gc", "--apply", "--json"])?;
        assert_ne!(
            code(&from_linked),
            0,
            "bare-backed linked checkout accepted as primary: {name}"
        );
        let value: Value = serde_json::from_slice(&from_linked.stdout.bytes)?;
        assert_eq!(value["error"]["code"], "GC");
        assert!(
            value["error"]["message"]
                .as_str()
                .ok_or("message")?
                .contains("bare repository")
        );
        rig.project = bare.clone();
        let from_bare = command(&rig, &["gc", "--apply", "--json"])?;
        assert_ne!(
            code(&from_bare),
            0,
            "{name}: {}",
            String::from_utf8_lossy(&from_bare.stdout.bytes)
        );
        assert!(bare.join("HEAD").is_file() && linked.join(".git").is_file());
        assert_eq!(
            git(&rig, &["worktree", "list", "--porcelain"])?,
            registration
        );
    }
    let rig = repository()?;
    let separate = rig.root.join("separate-git-dir");
    git(
        &rig,
        &[
            "init",
            "-q",
            "--separate-git-dir",
            separate.to_str().ok_or("path")?,
        ],
    )?;
    let included = rig.root.join("non-bare-include.conf");
    fs::write(&included, "[core]\n bare = false\n")?;
    git(&rig, &["config", "--unset", "core.bare"])?;
    git(
        &rig,
        &[
            "config",
            "--add",
            "include.path",
            included.to_str().ok_or("path")?,
        ],
    )?;
    ok(&rig, &["gc", "--pressure", "--apply", "--json"])?;
    Ok(())
}

pub(super) fn gc_collects_bound_bare_worktrees() -> Result {
    for mode in ["linked", "bare", "scheduled"] {
        let mut rig = repository()?;
        let bare = rig.root.join("owner.git");
        git(
            &rig,
            &[
                "clone",
                "--bare",
                "-q",
                rig.project.to_str().ok_or("path")?,
                bare.to_str().ok_or("path")?,
            ],
        )
        .map_err(|error| format!("clone bare: {error}"))?;
        let linked = rig.root.join("bare-linked");
        git(
            &rig,
            &[
                "--git-dir",
                bare.to_str().ok_or("path")?,
                "worktree",
                "add",
                "-qb",
                "bare-linked",
                linked.to_str().ok_or("path")?,
            ],
        )
        .map_err(|error| format!("add bare checkout: {error}"))?;
        // A clone --bare has `remote.origin.url` but no remote-tracking refs:
        // GC's fetch must record the advertised default itself.
        rig.project = linked;
        let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
        inputs.state_dir = Some(rig.state.clone());
        let roots = inputs
            .resolve(&provenant_os::fs::SystemPathResolver)
            .map_err(|error| format!("resolve roots: {error}"))?;
        let location = provenant_config::ProjectLocation::new(&bare)
            .map_err(|error| format!("bare location: {error}"))?;
        let binding = provenant_config::bind_project(&roots, location)
            .map_err(|error| format!("bind bare: {error}"))?;
        let created = ok(&rig, &["worktree", "create", "gc-bare", "--json"])
            .map_err(|error| format!("create bare worktree: {error}"))?;
        let path = bare.join(".worktrees/gc-bare");
        assert!(path.join(".git").is_file(), "{created}");
        let head = created["data"]["head"]
            .as_str()
            .ok_or("head")?
            .parse()
            .map_err(|error| format!("parse created head: {error}; {created}"))?;
        mark_created_lane_as_managed(&rig, &roots, &path, "gc-bare", head, head)
            .map_err(|error| format!("mark bare lane managed: {error}"))?;
        fs::write(
            rig.state.join("config.toml"),
            format!(
                "schema_version=1\n[gc]\nfree_floor='18446744073709551615B'\n[gc.projects.'{}']\nforeign_worktrees='keep'\n",
                binding.project_id()
            ),
        )?;
        if mode == "scheduled" {
            rig.project = rig.home.clone();
        } else if mode == "bare" {
            rig.project = bare;
        }
        let registration = roots
            .state
            .as_path()
            .join("worktrees")
            .join(binding.project_id().to_string())
            .join(provenant_confinement::worktrees::state_dir_name(&path));
        let state = provenant_os::fs::Directory::open_anchor(&registration)?;
        let held = state.try_lock_existing(
            std::ffi::OsStr::new("writer.lock"),
            provenant_os::fs::LockMode::Exclusive,
        )?;
        let args: &[&str] = if mode == "scheduled" {
            &["gc", "--scheduled", "--apply", "--idle", "0", "--json"]
        } else {
            &["gc", "--apply", "--idle", "0", "--json"]
        };
        ok(&rig, args)?;
        assert!(path.exists(), "held bare worktree removed ({mode})");
        drop(held);
        let report = ok(&rig, args)?;
        assert!(
            !path.exists(),
            "bound bare worktree retained ({mode}): {report}"
        );
    }
    Ok(())
}

pub(super) fn gc_sweep_budget_stops_then_resumes() -> Result {
    let rig = repository()?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nsweep_budget='0'\nfree_floor='18446744073709551615B'\n",
    )?;
    let stopped = command(&rig, &["gc", "--scheduled", "--apply", "--json"])?;
    // A budget stop saves its cursor: it is partial progress, not an error.
    assert_eq!(code(&stopped), 0);
    let stopped: Value = serde_json::from_slice(&stopped.stdout.bytes)?;
    assert_eq!(stopped["data"]["sweep_stopped"], true, "{stopped}");
    assert_eq!(stopped["data"]["partial"], true, "{stopped}");
    assert!(stopped["data"]["sweep_cursor"].is_object());
    assert!(
        stopped["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings
                .iter()
                .any(|warning| warning["code"] == "GC_BUDGET_STOP")),
        "{stopped}"
    );
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nsweep_budget='5m'\nfree_floor='18446744073709551615B'\n",
    )?;
    let resumed = ok(&rig, &["gc", "--scheduled", "--apply", "--json"])?;
    assert_eq!(resumed["data"]["sweep_stopped"], false);
    Ok(())
}

pub(super) fn gc_pressure_collects_only_the_selected_primary_project() -> Result {
    let mut rig = repository()?;
    fs::write(rig.project.join(".gitignore"), ".worktrees/\ntarget/\n")?;
    git(&rig, &["add", ".gitignore"])?;
    git(&rig, &["commit", "-qm", "ignore output"])?;
    let primary = rig.project.clone();
    let other = rig.root.join("other-project");
    git(
        &rig,
        &[
            "clone",
            "-q",
            primary.to_str().ok_or("path")?,
            other.to_str().ok_or("path")?,
        ],
    )?;
    rig.project = other;
    ok(&rig, &["worktree", "create", "other-idle", "--json"])?;
    let other_tree = rig.project.join(".worktrees/other-idle");
    let (_, other_context) = writer_context(&rig)?;
    fs::create_dir(other_tree.join("target"))?;
    fs::write(other_tree.join("target/artifact"), "other output")?;
    age_gc_output(&other_tree.join("target"))?;
    rig.project = primary;
    let created = ok(&rig, &["worktree", "create", "idle", "--json"])?;
    let tree = rig.project.join(".worktrees/idle");
    let head = commit_unlanded_lane(&rig, &tree)?;
    let (roots, context) = writer_context(&rig)?;
    mark_created_lane_as_managed(
        &rig,
        &roots,
        &tree,
        "idle",
        created["data"]["head"].as_str().ok_or("head")?.parse()?,
        head,
    )?;
    fs::create_dir(tree.join("target"))?;
    fs::write(tree.join("target/artifact"), "selected output")?;
    age_gc_output(&tree.join("target"))?;
    let config = format!(
        "schema_version=1\n[gc]\nschedule=false\nfree_floor='1B'\n[gc.projects.'{}']\nregenerable=['target']\n[gc.projects.'{}']\nregenerable=['target']\n",
        context.project_id, other_context.project_id
    );
    fs::write(rig.state.join("config.toml"), &config)?;
    rig.project = tree.clone();
    let disabled = ok(&rig, &["gc", "--pressure", "--apply", "--json"])?;
    assert!(
        disabled["data"]["worktree_cleanup"]
            .as_array()
            .ok_or("cleanup")?
            .is_empty()
    );
    assert!(tree.join("target/artifact").is_file());
    let disabled_text = command(&rig, &["gc", "--pressure", "--apply"])?;
    assert_eq!(code(&disabled_text), 0);
    let disabled_text = String::from_utf8(disabled_text.stdout.bytes)?;
    assert!(
        disabled_text.contains("pressure collection skipped: gc.schedule=false"),
        "{disabled_text}"
    );
    fs::write(
        rig.state.join("config.toml"),
        config.replace("schedule=false", "schedule=true"),
    )?;
    let pressure = ok(&rig, &["gc", "--pressure", "--apply", "--json"])?;
    assert_eq!(
        pressure["data"]["worktree_cleanup"]
            .as_array()
            .ok_or("cleanup")?
            .len(),
        1
    );
    assert!(!tree.join("target").exists());
    assert!(other_tree.join("target/artifact").is_file());
    assert!(tree.is_dir() && other_tree.is_dir());
    let empty = command(&rig, &["gc", "--pressure", "--apply"])?;
    assert_eq!(code(&empty), 0);
    let empty = String::from_utf8(empty.stdout.bytes)?;
    assert!(
        empty.contains("pressure collection: no eligible data in scope"),
        "{empty}"
    );
    Ok(())
}

pub(super) fn gc_reports_transient_and_preserves_unobserved_project_array() -> Result {
    let mut rig = repository()?;
    let parent = rig.root.join("scratchpads");
    fs::create_dir(&parent)?;
    let moved = parent.join("repository");
    fs::rename(&rig.project, &moved)?;
    rig.project = moved;
    let common = rig.project.join(".git");
    let outside = rig.root.join("outside");
    git(
        &rig,
        &[
            "worktree",
            "add",
            "-qb",
            "outside",
            outside.to_str().ok_or("path")?,
        ],
    )?;
    rig.project = outside;
    let preview = ok(&rig, &["gc", "--dry-run", "--json"])?;
    assert_eq!(
        preview["data"]["unobserved_projects"],
        serde_json::json!([])
    );
    assert_eq!(
        preview["data"]["skipped_transient"],
        serde_json::json!([common])
    );
    let output = command(&rig, &["gc", "--dry-run"])?;
    assert_eq!(code(&output), 0);
    let text = String::from_utf8(output.stdout.bytes)?;
    assert!(text.contains("would collect:"), "{text}");
    let mut normal = repository()?;
    ok(&normal, &["worktree", "create", "observe", "--json"])?;
    let scratch = normal.root.join("scratchpads");
    fs::create_dir(&scratch)?;
    let linked = scratch.join("linked");
    git(
        &normal,
        &[
            "worktree",
            "add",
            "-qb",
            "linked",
            linked.to_str().ok_or("path")?,
        ],
    )?;
    normal.project = linked;
    let normal_preview = ok(&normal, &["gc", "--dry-run", "--json"])?;
    assert_eq!(
        normal_preview["data"]["skipped_transient"],
        serde_json::json!([])
    );
    Ok(())
}

pub(super) fn gc_trims_lane_build_directories_to_the_cap_and_spares_held_locks() -> Result {
    use provenant_os::fs::{Directory, ForeignLock, LockMode};

    let rig = repository()?;
    fs::write(rig.project.join(".gitignore"), ".worktrees/\ntarget/\n")?;
    git(&rig, &["add", ".gitignore"])?;
    git(&rig, &["commit", "-qm", "ignore output"])?;
    let target = |branch: &str, profile: &str, age: u64| -> Result<PathBuf> {
        let created = ok(&rig, &["worktree", "create", branch, "--json"])?;
        let worktree = rig.project.join(".worktrees").join(branch);
        let head = commit_unlanded_lane(&rig, &worktree)?;
        let (roots, _) = writer_context(&rig)?;
        mark_created_lane_as_managed(
            &rig,
            &roots,
            &worktree,
            branch,
            created["data"]["head"].as_str().ok_or("head")?.parse()?,
            head,
        )?;
        let cache = prepare_lane_cache(&rig, &worktree, branch)?;
        let target = cache.join("target");
        let dir = target.join(profile);
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir.join("deps"))?;
        for lock in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
            fs::write(dir.join(lock), b"")?;
        }
        fs::write(dir.join("deps/payload"), vec![1; 65_536])?;
        let when = std::time::SystemTime::now() - Duration::from_secs(age);
        // Targets, including their roots and every profile, are the eviction unit.
        for lock in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
            fs::File::open(dir.join(lock))?.set_modified(when)?;
        }
        for path in [
            dir.join("deps/payload"),
            dir.join("deps"),
            dir,
            target.clone(),
        ] {
            fs::File::open(path)?.set_modified(when)?;
        }
        Ok(target)
    };
    let stale = target("oldest", "debug", 3_000)?;
    let building = target("building", "release", 2_000)?;
    let fresh = target("newer", "fast", 1_000)?;
    fs::write(
        rig.state.join("config.toml"),
        b"schema_version=1\n[gc]\nfree_floor='1B'\n[knobs]\n'lanes.cargo_cache_max'='100000'\n",
    )?;
    // A running Cargo holds its profile's lock: the directory is never taken.
    let held = Directory::open_anchor(&building.join("release"))?;
    let ForeignLock::Acquired(_cargo) =
        held.try_flock_foreign(std::ffi::OsStr::new(".cargo-lock"), LockMode::Exclusive)?
    else {
        return Err("the fixture lock is already held".into());
    };
    let names = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(|path| path.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    // Each removal names its target and why it went.
    let removed = |value: &Value| -> Vec<(String, String)> {
        value
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| {
                        Some((
                            entry["path"].as_str()?.to_owned(),
                            entry["reason"].as_str()?.to_owned(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let over_budget = [
        (
            stale.to_string_lossy().into_owned(),
            "over_budget".to_owned(),
        ),
        (
            fresh.to_string_lossy().into_owned(),
            "over_budget".to_owned(),
        ),
    ];
    // Over the cap, the least recently used goes first, the one Cargo holds
    // is skipped, and the next oldest goes until the cap is met.
    let preview = ok(&rig, &["gc", "--dry-run", "--json"])?;
    let dirs = &preview["data"]["build_dirs"];
    // A bounded preview may measure this small fixture but never mutates it.
    assert!(
        dirs["errors"].as_array().ok_or("errors")?.is_empty(),
        "{dirs}"
    );
    assert_eq!(removed(&dirs["removed"]), over_budget, "{dirs}");
    assert_eq!(names(&dirs["busy"]), [building.to_string_lossy()], "{dirs}");
    assert!(stale.join("debug/deps/payload").is_file());
    assert!(building.join("release/deps/payload").is_file());
    assert!(fresh.join("fast/deps/payload").is_file());
    let applied = ok(&rig, &["gc", "--apply", "--json"])?;
    let dirs = &applied["data"]["build_dirs"];
    assert_eq!(removed(&dirs["removed"]), over_budget, "{dirs}");
    assert_eq!(names(&dirs["busy"]), [building.to_string_lossy()], "{dirs}");
    assert!(building.join("release/deps/payload").is_file());
    assert!(dirs["bytes"].as_u64().ok_or("bytes")? >= 2 * 65_536);
    let remaining = dirs["cache_bytes"].as_u64().ok_or("cache_bytes")?;
    assert!((65_536..=100_000).contains(&remaining), "{dirs}");
    assert!(!stale.exists() && !fresh.exists() && building.is_dir());
    let text = command(&rig, &["gc", "--apply"])?;
    let text = String::from_utf8(text.stdout.bytes)?;
    assert!(text.contains("collected:"), "{text}");
    // The compact summary reports one lower-bound byte figure over every
    // measured class (cache, scratch, archives, Cargo targets and worktrees).
    let known = text
        .split(" known bytes")
        .next()
        .and_then(|head| head.rsplit(' ').next())
        .and_then(|figure| figure.parse::<u64>().ok());
    assert!(
        text.contains(" known bytes") && known.is_some(),
        "summary must report a numeric known-bytes figure: {text}"
    );
    Ok(())
}

pub(super) fn scheduled_gc_runs_outside_a_checkout_and_obeys_disable_and_writer_locks() -> Result {
    let mut rig = repository()?;
    fs::write(rig.project.join(".gitignore"), ".worktrees/\ntarget/\n")?;
    git(&rig, &["add", ".gitignore"])?;
    git(&rig, &["commit", "-qm", "ignore output"])?;
    let created = ok(&rig, &["worktree", "create", "idle", "--json"])?;
    let worktree = rig.project.join(".worktrees/idle");
    let head = commit_unlanded_lane(&rig, &worktree)?;
    let (roots, _) = writer_context(&rig)?;
    mark_created_lane_as_managed(
        &rig,
        &roots,
        &worktree,
        "idle",
        created["data"]["head"].as_str().ok_or("head")?.parse()?,
        head,
    )?;
    let cache = prepare_lane_cache(&rig, &worktree, "idle")?;
    fn age(path: &Path) -> Result {
        if path.is_dir() {
            for entry in fs::read_dir(path)? {
                age(&entry?.path())?;
            }
        }
        fs::File::open(path)?.set_modified(std::time::UNIX_EPOCH)?;
        Ok(())
    }
    age(&cache)?;
    let project = fs::read_dir(rig.state.join("worktrees"))?
        .next()
        .ok_or("project")??
        .path();
    let registration = fs::read_dir(&project)?
        .find_map(|entry| {
            let path = entry.ok()?.path();
            path.join("writer.lock").is_file().then_some(path)
        })
        .ok_or("registration")?;
    // launchd starts without a checkout as its working directory.
    rig.project = rig.home.clone();
    fs::write(
        rig.state.join("config.toml"),
        b"schema_version=1\n[gc]\nfree_floor='1B'\nschedule=false\n",
    )?;
    let disabled = ok(&rig, &["gc", "--scheduled", "--idle", "1d", "--json"])?;
    assert!(
        disabled["data"]["removed"]
            .as_array()
            .ok_or("removed")?
            .is_empty()
    );
    assert!(cache.is_dir());
    let pressure_disabled = ok(
        &rig,
        &[
            "gc",
            "--scheduled",
            "--pressure",
            "--apply",
            "--idle",
            "1d",
            "--json",
        ],
    )?;
    assert!(
        pressure_disabled["data"]["removed"]
            .as_array()
            .ok_or("removed")?
            .is_empty()
    );
    assert!(cache.is_dir());
    fs::write(
        rig.state.join("config.toml"),
        b"schema_version=1\n[gc]\nfree_floor='1B'\n",
    )?;
    let held = provenant_os::fs::Directory::open_anchor(&registration)?.try_lock_existing(
        std::ffi::OsStr::new("writer.lock"),
        provenant_os::fs::LockMode::Exclusive,
    )?;
    let reserved = ok(&rig, &["gc", "--scheduled", "--idle", "1d", "--json"])?;
    assert!(
        reserved["data"]["removed"]
            .as_array()
            .ok_or("removed")?
            .is_empty()
    );
    assert!(cache.is_dir());
    drop(held);
    let dry = ok(
        &rig,
        &["gc", "--scheduled", "--idle", "1d", "--dry-run", "--json"],
    )?;
    // The floor is one byte: ample free space does not skip the daily sweep.
    assert_eq!(dry["data"]["removed"][0]["reason"], "idle");
    assert!(cache.is_dir());
    fs::write(cache.join("artifact"), b"recent build")?;
    let recent = ok(
        &rig,
        &[
            "gc",
            "--scheduled",
            "--idle",
            "1d",
            "--free-floor",
            "18446744073709551615B",
            "--json",
        ],
    )?;
    assert!(
        recent["data"]["removed"]
            .as_array()
            .ok_or("removed")?
            .is_empty(),
        "recently written shared cache remains warm during pressure GC"
    );
    assert!(recent["data"]["free_bytes_before"].is_u64());
    assert!(recent["data"]["free_bytes_after"].is_u64());
    assert!(cache.join("artifact").is_file());
    age(&cache)?;
    let collected = ok(&rig, &["gc", "--scheduled", "--idle", "1d", "--json"])?;
    assert_eq!(collected["data"]["removed"][0]["reason"], "idle");
    assert!(!cache.exists(), "the daily sweep collects above the floor");
    let project_id = project
        .file_name()
        .ok_or("project id")?
        .to_str()
        .ok_or("project id")?;
    fs::write(
        rig.state.join("config.toml"),
        format!("schema_version=1\n[gc.projects.'{project_id}']\nregenerable=['target']\n"),
    )?;
    fs::create_dir(worktree.join("target"))?;
    fs::write(worktree.join("target/artifact"), "old output")?;
    age_gc_output(&worktree.join("target"))?;
    let pressure = ok(
        &rig,
        &[
            "gc",
            "--scheduled",
            "--pressure",
            "--apply",
            "--free-floor",
            "18446744073709551615B",
            "--json",
        ],
    )?;
    assert!(worktree.is_dir());
    assert!(!worktree.join("target").exists());
    assert_eq!(
        pressure["data"]["worktree_cleanup"][0]["idle_output"][0]["removed"],
        true
    );
    assert!(
        pressure["data"]["worktree_cleanup"][0]["worktrees"]["removed"]
            .as_array()
            .ok_or("removed")?
            .is_empty()
    );
    Ok(())
}

pub(super) fn gc_idle_keeps_live_and_unobservable_writers_and_removes_free_cache() -> Result {
    use provenant_os::fs::Directory;
    use provenant_os::fs::LockMode;
    use std::ffi::OsStr;

    fn make_idle(path: &Path) -> Result {
        if path.is_dir() {
            for entry in fs::read_dir(path)? {
                make_idle(&entry?.path())?;
            }
        }
        fs::File::open(path)?.set_modified(std::time::UNIX_EPOCH)?;
        Ok(())
    }

    let rig = repository()?;
    let mut cases = Vec::new();
    for writer in [
        "live",
        "live_reserved",
        "free",
        "missing",
        "unsafe",
        "reserved",
    ] {
        let branch = format!("idle-{writer}");
        ok(&rig, &["worktree", "create", &branch, "--json"])?;
        let worktree = rig.project.join(".worktrees").join(&branch);
        let cache = prepare_lane_cache(&rig, &worktree, &branch)?;
        let projects =
            fs::read_dir(rig.state.join("worktrees"))?.collect::<std::io::Result<Vec<_>>>()?;
        let project = projects.first().ok_or("project state")?.path();
        let state = project.join(provenant_confinement::worktrees::state_dir_name(&worktree));
        assert!(state.join("writer.lock").is_file());
        let directory = Directory::open_anchor(&state)?;
        let lock = OsStr::new("writer.lock");
        let held = match writer {
            "live" | "live_reserved" => {
                let held = directory.try_lock_existing(lock, LockMode::Exclusive)?;
                if writer == "live_reserved" {
                    fs::write(state.join("reservation.json"), b"active writer")?;
                }
                Some(held)
            }
            "missing" => {
                fs::remove_file(state.join(lock))?;
                None
            }
            "unsafe" => {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(state.join(lock), fs::Permissions::from_mode(0o666))?;
                None
            }
            "reserved" => {
                fs::write(state.join("reservation.json"), b"unsettled writer")?;
                None
            }
            _ => None,
        };
        if writer == "live" {
            let refused = command(&rig, &["worktree", "remove", &branch, "--json"])?;
            let value = json(&refused)?;
            assert_eq!(value["status"], "refused", "{value}");
            assert_eq!(value["error"]["code"], "WORKTREE_LOCK_BUSY", "{value}");
        }
        make_idle(&cache)?;
        cases.push((writer, branch, state, cache, held));
    }
    // One repository with a mixed set of writer states exercises the same
    // preview/apply contract without rebuilding and resampling it six times.
    let listed = ok(&rig, &["worktree", "list", "--json"])?;
    for (writer, branch, _, _, _) in &cases {
        let listed_writer = listed["data"]
            .as_array()
            .ok_or("worktrees")?
            .iter()
            .find(|info| info["branch"] == format!("refs/heads/{branch}"))
            .ok_or("idle worktree")?["writer"]
            .as_str()
            .ok_or("writer state")?;
        assert_eq!(
            listed_writer,
            match *writer {
                "live" | "live_reserved" => "busy",
                "free" | "missing" | "reserved" => "free",
                _ => "unknown",
            },
            "{writer}"
        );
    }
    for dry_run in [true, false] {
        let mut args = vec!["gc", "--idle", "1d", "--json"];
        if dry_run {
            args.push("--dry-run");
        }
        let result = ok(&rig, &args)?;
        assert_eq!(result["data"]["dry_run"], dry_run);
        let removed = result["data"]["removed"].as_array().ok_or("removed")?;
        let kept = result["data"]["kept"].as_array().ok_or("kept")?;
        for (writer, _, state, cache, _) in &cases {
            if dry_run && *writer == "missing" {
                assert!(
                    !state.join("writer.lock").exists(),
                    "preview must not create writer state"
                );
            }
            let entry = |entries: &[Value]| {
                entries
                    .iter()
                    .find(|entry| entry["path"].as_str() == cache.to_str())
                    .cloned()
            };
            if matches!(*writer, "free" | "missing" | "reserved") {
                let removed = entry(removed).ok_or_else(|| format!("{writer}: {result}"))?;
                assert_eq!(removed["reason"], "idle");
                assert!(entry(kept).is_none(), "{writer}: {result}");
                assert_eq!(cache.exists(), dry_run, "{writer}");
            } else {
                assert!(entry(removed).is_none(), "{writer}: {result}");
                let kept = entry(kept).ok_or_else(|| format!("{writer}: {result}"))?;
                assert_eq!(
                    kept["reason"],
                    // Kernel contention is busy, independent of old records.
                    if writer.starts_with("live") {
                        "busy"
                    } else {
                        "unobservable"
                    }
                );
                assert!(cache.is_dir(), "{writer}");
            }
        }
    }
    for (writer, _, state, _, held) in cases {
        drop(held);
        if writer.starts_with("live") {
            let directory = Directory::open_anchor(&state)?;
            let _released =
                directory.try_lock_existing(OsStr::new("writer.lock"), LockMode::Exclusive)?;
        }
    }
    rig.assert_v1_root_untouched()?;
    Ok(())
}

pub(super) fn gc_fetches_default_and_removes_only_clean_merged_worktrees() -> Result {
    // Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
    use provenant_os::fs::Directory;
    use provenant_os::fs::LockMode;
    use std::ffi::OsStr;
    let rig = repository()?;
    fs::write(rig.project.join(".gitignore"), ".worktrees/\n**/target/\n")?;
    git(&rig, &["add", ".gitignore"])?;
    git(&rig, &["commit", "-qm", "ignore output"])?;
    let remote = rig.root.join("upstream.git");
    git(
        &rig,
        &[
            "init",
            "--bare",
            "--initial-branch=trunk",
            remote.to_str().ok_or("remote")?,
        ],
    )?;
    git(
        &rig,
        &["remote", "add", "origin", remote.to_str().ok_or("remote")?],
    )?;
    let stale_main = git(&rig, &["rev-parse", "main"])?;
    ok(&rig, &["worktree", "create", "fresh-old", "--json"])?;
    let merged = branch_commit(&rig, "merged")?;
    let merged_tip = git(&rig, &["rev-parse", "merged"])?;
    let tree = git(&rig, &["rev-parse", "merged^{tree}"])?;
    let tip = git(
        &rig,
        &[
            "commit-tree",
            &tree,
            "-p",
            &stale_main,
            "-p",
            &merged_tip,
            "-m",
            "merge lane",
        ],
    )?;
    git(
        &rig,
        &["push", "origin", &format!("{tip}:refs/heads/trunk")],
    )?;
    ok(
        &rig,
        &["worktree", "create", "fresh-tip", "--base", &tip, "--json"],
    )?;
    for name in [
        "named",
        "explicit",
        "dirty",
        "live",
        "queued",
        "unrecorded",
        "locked",
    ] {
        ok(
            &rig,
            &["worktree", "create", name, "--base", "merged", "--json"],
        )?;
    }
    let cache = prepare_lane_cache(&rig, &merged, "merged")?;
    git(&rig, &["worktree", "lock", ".worktrees/locked"])?;
    fs::write(rig.project.join(".worktrees/dirty/untracked"), "keep")?;
    let live = rig.project.join(".worktrees/live");
    let state_project = fs::read_dir(rig.state.join("worktrees"))?
        .next()
        .ok_or("project state")??
        .path();
    let state = state_project.join(provenant_confinement::worktrees::state_dir_name(&live));
    let state = Directory::open_anchor(&state)?;
    let _guard = state.try_lock_existing(OsStr::new("writer.lock"), LockMode::Exclusive)?;
    let unmerged = branch_commit(&rig, "unmerged")?;
    let (_, context) = writer_context(&rig)?;
    let store = open_writer_store(&context)?;
    let clock = provenant_os::clock::SystemClock;
    let cancel = provenant_core::CancelToken::new();
    let call = writer_call(&clock, &cancel)?;
    let merged_writer =
        provenant_run::resolve_writer(context.state_root.as_path(), &rig.project, &merged)?;
    let ended = writer_run(merged_writer, "gc-merged", 120, "finished")?;
    store.create(&ended, &call)?;
    store.cancel(ended.attempt_id, "finished", &call)?;
    fs::create_dir(merged.join("target"))?;
    fs::write(merged.join("target/artifact"), "old build")?;
    age_gc_output(&merged.join("target"))?;
    let output_config = format!(
        "[gc.projects.'{}']\nregenerable=['target']\n",
        context.project_id
    );
    fs::write(
        rig.state.join("config.toml"),
        format!("schema_version=1\n[gc]\nfree_floor='1B'\n{output_config}"),
    )?;
    let queued_path = rig.project.join(".worktrees/queued");
    let queued_writer =
        provenant_run::resolve_writer(context.state_root.as_path(), &rig.project, &queued_path)?;
    let queued = writer_run(queued_writer, "gc-queued", 121, "waiting")?;
    store.create(&queued, &call)?;
    fs::write(
        rig.state.join("config.toml"),
        format!(
            "schema_version=1\n[gc]\nfree_floor='1B'\n{output_config}foreign_worktrees='collect'\n"
        ),
    )?;
    let queued_preview = ok(&rig, &["gc", "--dry-run", "--json"])?;
    let cleanup = queued_preview["data"]["worktree_cleanup"]
        .as_array()
        .ok_or("worktree cleanup")?;
    assert!(
        cleanup
            .iter()
            .flat_map(|report| report["worktrees"]["retained"]
                .as_array()
                .into_iter()
                .flatten())
            .any(|entry| entry["branch"] == "queued"),
        "GC preview should report the queued branch as retained: {}",
        queued_preview["data"]["worktree_cleanup"]
    );
    assert!(queued_path.is_dir());
    fs::write(
        rig.state.join("config.toml"),
        format!("schema_version=1\n[gc]\nfree_floor='1B'\n{output_config}"),
    )?;
    let explicit = ok(
        &rig,
        &[
            "worktree",
            "remove",
            "explicit",
            "--integration",
            "main",
            "--json",
        ],
    )?;
    assert_eq!(explicit["data"]["retained"][0]["reason"], "not_merged");
    assert!(has_branch(&rig, "explicit")?);
    let named = ok(&rig, &["worktree", "remove", "named", "--json"])?;
    assert_eq!(named["data"]["pruned_refs"], serde_json::json!(["named"]));
    assert_eq!(git(&rig, &["rev-parse", "main"])?, stale_main);
    assert_eq!(git(&rig, &["rev-parse", "origin/trunk"])?, tip);
    // One broken registration must not stop the remaining sweep.
    git(
        &rig,
        &["worktree", "add", "-qb", "broken", ".worktrees/broken"],
    )?;
    fs::remove_dir_all(rig.project.join(".worktrees/broken"))?;
    // A checkout made by Git remains foreign even when Provenant-created
    // worktrees have not yet been assigned to a lane.
    let foreign = rig.root.join("foreign-gc");
    git(
        &rig,
        &[
            "worktree",
            "add",
            "-qb",
            "foreign-gc",
            foreign.to_str().ok_or("path")?,
        ],
    )?;
    let dry = ok(&rig, &["gc", "--dry-run", "--json"])?;
    assert_eq!(dry["data"]["dry_run"], true);
    assert!(merged.is_dir());
    assert!(cache.is_dir());
    assert!(dry["data"]["worktree_cleanup"][0]["dry_run"] == true);
    assert!(merged.join("target/artifact").is_file());
    assert!(
        has_branch(&rig, "merged")?,
        "preview deleted the source ref"
    );
    // Alert failure must not block reclamation, including on a full disk.
    fs::write(
        rig.state.join("config.toml"),
        format!(
            "schema_version=1\n[gc]\nfree_floor='18446744073709551615B'\nalert_below='18446744073709551615B'\n{output_config}"
        ),
    )?;
    fs::create_dir(rig.state.join("gc"))?;
    fs::set_permissions(
        rig.state.join("gc"),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    fs::create_dir(rig.state.join("gc/alert.lock"))?;
    // A checkout made a moment ago may be someone's, so it waits out gc.idle.
    ok(&rig, &["gc", "--scheduled", "--apply", "--json"])?;
    assert!(merged.is_dir());
    assert!(rig.project.join(".worktrees/fresh-old").is_dir());
    let scheduled = &["gc", "--scheduled", "--apply", "--idle", "0", "--json"];
    let collected = ok(&rig, scheduled)?;
    // The schedule lists what Provenant did not make, and leaves it alone.
    let foreign_row = collected["data"]["worktree_cleanup"][0]["candidates"]
        .as_array()
        .ok_or("candidates")?
        .iter()
        .find(|row| {
            row["path"]
                .as_str()
                .is_some_and(|path| path.ends_with("/foreign-gc"))
        })
        .ok_or("the foreign checkout is not listed")?;
    assert_eq!(foreign_row["action"], "kept", "{foreign_row}");
    assert!(
        foreign_row["bytes"].as_u64().is_some_and(|bytes| bytes > 0),
        "{foreign_row}"
    );
    assert!(foreign.is_dir());
    assert!(has_branch(&rig, "foreign-gc")?);
    // What it did remove outlives the command's own output.
    let removals: Vec<Value> = fs::read_to_string(rig.state.join("gc/removed.jsonl"))?
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    let removal = removals
        .iter()
        .find(|line| {
            line["class"] == "git_worktree"
                && line["item"]
                    .as_str()
                    .is_some_and(|item| item.ends_with("/merged"))
        })
        .ok_or("the removed lane left no record")?;
    assert_eq!(removal["trigger"], "schedule", "{removal}");
    assert_eq!(removal["tip"], merged_tip.as_str(), "{removal}");
    assert!(
        removal["at"].is_string() || removal["at"].is_i64(),
        "{removal}"
    );
    assert!(removal["bytes"].is_u64(), "{removal}");
    assert!(
        removal["reason"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
    assert!(
        !removals.iter().any(|line| line["item"]
            .as_str()
            .is_some_and(|item| item.contains("foreign-gc"))),
        "{removals:?}"
    );
    assert!(
        collected["data"]["alerts"][0]
            .as_str()
            .ok_or("alert failure")?
            .contains("disk alert failed")
    );
    let gc_report = &collected["data"]["worktree_cleanup"][0];
    assert!(
        gc_report["refs"]
            .as_array()
            .ok_or("refs")?
            .iter()
            .any(|entry| entry["name"] == "refs/heads/merged" && entry["outcome"] == "removed"),
        "GC did not prune merged lane; report: {gc_report}"
    );
    assert!(!merged.exists());
    assert!(!cache.exists());
    assert!(!has_branch(&rig, "merged")?);
    assert!(rig.project.join(".worktrees/dirty").is_dir());
    assert!(live.is_dir());
    assert!(unmerged.is_dir());
    assert!(queued_path.is_dir());
    assert!(rig.project.join(".worktrees/locked").is_dir());
    assert!(has_branch(&rig, "locked")?);
    for name in ["fresh-old", "fresh-tip", "unrecorded"] {
        // Once quiet, a clean checkout whose work has landed goes even if no
        // lane ever used it.
        assert!(
            !rig.project.join(".worktrees").join(name).exists(),
            "subsumed {name} was retained"
        );
        assert!(!has_branch(&rig, name)?);
    }
    for (branch, reason) in [
        ("dirty", "dirty"),
        ("live", "lock_busy"),
        ("locked", "unknown_writer"),
        ("queued", "unknown_writer"),
    ] {
        let retained = collected["data"]["worktree_cleanup"][0]["worktrees"]["retained"]
            .as_array()
            .ok_or("retained")?;
        assert!(
            retained
                .iter()
                .any(|entry| entry["branch"] == branch && entry["reason"] == reason),
            "expected {branch} with {reason}; got {retained:?}"
        );
    }
    assert!(
        !collected["data"]["worktree_cleanup"][0]["worktrees"]["retained"]
            .as_array()
            .ok_or("retained")?
            .iter()
            .any(|entry| entry["branch"] == "main")
    );
    assert!(has_branch(&rig, "unmerged")?);
    assert_eq!(git(&rig, &["rev-parse", "main"])?, stale_main);
    store.cancel(queued.attempt_id, "queue ended", &call)?;
    // A person's own pass may take the foreign checkout, after one preview.
    let by_hand = &["gc", "--apply", "--idle", "0", "--json"];
    let first_foreign_pass = ok(&rig, by_hand)?;
    assert_eq!(
        first_foreign_pass["data"]["worktree_cleanup"][0]["first_foreign_preview"],
        true
    );
    assert!(queued_path.exists() && foreign.exists());
    ok(&rig, by_hand)?;
    assert!(!queued_path.exists());
    assert!(!foreign.exists());
    Ok(())
}

pub(super) fn gc_output_requires_terminal_lanes_and_respects_keep_recent_dirty_and_links() -> Result
{
    let rig = repository()?;
    fs::write(
        rig.project.join(".gitignore"),
        ".worktrees/\n**/target/\n**/node_modules\n",
    )?;
    fs::create_dir_all(rig.project.join("tracked/target"))?;
    fs::write(rig.project.join("tracked/target/keep"), "tracked")?;
    git(&rig, &["add", ".gitignore"])?;
    git(&rig, &["add", "-f", "tracked/target/keep"])?;
    git(&rig, &["commit", "-qm", "ignore build output"])?;
    ok(&rig, &["worktree", "create", "ended", "--json"])?;
    let path = rig.project.join(".worktrees/ended");
    for output in [
        "old/target",
        "kept/target",
        "recent/target",
        "another/node_modules",
    ] {
        fs::create_dir_all(path.join(output))?;
        fs::write(path.join(output).join("artifact.lock"), "regenerate")?;
        age_gc_output(&path.join(output))?;
    }
    age_gc_output(&path.join("tracked/target"))?;
    fs::write(path.join("recent/target/new"), "new build")?;
    let external = rig.root.join("external");
    fs::create_dir(&external)?;
    fs::write(external.join("keep"), "external")?;
    std::os::unix::fs::symlink(&external, path.join("node_modules"))?;
    let (roots, context) = writer_context(&rig)?;
    let store = open_writer_store(&context)?;
    let clock = provenant_os::clock::SystemClock;
    let cancel = provenant_core::CancelToken::new();
    let call = writer_call(&clock, &cancel)?;
    let writer = provenant_run::resolve_writer(context.state_root.as_path(), &rig.project, &path)?;
    let prepared = writer_run(writer.clone(), "gc-ended", 101, "regenerate")?;
    let attempt = prepared.attempt_id;
    store.create(&prepared, &call)?;
    let config = format!(
        "schema_version=1\n[gc]\nfree_floor='18446744073709551615B'\n[gc.projects.'{}']\nregenerable=['target','node_modules']\nkeep=['kept/target']\n",
        context.project_id
    );
    fs::write(rig.state.join("config.toml"), &config)?;
    // Queued is live, even without a running process or held writer lease.
    ok(&rig, &["gc", "--apply", "--json"])?;
    assert!(path.join("old/target").is_dir());
    store.cancel(attempt, "fixture ended", &call)?;
    let before_child = crate::gc_support::lane_states(&roots, context.project_id, &cancel)?;
    assert!(before_child.is_current());
    assert_eq!(
        crate::gc_support::lane_states(&roots, context.project_id, &cancel)?.get(&path),
        Some(&true)
    );
    // A queued child in the host graph also blocks output pruning.
    let child_store = open_writer_store(&context)?;
    let child_run = writer_run(writer, "gc-child", 111, "nested")?;
    child_store.create(&child_run, &call)?;
    assert!(!before_child.is_current());
    assert!(
        !crate::gc_support::lane_states(&roots, context.project_id, &cancel)
            .is_ok_and(|states| states.get(&path) == Some(&true))
    );
    ok(&rig, &["gc", "--apply", "--json"])?;
    assert!(path.join("old/target").is_dir());
    child_store.cancel(child_run.attempt_id, "child ended", &call)?;
    let snapshot = crate::gc_support::lane_states(&roots, context.project_id, &cancel)?;
    assert!(snapshot.is_current());
    let writer = provenant_run::resolve_writer(context.state_root.as_path(), &rig.project, &path)?;
    let later = writer_run(writer, "gc-later", 112, "queued after snapshot")?;
    store.create(&later, &call)?;
    assert!(!snapshot.is_current());
    store.cancel(later.attempt_id, "later ended", &call)?;
    assert!(!snapshot.is_current(), "a changed snapshot stays invalid");
    let dry = ok(&rig, &["gc", "--dry-run", "--json"])?;
    assert_eq!(dry["data"]["dry_run"], true);
    assert!(path.join("old/target").is_dir());
    assert!(
        dry["data"]["worktree_cleanup"][0]["output"]
            .as_array()
            .ok_or("output")?
            .iter()
            .all(|entry| entry["removed"] == false)
    );
    fs::write(path.join("dirty"), "keep")?;
    ok(&rig, &["gc", "--apply", "--json"])?;
    assert_eq!(fs::read(path.join("dirty"))?, b"keep");
    assert!(path.is_dir());
    assert!(!path.join("old/target").exists());
    fs::remove_file(path.join("dirty"))?;
    fs::create_dir_all(path.join("old/target"))?;
    fs::write(path.join("old/target/artifact.lock"), "regenerate")?;
    age_gc_output(&path.join("old/target"))?;
    // Unreadable sealed lane state protects the worktree.
    let request = rig
        .state
        .join("attempts")
        .join(prepared.attempt_id.to_string())
        .join("request.json");
    let sealed = fs::read(&request)?;
    fs::write(&request, b"broken")?;
    assert!(
        !crate::gc_support::lane_states(&roots, context.project_id, &cancel)
            .is_ok_and(|states| states.get(&path) == Some(&true))
    );
    let corrupt = command(&rig, &["gc", "--apply", "--json"])?;
    assert_ne!(code(&corrupt), 0, "corrupt sealed state must be reported");
    assert!(path.join("old/target").is_dir());
    fs::write(&request, sealed)?;
    // No declaration grants no output deletion.
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nfree_floor='1B'\n",
    )?;
    ok(&rig, &["gc", "--apply", "--json"])?;
    assert!(path.join("old/target").is_dir());
    fs::write(rig.state.join("config.toml"), config)?;
    let applied = ok(&rig, &["gc", "--scheduled", "--apply", "--json"])?;
    assert!(!path.join("old/target").exists(), "{applied}");
    assert!(!path.join("another/node_modules").exists());
    assert!(path.join("kept/target").is_dir());
    assert!(path.join("tracked/target/keep").is_file());
    assert!(path.join("recent/target/new").is_file());
    assert!(
        fs::symlink_metadata(path.join("node_modules"))?
            .file_type()
            .is_symlink()
    );
    assert!(external.join("keep").is_file());
    Ok(())
}

/// Spec: docs/specs/disk.md#bounded-sweeps
/// A preview's `gc.preview_budget` bounds only the class it stopped: the pass
/// still runs every later scheduled class, and a preview removes nothing.
pub(super) fn gc_preview_budget_ends_only_its_class() -> Result {
    use std::os::unix::fs::DirBuilderExt;

    let rig = repository()?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\npreview_budget='0s'\n",
    )?;
    // A preview creates nothing, so an applied pass first leaves the state a
    // host has: the utility home a read-only context opens for a later class.
    ok(&rig, &["gc", "--apply", "--json"])?;
    let (_, context) = writer_context(&rig)?;
    let store = open_writer_store(&context)?;
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = provenant_core::CancelToken::new();
    let call = writer_call(&clock, &cancel)?;
    let mut input = writer_run(
        provenant_run::WriterRequest {
            extra: Default::default(),
            custody_project: Some(context.project_id),
            project: rig.project.clone(),
            worktree: rig.project.join("unused"),
        },
        "gc-preview-budget",
        7,
        "fixture",
    )?;
    input.request.task.writer = None;
    input.created_at = provenant_core::WallTime::from_micros(1)?;
    store.create(&input, &call)?;
    let tmp = provenant_run::scratch_root(&rig.state, input.attempt_id).join("tmp");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&tmp)?;
    fs::write(tmp.join("payload"), [1_u8; 8192])?;
    store.withdraw(
        input.attempt_id,
        provenant_run::AttemptState::Queued {
            extra: Default::default(),
        },
        provenant_run::Outcome::Cancelled,
        "fixture",
        provenant_core::WallTime::from_micros(2)?,
        &call,
    )?;
    drop(store);
    let db = rusqlite::Connection::open(rig.state.join("run.sqlite3"))?;
    db.execute("UPDATE attempts SET tmp_retained=1", [])?;
    drop(db);

    let preview = ok(&rig, &["gc", "--dry-run", "--idle", "0", "--json"])?;
    let data = &preview["data"];
    assert_eq!(data["preview_budget_stopped"], true, "{preview}");
    assert_eq!(data["partial"], true, "{preview}");
    assert_eq!(data["sweep_stopped"], false, "{preview}");
    assert!(
        data["classes_not_run"].as_array().is_none_or(Vec::is_empty),
        "a class preview budget must not end the pass: {preview}"
    );
    assert!(
        tmp.join("payload").exists(),
        "a preview must not remove scratch"
    );
    Ok(())
}

// Spec: docs/specs/disk.md#bounded-sweeps
pub(super) fn gc_bounded_passes_collect_settled_scratch_and_keep_busy_custody() -> Result {
    use provenant_os::fs::{Directory, LockMode};
    use std::ffi::OsStr;
    use std::os::unix::fs::DirBuilderExt;

    let rig = repository()?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nsweep_budget='1s'\nfree_floor='1B'\n",
    )?;
    let (roots, context) = writer_context(&rig)?;
    let store = open_writer_store(&context)?;
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = provenant_core::CancelToken::new();
    let call = writer_call(&clock, &cancel)?;
    let mut scratch = Vec::new();
    for seed in 0..96_u8 {
        let mut input = writer_run(
            provenant_run::WriterRequest {
                extra: Default::default(),
                custody_project: Some(context.project_id),
                project: rig.project.clone(),
                worktree: rig.project.join("unused"),
            },
            &format!("gc-census-{seed}"),
            seed,
            "fixture",
        )?;
        input.request.task.writer = None;
        input.created_at = provenant_core::WallTime::from_micros(1)?;
        store.create(&input, &call)?;
        let tmp = provenant_run::scratch_root(&rig.state, input.attempt_id).join("tmp");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&tmp)?;
        fs::write(tmp.join("payload"), [1_u8; 8192])?;
        store.withdraw(
            input.attempt_id,
            provenant_run::AttemptState::Queued {
                extra: Default::default(),
            },
            provenant_run::Outcome::Cancelled,
            "fixture",
            provenant_core::WallTime::from_micros(2)?,
            &call,
        )?;
        scratch.push(tmp);
    }
    drop(store);
    let db = rusqlite::Connection::open(rig.state.join("run.sqlite3"))?;
    db.execute("UPDATE attempts SET tmp_retained=1", [])?;
    drop(db);
    let census_roots = crate::gc_support::settled_roots(&roots, &cancel);
    assert!(
        census_roots.len() >= scratch.len(),
        "the census must see settled attempts"
    );
    let held_id = scratch[0]
        .parent()
        .and_then(|root| root.file_name())
        .ok_or("scratch attempt id")?;
    let held_attempt = Directory::open_anchor(&rig.state.join("attempts").join(held_id))?;
    let held = held_attempt.try_lock(OsStr::new("writer.lock"), LockMode::Exclusive)?;
    let mut previous = scratch.len();
    let mut saw_progress = false;
    let mut saw_deferred = false;
    let mut first_scratch_report = None;
    let mut last_report = Value::Null;
    for _ in 0..30 {
        let output = command(&rig, &["gc", "--apply", "--idle", "0", "--json"])?;
        let report: Value = serde_json::from_slice(&output.stdout.bytes)?;
        let remaining = scratch.iter().filter(|path| path.exists()).count();
        assert!(
            remaining <= previous,
            "collection must be monotonic: {report}"
        );
        assert!(
            scratch[0].exists(),
            "busy custody must remain protected: {report}"
        );
        let progress = &report["data"]["candidate_progress"];
        if progress.is_object() && first_scratch_report.is_none() {
            first_scratch_report = Some(report.clone());
        }
        if progress["deferred"].as_u64().unwrap_or(0) > 0 {
            assert!(
                progress["deferred_bytes"].is_null()
                    || progress["deferred_bytes"]
                        .as_u64()
                        .is_some_and(|bytes| bytes >= 8192),
                "retained bytes are measured or explicitly unknown: {report}"
            );
        }
        if let Some(deferred) = report["data"]["provider_state"]["scratch_deferred"]
            .as_array()
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| entry["path"] == scratch[0].to_string_lossy().as_ref())
            })
        {
            saw_deferred = true;
            assert!(
                deferred["bytes"].is_null()
                    || deferred["bytes"]
                        .as_u64()
                        .is_some_and(|bytes| bytes >= 8192),
                "retained bytes are measured or explicitly unknown: {report}"
            );
        }
        saw_progress |= remaining < previous;
        previous = remaining;
        last_report = report;
        if remaining == 1 {
            break;
        }
    }
    assert!(
        saw_progress && saw_deferred && previous == 1,
        "bounded passes must collect every available candidate: remaining={previous}, progress={saw_progress}, deferred={saw_deferred}, first scratch report={first_scratch_report:?}, last report={last_report}"
    );
    drop(held);
    for _ in 0..30 {
        let output = command(&rig, &["gc", "--apply", "--idle", "0", "--json"])?;
        let report: Value = serde_json::from_slice(&output.stdout.bytes)?;
        let remaining = scratch.iter().filter(|path| path.exists()).count();
        assert!(
            remaining <= previous,
            "collection must be monotonic: {report}"
        );
        previous = remaining;
        if remaining == 0 {
            assert!(
                report["data"]["candidate_progress"].is_object(),
                "scratch progress must be reported: {report}"
            );
            break;
        }
    }
    assert_eq!(
        previous, 0,
        "bounded passes must finish after custody releases"
    );
    Ok(())
}

pub(super) fn gc_reports_terminal_tmp_details_and_compact_text_count() -> Result {
    use std::os::unix::fs::DirBuilderExt;
    let rig = repository()?;
    ok(&rig, &["worktree", "create", "gc-tmp", "--json"])?;
    let (_, context) = writer_context(&rig)?;
    let store = open_writer_store(&context)?;
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = provenant_core::CancelToken::new();
    let call = writer_call(&clock, &cancel)?;
    let mut input = writer_run(
        provenant_run::WriterRequest {
            extra: Default::default(),
            custody_project: Some(context.project_id),
            project: rig.project.clone(),
            worktree: rig.project.join(".worktrees/gc-tmp"),
        },
        "gc-tmp",
        201,
        "fixture",
    )?;
    input.request.task.writer = None;
    input.request.task.access.source_root = Some(rig.root.join("finished-source"));
    input.created_at = provenant_core::WallTime::from_micros(1)?;
    store.create(&input, &call)?;
    let id = input.attempt_id;
    let attempt = rig.state.join(format!("attempts/{id}"));
    let temporary = rig.state.join(format!("attempt-scratch/{id}/tmp"));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&temporary)?;
    fs::write(temporary.join("payload"), vec![1; 8192])?;
    store.withdraw(
        id,
        provenant_run::AttemptState::Queued {
            extra: Default::default(),
        },
        provenant_run::Outcome::Cancelled,
        "fixture",
        provenant_core::WallTime::from_micros(2)?,
        &call,
    )?;
    assert!(
        temporary.exists(),
        "release must preserve scratch for follow-up"
    );
    // Durable evidence and provider history must survive applied GC byte for byte.
    let mut retained = BTreeMap::new();
    for name in [
        "prompt.txt",
        "launch.json",
        "stdout.log",
        "stderr.log",
        "result.md",
        "process.json",
        "process-exit.json",
        "settlement.json",
        "terminal-pending.json",
        "terminal-commit.json",
        "release.json",
        "provider-history/candidate-0/sessions/session.jsonl",
        "provider-history/candidate-0/thread_history_1.sqlite",
    ] {
        let path = attempt.join(name);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().ok_or("retained parent")?)?;
        if !path.exists() {
            fs::write(&path, format!("retained fixture: {name}\n\0"))?;
        }
        retained.insert(path.clone(), fs::read(path)?);
    }
    drop(store);
    let db = rusqlite::Connection::open(rig.state.join("run.sqlite3"))?;
    db.execute(
        "UPDATE attempts SET tmp_retained=1 WHERE id=?1",
        [id.to_string()],
    )?;
    let preview = ok(&rig, &["gc", "--dry-run", "--json"])?;
    let removal = &preview["data"]["provider_state"]["attempt_tmp"][0];
    assert_eq!(removal["path"], temporary.to_str().ok_or("tmp path")?);
    let bytes = removal["bytes"].as_u64().ok_or("tmp bytes")?;
    assert!(bytes >= 8192);
    assert_eq!(preview["data"]["candidate_progress"]["collected"], 1);
    assert_eq!(preview["data"]["candidate_progress"]["bytes"], bytes);
    assert!(temporary.exists());
    let text = command(&rig, &["gc", "--dry-run"])?;
    assert_eq!(code(&text), 0);
    let text = String::from_utf8(text.stdout.bytes)?;
    assert!(text.contains("1 attempt scratch directories"), "{text}");
    assert!(temporary.exists());
    let applied = ok(&rig, &["gc", "--apply", "--json"])?;
    assert_eq!(
        applied["data"]["provider_state"]["attempt_tmp"][0],
        *removal
    );
    assert_eq!(applied["data"]["candidate_progress"]["collected"], 1);
    assert_eq!(applied["data"]["candidate_progress"]["bytes"], bytes);
    let scratch_bytes = applied["data"]["retention_bytes"]
        .as_array()
        .ok_or("retention bytes")?
        .iter()
        .find(|row| row["class"] == "attempt_scratch")
        .ok_or("scratch byte observation")?;
    assert_eq!(scratch_bytes["observation"]["bytes"], bytes);
    assert!(!temporary.exists());
    for (path, bytes) in retained {
        assert_eq!(
            fs::read(&path)?,
            bytes,
            "{} changed during GC",
            path.display()
        );
    }
    let retained: bool = db.query_row(
        "SELECT tmp_retained FROM attempts WHERE id=?1",
        [id.to_string()],
        |row| row.get(0),
    )?;
    assert!(!retained);
    Ok(())
}

pub(super) fn gc_disk_alert_is_once_per_dip_and_manual_preview_does_not_latch() -> Result {
    let rig = repository()?;
    ok(&rig, &["worktree", "create", "idle", "--json"])?;
    let set_floor = |floor: &str| -> Result {
        fs::write(
            rig.state.join("config.toml"),
            format!("schema_version=1\n[gc]\nfree_floor='{floor}'\nalert_below='1B'\n"),
        )?;
        Ok(())
    };
    set_floor("18446744073709551615B")?;
    let dry = ok(&rig, &["gc", "--dry-run", "--json"])?;
    assert_eq!(dry["data"]["alerts"].as_array().ok_or("alerts")?.len(), 1);
    assert!(!rig.state.join("gc/low-disk.json").exists());
    let first = ok(&rig, &["gc", "--apply", "--json"])?;
    assert_eq!(first["data"]["alerts"].as_array().ok_or("alerts")?.len(), 1);
    let again = ok(&rig, &["gc", "--apply", "--json"])?;
    assert!(
        again["data"]["alerts"]
            .as_array()
            .ok_or("alerts")?
            .is_empty()
    );
    set_floor("0B")?;
    ok(&rig, &["gc", "--apply", "--json"])?;
    assert!(!rig.state.join("gc/low-disk.json").exists());
    set_floor("18446744073709551615B")?;
    let second = ok(&rig, &["gc", "--apply", "--json"])?;
    assert_eq!(
        second["data"]["alerts"].as_array().ok_or("alerts")?.len(),
        1
    );
    let (roots, context) = writer_context(&rig)?;
    let clock = provenant_os::clock::SystemClock;
    let cancel = provenant_core::CancelToken::new();
    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(&roots.state, &request)?;
    let events = store.events(context.project_id, 0, 100, &request)?;
    assert_eq!(
        events
            .items
            .iter()
            .filter(|event| event.record.entity.as_deref() == Some("gc.low_disk"))
            .count(),
        2
    );
    Ok(())
}

/// Publish `tip` as the origin's default branch, so the sweep can prove landing.
fn publish_upstream(rig: &TestRig, tip: &str) -> Result {
    let remote = rig.root.join("upstream.git");
    let remote = remote.to_str().ok_or("remote")?;
    git(rig, &["init", "--bare", "--initial-branch=trunk", remote])?;
    git(rig, &["remote", "add", "origin", remote])?;
    git(
        rig,
        &["push", "-q", "origin", &format!("{tip}:refs/heads/trunk")],
    )?;
    Ok(())
}

/// Merge the lane's tip into the base as a second parent, so it has landed
/// without being on the target's first-parent line.
fn merged_upstream(rig: &TestRig, lane: &Path) -> Result<String> {
    let lane = lane.to_str().ok_or("lane path")?;
    let base = git(rig, &["rev-parse", "HEAD"])?;
    let tip = git(rig, &["-C", lane, "rev-parse", "HEAD"])?;
    let tree = git(rig, &["-C", lane, "rev-parse", "HEAD^{tree}"])?;
    git(
        rig,
        &[
            "commit-tree",
            &tree,
            "-p",
            &base,
            "-p",
            &tip,
            "-m",
            "merge lane",
        ],
    )
}

fn settlement_receipt(fixture: &crate::fabric::peer_tests::SettlementFixture) -> Result<Value> {
    let clock = provenant_os::clock::SystemClock;
    let cancel = provenant_core::CancelToken::new();
    let call = writer_call(&clock, &cancel)?;
    Ok(fixture
        .store
        .worktree_settlement(fixture.settled.attempt_id, &call)?
        .ok_or("settlement receipt")?)
}

fn files_under(root: &Path) -> Result<std::collections::BTreeSet<PathBuf>> {
    let mut files = std::collections::BTreeSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if fs::symlink_metadata(&path)?.is_dir() {
                pending.push(path.clone());
            }
            files.insert(path.strip_prefix(root)?.to_path_buf());
        }
    }
    Ok(files)
}

pub(super) fn gc_collects_a_settled_lane_whose_completion_attempt_failed() -> Result {
    use crate::fabric::gc_cleanup::SPAWNED;
    let fixture = crate::fabric::peer_tests::SettlementFixture::resumed_with_lane_commit()?;
    let rig = &fixture.rig;
    let merged = merged_upstream(rig, &fixture.worktree)?;
    publish_upstream(rig, &merged)?;
    let before = files_under(&rig.state)?;
    SPAWNED.set(Err("detached collection could not start".into()));
    crate::fabric::settle_owned_worktree(&fixture.settled, &fixture.roots, &FreeWorkers, None)?;
    SPAWNED.set(Ok(Vec::new()));
    let receipt = settlement_receipt(&fixture)?;
    assert_eq!(receipt["state"], "retained", "{receipt}");
    assert_eq!(receipt["cleanup_deferred"], true, "{receipt}");
    assert!(receipt.get("retryable").is_none(), "{receipt}");
    assert!(receipt.get("cleanup_warning").is_none(), "{receipt}");
    // The failed attempt leaves nothing behind outside the attempt's own receipt.
    let after = files_under(&rig.state)?;
    let added: Vec<_> = after.difference(&before).collect();
    assert!(
        added.iter().all(|path| path.starts_with("attempts")),
        "settlement wrote outside its attempt record: {added:?}"
    );
    assert!(fixture.worktree.exists());
    ok(rig, &["gc", "--apply", "--json"])?;
    assert!(
        !fixture.worktree.exists(),
        "the sweep must collect a lane its settlement attempt missed"
    );
    let receipt = settlement_receipt(&fixture)?;
    assert_eq!(receipt["state"], "pruned", "{receipt}");
    Ok(())
}

/// A lane with its own commits, landed by fast-forward so its head is on the
/// upstream's first-parent line, whose settlement collection found the
/// collector busy or never ran. The path-based sweep keeps such a lane; the
/// owner-bound pass for unsettled receipts collects it.
pub(super) fn gc_collects_a_fast_forwarded_lane_its_settlement_missed() -> Result {
    if crate::fabric::peer_tests::host_test(
        "gc_collects_a_fast_forwarded_lane_its_settlement_missed",
    )? {
        return Ok(());
    }
    use crate::fabric::gc_cleanup::SPAWNED;
    for busy in [true, false] {
        let fixture =
            crate::fabric::peer_tests::SettlementFixture::resumed_with_integrated_lane_commit()
                .map_err(|error| format!("fast-forward fixture creation failed: {error}"))?;
        let rig = &fixture.rig;
        let lane = fixture.worktree.to_str().ok_or("lane path")?;
        let lane_head = git(rig, &["-C", lane, "rev-parse", "HEAD"])?;
        publish_upstream(rig, &lane_head)?;
        let clock = provenant_os::clock::SystemClock;
        let cancel = provenant_core::CancelToken::new();
        let call = writer_call(&clock, &cancel)?;
        let delivered = fixture.store.deliver(
            fixture.settled.attempt_id,
            None,
            provenant_run::HostDeliveryContext::capture(),
            false,
            &call,
        )?;
        assert!(
            matches!(
                &delivered.state,
                provenant_run::WriterDeliveryState::Delivered { .. }
            ),
            "{delivered:?}"
        );
        let integration = delivered
            .integration
            .as_ref()
            .ok_or("integration receipt")?;
        assert_eq!(integration.target, "refs/heads/trunk");
        assert_eq!(integration.integrated.to_string(), lane_head);
        if busy {
            SPAWNED.set(Ok(Vec::new()));
            crate::fabric::settle_owned_worktree(
                &fixture.settled,
                &fixture.roots,
                &FreeWorkers,
                None,
            )
            .map_err(|error| format!("busy-branch settlement failed: {error}"))?;
            let request = SPAWNED
                .replace(Ok(Vec::new()))
                .map_err(|error| error.to_string())?
                .pop()
                .ok_or("settlement did not start collection")?;
            // Only this lane is busy. Other GC items remain collectable.
            let state = provenant_os::fs::Directory::open_anchor(
                &fixture
                    .rig
                    .state
                    .join("worktrees")
                    .join(fixture.settled.project_id.to_string())
                    .join(provenant_confinement::worktrees::state_dir_name(
                        &fixture.worktree,
                    )),
            )?;
            let held = state.try_lock(
                std::ffi::OsStr::new("writer.lock"),
                provenant_os::fs::LockMode::Exclusive,
            )?;
            let pending_receipt = settlement_receipt(&fixture)?;
            crate::fabric::gc_cleanup::run(&request, &FreeWorkers, |_| Ok(u64::MAX)).map_err(
                |error| {
                    format!("busy settlement cleanup failed: {error}; receipt={pending_receipt}")
                },
            )?;
            assert!(fixture.worktree.exists());
            drop(held);
        } else {
            SPAWNED.set(Err("detached collection could not start".into()));
            crate::fabric::settle_owned_worktree(
                &fixture.settled,
                &fixture.roots,
                &FreeWorkers,
                None,
            )
            .map_err(|error| format!("deferred-branch settlement failed: {error}"))?;
            SPAWNED.set(Ok(Vec::new()));
            assert_eq!(settlement_receipt(&fixture)?["cleanup_deferred"], true);
        }
        assert!(fixture.worktree.exists(), "busy={busy}");
        let swept = ok(rig, &["gc", "--apply", "--json"])
            .map_err(|error| format!("fast-forward lane GC sweep failed (busy={busy}): {error}"))?;
        assert!(
            !fixture.worktree.exists(),
            "the sweep must collect a fast-forwarded lane its settlement missed (busy={busy}); gc={swept}; settlement={}",
            settlement_receipt(&fixture)?
        );
        let receipt = settlement_receipt(&fixture)?;
        assert_eq!(receipt["state"], "pruned", "busy={busy}: {receipt}");
    }
    Ok(())
}

pub(super) fn completion_and_sweep_retain_unlanded_or_dirty_lanes() -> Result {
    use crate::fabric::gc_cleanup::SPAWNED;
    for dirty in [false, true] {
        let fixture = crate::fabric::peer_tests::SettlementFixture::resumed_with_lane_commit()?;
        let rig = &fixture.rig;
        // One resolved forge context lets the later sweep collect the clean lane.
        git(
            rig,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/heads/main",
            ],
        )?;
        if dirty {
            let merged = merged_upstream(rig, &fixture.worktree)?;
            publish_upstream(rig, &merged)?;
            fs::write(fixture.worktree.join("edit.txt"), "uncommitted")?;
        } else {
            publish_upstream(rig, &git(rig, &["rev-parse", "HEAD"])?)?;
        }
        SPAWNED.set(Ok(Vec::new()));
        crate::fabric::settle_owned_worktree(&fixture.settled, &fixture.roots, &FreeWorkers, None)?;
        let request = SPAWNED
            .replace(Ok(Vec::new()))
            .map_err(|error| error.to_string())?
            .pop()
            .ok_or("settlement did not start collection")?;
        crate::fabric::gc_cleanup::run(&request, &FreeWorkers, |_| Ok(u64::MAX))?;
        assert!(
            fixture.worktree.exists(),
            "settlement collection removed a kept lane (dirty={dirty})"
        );
        let receipt = settlement_receipt(&fixture)?;
        assert_eq!(receipt["state"], "retained", "{receipt}");
        ok(rig, &["gc", "--apply", "--json"])?;
        assert!(
            fixture.worktree.exists(),
            "the sweep removed a kept lane (dirty={dirty})"
        );
        if dirty {
            // The edit alone kept it: once it is gone the sweep collects.
            fs::remove_file(fixture.worktree.join("edit.txt"))?;
            ok(rig, &["gc", "--apply", "--json"])?;
            assert!(!fixture.worktree.exists());
        }
    }
    Ok(())
}

/// When the run store cannot be opened or listed during unsettled lane
/// collection, the sweep warns on stderr and carries on with the path-based pass.
pub(super) fn gc_reports_settled_lane_store_error_and_continues() -> Result {
    let fixture = crate::fabric::peer_tests::SettlementFixture::resumed_with_lane_commit()?;
    let rig = &fixture.rig;
    // Close the fixture's WAL-mode store first. While it is open, the WAL
    // frames hold page 1 and mask a corrupted main file, so the read-only open
    // would succeed. Removing the companions makes the corruption visible.
    drop(fixture.store);
    let run_db = rig.state.join("run.sqlite3");
    for companion in ["run.sqlite3-wal", "run.sqlite3-shm"] {
        match fs::remove_file(rig.state.join(companion)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    // Corrupt the run database file so open_disk_read_only fails.
    fs::write(&run_db, b"corrupted sqlite database")?;
    let output = command(rig, &["gc", "--apply", "--json"])?;
    // Provider retention reads the same unreadable store and reports it as an
    // incomplete retention, so the exit status is not asserted here.
    let value: Value = serde_json::from_slice(&output.stdout.bytes)?;
    let warnings = value["warnings"].as_array().ok_or("envelope warnings")?;
    // Spec: docs/specs/cli.md#warnings-are-typed-values
    assert!(
        warnings.iter().any(|warning| {
            warning["code"] == "SETTLED_LANE_COLLECTION_FAILED"
                && warning["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("settled lane collection failed"))
        }),
        "envelope must carry the settled lane collection warning: {warnings:?}"
    );
    Ok(())
}

/// The import-pin sweep reports a count in the preview and only deletes in
/// apply. The pin of a missing attempt is eligible for collection.
pub(super) fn gc_preview_reports_import_pins_and_apply_removes_them() -> Result {
    let rig = repository()?;
    // A bound project has a utility home and a run store by the time GC runs;
    // preview opens both read-only and finds nothing in a fresh state.
    ok(&rig, &["worktree", "create", "gc-pins", "--json"])?;
    let (_, context) = writer_context(&rig)?;
    drop(open_writer_store(&context)?);
    let oid = git(&rig, &["rev-parse", "HEAD"])?;
    let missing = provenant_core::AttemptId::from_bytes([0x9a; 16]);
    let reference = format!("refs/provenant/import-extra/{missing}/object");
    git(&rig, &["update-ref", &reference, &oid])?;

    let preview = ok(&rig, &["gc", "--dry-run", "--json"])?;
    assert_eq!(preview["data"]["import_pins"], 1, "{preview}");
    assert_eq!(
        git(&rig, &["for-each-ref", "--format=%(refname)", &reference])?,
        reference,
        "a preview must not delete import pins"
    );

    ok(&rig, &["gc", "--apply", "--json"])?;
    assert!(
        git(&rig, &["for-each-ref", "--format=%(refname)", &reference])?.is_empty(),
        "apply must delete the pin of a missing attempt"
    );
    Ok(())
}
