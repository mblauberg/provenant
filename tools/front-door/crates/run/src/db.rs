use crate::*;
use provenant_core::{ActorId, CancelToken, Clock, ProjectId, StateRoot, WaitBudget};
use provenant_os::fs::{Directory, FsError, LockGuard, LockMode};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::{
    ffi::OsStr,
    marker::PhantomData,
    path::{Component, Path},
    rc::Rc,
};

/// Identity and prompt-read authority verified by the calling edge. This store
/// does not infer identity from paths, the environment or provider records.
#[derive(Clone, Debug)]
pub struct ExecutionContext {
    pub state_root: StateRoot,
    pub project_id: ProjectId,
    pub actor_id: ActorId,
    pub read_prompts: bool,
}
/// The least time a launcher waits for a guardian to accept custody: the
/// guardian's own bound for reading the launch message.
pub const HANDSHAKE_FLOOR: std::time::Duration = std::time::Duration::from_secs(10);
pub struct Request<'a> {
    pub clock: &'a dyn Clock,
    pub cancel: &'a CancelToken,
}
impl Request<'_> {
    /// The wait for a run-store advisory lock or custody proof that starts
    /// now: the same allowance as SQLite's busy timeout.
    pub fn lock_budget(&self) -> WaitBudget {
        provenant_sqlite::lock_budget(self.clock.mono_now())
    }
    /// Custody ACK uses one bounded store-integrity allowance, without a
    /// separate launch retry window. Missing proof still refuses the transfer.
    ///
    /// The handshake is a process exchange, not a store lock wait, so it
    /// ignores a thread's scoped busy timeout and never drops below
    /// [`HANDSHAKE_FLOOR`]. A nonblocking status read that advances a graph
    /// scopes its store waits to zero; a zero handshake can never confirm a
    /// handoff and would leave the launched reservation fenced.
    pub fn handshake_budget(&self) -> WaitBudget {
        let timeout = provenant_sqlite::configured_busy_timeout().max(HANDSHAKE_FLOOR);
        WaitBudget::up_to(
            self.clock.mono_now(),
            provenant_core::DurationMicros::from_micros(
                u64::try_from(timeout.as_micros()).unwrap_or(u64::MAX),
            ),
        )
    }
    pub(crate) fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        Ok(())
    }
}
const RUN_DATABASE: &str = "run.sqlite3";

/// One connection, one owning thread. No transaction survives a call or
/// includes filesystem publication.
pub struct RunStore {
    pub(crate) db: Connection,
    pub(crate) root: Directory,
    pub(crate) context: ExecutionContext,
    pub(crate) writer_registry: std::path::PathBuf,
    pub(crate) repo_facts: provenant_confinement::worktrees::RepoFacts,
    pub(crate) policy: crate::admission::AdmissionPolicy,
    pub(crate) sealed_parent_network: Option<NetworkAccess>,
    /// This host's ID, stamped on new attempts when the edge supplies it.
    pub(crate) host: Option<provenant_core::HostId>,
    /// Set only in the detached settlement worker; see [`Self::writer_lock_wait`].
    pub(crate) settle_worker: bool,
    _owner: PhantomData<Rc<()>>,
}
impl RunStore {
    /// Bound child launches by the network sealed for their parent.
    pub fn with_sealed_parent_network(mut self, network: NetworkAccess) -> Self {
        self.sealed_parent_network = Some(network);
        self
    }
    /// Stamp new attempts and their events with this host. Supplied by the host
    /// composition edge; absent, the host stays unknown in the trace.
    pub fn with_host(mut self, host: provenant_core::HostId) -> Self {
        self.host = Some(host);
        self
    }
    /// Share the command's facts with admission, provider preparation and recovery.
    pub fn with_repo_facts(mut self, facts: &provenant_confinement::worktrees::RepoFacts) -> Self {
        self.repo_facts = facts.clone();
        self
    }

    pub fn repo_facts(&self) -> &provenant_confinement::worktrees::RepoFacts {
        &self.repo_facts
    }

    /// The trusted host config root owns worktree registrations and the host
    /// admission ledger even when this store contains nested runs. Supplied by
    /// the host composition edge.
    pub fn with_writer_registry(mut self, state: &std::path::Path) -> Self {
        self.writer_registry = state.to_owned();
        self
    }
    /// Run as the detached settlement worker, the one path that waits for
    /// another holder's writer lock.
    pub(crate) fn into_settle_worker(mut self) -> Self {
        self.settle_worker = true;
        self
    }
    /// How long to wait for another holder of a writer lock. Only the
    /// detached settlement worker waits, boundedly by the lock budget, to
    /// take recovery custody. Every other path tries the lock once and defers
    /// the step to that worker: a request must not stall, and the holder may
    /// be this very process through another description.
    pub(crate) fn writer_lock_wait(&self, call: &crate::Request<'_>) -> provenant_core::WaitBudget {
        if self.settle_worker {
            call.lock_budget()
        } else {
            provenant_core::WaitBudget::nonblocking(call.clock.mono_now())
        }
    }
    /// The host state root whose admission ledger and registrations this store
    /// reads, which is not its own directory inside a nested lane.
    pub fn writer_registry(&self) -> &std::path::Path {
        &self.writer_registry
    }

    /// SQLite and the post-commit host hint files that signal committed run changes.
    /// Subscribers register all paths before reading records; a hint may be skipped
    /// under contention, so the database companions remain in the observed set.
    pub fn observation_paths(&self) -> Vec<std::path::PathBuf> {
        let database = self.context.state_root.as_path().join("run.sqlite3");
        vec![
            database.clone(),
            database.with_file_name("run.sqlite3-wal"),
            database.with_file_name("run.sqlite3-journal"),
            self.context
                .state_root
                .as_path()
                .join(provenant_os::changes::FILE_NAME),
        ]
    }
    /// Opens an existing, initialised store without changing durable state.
    /// SQLite may create or update WAL/shared-memory companions.
    /// A missing store or schema is an empty read; unsupported versions fail.
    pub fn open_read_only(
        context: &ExecutionContext,
        request: &Request<'_>,
    ) -> Result<Option<Self>> {
        Self::open_read_only_mode(context, request, false)
    }

    /// [`Self::open_read_only`] with SQLite's busy wait bounded by `busy`, so a
    /// caller with its own deadline never waits past it on a contended store.
    pub fn open_read_only_within(
        context: &ExecutionContext,
        request: &Request<'_>,
        busy: std::time::Duration,
    ) -> Result<Option<Self>> {
        provenant_sqlite::with_busy_timeout(busy, || {
            Self::open_read_only_mode(context, request, false)
        })
    }

    /// Inspect an existing store, including committed WAL frames. SQLite may
    /// update read marks or create WAL/shared-memory companions of that store.
    /// Never create a database, initialise a schema or recover a journal.
    pub fn open_disk_read_only(
        context: &ExecutionContext,
        request: &Request<'_>,
    ) -> Result<Option<Self>> {
        Self::open_read_only_mode(context, request, true)
    }

    fn open_read_only_mode(
        context: &ExecutionContext,
        request: &Request<'_>,
        disk_report: bool,
    ) -> Result<Option<Self>> {
        request.check()?;
        let mut root = Directory::root(true)?;
        for component in context.state_root.as_path().components() {
            if let Component::Normal(name) = component {
                let opened = match root.open_directory(name) {
                    Ok(opened) => opened,
                    Err(error) if error.is_not_found() => return Ok(None),
                    Err(error) => return Err(error.into()),
                };
                root = opened;
            }
        }
        private_root(&root)?;
        let root = root.into_anchor()?;
        match root.metadata_at(OsStr::new("run.sqlite3"), false) {
            Ok(_) => {}
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        companions(&root, "run.sqlite3")?;
        if disk_report {
            match root.metadata_at(OsStr::new("run.sqlite3-journal"), false) {
                Ok(metadata) if metadata.size > 0 => {
                    return Err(RunError::Validation(
                        "run database has rollback journal data; terminal state is unknown in the disk report",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
        }
        let path = context.state_root.as_path().join("run.sqlite3");
        let db = provenant_sqlite::open_connection(&path, true)?;
        let version = provenant_sqlite::stored_version(&db)?;
        if version == 0 {
            return Ok(None);
        }
        provenant_sqlite::check_version(&db, schema_before_cutover(version))?;
        Ok(Some(Self {
            db,
            root,
            context: context.clone(),
            writer_registry: context.state_root.as_path().to_owned(),
            settle_worker: false,
            repo_facts: Default::default(),
            policy: Default::default(),
            sealed_parent_network: None,
            host: None,
            _owner: PhantomData,
        }))
    }

    pub fn open(context: &ExecutionContext, request: &Request<'_>) -> Result<Self> {
        request.check()?;
        let (root, db, _initialisation) =
            open_database(context.state_root.as_path(), RUN_DATABASE, SCHEMA, request)?;
        // Opens initialise the active base and apply compatible steps only.
        // The install cut-over owns every incompatible version change.
        let version = provenant_sqlite::stored_version(&db)?;
        provenant_sqlite::ensure_schema(&db, schema_before_cutover(version))?;
        Ok(Self {
            db,
            root,
            context: context.clone(),
            writer_registry: context.state_root.as_path().to_owned(),
            settle_worker: false,
            repo_facts: Default::default(),
            policy: Default::default(),
            sealed_parent_network: None,
            host: None,
            _owner: PhantomData,
        })
    }

    pub(crate) fn write<T>(
        &self,
        request: &Request<'_>,
        action: impl Fn(&Connection) -> Result<T>,
    ) -> Result<T> {
        let committed = immediate(&self.db, request, action)?;
        // A host hint follows every successful SQLite commit, so observers can
        // distinguish a durable commit from early WAL/journal activity.
        provenant_os::changes::hint(
            self.context.state_root.as_path(),
            &[provenant_os::changes::Scope::Board],
        );
        Ok(committed)
    }
}
/// One immediate transaction. BEGIN IMMEDIATE waits up to the busy timeout.
pub(crate) fn immediate<T>(
    db: &Connection,
    request: &Request<'_>,
    action: impl Fn(&Connection) -> Result<T>,
) -> Result<T> {
    request.check()?;
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let value = action(&tx)?;
    tx.commit()?;
    Ok(value)
}
/// Create the private directory chain and database file, then open it in WAL
/// mode with full synchronisation. Every component is identity-checked.
/// The caller must hold the returned lock through schema initialisation.
pub(crate) fn open_database(
    path: &Path,
    name: &str,
    schema: provenant_sqlite::Schema,
    request: &Request<'_>,
) -> Result<(Directory, Connection, LockGuard)> {
    let mut root = Directory::root(true)?;
    for component in path.components() {
        if let Component::Normal(part) = component {
            match root.metadata_at(part, false) {
                Ok(_) => {}
                Err(error) if error.is_not_found() => match root.mkdir(part, 0o700) {
                    Ok(()) => root.sync()?,
                    Err(error) if error.is_exists() => {}
                    Err(error) => return Err(error.into()),
                },
                Err(error) => return Err(error.into()),
            }
            root = provenant_sqlite::checked_directory(&root, part, None)?;
        }
    }
    private_root(&root)?;
    let root = root.into_anchor()?;
    // SQLite serialises transactions, but first-file and WAL setup precede them.
    let lock_name = format!("{name}.lock");
    prepare_database_lock(&root, &lock_name)?;
    let initialisation = root
        .lock(
            OsStr::new(&lock_name),
            LockMode::Exclusive,
            request.lock_budget(),
            request.cancel,
            request.clock,
        )
        .map_err(|error| match error {
            FsError::LockTimeout { .. } => RunError::Contention,
            FsError::Cancelled { .. } => RunError::Cancelled,
            error => error.into(),
        })?;
    match root.create_new(OsStr::new(name)) {
        Ok(file) => {
            file.sync()?;
            root.sync()?;
        }
        Err(e) if e.is_exists() => {}
        Err(e) => return Err(e.into()),
    }
    companions(&root, name)?;
    let db = provenant_sqlite::open_connection(&path.join(name), false)?;
    provenant_sqlite::check_format(&db, schema)?;
    match provenant_sqlite::enable_wal(&db) {
        Ok(()) => {}
        Err(provenant_sqlite::WalError::Unavailable(_)) => {
            return Err(RunError::Validation("WAL unavailable"));
        }
        Err(provenant_sqlite::WalError::Sqlite(error)) => return Err(error.into()),
    }
    Ok((root, db, initialisation))
}
fn prepare_database_lock(root: &Directory, lock_name: &str) -> Result<()> {
    // Concurrent non-exclusive O_CREAT opens can fail with ENOENT on macOS.
    // Establish the stable inode with exclusive creation before opening the lock.
    match root.create_new(OsStr::new(lock_name)) {
        Ok(_) => {}
        Err(error) if error.is_exists() => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Fence writable run-store opens, including admission and settlement by
/// already-running binaries. The caller keeps this through install cut-over.
pub fn try_run_store_open_exclusion(state_root: &Path) -> Result<LockGuard> {
    let root = Directory::open_anchor(state_root)?;
    let lock_name = format!("{RUN_DATABASE}.lock");
    prepare_database_lock(&root, &lock_name)?;
    match root.try_lock(OsStr::new(&lock_name), LockMode::Exclusive) {
        Err(FsError::LockTimeout { .. }) => Err(RunError::Contention),
        result => result.map_err(Into::into),
    }
}

/// The run store's format-major base and additive steps.
pub(crate) const SCHEMA: provenant_sqlite::Schema = include!("schema.rs");

/// A pending install cut-over leaves the previous base readable. The current
/// run queries also work on that base, which still has the retired columns.
fn schema_before_cutover(version: i64) -> provenant_sqlite::Schema {
    let previous = SCHEMA
        .migrations
        .iter()
        .any(|migration| migration.from == version && migration.to == SCHEMA.version);
    provenant_sqlite::Schema {
        version: if previous { version } else { SCHEMA.version },
        migrations: &[],
        ..SCHEMA
    }
}

pub(crate) fn private(directory: &Directory) -> Result<()> {
    let m = directory.metadata()?;
    if let Some(check) = PathCheck::directory(m) {
        return Err(RunError::unsafe_path(directory.anchored_path(), check));
    }
    Ok(())
}
/// The state root has not been anchored yet, so name it relative to itself.
fn private_root(directory: &Directory) -> Result<()> {
    if let Some(check) = PathCheck::directory(directory.metadata()?) {
        return Err(RunError::unsafe_path(".", check));
    }
    Ok(())
}
pub(crate) fn companions(directory: &Directory, base: &str) -> Result<()> {
    let names = ["", "-wal", "-shm", "-journal"]
        .map(|suffix| std::ffi::OsString::from(format!("{base}{suffix}")));
    provenant_sqlite::check_companions(directory, &names, Into::into, |name, fault| {
        RunError::unsafe_entry(directory, name, fault.into())
    })
}
pub(crate) fn bytes<T: serde::Serialize>(record: &T) -> Result<Vec<u8>> {
    bytes_with_limit(record, RECORD_LIMIT)
}

pub(crate) fn attempt_bytes(record: &AttemptRecord) -> Result<Vec<u8>> {
    bytes_with_limit(record, TERMINAL_RECORD_LIMIT)
}

fn bytes_with_limit<T: serde::Serialize>(record: &T, limit: u64) -> Result<Vec<u8>> {
    let bytes = provenant_records::CanonicalV1::bytes(record)?;
    if bytes.as_bytes().len() as u64 > limit {
        return Err(RunError::TooLarge { limit });
    }
    Ok(bytes.as_bytes().to_vec())
}
pub(crate) fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    Ok(provenant_records::decode_v1(
        bytes,
        provenant_records::Limits {
            max_bytes: RECORD_LIMIT,
            ..Default::default()
        },
    )?)
}

/// Decode a host lifecycle receipt kept as an open JSON value. Its writer owns
/// the shape and version, so this reader bounds the document but accepts any
/// `schema_version` the writer recorded.
pub(crate) fn decode_receipt(bytes: &[u8]) -> Result<serde_json::Value> {
    Ok(provenant_records::decode(
        bytes,
        provenant_records::Limits {
            max_bytes: RECORD_LIMIT,
            ..Default::default()
        },
    )?)
}

/// Decode a record stored in its own column. The column fixes its shape, so the
/// bytes carry no `schema_version` header.
pub(crate) fn decode_column<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    Ok(provenant_records::decode(
        bytes,
        provenant_records::Limits {
            max_bytes: RECORD_LIMIT,
            ..Default::default()
        },
    )?)
}

pub(crate) fn decode_attempt(bytes: &[u8]) -> Result<AttemptRecord> {
    let record: AttemptRecord = provenant_records::decode(
        bytes,
        provenant_records::Limits {
            max_bytes: TERMINAL_RECORD_LIMIT,
            // Bound structural work by the actual document, not a grant-count cap.
            max_members: bytes.len(),
            ..Default::default()
        },
    )?;
    if !matches!(record.schema_version, 1 | 2) {
        return Err(RunError::Version(record.schema_version as i64));
    }
    Ok(record)
}

pub(crate) fn sql_int(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| RunError::Validation("integer exceeds SQLite range"))
}

#[cfg(test)]
mod handshake_budget_tests {
    use super::*;
    use provenant_core::{MonoTime, TestClock, WallTime};

    /// A nonblocking store scope must not make the custody handshake
    /// nonblocking: the guardian could never accept and the launch would stay
    /// fenced as LAUNCH_UNKNOWN.
    #[test]
    fn handshake_ignores_a_scoped_nonblocking_store_wait() {
        let clock = TestClock::new(
            WallTime::from_micros(0).unwrap(),
            MonoTime::from_micros(1_000),
        );
        let cancel = CancelToken::new();
        let call = Request {
            clock: &clock,
            cancel: &cancel,
        };
        let (lock, handshake) =
            provenant_sqlite::with_busy_timeout(std::time::Duration::ZERO, || {
                (call.lock_budget(), call.handshake_budget())
            });
        assert_eq!(lock.remaining(clock.mono_now()).as_micros(), 0);
        assert!(
            handshake.remaining(clock.mono_now()).as_micros()
                >= u64::try_from(HANDSHAKE_FLOOR.as_micros()).unwrap()
        );
    }
}
