//! Safe descriptor-relative filesystem capabilities for custody and publication.
//!
//! An anchor is opened once from a trusted path. Every operation after that uses
//! its held descriptor and exactly one normal component; renaming the anchor or
//! replacing an ancestor with a symlink cannot redirect an operation. Callers
//! retain responsibility for directory ownership and permissions: an attacker
//! with write access to a held directory can replace entries between syscalls.
//! No check-then-unlink or conditional-rename atomicity is promised.
use crate::sys::{errno, fs as os};
use provenant_core::{CancelToken, Clock, WaitBudget};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Apply a Git index's stored mode and modification time through the OS layer.
pub fn set_mode_and_modified(
    file: &FileHandle,
    mode: u32,
    modified: std::time::SystemTime,
) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    file.file
        .set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))?;
    file.file
        .set_times(std::fs::FileTimes::new().set_modified(modified))
}

/// Sync file data and metadata; on macOS this is a storage-device flush unless
/// `PROVENANT_DURABILITY=relaxed`.
pub fn durable_sync_file(file: &File) -> io::Result<()> {
    os::sync_file(file)
}

pub use os::{DURABILITY_ENV, DirectoryPosition, durability_relaxed};

pub mod ledger;

#[derive(Debug, Error)]
pub enum FsError {
    #[error("expected one normal relative path component: {name:?}")]
    InvalidComponent { name: OsString },
    #[error("filesystem {operation} failed for {path:?}: {source} ({kind:?})", kind = .source.kind())]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("filesystem read file failed for {path:?}: {source} ({kind:?})", kind = .source.kind())]
    ReadIo {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("filesystem rename failed from {from_path:?} to {to_path:?}: {source} ({kind:?})", kind = .source.kind())]
    Rename {
        from_path: PathBuf,
        to_path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("symlink or link loop refused for {path:?}: {source} ({kind:?})", kind = .source.kind())]
    Symlink {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("entry crossed the anchor device: {path:?}")]
    CrossDevice { path: PathBuf },
    #[error("entry changed identity: {name:?}")]
    RaceRefused { name: OsString },
    #[error("entry is not a regular file: {name:?}")]
    NotRegular { name: OsString },
    #[error("lock acquisition timed out for {path:?} after {timeout:?}")]
    LockTimeout { path: PathBuf, timeout: Duration },
    #[error("lock acquisition was cancelled for {path:?}")]
    Cancelled { path: PathBuf },
    #[error("owner lock refused for {name:?}: {reason:?}")]
    LockRefused { name: OsString, reason: LockRefusal },
    #[error("lock deadline could not be represented for {path:?}")]
    LockDeadlineOverflow { path: PathBuf },
    #[error("stable lock names must end in .lock: {name:?}")]
    InvalidLockName { name: OsString },
    #[error("stable lock entry cannot be mutated: {name:?}")]
    ReservedLockName { name: OsString },
    #[error("payload tree changed from the holder's observation: {name:?}")]
    PayloadMismatch { name: OsString },
    #[error("payload tree is not private to the effective user: {name:?}")]
    NotPrivate { name: OsString },
    #[error("directory exceeds entry limit {limit}")]
    EntryLimit { limit: usize },
    #[error("file exceeds byte limit {limit}")]
    TooLarge { limit: u64 },
}
pub type Result<T> = std::result::Result<T, FsError>;

/// Resolve trusted path aliases at setup. This is a read-only name binding,
/// never mutation authority; retain and revalidate held handles afterwards.
pub fn canonicalize(path: &Path) -> Result<PathBuf> {
    os::canonicalize(path).map_err(error("canonicalize", path))
}

/// Owner identity for validating private state directories. No process-control
/// or filesystem capability is implied by this observation.
pub fn effective_uid() -> u32 {
    os::effective_uid()
}

/// Unprivileged free bytes on an existing path's filesystem. This performs one
/// filesystem-stat call with no open, metadata lookup or ancestor resolution.
pub fn available_bytes_at(path: &Path) -> io::Result<u64> {
    crate::sys::resources::available_bytes_at(path)
}

/// Available and total bytes from one filesystem observation, following links.
pub fn filesystem_bytes_at(path: &Path) -> io::Result<(u64, u64)> {
    crate::sys::resources::filesystem_bytes_at(path)
}

/// Resolve trusted setup paths without granting filesystem mutation authority.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemPathResolver;
impl provenant_core::PathResolver for SystemPathResolver {
    fn resolve_existing_ancestor(&self, path: &Path) -> io::Result<PathBuf> {
        os::resolve_existing_ancestor(path)
    }
}

/// Bind a captured root context, discovering actual Git markers and their
/// private/common directories. Installed release assets need not be checkouts;
/// a pathname alone implies no live state.
pub fn bind_roots(
    inputs: &provenant_core::RootInputs,
) -> std::result::Result<provenant_core::Roots, provenant_core::RootError> {
    let mut inputs = inputs.clone();
    for top in std::iter::once(&inputs.checkout).chain(&inputs.workspaces) {
        let metadata = (|| -> io::Result<Vec<PathBuf>> {
            let path = top.join(".git");
            match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(error),
                Ok(_) => {}
            }
            let marker = crate::git::repository_marker(top)
                .filter(|marker| marker.git_dir.is_some() && marker.common_dir.is_some())
                .ok_or_else(|| {
                    io::Error::other(format!("cannot read Git metadata at {}", path.display()))
                })?;
            let mut paths = vec![path];
            for target in marker.git_dir.iter().chain(&marker.common_dir) {
                paths.push(std::fs::canonicalize(target)?);
            }
            Ok(paths)
        })()
        .map_err(|source| provenant_core::RootError::Resolution {
            path: top.clone(),
            source,
        })?;
        for path in metadata {
            if !inputs.git_metadata.contains(&path) {
                inputs.git_metadata.push(path);
            }
        }
    }
    inputs.resolve(&SystemPathResolver)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockRefusal {
    AnchorOwner,
    AnchorPermissions,
    FileOwner,
    FilePermissions,
    LinkCount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockMode {
    Shared,
    Exclusive,
}

/// The outcome of probing a lock file owned by another program.
#[derive(Debug)]
pub enum ForeignLock {
    /// No such file: nothing can hold it.
    Absent,
    /// Another open file description holds a conflicting lock.
    Held,
    /// Locked here until the guard drops.
    Acquired(LockGuard),
}

/// Successful publication status. An unconfirmed directory sync means the
/// new entry is already visible and must not be retried as an absent write.
#[derive(Debug)]
pub enum Publication {
    Durable,
    VisibleDurabilityUnconfirmed { sync_error: FsError },
}

// Fixture consumers exercise the real staging, cleanup and publication path.
mod atomic_write_operations {
    use super::*;
    pub trait AtomicWriteOperations {
        fn write(&mut self, file: &mut FileHandle, bytes: &[u8], path: &Path) -> Result<()>;
        fn sync_file(&mut self, file: &FileHandle) -> Result<()>;
        fn rename(
            &mut self,
            directory: &Directory,
            temporary: &OsStr,
            name: &OsStr,
            mode: PublishMode,
        ) -> Result<()>;
        fn sync_directory(&mut self, directory: &Directory) -> Result<()>;
    }
}
#[cfg(any(test, feature = "fixture"))]
#[doc(hidden)]
pub use atomic_write_operations::AtomicWriteOperations;
#[cfg(not(any(test, feature = "fixture")))]
use atomic_write_operations::AtomicWriteOperations;

struct LocalAtomicWriteOperations;
impl AtomicWriteOperations for LocalAtomicWriteOperations {
    fn write(&mut self, file: &mut FileHandle, bytes: &[u8], path: &Path) -> Result<()> {
        file.write_all(bytes)
            .map_err(error("write staging file", path))
    }
    fn sync_file(&mut self, file: &FileHandle) -> Result<()> {
        file.sync()
    }
    fn rename(
        &mut self,
        directory: &Directory,
        temporary: &OsStr,
        name: &OsStr,
        mode: PublishMode,
    ) -> Result<()> {
        match mode {
            PublishMode::NoReplace => directory.rename_noreplace(temporary, directory, name),
            PublishMode::Replace => directory.replace(temporary, directory, name),
        }
    }
    fn sync_directory(&mut self, directory: &Directory) -> Result<()> {
        directory.sync()
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AtomicWritePhase {
    Write,
    FileSync,
    Rename,
    DirectorySync,
}

/// Permission observations made while verifying an owner lock's descriptor.
/// These are acquisition-time facts, not a promise that modes cannot change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockPermissionFacts {
    pub directory_mode: u32,
    pub before_mode: Option<u32>,
    pub opened_mode: u32,
    pub after_mode: u32,
}

/// Owning, non-cloneable flock lease. Closing the last owner releases the lock;
/// the API intentionally has no explicit unlock or descriptor duplication.
#[derive(Debug)]
pub struct LockGuard {
    _file: File,
    exclusive: bool,
    permission_facts: Option<LockPermissionFacts>,
}
impl LockGuard {
    /// Facts are available for verified owner locks, not foreign probes or handoffs.
    pub fn permission_facts(&self) -> Option<LockPermissionFacts> {
        self.permission_facts
    }
    /// Identity of the locked file, to compare with its directory entry: a
    /// lock taken on an inode that was unlinked meanwhile excludes nobody.
    pub fn metadata(&self) -> Result<Metadata> {
        self._file
            .metadata()
            .map(Metadata::from_std)
            .map_err(error("fstat owner lock", Path::new("<lock>")))
    }
    // Only the private guardian handoff can duplicate custody descriptions.
    #[doc(hidden)]
    pub fn handoff_file(&self) -> &File {
        &self._file
    }
    #[doc(hidden)]
    pub fn from_handoff(file: File) -> Self {
        Self {
            _file: file,
            exclusive: false,
            permission_facts: None,
        }
    }
}

impl FsError {
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Io { source, .. }
            | Self::ReadIo { source, .. }
            | Self::Symlink { source, .. }
            | Self::Rename { source, .. } => source.raw_os_error(),
            Self::CrossDevice { .. } => Some(errno::EXDEV),
            _ => None,
        }
    }
    pub fn is_not_found(&self) -> bool {
        self.raw_os_error() == Some(errno::ENOENT)
    }
    pub fn is_exists(&self) -> bool {
        self.raw_os_error() == Some(errno::EEXIST)
    }
    /// A sandbox or mode denial, as opposed to a missing or malformed path.
    pub fn is_permission_denied(&self) -> bool {
        matches!(self.raw_os_error(), Some(errno::EPERM | errno::EACCES))
    }
    pub fn is_symlink(&self) -> bool {
        matches!(self, Self::Symlink { .. }) || self.is_loop()
    }
    fn is_loop(&self) -> bool {
        self.raw_os_error() == Some(errno::ELOOP)
    }
    pub fn is_cross_device(&self) -> bool {
        self.raw_os_error() == Some(errno::EXDEV)
    }
    #[cfg(test)]
    fn is_not_directory(&self) -> bool {
        self.raw_os_error() == Some(errno::ENOTDIR)
    }
    #[cfg(test)]
    fn is_unsupported(&self) -> bool {
        self.raw_os_error().is_some_and(|code| {
            [
                errno::EINVAL,
                errno::ENOTSUP,
                errno::EOPNOTSUPP,
                errno::ENOSYS,
            ]
            .contains(&code)
        })
    }
}
/// OS failures retain their original io::Error (including errno and kind).
/// Inspect FsError before conversion when operation/path context is needed.
impl From<FsError> for io::Error {
    fn from(error: FsError) -> Self {
        match error {
            FsError::Io { source, .. }
            | FsError::ReadIo { source, .. }
            | FsError::Symlink { source, .. }
            | FsError::Rename { source, .. } => source,
            FsError::CrossDevice { .. } => Self::from_raw_os_error(errno::EXDEV),
            error => Self::new(
                match &error {
                    FsError::InvalidComponent { .. } => io::ErrorKind::InvalidInput,
                    FsError::NotRegular { .. } | FsError::TooLarge { .. } => {
                        io::ErrorKind::InvalidData
                    }
                    _ => io::ErrorKind::Other,
                },
                error,
            ),
        }
    }
}
fn error<'a>(operation: &'static str, path: &'a Path) -> impl FnOnce(io::Error) -> FsError + 'a {
    move |source| {
        if source.raw_os_error() == Some(errno::ELOOP) {
            FsError::Symlink {
                path: path.into(),
                source,
            }
        } else {
            FsError::Io {
                operation,
                path: path.into(),
                source,
            }
        }
    }
}
fn component(name: &OsStr) -> Result<&OsStr> {
    let bytes = name.as_bytes();
    // Check bytes, not Path::components(): that API normalises `a/.` and `a//`.
    if bytes.is_empty()
        || bytes == b"."
        || bytes == b".."
        || bytes.contains(&b'/')
        || bytes.contains(&0)
    {
        return Err(FsError::InvalidComponent { name: name.into() });
    }
    Ok(name)
}

/// Whether a component is reserved for lock-name mutation protection.
/// Includes bare `lock` names and case or Unicode aliases of `.lock`.
pub fn is_reserved_lock_name(name: &OsStr) -> bool {
    is_lock_name(name)
}

fn is_lock_name(name: &OsStr) -> bool {
    // Case-insensitive filesystems also accept case and Unicode spellings of
    // an existing leaf. Inspect just the extension so non-UTF-8 prefixes retain
    // their native bytes (e.g. Kelvin sign canonically aliases ASCII K).
    let extension = name
        .as_bytes()
        .rsplit(|byte| *byte == b'.')
        .next()
        .unwrap_or_default();
    std::str::from_utf8(extension).is_ok_and(|text| text.to_lowercase() == "lock")
}
fn mutable_component(name: &OsStr) -> Result<&OsStr> {
    component(name)?;
    if is_lock_name(name) {
        return Err(FsError::ReservedLockName { name: name.into() });
    }
    Ok(name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Regular,
    Directory,
    Symlink,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub kind: FileKind,
    pub device: u64,
    pub inode: u64,
    pub links: u64,
    pub size: u64,
    pub allocated: u64,
    pub modified_ns: i128,
    pub changed_ns: i128,
    pub uid: u32,
    pub mode: u32,
}
impl Metadata {
    /// Compare identity and read-relevant metadata, excluding allocated bytes.
    pub fn unchanged(&self, other: &Self) -> bool {
        self.same_identity(other)
            && self.kind == other.kind
            && self.links == other.links
            && self.size == other.size
            && self.modified_ns == other.modified_ns
            && self.changed_ns == other.changed_ns
            && self.uid == other.uid
            && self.mode == other.mode
    }

    pub fn from_std(m: std::fs::Metadata) -> Self {
        Self {
            kind: if m.is_file() {
                FileKind::Regular
            } else if m.is_dir() {
                FileKind::Directory
            } else if m.file_type().is_symlink() {
                FileKind::Symlink
            } else {
                FileKind::Other
            },
            device: m.dev(),
            inode: m.ino(),
            links: m.nlink(),
            size: m.size(),
            allocated: m.blocks().saturating_mul(512),
            modified_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
            changed_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
            uid: m.uid(),
            mode: m.mode(),
        }
    }
    pub fn same_identity(&self, other: &Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }
}

/// Destination policy for atomic publication. Neither mode follows final links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishMode {
    NoReplace,
    Replace,
}

/// Owning directory handle. It deliberately implements neither AsRawFd nor Deref.
#[derive(Debug)]
pub struct Directory {
    file: File,
    device: u64,
    // True only for handles derived from a trusted anchor without following links.
    anchorable: bool,
    // Diagnostic only; never used to resolve an operation. Relative to anchor.
    path: PathBuf,
    // Leading components of `path` that precede the nearest `into_anchor` boundary.
    anchor_depth: usize,
}
thread_local! {
    static DIRECTORY_SCANS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "fixture"))]
type OwnerLockHook = Box<dyn FnMut(&OsStr)>;
#[cfg(any(test, feature = "fixture"))]
thread_local! {
    pub(crate) static EXISTING_LOCK_WAIT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Run once after a contended lock is acquired but before the path's inode
    /// is revalidated, so fixtures can simulate an unlink under the waiter.
    pub(crate) static EXISTING_LOCK_ACQUIRE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Run once after an owner lock is acquired but before its inode is
    /// revalidated, named so an unrelated acquisition in the same thread does
    /// not consume the fixture's simulation of a concurrent reaper.
    pub(crate) static OWNER_LOCK_ACQUIRE_HOOK: std::cell::RefCell<Option<OwnerLockHook>> =
        const { std::cell::RefCell::new(None) };
    /// Run when a contended owner lock is about to wait, named so an unrelated
    /// acquisition in the same thread does not consume the fixture.
    pub(crate) static OWNER_LOCK_WAIT_HOOK: std::cell::RefCell<Option<OwnerLockHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Directory enumerations started by this thread, so a caller can show that a
/// view scans a number of directories bounded by what it displays.
pub fn directory_scans() -> u64 {
    DIRECTORY_SCANS.with(std::cell::Cell::get)
}

impl Directory {
    /// Test seam for simulating a mount boundary without requiring a host mount.
    #[cfg(test)]
    pub(crate) fn with_device_for_test(mut self, device: u64) -> Self {
        self.device = device;
        self
    }

    /// Open the signal itself as its lock, refusing links and replaced entries.
    pub(crate) fn signal_file(&self, name: &OsStr, write: bool) -> Result<File> {
        let name = component(name)?;
        let path = self.path.join(name);
        let uid = os::effective_uid();
        verify_lock_directory(name, self.metadata()?, uid)?;
        let before = match self.metadata_at(name, false) {
            Ok(meta) => Some(meta),
            Err(e) if e.is_not_found() => None,
            Err(e) => return Err(e),
        };
        let file = if write {
            os::open_lock(&self.file, name)
        } else {
            os::open_read(&self.file, name)
        }
        .map_err(error("open change signal", &path))?;
        let opened = file
            .metadata()
            .map(Metadata::from_std)
            .map_err(error("fstat change signal", &path))?;
        let after = self.metadata_at(name, false)?;
        verify_owner_lock_metadata(name, before, opened, after, self.device, uid)?;
        Ok(file)
    }

    pub(crate) fn verify_signal_file(&self, name: &OsStr, file: &File) -> Result<()> {
        let opened = file
            .metadata()
            .map(Metadata::from_std)
            .map_err(error("fstat change signal", &self.path))?;
        let after = self.metadata_at(name, false)?;
        verify_owner_lock_metadata(name, None, opened, after, self.device, os::effective_uid())
    }
    /// Bounded no-follow read that refuses changed metadata or name identity.
    /// This detects observed changes; it is not a filesystem snapshot.
    pub fn read_stable(&self, name: &OsStr, limit: u64) -> Result<Vec<u8>> {
        let before = self.metadata_at(name, false)?;
        let mut file = self.open_read(name)?;
        let opened = file.metadata()?;
        if before.kind != FileKind::Regular || !before.unchanged(&opened) {
            return Err(FsError::RaceRefused { name: name.into() });
        }
        if opened.size > limit {
            return Err(FsError::TooLarge { limit });
        }
        let bytes = file.read_bounded(limit)?;
        if bytes.len() as u64 != opened.size
            || !opened.unchanged(&file.metadata()?)
            || !opened.unchanged(&self.metadata_at(name, false)?)
        {
            return Err(FsError::RaceRefused { name: name.into() });
        }
        Ok(bytes)
    }

    pub fn atomic_write_with_permissions(
        &self,
        name: &OsStr,
        prefix: &str,
        bytes: &[u8],
        permissions: u32,
        mode: PublishMode,
    ) -> Result<Publication> {
        let mut operations = PermissionedAtomicWriteOperations {
            inner: LocalAtomicWriteOperations,
            permissions,
        };
        self.atomic_write_with_operations(name, prefix, bytes, mode, &mut operations)
    }

    /// Duplicate the held descriptor without resolving its pathname again.
    pub fn try_clone(&self) -> Result<Self> {
        Self::from_file(
            self.file
                .try_clone()
                .map_err(error("duplicate directory", &self.path))?,
            self.path.clone(),
            self.anchorable,
        )
    }
    #[doc(hidden)]
    pub fn handoff_file(&self) -> &File {
        &self.file
    }
    #[doc(hidden)]
    pub fn from_handoff(file: File) -> Result<Self> {
        Self::from_file(file, PathBuf::new(), false)
    }
    /// The initial path is trusted; symlinks in ancestors (e.g. macOS /var) are
    /// permitted. The final component must be a directory, never a symlink.
    pub fn open_anchor(path: &Path) -> Result<Self> {
        Self::from_file(
            os::open_anchor(path).map_err(error("open anchor", path))?,
            PathBuf::new(),
            true,
        )
    }
    /// Open / or . without resolving a held directory back to a pathname.
    pub fn root(absolute: bool) -> Result<Self> {
        Self::open_anchor(Path::new(if absolute { "/" } else { "." }))
    }
    fn from_file(file: File, path: PathBuf, anchorable: bool) -> Result<Self> {
        let device = file
            .metadata()
            .map_err(error("fstat directory", &path))?
            .dev();
        Ok(Self {
            file,
            device,
            anchorable,
            path,
            anchor_depth: 0,
        })
    }
    /// Diagnostic path of this directory below its nearest established anchor.
    /// Never used to resolve an operation.
    pub fn anchored_path(&self) -> PathBuf {
        self.path.components().skip(self.anchor_depth).collect()
    }

    /// Resolve a held directory for a child utility which requires a pathname.
    /// Callers must keep the handle and exclude concurrent writers while the
    /// utility uses it. This is not a replacement for descriptor-relative I/O.
    pub fn current_path(&self) -> Result<PathBuf> {
        os::current_path(&self.file).map_err(error("resolve held directory", &self.path))
    }
    /// Establish this held directory as a new filesystem-device boundary.
    /// Call only after the caller has validated the configured root. Unlike
    /// open_anchor, this consumes the existing handle without resolving a path
    /// again; descendant operations retain the usual no-cross-device policy.
    /// Handles derived from a followed link or private guardian handoff are
    /// refused, so link expansion cannot launder a cross-device child into an
    /// anchor and guardian-side handles cannot establish new boundaries.
    pub fn into_anchor(self) -> Result<Self> {
        if !self.anchorable {
            return Err(FsError::Symlink {
                path: self.path,
                source: io::Error::from_raw_os_error(errno::ELOOP),
            });
        }
        let depth = self.path.components().count();
        let mut anchor = Self::from_file(self.file, self.path, true)?;
        anchor.anchor_depth = depth;
        Ok(anchor)
    }
    pub fn metadata(&self) -> Result<Metadata> {
        self.file
            .metadata()
            .map(Metadata::from_std)
            .map_err(error("fstat directory", &self.path))
    }
    /// Stat a single entry. Following a final link requires explicit authority
    /// from the caller; it does not affect the default no-follow open methods.
    pub fn metadata_at(&self, name: &OsStr, follow: bool) -> Result<Metadata> {
        let name = component(name)?;
        os::metadata_at(&self.file, name, follow).map_err(error("fstatat", &self.path.join(name)))
    }
    pub fn open_directory(&self, name: &OsStr) -> Result<Self> {
        self.open_directory_with_links(name, false)
    }
    /// Explicitly permit following the final symlink for callers whose path
    /// policy authorises it (e.g. the confinement resolver's link expansion).
    pub fn open_directory_with_links(&self, name: &OsStr, follow: bool) -> Result<Self> {
        let name = component(name)?;
        let mut child = Self::from_file(
            os::open_directory(&self.file, name, follow)
                .map_err(error("openat directory", &self.path.join(name)))?,
            self.path.join(name),
            self.anchorable && !follow,
        )?;
        child.device = self.device;
        child.anchor_depth = self.anchor_depth;
        Ok(child)
    }
    /// Refuse observed identity differences across stat/open/stat and traversal
    /// off the original anchor device. This cannot detect ABA replacement or
    /// prevent entry mutation after the final stat; callers own directory access
    /// policy. The returned descriptor retains its opened identity after rename.
    /// Unprivileged free bytes on this directory's filesystem, for admission.
    pub fn available_bytes(&self) -> std::io::Result<u64> {
        crate::sys::resources::available_bytes(&self.file)
    }
    /// Total capacity of this directory's filesystem.
    pub fn total_bytes(&self) -> std::io::Result<u64> {
        crate::sys::resources::total_bytes(&self.file)
    }
    /// Exclusive APFS allocation, or None when the filesystem omits it.
    /// Observes one normal component without following its final symlink.
    pub fn private_size_at(&self, name: &OsStr) -> Result<Option<u64>> {
        let name = component(name)?;
        os::private_size_at(&self.file, name).map_err(error("getattrlistat", &self.path.join(name)))
    }
    pub fn open_verified_directory(&self, name: &OsStr) -> Result<Self> {
        let before = self.metadata_at(name, false)?;
        let child = self.open_directory(name)?;
        let opened = child.metadata()?;
        let after = self.metadata_at(name, false)?;
        verify_directory_identity(
            self.path.join(name).as_os_str(),
            before,
            opened,
            after,
            self.device,
        )?;
        Ok(child)
    }
    /// Restore owner rwx on an owned directory entry using this held parent.
    /// Links and directories owned by another user are left untouched. The
    /// caller can then open the directory normally and report any remaining
    /// access failure through its usual path.
    pub fn make_owner_accessible_at(&self, name: &OsStr) -> Result<bool> {
        let name = component(name)?;
        let before = self.metadata_at(name, false)?;
        if before.kind != FileKind::Directory || before.uid != effective_uid() {
            return Ok(false);
        }
        if before.mode & 0o700 == 0o700 {
            return Ok(true);
        }
        os::chmod_at(&self.file, name, before.mode | 0o700)
            .map_err(error("fchmodat directory", &self.path.join(name)))?;
        let after = self.metadata_at(name, false)?;
        if !before.same_identity(&after)
            || after.kind != FileKind::Directory
            || after.uid != effective_uid()
            || after.mode & 0o700 != 0o700
        {
            return Err(FsError::RaceRefused { name: name.into() });
        }
        Ok(true)
    }
    pub fn open_read(&self, name: &OsStr) -> Result<FileHandle> {
        let name = component(name)?;
        FileHandle::regular(
            os::open_read(&self.file, name).map_err(error("openat read", &self.path.join(name)))?,
            &self.path.join(name),
        )
    }
    /// Open a regular file through a final symlink, relative to the held
    /// directory. The caller must validate the opened file's device.
    pub fn open_read_follow(&self, name: &OsStr) -> Result<FileHandle> {
        let name = component(name)?;
        FileHandle::regular(
            os::open_read_follow(&self.file, name)
                .map_err(error("openat linked read", &self.path.join(name)))?,
            &self.path.join(name),
        )
    }
    /// Clone a held regular file into a new entry. Never copies as a fallback
    /// and never replaces an existing entry; filesystem errors are returned.
    #[cfg(unix)]
    pub fn clone_file_from(&self, source: &FileHandle, name: &OsStr) -> Result<()> {
        let name = component(name)?;
        os::clone_file(&source.file, &self.file, name)
            .map_err(error("clone file", &self.path.join(name)))
    }
    /// Clone a held directory, with everything under it, into a new entry. The
    /// kernel does this in one call, keeping modes and leaving links unfollowed.
    /// Never copies as a fallback and never replaces an existing entry.
    #[cfg(target_os = "macos")]
    pub fn clone_directory_from(&self, source: &Directory, name: &OsStr) -> Result<()> {
        let name = component(name)?;
        os::clone_file(&source.file, &self.file, name)
            .map_err(error("clone directory", &self.path.join(name)))
    }
    /// Open and validate a stable owner lock, then acquire it with bounded
    /// nonblocking polling. The supplied clock interprets the WaitBudget's
    /// process-local monotonic coordinate; its current sample is taken once.
    pub fn lock(
        &self,
        name: &OsStr,
        mode: LockMode,
        budget: WaitBudget,
        cancel: &CancelToken,
        clock: &dyn Clock,
    ) -> Result<LockGuard> {
        let remaining = budget.remaining(clock.mono_now());
        let timeout = Duration::from_micros(remaining.as_micros());
        self.lock_with_timeout(name, mode, timeout, cancel)
    }

    /// Attempt one nonblocking acquisition with the same verified inode checks.
    pub fn try_lock(&self, name: &OsStr, mode: LockMode) -> Result<LockGuard> {
        self.lock_with_timeout(name, mode, Duration::ZERO, &CancelToken::new())
    }

    /// Check that an existing owner lock can be opened read/write by the lock
    /// path without creating it or acquiring its flock. Returns false when the
    /// lock is absent; callers that will create it must also probe the parent.
    pub fn probe_lock_openable(&self, name: &OsStr) -> Result<bool> {
        let name = component(name)?;
        if !name.as_bytes().ends_with(b".lock") {
            return Err(FsError::InvalidLockName { name: name.into() });
        }
        let path = self.path.join(name);
        let owner_uid = os::effective_uid();
        let directory_metadata = self.metadata()?;
        verify_lock_directory(name, directory_metadata, owner_uid)?;
        let before = match self.metadata_at(name, false) {
            Ok(metadata) => metadata,
            Err(error) if error.is_not_found() => return Ok(false),
            Err(error) => return Err(error),
        };
        if before.kind != FileKind::Regular {
            return Err(FsError::NotRegular {
                name: path.into_os_string(),
            });
        }
        let file = os::open_lock_existing(&self.file, name)
            .map_err(error("open existing owner lock", &path))?;
        let opened = file
            .metadata()
            .map(Metadata::from_std)
            .map_err(error("fstat existing owner lock", &path))?;
        let after = self.metadata_at(name, false)?;
        verify_owner_lock_metadata(name, Some(before), opened, after, self.device, owner_uid)?;
        Ok(true)
    }

    /// Observe a stable existing lock using a read-only descriptor. This never
    /// creates a missing lock or changes its contents, mode or timestamps.
    pub fn try_lock_existing(&self, name: &OsStr, mode: LockMode) -> Result<LockGuard> {
        self.lock_existing_with_timeout(name, mode, Duration::ZERO, &CancelToken::new(), os::wait)
    }

    /// Probe a lock file another program owns, such as Cargo's `.cargo-lock`,
    /// with one nonblocking flock through a read-only descriptor. It never
    /// creates the file, follows a link or changes it. Only a regular file
    /// can be probed; anything else is refused, so it is never read as idle.
    pub fn try_flock_foreign(&self, name: &OsStr, mode: LockMode) -> Result<ForeignLock> {
        let name = component(name)?;
        let path = self.path.join(name);
        let file = match os::open_read(&self.file, name) {
            Ok(file) => file,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(ForeignLock::Absent);
            }
            Err(source) => return Err(error("open foreign lock", &path)(source)),
        };
        if !file
            .metadata()
            .map_err(error("fstat foreign lock", &path))?
            .is_file()
        {
            return Err(FsError::NotRegular {
                name: path.as_os_str().into(),
            });
        }
        loop {
            match os::try_flock(&file, mode) {
                Ok(()) => {
                    return Ok(ForeignLock::Acquired(LockGuard {
                        _file: file,
                        exclusive: false,
                        permission_facts: None,
                    }));
                }
                Err(source) if source.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(ForeignLock::Held);
                }
                Err(source) if source.raw_os_error() == Some(errno::EINTR) => {}
                Err(source) => return Err(error("flock foreign lock", &path)(source)),
            }
        }
    }

    /// Acquire an existing stable lock through a read-only descriptor, waiting
    /// within the supplied budget without creating or changing the lock.
    pub fn lock_existing(
        &self,
        name: &OsStr,
        mode: LockMode,
        budget: WaitBudget,
        cancel: &CancelToken,
        clock: &dyn Clock,
    ) -> Result<LockGuard> {
        let timeout = Duration::from_micros(budget.remaining(clock.mono_now()).as_micros());
        self.lock_existing_with_timeout(name, mode, timeout, cancel, os::wait)
    }

    #[allow(clippy::disallowed_methods)]
    fn lock_existing_with_timeout(
        &self,
        name: &OsStr,
        mode: LockMode,
        timeout: Duration,
        cancel: &CancelToken,
        mut wait: impl FnMut(Duration),
    ) -> Result<LockGuard> {
        let name = component(name)?;
        if !name.as_bytes().ends_with(b".lock") {
            return Err(FsError::InvalidLockName { name: name.into() });
        }
        let path = self.path.join(name);
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled { path });
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| FsError::LockDeadlineOverflow { path: path.clone() })?;
        let owner_uid = os::effective_uid();
        let directory_metadata = self.metadata()?;
        verify_lock_directory(name, directory_metadata, owner_uid)?;
        let before = self.metadata_at(name, false)?;
        let file = os::open_read(&self.file, name).map_err(error("open existing lock", &path))?;
        let opened = file
            .metadata()
            .map(Metadata::from_std)
            .map_err(error("fstat existing lock", &path))?;
        let after = self.metadata_at(name, false)?;
        verify_owner_lock_metadata(name, Some(before), opened, after, self.device, owner_uid)?;
        loop {
            match os::try_flock(&file, mode) {
                Ok(()) => {
                    if cancel.is_cancelled() {
                        return Err(FsError::Cancelled { path });
                    }
                    #[cfg(any(test, feature = "fixture"))]
                    if let Some(hook) =
                        EXISTING_LOCK_ACQUIRE_HOOK.with(|hook| hook.borrow_mut().take())
                    {
                        hook();
                    }
                    let guard = LockGuard {
                        _file: file,
                        exclusive: mode == LockMode::Exclusive,
                        permission_facts: Some(LockPermissionFacts {
                            directory_mode: directory_metadata.mode,
                            before_mode: Some(before.mode),
                            opened_mode: opened.mode,
                            after_mode: after.mode,
                        }),
                    };
                    // Re-validate the path's inode after locking: a holder that
                    // unlinked this entry while we waited must not leave us
                    // holding a lock on a stale inode.
                    self.verify_held_lock(name, &guard)?;
                    return Ok(guard);
                }
                Err(source)
                    if source.kind() == io::ErrorKind::WouldBlock
                        || source.raw_os_error() == Some(errno::EINTR) => {}
                Err(source) => return Err(error("flock existing lock", &path)(source)),
            }
            if cancel.is_cancelled() {
                return Err(FsError::Cancelled { path });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(FsError::LockTimeout { path, timeout });
            }
            #[cfg(any(test, feature = "fixture"))]
            if let Some(hook) = EXISTING_LOCK_WAIT_HOOK.with(|hook| hook.borrow_mut().take()) {
                hook();
            }
            wait(remaining.min(Duration::from_millis(5)));
        }
    }

    // File lock acquisition is bounded by a real-time deadline.
    #[allow(clippy::disallowed_methods)]
    fn lock_with_timeout(
        &self,
        name: &OsStr,
        mode: LockMode,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<LockGuard> {
        let name = component(name)?;
        if !name.as_bytes().ends_with(b".lock") {
            return Err(FsError::InvalidLockName { name: name.into() });
        }
        let path = self.path.join(name);
        if cancel.is_cancelled() {
            return Err(FsError::Cancelled { path });
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| FsError::LockDeadlineOverflow { path: path.clone() })?;
        let owner_uid = os::effective_uid();
        let directory_metadata = self.metadata()?;
        verify_lock_directory(name, directory_metadata, owner_uid)?;
        let before = match self.metadata_at(name, false) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.is_not_found() => None,
            Err(error) => return Err(error),
        };
        let file = os::open_lock(&self.file, name).map_err(error("open owner lock", &path))?;
        let opened = file
            .metadata()
            .map(Metadata::from_std)
            .map_err(error("fstat owner lock", &path))?;
        let after = self.metadata_at(name, false)?;
        verify_owner_lock_metadata(name, before, opened, after, self.device, owner_uid)?;

        loop {
            match os::try_flock(&file, mode) {
                Ok(()) => {
                    if cancel.is_cancelled() {
                        return Err(FsError::Cancelled { path });
                    }
                    #[cfg(any(test, feature = "fixture"))]
                    OWNER_LOCK_ACQUIRE_HOOK.with(|hook| {
                        if let Some(hook) = hook.borrow_mut().as_mut() {
                            hook(name);
                        }
                    });
                    let guard = LockGuard {
                        _file: file,
                        exclusive: mode == LockMode::Exclusive,
                        permission_facts: Some(LockPermissionFacts {
                            directory_mode: directory_metadata.mode,
                            before_mode: before.map(|metadata| metadata.mode),
                            opened_mode: opened.mode,
                            after_mode: after.mode,
                        }),
                    };
                    self.verify_held_lock(name, &guard)?;
                    return Ok(guard);
                }
                Err(source)
                    if source.kind() == io::ErrorKind::WouldBlock
                        || source.raw_os_error() == Some(errno::EINTR) => {}
                Err(source) => return Err(error("flock", &path)(source)),
            }
            if cancel.is_cancelled() {
                return Err(FsError::Cancelled { path });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(FsError::LockTimeout { path, timeout });
            }
            #[cfg(any(test, feature = "fixture"))]
            OWNER_LOCK_WAIT_HOOK.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() {
                    hook(name);
                }
            });
            os::wait(remaining.min(Duration::from_millis(5)));
        }
    }
    fn verify_held_lock(&self, name: &OsStr, guard: &LockGuard) -> Result<()> {
        let held = guard.metadata()?;
        let named = self.metadata_at(name, false).map_err(|error| {
            if error.is_not_found() {
                FsError::RaceRefused { name: name.into() }
            } else {
                error
            }
        })?;
        if held.links != 1 || !held.same_identity(&named) {
            return Err(FsError::RaceRefused { name: name.into() });
        }
        Ok(())
    }

    /// Retire an owner lock while holding it. Call this only after all data
    /// protected by the lock has been removed, as a final operation under it.
    /// Waiters verify their lock identity after acquisition and refuse stale inodes.
    pub fn retire_owner_lock(&self, name: &OsStr, guard: &LockGuard) -> Result<()> {
        let name = component(name)?;
        if !name.as_bytes().ends_with(b".lock") {
            return Err(FsError::InvalidLockName { name: name.into() });
        }
        if !guard.exclusive {
            return Err(FsError::RaceRefused { name: name.into() });
        }
        self.verify_held_lock(name, guard)?;
        os::unlink(&self.file, name, false)
            .map_err(error("unlinkat owner lock", &self.path.join(name)))?;
        self.sync()
    }
    /// Exclusive create, mode 0600 subject to umask, O_NOFOLLOW | O_CLOEXEC.
    pub fn create_new(&self, name: &OsStr) -> Result<FileHandle> {
        let name = component(name)?;
        FileHandle::regular(
            os::create_new(&self.file, name)
                .map_err(error("openat create", &self.path.join(name)))?,
            &self.path.join(name),
        )
    }
    /// Publish a Git ref lock created by this caller as its corresponding ref.
    /// General rename deliberately refuses lock names; this narrow operation
    /// requires the held lock inode and derives its name from the ref leaf.
    pub fn publish_git_ref_lock(&self, name: &OsStr, lock: &FileHandle) -> Result<()> {
        let name = mutable_component(name)?;
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        self.check_git_ref_lock(&lock_name, lock)?;
        os::rename(
            &self.file,
            &lock_name,
            &self.file,
            name,
            os::Rename::Replace,
        )
        .map_err(|source| FsError::Rename {
            from_path: self.path.join(&lock_name),
            to_path: self.path.join(name),
            source,
        })
    }
    /// Discard only the Git ref lock held by this caller.
    pub fn discard_git_ref_lock(&self, name: &OsStr, lock: &FileHandle) -> Result<()> {
        let name = mutable_component(name)?;
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        self.check_git_ref_lock(&lock_name, lock)?;
        os::unlink(&self.file, &lock_name, false)
            .map_err(error("unlinkat", &self.path.join(&lock_name)))
    }
    fn check_git_ref_lock(&self, name: &OsStr, lock: &FileHandle) -> Result<()> {
        let held = lock.metadata()?;
        let named = self.metadata_at(name, false)?;
        if held.kind != FileKind::Regular || held.links != 1 || !held.same_identity(&named) {
            return Err(FsError::RaceRefused { name: name.into() });
        }
        Ok(())
    }
    /// Best-effort logs append without truncation or following a final link.
    pub fn open_append(&self, name: &OsStr) -> Result<FileHandle> {
        let name = component(name)?;
        let file = FileHandle::regular(
            os::open_append_at(&self.file, name)
                .map_err(error("openat append", &self.path.join(name)))?,
            &self.path.join(name),
        )?;
        let metadata = file.metadata()?;
        if metadata.links != 1 || metadata.uid != os::effective_uid() {
            return Err(FsError::RaceRefused { name: name.into() });
        }
        Ok(file)
    }
    pub fn mkdir(&self, name: &OsStr, mode: u32) -> Result<()> {
        let name = component(name)?;
        os::mkdir(&self.file, name, mode).map_err(error("mkdirat", &self.path.join(name)))
    }
    pub fn unlink(&self, name: &OsStr) -> Result<()> {
        self.remove(name, false)
    }
    /// Unlink only the symlink observed by the caller, including lock-named
    /// links. Never opens the link or its target, and refuses a replaced entry.
    pub fn unlink_symlink(&self, name: &OsStr, expected: &Metadata) -> Result<()> {
        let name = component(name)?;
        let current = self.metadata_at(name, false)?;
        if expected.kind != FileKind::Symlink || !expected.unchanged(&current) {
            return Err(FsError::RaceRefused { name: name.into() });
        }
        os::unlink(&self.file, name, false)
            .map_err(error("unlinkat symlink", &self.path.join(name)))?;
        self.sync()
    }
    pub fn rmdir(&self, name: &OsStr) -> Result<()> {
        self.remove(name, true)
    }
    fn remove(&self, name: &OsStr, directory: bool) -> Result<()> {
        let name = mutable_component(name)?;
        os::unlink(&self.file, name, directory).map_err(error("unlinkat", &self.path.join(name)))
    }
    /// Atomic same-filesystem publication; existing destinations are refused.
    /// This never falls back to a check-then-rename sequence.
    pub fn rename_noreplace(
        &self,
        source: &OsStr,
        destination_dir: &Self,
        destination: &OsStr,
    ) -> Result<()> {
        self.rename(source, destination_dir, destination, os::Rename::NoReplace)
    }
    pub fn replace(
        &self,
        source: &OsStr,
        destination_dir: &Self,
        destination: &OsStr,
    ) -> Result<()> {
        self.rename(source, destination_dir, destination, os::Rename::Replace)
    }
    fn rename(
        &self,
        source: &OsStr,
        destination_dir: &Self,
        destination: &OsStr,
        mode: os::Rename,
    ) -> Result<()> {
        mutable_component(source)?;
        mutable_component(destination)?;
        os::rename(&self.file, source, &destination_dir.file, destination, mode).map_err(
            |source_error| FsError::Rename {
                from_path: self.path.join(source),
                to_path: destination_dir.path.join(destination),
                source: source_error,
            },
        )
    }
    pub fn symlink(&self, target: &Path, name: &OsStr) -> Result<()> {
        let name = mutable_component(name)?;
        os::symlink(target, &self.file, name).map_err(error("symlinkat", &self.path.join(name)))
    }
    /// Read a link's stored target without following it.
    pub fn read_link(&self, name: &OsStr) -> Result<PathBuf> {
        let name = component(name)?;
        os::read_link(&self.file, name).map_err(error("readlinkat", &self.path.join(name)))
    }
    pub fn sync(&self) -> Result<()> {
        os::sync_file(&self.file).map_err(error("fsync directory", &self.path))
    }
    pub fn make_writable(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let permissions = self
            .file
            .metadata()
            .map_err(error("fstat directory", &self.path))?
            .permissions();
        self.file
            .set_permissions(std::fs::Permissions::from_mode(permissions.mode() | 0o700))
            .map_err(error("fchmod directory", &self.path))
    }
    /// Narrow an owned directory through its held descriptor. Detached
    /// provider payloads may have been created with group-readable modes
    /// beneath a private attempt root.
    pub fn make_private(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if self.metadata()?.uid != effective_uid() {
            return Err(FsError::NotPrivate {
                name: self.path.clone().into_os_string(),
            });
        }
        self.file
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .map_err(error("fchmod private directory", &self.path))
    }
    /// A fresh descriptor stream on each call, independent of prior enumeration.
    pub fn entries(&self) -> Result<Entries> {
        DIRECTORY_SCANS.with(|scans| scans.set(scans.get() + 1));
        os::entries(&self.file)
            .map(|stream| Entries {
                stream,
                path: self.path.clone(),
            })
            .map_err(error("opendir", &self.path))
    }
    /// Stage mode-0600 bytes in this directory, fsync the file, atomically
    /// publish, then fsync the directory. A post-rename sync error means the
    /// entry is visible but durability is unconfirmed. The directory must be
    /// writable only by trusted actors. Failed staging is cleaned up best-effort;
    /// a cleanup failure never replaces the original error.
    pub fn atomic_write(
        &self,
        name: &OsStr,
        prefix: &str,
        bytes: &[u8],
        mode: PublishMode,
    ) -> Result<Publication> {
        let mut operations = LocalAtomicWriteOperations;
        self.atomic_write_with_operations(name, prefix, bytes, mode, &mut operations)
    }

    /// Exercise anchored create, write, publish, unlink and directory sync
    /// without leaving an entry behind. Used by preflight paths that need to
    /// prove a destination directory can accept an atomic replacement.
    pub fn probe_writable(&self) -> Result<()> {
        for _ in 0..128 {
            let name = temporary_name()?;
            let publication = match self.atomic_write(
                &name,
                ".provenant-write-probe.",
                b"",
                PublishMode::NoReplace,
            ) {
                Ok(publication) => publication,
                Err(error) if error.is_exists() => continue,
                Err(error) => return Err(error),
            };
            if let Err(error) = publication.require_durable() {
                let _ = self.unlink(&name);
                let _ = self.sync();
                return Err(error);
            }
            self.unlink(&name)?;
            return self.sync();
        }
        Err(error(
            "reserve write probe",
            &self.path.join("<write probe>"),
        )(io::Error::from_raw_os_error(errno::EEXIST)))
    }

    /// Fixture entry for other crates' fault tests; the trait is public only
    /// under `fixture`, so this cannot take the private method's place.
    #[cfg(any(test, feature = "fixture"))]
    #[doc(hidden)]
    pub fn atomic_write_with_faults(
        &self,
        name: &OsStr,
        prefix: &str,
        bytes: &[u8],
        mode: PublishMode,
        faults: &mut dyn AtomicWriteOperations,
    ) -> Result<Publication> {
        self.atomic_write_with_operations(name, prefix, bytes, mode, faults)
    }
    fn atomic_write_with_operations(
        &self,
        name: &OsStr,
        prefix: &str,
        bytes: &[u8],
        mode: PublishMode,
        operations: &mut dyn AtomicWriteOperations,
    ) -> Result<Publication> {
        component(name)?;
        component(OsStr::new(prefix))?;
        for _ in 0..128 {
            let temporary = staging_name(prefix)?;
            let mut file = match self.create_new(&temporary) {
                Ok(file) => file,
                Err(error) if error.is_exists() => continue,
                Err(error) => return Err(error),
            };
            let temporary_path = self.path.join(&temporary);
            let result = operations
                .write(&mut file, bytes, &temporary_path)
                .and_then(|()| operations.sync_file(&file));
            drop(file);
            let result = result.and_then(|()| operations.rename(self, &temporary, name, mode));
            return self.finish_publication(&temporary, result, || operations.sync_directory(self));
        }
        Err(error("reserve staging file", &self.path.join(name))(
            io::Error::from_raw_os_error(errno::EEXIST),
        ))
    }
    /// Atomically replace an entry with a staged symlink and fsync the directory.
    /// Target bytes are stored verbatim; this operation does not follow them.
    /// The same trusted-directory and post-rename durability rules apply.
    pub fn replace_link(&self, name: &OsStr, target: &Path) -> Result<Publication> {
        self.replace_link_with_sync(name, target, || self.sync())
    }
    fn replace_link_with_sync(
        &self,
        name: &OsStr,
        target: &Path,
        sync_directory: impl FnOnce() -> Result<()>,
    ) -> Result<Publication> {
        component(name)?;
        for _ in 0..128 {
            let temporary = staging_name(STAGING_PREFIX)?;
            match self.symlink(target, &temporary) {
                Ok(()) => {}
                Err(error) if error.is_exists() => continue,
                Err(error) => return Err(error),
            }
            return self.finish_publication(
                &temporary,
                self.replace(&temporary, self, name),
                sync_directory,
            );
        }
        Err(error("reserve staging link", &self.path.join(name))(
            io::Error::from_raw_os_error(errno::EEXIST),
        ))
    }
    fn finish_publication(
        &self,
        temporary: &OsStr,
        result: Result<()>,
        sync_directory: impl FnOnce() -> Result<()>,
    ) -> Result<Publication> {
        if let Err(error) = result {
            let _ = self.unlink(temporary);
            return Err(error);
        }
        // A successful rename already consumed temporary. Never unlink its name
        // after publication: a subsequent creator could now own that entry.
        match sync_directory() {
            Ok(()) => Ok(Publication::Durable),
            Err(sync_error) => Ok(Publication::VisibleDurabilityUnconfirmed { sync_error }),
        }
    }
    pub fn read_bounded(&self, name: &OsStr, limit: u64) -> Result<Vec<u8>> {
        self.open_read(name)?.read_bounded(limit)
    }
}

fn verify_lock_directory(name: &OsStr, directory: Metadata, owner_uid: u32) -> Result<()> {
    if directory.kind != FileKind::Directory {
        return Err(FsError::RaceRefused { name: name.into() });
    }
    if directory.uid != owner_uid {
        return Err(FsError::LockRefused {
            name: name.into(),
            reason: LockRefusal::AnchorOwner,
        });
    }
    if directory.mode & 0o022 != 0 {
        return Err(FsError::LockRefused {
            name: name.into(),
            reason: LockRefusal::AnchorPermissions,
        });
    }
    Ok(())
}

fn verify_owner_lock_metadata(
    name: &OsStr,
    before: Option<Metadata>,
    opened: Metadata,
    after: Metadata,
    anchor_device: u64,
    owner_uid: u32,
) -> Result<()> {
    if opened.device != anchor_device
        || after.device != anchor_device
        || before.is_some_and(|metadata| metadata.device != anchor_device)
    {
        return Err(FsError::CrossDevice { path: name.into() });
    }
    if opened.kind != FileKind::Regular
        || after.kind != FileKind::Regular
        || before.is_some_and(|metadata| metadata.kind != FileKind::Regular)
    {
        return Err(FsError::NotRegular { name: name.into() });
    }
    if !opened.same_identity(&after)
        || before.is_some_and(|metadata| !metadata.same_identity(&opened))
    {
        return Err(FsError::RaceRefused { name: name.into() });
    }
    if opened.links != 1 || after.links != 1 || before.is_some_and(|metadata| metadata.links != 1) {
        return Err(FsError::LockRefused {
            name: name.into(),
            reason: LockRefusal::LinkCount,
        });
    }
    if opened.uid != owner_uid
        || after.uid != owner_uid
        || before.is_some_and(|metadata| metadata.uid != owner_uid)
    {
        return Err(FsError::LockRefused {
            name: name.into(),
            reason: LockRefusal::FileOwner,
        });
    }
    if opened.mode & 0o022 != 0
        || after.mode & 0o022 != 0
        || before.is_some_and(|metadata| metadata.mode & 0o022 != 0)
    {
        return Err(FsError::LockRefused {
            name: name.into(),
            reason: LockRefusal::FilePermissions,
        });
    }
    Ok(())
}

/// Pure refusal policy over stat/open/stat observations. This grants no handle
/// authority: the OS adapter must retain the opened descriptor through use.
pub fn verify_directory_identity(
    name: &OsStr,
    before: Metadata,
    opened: Metadata,
    after: Metadata,
    anchor_device: u64,
) -> Result<()> {
    if opened.device != anchor_device {
        return Err(FsError::CrossDevice { path: name.into() });
    }
    if before.kind != FileKind::Directory
        || opened.kind != FileKind::Directory
        || after.kind != FileKind::Directory
        || !before.same_identity(&opened)
        || !opened.same_identity(&after)
    {
        return Err(FsError::RaceRefused { name: name.into() });
    }
    Ok(())
}

/// Lazy, owning directory stream. Each item retains the original OS error and
/// its directory context. Dropping the anchor does not close this stream's
/// independent descriptor.
pub struct Entries {
    stream: os::Entries,
    path: PathBuf,
}
impl Iterator for Entries {
    type Item = Result<OsString>;
    fn next(&mut self) -> Option<Self::Item> {
        self.stream
            .next()
            .map(|result| result.map_err(error("readdir", &self.path)))
    }
}
impl Entries {
    /// Return an opaque offset for resumable traversal of an unchanged tree.
    pub fn position(&mut self) -> Result<DirectoryPosition> {
        self.stream.position().map_err(error("telldir", &self.path))
    }

    /// Resume from a prior offset after checking that the directory is
    /// unchanged. Offsets are filesystem cookies, not entry counts.
    pub fn seek(&mut self, position: DirectoryPosition) -> Result<()> {
        self.stream
            .seek(position)
            .map_err(error("seekdir", &self.path))
    }
}

/// File capability; native handoff stays within the OS and custody boundaries.
#[derive(Debug)]
pub struct FileHandle {
    file: File,
    path: PathBuf,
}
impl FileHandle {
    #[doc(hidden)]
    pub fn handoff_file(&self) -> &File {
        &self.file
    }
    fn regular(file: File, path: &Path) -> Result<Self> {
        if !file
            .metadata()
            .map_err(error("fstat file", path))?
            .is_file()
        {
            return Err(FsError::NotRegular {
                name: path.as_os_str().into(),
            });
        }
        os::clear_nonblocking(&file).map_err(error("clear nonblocking", path))?;
        Ok(Self {
            file,
            path: path.into(),
        })
    }
    /// Trusted initial source path; O_NOFOLLOW applies to its final component.
    pub fn open_source(path: &Path) -> Result<Self> {
        Self::regular(
            os::open_source(path).map_err(error("open source", path))?,
            path,
        )
    }
    /// Like dup: shared file offset; descriptor remains close-on-exec.
    pub fn duplicate(&self) -> Result<Self> {
        self.file
            .try_clone()
            .map(|file| Self {
                file,
                path: self.path.clone(),
            })
            .map_err(error("duplicate file", &self.path))
    }
    pub fn metadata(&self) -> Result<Metadata> {
        self.file
            .metadata()
            .map(Metadata::from_std)
            .map_err(error("fstat file", &self.path))
    }
    pub fn sync(&self) -> Result<()> {
        os::sync_file(&self.file).map_err(error("fsync file", &self.path))
    }
    /// Give the owner write permission through the open descriptor.
    pub fn make_owner_writable(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mode = self
            .file
            .metadata()
            .map_err(error("fstat file", &self.path))?
            .permissions()
            .mode();
        self.file
            .set_permissions(std::fs::Permissions::from_mode(mode | 0o200))
            .map_err(error("fchmod file", &self.path))
    }
    /// Remove group and other access from an owned regular file through its
    /// open descriptor, returning the previous mode. A link, foreign owner or
    /// changed identity refuses: the change never widens access to another
    /// entry, and the caller can warn with the mode it observed.
    pub fn make_owner_private(&self) -> Result<Option<u32>> {
        let before = self.metadata()?;
        if before.kind != FileKind::Regular {
            return Err(FsError::NotRegular {
                name: self.path.as_os_str().into(),
            });
        }
        if before.links != 1 || before.uid != effective_uid() {
            return Err(FsError::NotPrivate {
                name: self.path.as_os_str().into(),
            });
        }
        if before.mode & 0o077 == 0 {
            return Ok(None);
        }
        use std::os::unix::fs::PermissionsExt;
        self.file
            .set_permissions(std::fs::Permissions::from_mode(before.mode & !0o077))
            .map_err(error("fchmod file", &self.path))?;
        let after = self.metadata()?;
        if !before.same_identity(&after)
            || after.kind != FileKind::Regular
            || after.links != 1
            || after.uid != effective_uid()
            || after.mode & 0o077 != 0
        {
            return Err(FsError::RaceRefused {
                name: self.path.as_os_str().into(),
            });
        }
        Ok(Some(before.mode))
    }
    /// Give the owner execute permission through the open descriptor.
    pub fn make_owner_executable(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mode = self
            .file
            .metadata()
            .map_err(error("fstat file", &self.path))?
            .permissions()
            .mode();
        self.file
            .set_permissions(std::fs::Permissions::from_mode(mode | 0o700))
            .map_err(error("fchmod file", &self.path))
    }
    /// Read at most limit+1 bytes from the current offset, then refuse oversize.
    /// Metadata alone is never used to enforce the cap (files can grow).
    pub fn read_bounded(&mut self, limit: u64) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        (&mut self.file)
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|source| FsError::ReadIo {
                path: self.path.clone(),
                source,
            })?;
        if bytes.len() as u64 > limit {
            return Err(FsError::TooLarge { limit });
        }
        Ok(bytes)
    }
}
impl Read for FileHandle {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.file.read(b)
    }
}
impl Write for FileHandle {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.file.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
impl Seek for FileHandle {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        self.file.seek(p)
    }
}

/// Supply host-local identity entropy from the operating system.
pub fn entropy_128() -> Result<[u8; 16]> {
    os::entropy::<16>().map_err(error("getentropy", Path::new("<identity entropy>")))
}

/// OS entropy, no global counter or clock; callers use exclusive creation too.
const STAGING_PREFIX: &str = ".provenant-staging.";

pub fn temporary_name() -> Result<OsString> {
    let bytes = os::entropy::<12>().map_err(error("getentropy", Path::new("<temporary name>")))?;
    let mut name = String::from(STAGING_PREFIX);
    name.push_str(&provenant_core::hex(&bytes));
    Ok(name.into())
}

#[cfg(test)]
// OS lock tests use real time to bound interprocess coordination.
#[allow(clippy::disallowed_methods)]
mod tests;

fn staging_name(prefix: &str) -> Result<OsString> {
    let random = temporary_name()?;
    let mut name = OsString::from(prefix);
    name.push(random);
    name.push(".tmp");
    component(&name)?;
    Ok(name)
}

struct PermissionedAtomicWriteOperations {
    inner: LocalAtomicWriteOperations,
    permissions: u32,
}
impl AtomicWriteOperations for PermissionedAtomicWriteOperations {
    fn write(&mut self, file: &mut FileHandle, bytes: &[u8], path: &Path) -> Result<()> {
        self.inner.write(file, bytes, path)?;
        use std::os::unix::fs::PermissionsExt;
        file.file
            .set_permissions(std::fs::Permissions::from_mode(self.permissions))
            .map_err(error("fchmod staging file", path))
    }
    fn sync_file(&mut self, file: &FileHandle) -> Result<()> {
        self.inner.sync_file(file)
    }
    fn rename(
        &mut self,
        directory: &Directory,
        temporary: &OsStr,
        name: &OsStr,
        mode: PublishMode,
    ) -> Result<()> {
        self.inner.rename(directory, temporary, name, mode)
    }
    fn sync_directory(&mut self, directory: &Directory) -> Result<()> {
        self.inner.sync_directory(directory)
    }
}

mod payload;
pub use payload::PayloadTree;

mod path_io;
pub use path_io::*;

impl Publication {
    /// Require directory durability without retrying an already visible write.
    pub fn require_durable(self) -> Result<()> {
        match self {
            Self::Durable => Ok(()),
            Self::VisibleDurabilityUnconfirmed { sync_error } => Err(sync_error),
        }
    }
}

/// Snapshot names before mutating a bounded directory.
pub fn entry_names(directory: &Directory, limit: usize) -> Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in directory.entries()? {
        let name = entry?;
        if names.len() == limit {
            return Err(FsError::EntryLimit { limit });
        }
        names.push(name);
    }
    Ok(names)
}
