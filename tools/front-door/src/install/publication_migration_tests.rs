use super::{CancelToken, Clock, InstallContext, SystemClock, SystemSmoke, WaitBudget, cli};
use std::path::Path;

#[test]
fn source_install_delegates_to_a_distinct_regular_candidate() {
    let root = tempfile::tempdir().unwrap();
    let current = root.path().join("running-provenant");
    let candidate = root.path().join("release/bin/provenant");
    std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
    std::fs::write(&current, b"running").unwrap();
    std::fs::write(&candidate, b"candidate").unwrap();

    assert_eq!(
        super::candidate::candidate_handoff_target(&candidate, &current).unwrap(),
        Some(std::fs::canonicalize(candidate).unwrap())
    );
}

#[test]
fn source_install_does_not_redelegate_the_candidate_already_running() {
    let root = tempfile::tempdir().unwrap();
    let candidate = root.path().join("release/bin/provenant");
    std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
    std::fs::write(&candidate, b"candidate").unwrap();

    assert_eq!(
        super::candidate::candidate_handoff_target(&candidate, &candidate).unwrap(),
        None
    );
}

#[test]
fn source_install_keeps_missing_directories_and_symlinks_on_validation_path() {
    let root = tempfile::tempdir().unwrap();
    let current = root.path().join("running-provenant");
    let bin = root.path().join("release/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(&current, b"running").unwrap();

    assert_eq!(
        super::candidate::candidate_handoff_target(&bin.join("missing"), &current).unwrap(),
        None
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let target = bin.join("target");
        std::fs::write(&target, b"candidate").unwrap();
        let link = bin.join("provenant");
        symlink(&target, &link).unwrap();
        assert_eq!(
            super::candidate::candidate_handoff_target(&link, &current).unwrap(),
            None
        );
        std::fs::remove_file(&link).unwrap();
        symlink(bin.join("absent"), &link).unwrap();
        assert_eq!(
            super::candidate::candidate_handoff_target(&link, &current).unwrap(),
            None
        );
    }
    assert_eq!(
        super::candidate::candidate_handoff_target(&bin, &current).unwrap(),
        None
    );
    assert!(
        super::candidate::candidate_handoff_target(
            &bin.join("target"),
            Path::new("missing-current")
        )
        .is_err()
    );
}

#[test]
fn publication_failure_does_not_start_store_migration() {
    let mut migration_started = false;
    let result = super::publication::after_publication::<bool, (), (), &str>(
        &mut migration_started,
        |_| Err("publication failed"),
        |started| {
            *started = true;
            Ok(())
        },
    );
    assert_eq!(result, Err("publication failed"));
    assert!(!migration_started);
}

#[test]
fn incompatible_run_store_refuses_before_install_publication() {
    let root = tempfile::tempdir().unwrap();
    let state_root = std::fs::canonicalize(root.path()).unwrap();
    let path = state_root.join("run.sqlite3");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE evidence (value TEXT); PRAGMA user_version=19;")
        .unwrap();

    let mut published = false;
    let result = super::publication::preflight_before_publication(
        &mut published,
        |_| super::preflight_destination_stores(&state_root),
        |published| {
            *published = true;
            Ok::<_, super::Refused>(())
        },
        |_| Ok::<_, super::Refused>(()),
    );

    assert!(result.is_err());
    assert!(
        !published,
        "an incompatible store must be rejected pre-publication"
    );
    let db = provenant_sqlite::open_connection(&path, true).unwrap();
    assert_eq!(provenant_sqlite::stored_version(&db).unwrap(), 19);
}

#[test]
fn actual_install_preflight_refuses_incompatible_store_before_install_work() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let project = root.path().join("project");
    let state = root.path().join("state");
    let publication = root.path().join("published/bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let state = std::fs::canonicalize(state).unwrap();
    let path = state.join("run.sqlite3");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE evidence (value TEXT); PRAGMA user_version=19;")
        .unwrap();

    let mut inputs = provenant_core::RootInputs::new(home.clone(), project.clone());
    inputs.state_dir = Some(state.clone());
    let roots = inputs
        .resolve(&provenant_os::fs::SystemPathResolver)
        .unwrap();
    let environment = crate::roots::Resolved {
        assets: root.path().to_path_buf(),
        home,
        project,
        roots: roots.clone(),
        claude_config: None,
        codex_home: None,
    };
    let args = cli::Install {
        source: root.path().join("candidate"),
        harness: Vec::new(),
        bin_dir: Some(publication.clone()),
        hooks: None,
        adopt_existing: false,
        dry_run: false,
        upgrade_preflight: false,
    };
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let context = InstallContext {
        clock: &clock,
        budget: WaitBudget::cli(clock.mono_now(), 30).unwrap(),
        cancel: &cancel,
    };
    let smoke = SystemSmoke::new(None).unwrap();

    let result = super::preflight_install(
        &environment,
        &roots,
        &args,
        super::SyncOptions::default(),
        &context,
        &smoke,
    );

    assert!(matches!(
        result,
        Err(super::Refused::Fail(_, "UPGRADE_MIGRATION_FAILED", _))
    ));
    assert!(
        !publication.exists(),
        "the install binary link was published"
    );
    let db = provenant_sqlite::open_connection(&path, true).unwrap();
    assert_eq!(provenant_sqlite::stored_version(&db).unwrap(), 19);
}

#[test]
fn actual_install_preflight_refuses_read_only_run_store_before_publication() {
    use std::os::unix::fs::PermissionsExt;

    if provenant_os::fs::effective_uid() == 0 {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let project = root.path().join("project");
    let state = root.path().join("state");
    let publication = root.path().join("published/bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let state = std::fs::canonicalize(state).unwrap();
    std::fs::File::create(state.join("run.sqlite3")).unwrap();
    provenant_run::lease_migrate::migrate_database(&state).unwrap();

    let mut inputs = provenant_core::RootInputs::new(home.clone(), project.clone());
    inputs.state_dir = Some(state.clone());
    let roots = inputs
        .resolve(&provenant_os::fs::SystemPathResolver)
        .unwrap();
    let environment = crate::roots::Resolved {
        assets: root.path().to_path_buf(),
        home,
        project,
        roots: roots.clone(),
        claude_config: None,
        codex_home: None,
    };
    let args = cli::Install {
        source: root.path().join("candidate"),
        harness: Vec::new(),
        bin_dir: Some(publication.clone()),
        hooks: None,
        adopt_existing: false,
        dry_run: false,
        upgrade_preflight: false,
    };
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let context = InstallContext {
        clock: &clock,
        budget: WaitBudget::cli(clock.mono_now(), 30).unwrap(),
        cancel: &cancel,
    };
    let smoke = SystemSmoke::new(None).unwrap();

    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = super::preflight_install(
        &environment,
        &roots,
        &args,
        super::SyncOptions::default(),
        &context,
        &smoke,
    );
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(matches!(
        result,
        Err(super::Refused::Fail(_, "UPGRADE_MIGRATION_FAILED", _))
    ));
    assert!(!publication.exists(), "install publication occurred");
    let db = provenant_sqlite::open_connection(&state.join("run.sqlite3"), true).unwrap();
    assert_eq!(
        provenant_sqlite::stored_version(&db).unwrap(),
        provenant_run::RUN_STORE_SCHEMA_VERSION
    );
}
