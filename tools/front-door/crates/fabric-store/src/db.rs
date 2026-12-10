use crate::*;
use provenant_core::{CancelToken, Clock, StateRoot};
use provenant_os::changes::Scope;
#[cfg(test)]
use provenant_os::fs::Metadata;
use provenant_os::fs::{Directory, FsError, LockMode};
use rusqlite::{Connection, Transaction, TransactionBehavior};
#[cfg(test)]
use std::path::PathBuf;
use std::{
    ffi::{OsStr, OsString},
    marker::PhantomData,
    path::Component,
    rc::Rc,
};

/// Format-major base and additive steps for `fabric.sqlite3` and `host.sqlite3`.
pub(crate) const SCHEMA: provenant_sqlite::Schema = include!("schema.rs");

/// The database schema version this release opens.
pub const CURRENT_SCHEMA_VERSION: usize = SCHEMA.version as usize;

/// Validate the format, known base and steps without changing the database.
fn check_version(db: &Connection) -> Result<()> {
    provenant_sqlite::check_version(db, SCHEMA).map_err(Error::from)
}
fn enable_wal(db: &Connection) -> Result<()> {
    match provenant_sqlite::enable_wal(db) {
        Ok(()) => Ok(()),
        Err(provenant_sqlite::WalError::Unavailable(mode)) => Err(Error::JournalMode(mode)),
        Err(provenant_sqlite::WalError::Sqlite(error)) => Err(error.into()),
    }
}

pub struct Request<'a> {
    pub clock: &'a dyn Clock,
    pub cancel: &'a CancelToken,
}
impl Request<'_> {
    pub fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        Ok(())
    }
    /// The wait for an advisory lock that starts now: SQLite's busy timeout.
    pub fn lock_budget(&self) -> provenant_core::WaitBudget {
        provenant_sqlite::lock_budget(self.clock.mono_now())
    }
}

pub struct Store {
    pub(crate) db: Connection,
    pub(crate) state_root: StateRoot,
    database_path: std::path::PathBuf,
    /// Sessions whose answer hint is written once the enclosing commit lands.
    pub(crate) answered: std::cell::RefCell<Vec<String>>,
    // SQLite supports movable connections, but Fabric requires worker ownership.
    _owner: PhantomData<Rc<()>>,
}

/// What a committed write tells change watchers. A writer must choose: a write
/// a person or the board can see, or one only machinery reads.
pub(crate) const VISIBLE: &[Scope] = &[Scope::Inbox, Scope::Board];
pub(crate) const SILENT: &[Scope] = &[];
impl Store {
    /// No creation, migration, journal changes or retries. WAL and shared memory
    /// are opened read-only too; an unavailable WAL index fails closed.
    /// Filesystem calls are blocking. The deadline is checked between steps;
    /// callers needing a hard bound must run this off-thread with a timeout.
    pub fn open_read_only(root: &StateRoot, deadline: std::time::Instant) -> Result<Option<Self>> {
        Self::open_local_delivery(root, deadline, false)
    }

    /// Release the initial snapshot for a long-lived lane reader. Each SQL
    /// observation sees fresh WAL commits and request budgets bound operations.
    /// Call only on a store returned by `open_read_only`.
    pub fn live_read_only(mut self) -> Result<Self> {
        if !self.db.is_readonly("main")? {
            return Err(Error::Invalid("expected read-only store"));
        }
        self.db.execute_batch("ROLLBACK")?;
        self.db.progress_handler(0, None::<fn() -> bool>)?;
        Ok(self)
    }

    /// Open an existing store for bounded hook delivery updates.
    pub fn open_hook_delivery(
        root: &StateRoot,
        deadline: std::time::Instant,
    ) -> Result<Option<Self>> {
        Self::open_local_delivery(root, deadline, true)
    }

    pub(crate) fn open_local_delivery(
        root: &StateRoot,
        deadline: std::time::Instant,
        writable: bool,
    ) -> Result<Option<Self>> {
        Self::open_bounded_database(root, deadline, writable, "fabric.sqlite3", true)
    }

    pub(crate) fn open_read_only_host(
        root: &StateRoot,
        deadline: std::time::Instant,
    ) -> Result<Option<Self>> {
        Self::open_bounded_database(root, deadline, false, "host.sqlite3", false)
    }

    #[allow(clippy::disallowed_methods)]
    fn open_bounded_database(
        root: &StateRoot,
        deadline: std::time::Instant,
        writable: bool,
        database: &str,
        read_only_wal: bool,
    ) -> Result<Option<Self>> {
        crate::local_delivery::before(deadline)?;
        let open = || -> Result<Directory> {
            let state = Directory::open_anchor(root.as_path())?;
            private(&state, root.as_path())?;
            let fabric = state.open_verified_directory(OsStr::new("fabric"))?;
            private(&fabric, &root.as_path().join("fabric"))?;
            fabric.open_read(OsStr::new(database))?;
            Ok(fabric)
        };
        let fabric = match open() {
            Ok(fabric) => fabric,
            Err(Error::Filesystem(error)) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };
        let path = root.as_path().join("fabric");
        let names = ["", "-wal", "-shm", "-journal"]
            .map(|suffix| OsString::from(format!("{database}{suffix}")));
        provenant_sqlite::check_companions(&fabric, &names, Into::into, |name, _| {
            Error::UnsafePath(path.join(name))
        })?;
        let path = path.join(database);
        let database_path = path.clone();
        let mut db = if writable {
            provenant_sqlite::open_connection(&path, false)?
        } else if read_only_wal {
            provenant_sqlite::open_read_only_connection(&path)?
        } else {
            provenant_sqlite::open_connection(&path, true)?
        };
        // SQLite runs no progress handler while it waits on a lock, so the
        // caller's deadline also caps the busy timeout.
        db.busy_timeout(
            provenant_sqlite::busy_timeout()
                .min(deadline.saturating_duration_since(std::time::Instant::now())),
        )?;
        db.progress_handler(100, Some(move || std::time::Instant::now() >= deadline))?;
        // Filesystem discovery was validated before this connection opened.
        if writable {
            provenant_sqlite::retain_read_only_wal(&db)?;
        } else {
            // Pin the answer walk to one snapshot despite concurrent writes.
            db.execute_batch("BEGIN")?;
        }
        let store = Self {
            db,
            state_root: root.clone(),
            database_path,
            answered: Default::default(),
            _owner: PhantomData,
        };
        check_version(&store.db)?;
        crate::local_delivery::before(deadline)?;
        Ok(Some(store))
    }

    /// Open existing owner state without creating directories, databases or migrations.
    /// SQLite may create its own WAL companions for an existing database.
    pub fn open_existing(root: &StateRoot, request: &Request<'_>) -> Result<Self> {
        request.check()?;
        let mut directory = Directory::root(true)?;
        for part in root.as_path().components() {
            if let Component::Normal(name) = part {
                match directory.metadata_at(name, false) {
                    Err(error) if error.is_not_found() => return Err(Error::NotFound),
                    Err(error) => return Err(error.into()),
                    Ok(_) => {}
                }
                directory = checked_directory(&directory, name, None)?;
            }
        }
        private(&directory, root.as_path())?;
        let directory = directory.into_anchor()?;
        let name = OsStr::new("fabric");
        match directory.metadata_at(name, false) {
            Err(error) if error.is_not_found() => return Err(Error::NotFound),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let fabric = checked_directory(&directory, name, Some(directory.metadata()?.device))?;
        let path = root.as_path().join("fabric");
        private(&fabric, &path)?;
        match fabric.metadata_at(OsStr::new("fabric.sqlite3"), false) {
            Err(error) if error.is_not_found() => return Err(Error::NotFound),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        companions(&fabric, &path, "fabric.sqlite3")?;
        let database_path = path.join("fabric.sqlite3");
        let db = provenant_sqlite::open_connection(&database_path, true)?;
        if provenant_sqlite::stored_version(&db)? == 0 {
            return Err(Error::NotFound);
        }
        check_version(&db)?;
        Ok(Self {
            db,
            state_root: root.clone(),
            database_path,
            answered: Default::default(),
            _owner: PhantomData,
        })
    }

    pub fn open(root: &StateRoot, request: &Request<'_>) -> Result<Self> {
        Self::open_database(root, request, "fabric.sqlite3", true)
    }

    /// Files that change when owner commits append a Fabric event. The post-commit
    /// hint is lossy, so watchers also follow SQLite's event database companions.
    pub fn event_observation_paths(&self) -> Vec<std::path::PathBuf> {
        let mut paths = vec![self.database_path.clone()];
        for suffix in ["-wal", "-journal"] {
            let mut name = self
                .database_path
                .file_name()
                .unwrap_or_default()
                .to_os_string();
            name.push(suffix);
            paths.push(self.database_path.with_file_name(name));
        }
        paths.push(
            self.state_root
                .as_path()
                .join(provenant_core::changes::FILE_NAME),
        );
        paths
    }

    /// Host-only records live outside the exact coordination DB grants lanes
    /// receive. Reuse all directory, companion and migration checks.
    pub(crate) fn open_host(root: &StateRoot, request: &Request<'_>) -> Result<Self> {
        Self::open_database(root, request, "host.sqlite3", false)
    }

    fn open_database(
        root: &StateRoot,
        request: &Request<'_>,
        database: &str,
        lane_locks: bool,
    ) -> Result<Self> {
        request.check()?;
        let mut directory = Directory::root(true)?;
        for part in root.as_path().components() {
            if let Component::Normal(name) = part {
                match directory.metadata_at(name, false) {
                    Ok(_) => {}
                    Err(error) if error.is_not_found() => match directory.mkdir(name, 0o700) {
                        Ok(()) => directory.sync()?,
                        Err(error) if error.is_exists() => {}
                        Err(error) => return Err(error.into()),
                    },
                    Err(error) => return Err(error.into()),
                }
                directory = checked_directory(&directory, name, None)?;
            }
        }
        private(&directory, root.as_path())?;
        // Traversal from / may cross a local mount before the configured
        // state root. Pin supervisor's device policy to this validated handle,
        // without reopening ancestors or relaxing descendant checks.
        let directory = directory.into_anchor()?;
        match directory.metadata_at(OsStr::new("fabric"), false) {
            Ok(_) => {}
            Err(error) if error.is_not_found() => {
                match directory.mkdir(OsStr::new("fabric"), 0o700) {
                    Ok(()) => directory.sync()?,
                    Err(error) if error.is_exists() => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
        let fabric = checked_directory(
            &directory,
            OsStr::new("fabric"),
            Some(directory.metadata()?.device),
        )?;
        let path = root.as_path().join("fabric");
        private(&fabric, &path)?;
        // Lanes may write only the shared database files and `locks`, so the
        // shared database's initialisation lock lives there. Host-only
        // databases ignore that lane-writable directory and lock in `fabric`.
        let locks = if lane_locks {
            match fabric.mkdir(OsStr::new("locks"), 0o700) {
                Ok(()) => fabric.sync()?,
                Err(error) if error.is_exists() => {}
                Err(error) => return Err(error.into()),
            }
            let locks = checked_directory(
                &fabric,
                OsStr::new("locks"),
                Some(fabric.metadata()?.device),
            )?;
            private(&locks, &path.join("locks"))?;
            Some(locks)
        } else {
            None
        };
        let lock_directory = locks.as_ref().unwrap_or(&fabric);
        // SQLite serialises transactions, but first-file and WAL setup precede
        // them, and it never calls the busy handler on the switch to WAL.
        let lock_name = OsString::from(format!("{database}.init.lock"));
        // Concurrent non-exclusive O_CREAT opens can fail with ENOENT on macOS.
        match lock_directory.create_new(&lock_name) {
            Ok(_) => {}
            Err(error) if error.is_exists() => {}
            Err(error) => return Err(error.into()),
        }
        let _initialisation = lock_directory
            .lock(
                &lock_name,
                LockMode::Exclusive,
                request.lock_budget(),
                request.cancel,
                request.clock,
            )
            .map_err(|error| match error {
                FsError::LockTimeout { .. } => Error::Busy,
                FsError::Cancelled { .. } => Error::Cancelled,
                error => error.into(),
            })?;
        let db_path = path.join(database);
        match fabric.create_new(OsStr::new(database)) {
            Ok(file) => {
                file.sync()?;
                fabric.sync()?;
            }
            Err(error) if error.is_exists() => {}
            Err(error) => return Err(error.into()),
        }
        companions(&fabric, &path, database)?;
        let db = provenant_sqlite::open_connection(&db_path, false)?;
        // Refuse another format or missing base before journal-mode changes.
        provenant_sqlite::check_format(&db, SCHEMA).map_err(Error::from)?;
        enable_wal(&db)?;
        if database == "fabric.sqlite3" {
            provenant_sqlite::retain_read_only_wal(&db)?;
        }
        provenant_sqlite::ensure_schema(&db, SCHEMA).map_err(Error::from)?;
        Ok(Self {
            db,
            state_root: root.clone(),
            database_path: db_path,
            answered: Default::default(),
            _owner: PhantomData,
        })
    }
    /// Called after commit. The signal is a hint, so a failure never fails the write.
    pub(crate) fn signal_changes(&self, scopes: &[Scope]) {
        provenant_os::changes::hint(self.state_root.as_path(), scopes);
        for session in self.answered.take() {
            crate::answer_hint::mark(&self.state_root, &session);
        }
    }
    pub(crate) fn write<T>(
        &self,
        request: &Request<'_>,
        scopes: &[Scope],
        action: impl Fn(&Connection) -> Result<T>,
    ) -> Result<T> {
        if !self.db.is_autocommit() {
            return action(&self.db);
        }
        request.check()?;
        // BEGIN IMMEDIATE waits up to the busy timeout for the write lock.
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let value = action(&tx)?;
        tx.commit()?;
        self.signal_changes(scopes);
        Ok(value)
    }
}
fn private(directory: &Directory, path: &std::path::Path) -> Result<()> {
    let metadata = directory.metadata()?;
    if !provenant_sqlite::is_private(metadata) {
        return Err(Error::UnsafePath(path.into()));
    }
    Ok(())
}
fn companions(directory: &Directory, path: &std::path::Path, database: &str) -> Result<()> {
    let names = ["", "-wal", "-shm", "-journal"]
        .map(|suffix| OsString::from(format!("{database}{suffix}")));
    provenant_sqlite::check_companions(directory, &names, Into::into, |name, _| {
        Error::UnsafePath(path.join(name))
    })
}
#[cfg(test)]
fn companion(
    path: PathBuf,
    mut metadata: impl FnMut() -> provenant_os::fs::Result<Metadata>,
) -> Result<()> {
    provenant_sqlite::check_companion(&mut metadata, Into::into, |_| {
        Error::UnsafePath(path.clone())
    })
}

// The configured root may live on another local volume than `/`. Once there,
// Fabric descendants stay on that volume. Every component remains no-follow
// with the supervisor's stat/open/stat identity verification.
fn checked_directory(parent: &Directory, name: &OsStr, device: Option<u64>) -> Result<Directory> {
    provenant_sqlite::checked_directory(parent, name, device).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn companion_refuses_another_owner() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = Directory::open_anchor(temp.path())?;
        for name in [
            "fabric.sqlite3",
            "fabric.sqlite3-wal",
            "fabric.sqlite3-shm",
            "fabric.sqlite3-journal",
        ] {
            let metadata = Metadata {
                uid: provenant_os::fs::effective_uid().wrapping_add(1),
                ..directory.create_new(OsStr::new(name))?.metadata()?
            };
            let path = temp.path().join(name);
            assert!(matches!(
                companion(path.clone(), || Ok(metadata)),
                Err(Error::UnsafePath(p)) if p == path
            ));
        }
        Ok(())
    }

    #[test]
    fn companions_allow_a_safe_journal_and_refuse_a_symlink() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = Directory::open_anchor(temp.path())?;
        let path = temp.path().join("fabric.sqlite3-journal");
        // Entering WAL can leave a valid rollback journal for recovery.
        directory.create_new(OsStr::new("fabric.sqlite3-journal"))?;
        std::fs::write(&path, b"rollback journal data")?;
        companions(&directory, temp.path(), "fabric.sqlite3")?;
        directory.unlink(OsStr::new("fabric.sqlite3-journal"))?;
        std::os::unix::fs::symlink(temp.path().join("missing"), &path)?;
        let error = companions(&directory, temp.path(), "fabric.sqlite3").unwrap_err();
        assert!(matches!(&error, Error::UnsafePath(p) if p == &path));
        assert!(error.to_string().contains("fabric.sqlite3-journal"));
        Ok(())
    }

    #[test]
    fn refuses_a_vfs_that_cannot_enable_wal() {
        let db = Connection::open_in_memory().unwrap();
        assert!(matches!(enable_wal(&db), Err(Error::JournalMode(mode)) if mode == "memory"));
    }
}
