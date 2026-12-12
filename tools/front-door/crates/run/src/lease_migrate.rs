//! Batch 1 run-store cut-over: sealed writer ownership becomes a worktree
//! lease. The lease state (live or lapsed) is derived from the holder's attempt
//! state on every read, so no sweeper runs and a crash leaves no stale lease.
//!
//! The transform is pure and deterministic; [`migrate_store`] is the only
//! file-touching path. It runs under the attempt's writer lock and publishes
//! the lease under the named worktree slot's writer lock.

use provenant_confinement::worktrees::{LEASE_FILE, lease_path, state_dir_name};
use provenant_core::{AttemptId, ProjectId};
use provenant_os::fs::{Directory, FileKind, LockMode, PublishMode};
use provenant_records::custody::{Sharing, WorktreeLease};
use provenant_records::migrate::MigrationError;
use provenant_records::run::CanonicalRequest;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// A sealed `writer-owned.json` record is version 1. The replacement lease
/// store is version 2; the marker names this target so an interrupted pass is
/// resumed by the next install.
pub const WRITER_OWNERSHIP_VERSION: u64 = 1;
pub const LEASE_STORE_VERSION: u64 = 2;

const RENAMED_ATTEMPT_FILES: [(&str, &str); 4] = [
    ("handoff.json", "declaration.json"),
    (
        "handoff.provider-written.json",
        "declaration.provider-written.json",
    ),
    (
        "handoff.provider-written.unsafe",
        "declaration.provider-written.unsafe",
    ),
    ("handoff.settlement-seal", "declaration.settlement-seal"),
];

fn migrate_attempt_file_name(
    directory: &Directory,
    from: &str,
    to: &str,
) -> Result<bool, MigrationError> {
    match directory.metadata_at(OsStr::new(from), false) {
        Ok(_) => {}
        Err(error) if error.is_not_found() => return Ok(false),
        Err(error) => return Err(MigrationError::new(error.to_string())),
    }
    directory
        .rename_noreplace(OsStr::new(from), directory, OsStr::new(to))
        .map_err(|error| MigrationError::new(error.to_string()))?;
    directory
        .sync()
        .map_err(|error| MigrationError::new(error.to_string()))?;
    Ok(true)
}

/// The legacy sealed launch record. Only this migration decodes it; no live
/// path writes it again.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct LegacyWriterOwnership {
    #[serde(default, flatten)]
    pub extra: provenant_records::ExtraFields,
    pub schema_version: u64,
    pub lane_owned: bool,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub owner: Option<provenant_confinement::worktrees::WorktreeOwner>,
}

/// Locate the worktree slot named by an attempt's sealed launch request. The
/// slot is the one place a confinement reader looks for `lease.json`, so the
/// migrated lease must be published there and nowhere else.
fn slot_for_request(state_root: &Path, directory: &Directory) -> Option<PathBuf> {
    let raw = crate::artifacts::read_sealed(directory, "request.json", crate::RECORD_LIMIT)
        .ok()
        .flatten()?;
    let request: CanonicalRequest = crate::db::decode(&raw).ok()?;
    let writer = request.task.writer?;
    let project: ProjectId = writer.custody_project?;
    Some(
        state_root
            .join("worktrees")
            .join(project.to_string())
            .join(state_dir_name(&writer.worktree)),
    )
}

/// Pure transform of one sealed ownership record. A record that is not owned
/// by a lane has no lease; a record already at the target version is left as
/// it was. The caller removes the old record and publishes the new one under
/// the attempt's writer lock.
pub(crate) fn migrate(
    from: u64,
    to: u64,
    record: &LegacyWriterOwnership,
) -> Result<Option<WorktreeLease>, MigrationError> {
    if from == to {
        return Ok(None);
    }
    if (from, to) != (WRITER_OWNERSHIP_VERSION, LEASE_STORE_VERSION) {
        return Err(MigrationError::new(format!(
            "unsupported writer ownership migration {from} -> {to}"
        )));
    }
    if !record.lane_owned {
        return Ok(None);
    }
    let Some(owner) = record.owner.as_ref() else {
        return Ok(None);
    };
    let Some(holder) = owner.attempt_id else {
        // An adopted human checkout has no attempt to hold a lease.
        return Ok(None);
    };
    Ok(Some(WorktreeLease {
        holder,
        since: owner.created_at,
        sharing: Sharing::Inherit,
    }))
}

/// Bring an existing run database to the current schema during cut-over.
pub fn migrate_database(state_root: &Path) -> Result<(), MigrationError> {
    let path = state_root.join("run.sqlite3");
    if !path.exists() {
        return Ok(());
    }
    let db = provenant_sqlite::open_connection(&path, false)
        .map_err(|error| MigrationError::new(error.to_string()))?;
    provenant_sqlite::ensure_schema(&db, crate::db::SCHEMA)
        .map_err(|error| MigrationError::new(error.to_string()))
}

/// Check candidate schema compatibility on a private copy, then probe the
/// destination's write transaction without leaving a run row behind.
pub fn preflight_database(state_root: &Path) -> Result<(), MigrationError> {
    use rusqlite::backup::{Backup, StepResult};

    let path = state_root.join("run.sqlite3");
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Err(MigrationError::new("run database is not a regular file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }

    let source = provenant_sqlite::open_connection(&path, true)
        .map_err(|error| MigrationError::new(error.to_string()))?;
    let version = provenant_sqlite::stored_version(&source)
        .map_err(|error| MigrationError::new(error.to_string()))?;
    if version == crate::db::SCHEMA.version {
        provenant_sqlite::check_version(&source, crate::db::SCHEMA)
            .map_err(|error| MigrationError::new(error.to_string()))?;
    } else {
        provenant_sqlite::check_format(&source, crate::db::SCHEMA)
            .map_err(|error| MigrationError::new(error.to_string()))?;

        let mut candidate = rusqlite::Connection::open_in_memory()
            .map_err(|error| MigrationError::new(error.to_string()))?;
        {
            let backup = Backup::new(&source, &mut candidate)
                .map_err(|error| MigrationError::new(error.to_string()))?;
            loop {
                match backup
                    .step(128)
                    .map_err(|error| MigrationError::new(error.to_string()))?
                {
                    StepResult::Done => break,
                    StepResult::More => {}
                    StepResult::Busy | StepResult::Locked => {
                        return Err(MigrationError::new(
                            "run database changed during install preflight; retry the install",
                        ));
                    }
                    _ => {
                        return Err(MigrationError::new(
                            "SQLite backup returned an unknown state",
                        ));
                    }
                }
            }
        }
        provenant_sqlite::ensure_schema(&candidate, crate::db::SCHEMA)
            .map_err(|error| MigrationError::new(error.to_string()))?;
    }

    probe_database_write(&path)
}

fn probe_database_write(path: &Path) -> Result<(), MigrationError> {
    let db = provenant_sqlite::open_connection(path, false)
        .map_err(|error| MigrationError::new(format!("run database writable open: {error}")))?;
    let random = provenant_os::fs::temporary_name()
        .map_err(|error| MigrationError::new(error.to_string()))?;
    let suffix = random
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    db.execute_batch("BEGIN IMMEDIATE")
        .map_err(|error| MigrationError::new(format!("run database write lock: {error}")))?;
    // The probe commits a real write without depending on any run table, so
    // it holds for a fresh (empty) store as well as an old or current one.
    let table = format!("preflight_probe_{suffix}");
    let write = (|| -> rusqlite::Result<()> {
        db.execute_batch(&format!(
            "CREATE TABLE \"{table}\" (value INTEGER); DROP TABLE \"{table}\";"
        ))?;
        db.execute_batch("COMMIT")
    })();
    if let Err(error) = write {
        let _ = db.execute_batch("ROLLBACK");
        return Err(MigrationError::new(format!(
            "run database write probe: {error}"
        )));
    }
    Ok(())
}

/// Check the file transforms in the run-store cut-over without renaming or
/// deleting evidence. The actual cut-over repeats these checks under its locks.
pub fn preflight_store(state_root: &Path) -> Result<(), MigrationError> {
    let attempts = state_root.join("attempts");
    let entries = match std::fs::read_dir(&attempts) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let attempts_directory = Directory::open_anchor(&attempts)
        .map_err(|error| MigrationError::new(error.to_string()))?;
    preflight_migration_marker(
        &attempts_directory,
        &format!("migrating-{LEASE_STORE_VERSION}"),
    )?;
    attempts_directory
        .probe_writable()
        .map_err(|error| MigrationError::new(format!("{}: {error}", attempts.display())))?;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if AttemptId::parse(&name).is_err() {
            continue;
        }
        let directory = Directory::open_anchor(&entry.path())
            .map_err(|error| MigrationError::new(error.to_string()))?;
        let writer_lock_exists = directory
            .probe_lock_openable(OsStr::new("writer.lock"))
            .map_err(|error| {
                MigrationError::new(format!(
                    "{}: writer lock cannot be opened: {error}",
                    entry.path().display()
                ))
            })?;
        let mut will_modify = false;
        for (from, to) in RENAMED_ATTEMPT_FILES {
            let source = match directory.metadata_at(OsStr::new(from), false) {
                Ok(metadata) if metadata.kind == FileKind::Regular => true,
                Ok(_) => {
                    return Err(MigrationError::new(format!(
                        "{}: {from} is not a regular file",
                        entry.path().display()
                    )));
                }
                Err(error) if error.is_not_found() => false,
                Err(error) => return Err(MigrationError::new(error.to_string())),
            };
            if source {
                will_modify = true;
                match directory.metadata_at(OsStr::new(to), false) {
                    Ok(_) => {
                        return Err(MigrationError::new(format!(
                            "{}: both {from} and {to} exist; the attempt artifact rename cannot proceed",
                            entry.path().display()
                        )));
                    }
                    Err(error) if error.is_not_found() => {}
                    Err(error) => return Err(MigrationError::new(error.to_string())),
                }
            }
        }
        if let Some(raw) =
            crate::artifacts::read_sealed(&directory, "writer-owned.json", crate::RECORD_LIMIT)
                .map_err(|error| MigrationError::new(error.to_string()))?
        {
            let ownership: LegacyWriterOwnership =
                crate::db::decode(&raw).map_err(|error| MigrationError::new(error.to_string()))?;
            if ownership.schema_version == WRITER_OWNERSHIP_VERSION {
                will_modify = true;
                if migrate(WRITER_OWNERSHIP_VERSION, LEASE_STORE_VERSION, &ownership)?.is_some() {
                    let slot = slot_for_request(state_root, &directory).ok_or_else(|| {
                        MigrationError::new(format!(
                            "{}: no sealed writer slot for migrated lease",
                            entry.path().display()
                        ))
                    })?;
                    let slot_directory = Directory::open_anchor(&slot).map_err(|error| {
                        MigrationError::new(format!("{}: {error}", slot.display()))
                    })?;
                    slot_directory
                        .probe_lock_openable(OsStr::new("writer.lock"))
                        .map_err(|error| {
                            MigrationError::new(format!(
                                "{}: slot writer lock cannot be opened: {error}",
                                slot.display()
                            ))
                        })?;
                    slot_directory.probe_writable().map_err(|error| {
                        MigrationError::new(format!(
                            "{}: lease destination: {error}",
                            slot.display()
                        ))
                    })?;
                }
            }
        }
        if will_modify || !writer_lock_exists {
            directory.probe_writable().map_err(|error| {
                MigrationError::new(format!("{}: {error}", entry.path().display()))
            })?;
        }
    }
    Ok(())
}

fn preflight_migration_marker(directory: &Directory, name: &str) -> Result<(), MigrationError> {
    match directory.metadata_at(OsStr::new(name), false) {
        Ok(metadata) if metadata.kind == FileKind::Regular => Ok(()),
        Ok(_) => Err(MigrationError::new(format!(
            "{} is not a regular migration marker",
            name
        ))),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(MigrationError::new(error.to_string())),
    }
}

/// One cut-over for the run store. Every attempt's sealed ownership record is
/// rewritten under that attempt's writer lock. A `migrating-<to>` marker makes
/// an interrupted pass resumable, and records already converted are skipped.
pub fn migrate_store(state_root: &Path) -> Result<Vec<String>, MigrationError> {
    let attempts = state_root.join("attempts");
    let mut changed = Vec::new();
    let entries = match std::fs::read_dir(&attempts) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(changed),
        Err(error) => return Err(error.into()),
    };
    let attempts_directory = Directory::open_anchor(&attempts)
        .map_err(|error| MigrationError::new(error.to_string()))?;
    let marker = format!("migrating-{LEASE_STORE_VERSION}");
    attempts_directory
        .atomic_write(
            OsStr::new(&marker),
            ".migrating-",
            b"",
            PublishMode::Replace,
        )
        .and_then(|publication| publication.require_durable())
        .map_err(|error| MigrationError::new(error.to_string()))?;
    let result = (|| -> Result<(), MigrationError> {
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if AttemptId::parse(&name).is_err() {
                continue;
            }
            let directory = Directory::open_anchor(&entry.path())
                .map_err(|error| MigrationError::new(error.to_string()))?;
            let _lock = directory
                .try_lock(OsStr::new("writer.lock"), LockMode::Exclusive)
                .map_err(|error| {
                    MigrationError::new(format!("{}: writer lock: {error}", entry.path().display()))
                })?;
            for (from, to) in RENAMED_ATTEMPT_FILES {
                if migrate_attempt_file_name(&directory, from, to)? {
                    changed.push(entry.path().join(from).display().to_string());
                }
            }
            let Some(raw) =
                crate::artifacts::read_sealed(&directory, "writer-owned.json", crate::RECORD_LIMIT)
                    .map_err(|error| MigrationError::new(error.to_string()))?
            else {
                continue;
            };
            let ownership: LegacyWriterOwnership =
                crate::db::decode(&raw).map_err(|error| MigrationError::new(error.to_string()))?;
            if ownership.schema_version != WRITER_OWNERSHIP_VERSION {
                // A future writer, or a record already handled by a resumed
                // pass, is never rewritten.
                continue;
            }
            let lease = migrate(WRITER_OWNERSHIP_VERSION, LEASE_STORE_VERSION, &ownership)?;
            // Publish the replacement before removing the old record: a
            // failure here must leave the ownership evidence for a resumed
            // pass, never an attempt with neither record. The lease goes to
            // the worktree slot, the one path confinement reads; there is no
            // second lease in the attempt directory.
            if let Some(lease) = lease {
                let slot = slot_for_request(state_root, &directory).ok_or_else(|| {
                    MigrationError::new(format!(
                        "{}: no sealed writer slot for migrated lease",
                        entry.path().display()
                    ))
                })?;
                let slot_directory = Directory::open_anchor(&slot)
                    .map_err(|error| MigrationError::new(error.to_string()))?;
                let _slot_lock = slot_directory
                    .try_lock(OsStr::new("writer.lock"), LockMode::Exclusive)
                    .map_err(|error| {
                        MigrationError::new(format!(
                            "{}: slot writer lock: {error}",
                            slot.display()
                        ))
                    })?;
                let bytes = serde_json::to_vec(&lease)
                    .map_err(|error| MigrationError::new(error.to_string()))?;
                slot_directory
                    .atomic_write(
                        OsStr::new(LEASE_FILE),
                        ".lease-",
                        &bytes,
                        PublishMode::Replace,
                    )
                    .and_then(|publication| publication.require_durable())
                    .map_err(|error| MigrationError::new(error.to_string()))?;
                changed.push(lease_path(&slot).display().to_string());
            }
            directory
                .unlink(OsStr::new("writer-owned.json"))
                .map_err(|error| MigrationError::new(error.to_string()))?;
            changed.push(entry.path().join("writer-owned.json").display().to_string());
        }
        Ok(())
    })();
    result?;
    attempts_directory
        .unlink(OsStr::new(&marker))
        .map_err(|error| MigrationError::new(error.to_string()))?;
    attempts_directory
        .sync()
        .map_err(|error| MigrationError::new(error.to_string()))?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use provenant_confinement::worktrees::{WorktreeOrigin, WorktreeOwner};
    use provenant_core::{HostId, WallTime};

    #[test]
    fn unsupported_run_schema_is_refused_without_rewriting_it() {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let path = canonical_root.join("run.sqlite3");
        std::fs::File::create(&path).unwrap();
        let db = provenant_sqlite::open_connection(&path, false).unwrap();
        db.execute_batch("CREATE TABLE evidence (value TEXT); INSERT INTO evidence VALUES ('kept'); PRAGMA user_version=16;").unwrap();
        drop(db);

        assert!(migrate_database(&canonical_root).is_err());
        let db = provenant_sqlite::open_connection(&path, false).unwrap();
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        let evidence: String = db
            .query_row("SELECT value FROM evidence", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 16);
        assert_eq!(evidence, "kept");
    }

    #[test]
    fn writable_open_keeps_schema_17_until_the_install_cutover()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir()?;
        let context = crate::tests::context(root.path())?;
        let state_root = context.state_root.as_path();
        std::fs::create_dir_all(state_root)?;
        // `create_dir_all` follows the process umask; the run store requires a
        // private root even when the test runner uses a permissive umask.
        std::fs::set_permissions(state_root, std::fs::Permissions::from_mode(0o700))?;
        let path = state_root.join("run.sqlite3");
        let db = rusqlite::Connection::open(&path)?;
        db.execute_batch(crate::db::SCHEMA.sql)?;
        db.execute_batch(
            "ALTER TABLE attempts ADD COLUMN sealed INTEGER NOT NULL DEFAULT 0 CHECK(sealed IN (0,1));
             ALTER TABLE attempts ADD COLUMN repository TEXT;
             ALTER TABLE attempts ADD COLUMN head TEXT;
             DROP TRIGGER immutable_terminal_update;
             CREATE TRIGGER immutable_terminal_update
              BEFORE UPDATE OF rowid,oid,_rowid_,sequence,id,project,graph,node,attempt,digest,actor,operation,number,continues,refused,revision,terminal,record,sealed,repository,head ON attempts
              WHEN OLD.terminal=1
              BEGIN SELECT RAISE(ABORT,'terminal attempt is immutable'); END;
             PRAGMA user_version=17;
             INSERT INTO attempts (id,project,graph,node,attempt,digest,actor,operation,number,operation_record,revision,terminal,record,sealed,repository,head)
             VALUES ('a','p','g','n',1,'d','actor','op',1,x'7b7d',1,1,x'7b7d',1,'repo','head');",
        )?;
        drop(db);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;

        let clock = provenant_os::clock::SystemClock::new();
        let cancel = provenant_core::CancelToken::new();
        let call = crate::Request {
            clock: &clock,
            cancel: &cancel,
        };
        {
            let store = crate::RunStore::open(&context, &call)?;
            let row: (String, Vec<u8>) =
                store
                    .db
                    .query_row("SELECT id, record FROM attempts WHERE id='a'", [], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;
            assert_eq!(row.0, "a");
            assert_eq!(row.1, b"{}".to_vec());
            store.write(&call, |db| {
                db.execute(
                    "INSERT INTO cursors (project,actor,selection,sequence) VALUES ('p','a','s',0)",
                    [],
                )?;
                Ok(())
            })?;
            assert_eq!(provenant_sqlite::stored_version(&store.db)?, 17);
            let sealed: i64 =
                store
                    .db
                    .query_row("SELECT sealed FROM attempts WHERE id='a'", [], |row| {
                        row.get(0)
                    })?;
            assert_eq!(sealed, 1);
        }

        {
            let reader = crate::RunStore::open_read_only(&context, &call)?.ok_or("run store")?;
            assert_eq!(provenant_sqlite::stored_version(&reader.db)?, 17);
        }

        // Only the install-owned cut-over removes the obsolete columns and
        // advances the base after live run-store guardians have drained.
        migrate_database(state_root)?;
        let store = crate::RunStore::open(&context, &call)?;
        let row: (String, Vec<u8>) =
            store
                .db
                .query_row("SELECT id, record FROM attempts WHERE id='a'", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
        assert_eq!(row.0, "a");
        assert_eq!(row.1, b"{}".to_vec());
        let version = provenant_sqlite::stored_version(&store.db)?;
        assert_eq!(version, 18);
        for column in ["sealed", "repository", "head"] {
            let exists: bool = store.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('attempts') WHERE name=?1)",
                [column],
                |row| row.get(0),
            )?;
            assert!(!exists, "obsolete column remains: {column}");
        }
        Ok(())
    }

    #[test]
    fn preflight_migrates_a_copy_and_keeps_the_source_at_17()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let path = state_root.join("run.sqlite3");
        let db = rusqlite::Connection::open(&path)?;
        db.execute_batch(crate::db::SCHEMA.sql)?;
        db.execute_batch(
            "ALTER TABLE attempts ADD COLUMN sealed INTEGER NOT NULL DEFAULT 0 CHECK(sealed IN (0,1));
             ALTER TABLE attempts ADD COLUMN repository TEXT;
             ALTER TABLE attempts ADD COLUMN head TEXT;
             DROP TRIGGER immutable_terminal_update;
             CREATE TRIGGER immutable_terminal_update
              BEFORE UPDATE OF rowid,oid,_rowid_,sequence,id,project,graph,node,attempt,digest,actor,operation,number,continues,refused,revision,terminal,record,sealed,repository,head ON attempts
              WHEN OLD.terminal=1
              BEGIN SELECT RAISE(ABORT,'terminal attempt is immutable'); END;
             PRAGMA user_version=17;",
        )?;
        drop(db);

        preflight_database(&state_root)?;
        let db = provenant_sqlite::open_connection(&path, true)?;
        assert_eq!(provenant_sqlite::stored_version(&db)?, 17);
        let attempts: i64 = db.query_row("SELECT count(*) FROM attempts", [], |row| row.get(0))?;
        assert_eq!(attempts, 0, "preflight left a run row behind");
        Ok(())
    }

    #[test]
    fn preflight_accepts_a_fresh_empty_run_database() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let path = state_root.join("run.sqlite3");
        std::fs::File::create(&path)?;

        preflight_database(&state_root)?;

        let db = provenant_sqlite::open_connection(&path, true)?;
        assert_eq!(provenant_sqlite::stored_version(&db)?, 0);
        let tables: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='table'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(tables, 0, "preflight left a table in a fresh store");
        Ok(())
    }

    #[test]
    fn preflight_checks_write_transactions_for_a_current_run_database()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        if provenant_os::fs::effective_uid() == 0 {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let path = state_root.join("run.sqlite3");
        let db = rusqlite::Connection::open(&path)?;
        provenant_sqlite::ensure_schema(&db, crate::db::SCHEMA)?;
        drop(db);
        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o500))?;

        let result = preflight_database(&state_root);

        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700))?;
        assert!(
            result.is_err(),
            "read-only destination passed writable preflight"
        );
        let db = provenant_sqlite::open_connection(&path, true)?;
        assert_eq!(
            provenant_sqlite::stored_version(&db)?,
            crate::db::SCHEMA.version
        );
        Ok(())
    }

    #[test]
    fn preflight_refuses_a_read_only_wal_file() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        if provenant_os::fs::effective_uid() == 0 {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let path = state_root.join("run.sqlite3");
        let db = rusqlite::Connection::open(&path)?;
        provenant_sqlite::ensure_schema(&db, crate::db::SCHEMA)?;
        provenant_sqlite::enable_wal(&db).unwrap();
        db.execute_batch(
            "CREATE TABLE preflight_setup (value INTEGER); DROP TABLE preflight_setup;",
        )?;
        let mut wal = path.as_os_str().to_os_string();
        wal.push("-wal");
        let wal = std::path::PathBuf::from(wal);
        let mut shm = path.as_os_str().to_os_string();
        shm.push("-shm");
        let shm = std::path::PathBuf::from(shm);
        assert!(wal.exists(), "fixture did not retain the SQLite WAL");
        assert!(
            shm.exists(),
            "fixture did not retain the SQLite shared memory"
        );
        std::fs::set_permissions(&wal, std::fs::Permissions::from_mode(0o400))?;
        std::fs::set_permissions(&shm, std::fs::Permissions::from_mode(0o600))?;
        let reader = provenant_sqlite::open_connection(&path, true)?;
        provenant_sqlite::check_version(&reader, crate::db::SCHEMA)?;
        drop(reader);

        let result = preflight_database(&state_root);

        std::fs::set_permissions(&wal, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(&shm, std::fs::Permissions::from_mode(0o600))?;
        assert!(result.is_err(), "read-only WAL passed writable preflight");
        drop(db);
        Ok(())
    }

    #[test]
    fn preflight_refuses_a_live_run_database_writer() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let path = state_root.join("run.sqlite3");
        let writer = rusqlite::Connection::open(&path)?;
        provenant_sqlite::ensure_schema(&writer, crate::db::SCHEMA)?;
        provenant_sqlite::enable_wal(&writer).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE")?;

        let result = provenant_sqlite::with_busy_timeout(std::time::Duration::ZERO, || {
            preflight_database(&state_root)
        });

        writer.execute_batch("ROLLBACK")?;
        assert!(result.is_err(), "preflight passed a contended run database");
        Ok(())
    }

    #[test]
    fn preflight_refuses_a_non_file_run_migration_marker() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let attempts = state_root.join("attempts");
        std::fs::create_dir_all(attempts.join(format!("migrating-{LEASE_STORE_VERSION}")))?;

        assert!(preflight_store(&state_root).is_err());
        Ok(())
    }

    #[test]
    fn preflight_refuses_a_nonregular_attempt_writer_lock() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let attempt = state_root
            .join("attempts")
            .join(AttemptId::from_bytes([23; 16]).to_string());
        std::fs::create_dir_all(attempt.join("writer.lock"))?;
        std::fs::write(attempt.join("handoff.json"), b"legacy")?;

        let result = preflight_store(&state_root);

        assert!(result.is_err(), "nonregular writer lock passed preflight");
        assert!(attempt.join("writer.lock").is_dir());
        assert!(attempt.join("handoff.json").exists());
        Ok(())
    }

    #[test]
    fn preflight_refuses_a_nonregular_slot_writer_lock() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let holder = AttemptId::from_bytes([24; 16]);
        let attempt = state_root.join("attempts").join(holder.to_string());
        std::fs::create_dir_all(&attempt)?;
        let directory = Directory::open_anchor(&attempt)?;
        write_ownership(&directory, true, Some(holder));
        let slot = write_slot_request(&state_root, &directory);
        std::fs::create_dir(slot.join("writer.lock"))?;

        let result = preflight_store(&state_root);

        assert!(
            result.is_err(),
            "nonregular slot writer lock passed preflight"
        );
        assert!(attempt.join("writer-owned.json").exists());
        assert!(slot.join("writer.lock").is_dir());
        Ok(())
    }

    #[test]
    fn preflight_checks_attempt_and_slot_write_directories()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        if provenant_os::fs::effective_uid() == 0 {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let holder = AttemptId::from_bytes([21; 16]);
        let attempt = state_root.join("attempts").join(holder.to_string());
        std::fs::create_dir_all(&attempt)?;
        std::fs::write(attempt.join("handoff.json"), b"legacy")?;
        std::fs::set_permissions(&attempt, std::fs::Permissions::from_mode(0o500))?;
        let result = preflight_store(&state_root);
        std::fs::set_permissions(&attempt, std::fs::Permissions::from_mode(0o700))?;
        assert!(
            result.is_err(),
            "read-only artifact directory passed preflight"
        );

        let slot_attempt = state_root
            .join("attempts")
            .join(AttemptId::from_bytes([22; 16]).to_string());
        std::fs::create_dir_all(&slot_attempt)?;
        let directory = Directory::open_anchor(&slot_attempt)?;
        write_ownership(&directory, true, Some(AttemptId::from_bytes([22; 16])));
        let slot = write_slot_request(&state_root, &directory);
        std::fs::set_permissions(&slot, std::fs::Permissions::from_mode(0o500))?;
        let result = preflight_store(&state_root);
        std::fs::set_permissions(&slot, std::fs::Permissions::from_mode(0o700))?;
        assert!(
            result.is_err(),
            "read-only lease destination passed preflight"
        );
        Ok(())
    }

    #[test]
    fn preflight_refuses_artifact_rename_collision_without_changing_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let state_root = std::fs::canonicalize(root.path())?;
        let attempt = state_root
            .join("attempts")
            .join(AttemptId::from_bytes([12; 16]).to_string());
        std::fs::create_dir_all(&attempt)?;
        let old = attempt.join("handoff.json");
        let new = attempt.join("declaration.json");
        std::fs::write(&old, b"old")?;
        std::fs::write(&new, b"new")?;

        assert!(preflight_store(&state_root).is_err());
        assert_eq!(std::fs::read(old)?, b"old");
        assert_eq!(std::fs::read(new)?, b"new");
        Ok(())
    }

    fn owner(holder: Option<AttemptId>) -> WorktreeOwner {
        WorktreeOwner {
            attempt_id: holder,
            operation_id: None,
            branch: "slice/E1-33".to_owned(),
            base: "origin/main".to_owned(),
            host: HostId::from_bytes([3; 16]),
            created_at: WallTime::from_unix_seconds(1_700_000_000).expect("wall time"),
            origin: WorktreeOrigin::Lane,
            label: None,
            reference: None,
        }
    }

    fn write_ownership(directory: &Directory, lane_owned: bool, holder: Option<AttemptId>) {
        let record = LegacyWriterOwnership {
            extra: Default::default(),
            schema_version: WRITER_OWNERSHIP_VERSION,
            lane_owned,
            owner: Some(owner(holder)),
        };
        let bytes = crate::db::bytes(&record).expect("encode ownership");
        crate::artifacts::seal(directory, "writer-owned.json", &bytes, crate::RECORD_LIMIT)
            .expect("seal ownership");
    }

    /// Seal the launch request that names the one worktree slot, and create it.
    fn write_slot_request(root: &Path, directory: &Directory) -> PathBuf {
        let submission = crate::tests::input();
        let project = ProjectId::from_bytes([3; 16]);
        let worktree = root.join("bound-worktree");
        let mut request = submission.request;
        request.task.writer = Some(provenant_records::run::WriterRequest {
            extra: Default::default(),
            custody_project: Some(project),
            project: root.to_path_buf(),
            worktree: worktree.clone(),
        });
        let bytes = crate::db::bytes(&request).expect("encode request");
        crate::artifacts::seal(directory, "request.json", &bytes, crate::RECORD_LIMIT)
            .expect("seal request");
        let slot = root
            .join("worktrees")
            .join(project.to_string())
            .join(state_dir_name(&worktree));
        std::fs::create_dir_all(&slot).expect("create slot");
        slot
    }

    #[test]
    fn writer_owned_reads_as_lease() {
        let root = tempfile::tempdir().expect("tempdir");
        let holder = AttemptId::from_bytes([7; 16]);
        let attempt = root.path().join("attempts").join(holder.to_string());
        std::fs::create_dir_all(&attempt).expect("attempt dir");
        let directory = Directory::open_anchor(&attempt).expect("attempt anchor");
        write_ownership(&directory, true, Some(holder));
        let slot = write_slot_request(root.path(), &directory);

        let changed = migrate_store(root.path()).expect("migrate");
        assert!(changed.iter().any(|path| path.ends_with("lease.json")));
        assert!(
            !attempt.join("writer-owned.json").exists(),
            "old ownership record was replaced"
        );
        assert!(
            !attempt.join("lease.json").exists(),
            "no second lease is written into the attempt directory"
        );
        let bytes = std::fs::read(slot.join(LEASE_FILE)).expect("slot lease exists");
        let lease: WorktreeLease = serde_json::from_slice(&bytes).expect("decode lease");
        assert_eq!(lease.holder, holder);
        assert_eq!(lease.since, owner(Some(holder)).created_at);
        assert_eq!(lease.sharing, Sharing::Inherit);
        assert!(
            !root.path().join("attempts").join("migrating-2").exists(),
            "marker removed after the cut-over"
        );

        let again = migrate_store(root.path()).expect("migrate twice");
        assert!(again.is_empty(), "second pass changes nothing: {again:?}");
    }

    #[test]
    fn unowned_record_has_no_lease() {
        let root = tempfile::tempdir().expect("tempdir");
        let id = AttemptId::from_bytes([8; 16]);
        let attempt = root.path().join("attempts").join(id.to_string());
        std::fs::create_dir_all(&attempt).expect("attempt dir");
        let directory = Directory::open_anchor(&attempt).expect("attempt anchor");
        write_ownership(&directory, false, Some(id));

        migrate_store(root.path()).expect("migrate");
        assert!(!attempt.join("writer-owned.json").exists());
        assert!(!attempt.join("lease.json").exists());
    }

    #[test]
    fn cutover_renames_persisted_handoff_files_to_declaration() {
        let root = tempfile::tempdir().expect("tempdir");
        let id = AttemptId::from_bytes([10; 16]);
        let attempt = root.path().join("attempts").join(id.to_string());
        std::fs::create_dir_all(&attempt).expect("attempt dir");
        for (old, _) in RENAMED_ATTEMPT_FILES {
            std::fs::write(attempt.join(old), b"record").expect("old artifact");
        }

        migrate_store(root.path()).expect("cut-over");
        for (old, new) in RENAMED_ATTEMPT_FILES {
            assert!(!attempt.join(old).exists(), "old name {old} remains");
            assert_eq!(
                std::fs::read(attempt.join(new)).expect("renamed artifact"),
                b"record"
            );
        }
    }

    #[test]
    fn unsupported_version_pair_is_refused() {
        let record = LegacyWriterOwnership {
            extra: Default::default(),
            schema_version: WRITER_OWNERSHIP_VERSION,
            lane_owned: true,
            owner: Some(owner(Some(AttemptId::from_bytes([9; 16])))),
        };
        assert!(migrate(1, 3, &record).is_err());
        assert!(migrate(2, 1, &record).is_err());
    }
}
