//! Filesystem FFI. All descriptors stay behind private File/Directory handles.
use crate::fs::{FileKind, Metadata};
#[cfg(target_os = "linux")]
use std::ffi::CStr;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::IntoRawFd;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

/// Environment variable selecting the process-wide durability level.
pub const DURABILITY_ENV: &str = "PROVENANT_DURABILITY";

fn is_relaxed(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("relaxed"))
}

/// True when `PROVENANT_DURABILITY=relaxed`; read once per process.
pub fn durability_relaxed() -> bool {
    static RELAXED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *RELAXED.get_or_init(|| is_relaxed(std::env::var_os(DURABILITY_ENV).as_deref()))
}

/// Flush a file or directory descriptor. macOS `sync_all` already issues
/// `F_FULLFSYNC` (a storage-device flush), so it is the single sync there; the
/// relaxed setting uses plain `fsync`, which survives a process crash but not
/// power loss. Elsewhere `sync_all` is already plain `fsync`.
pub fn sync_file(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if durability_relaxed() {
        // SAFETY: the descriptor is owned by `file` and remains open for the call.
        return retry(|| unsafe { libc::fsync(file.as_raw_fd()) }).map(drop);
    }
    file.sync_all()
}

pub fn canonicalize(path: &Path) -> io::Result<std::path::PathBuf> {
    std::fs::canonicalize(path)
}

pub fn resolve_existing_ancestor(path: &Path) -> io::Result<std::path::PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match canonicalize(existing) {
            Ok(mut bound) => {
                for name in missing.iter().rev() {
                    bound.push(name);
                }
                return Ok(bound);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = existing.file_name().ok_or(error)?;
                if !matches!(
                    existing.components().next_back(),
                    Some(std::path::Component::Normal(_))
                ) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid missing path component",
                    ));
                }
                missing.push(name.to_os_string());
                existing = existing.parent().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "missing path parent")
                })?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn string(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}
fn status(result: i32) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
// Retry only calls whose failure has no completed result to consume.
fn retry(mut call: impl FnMut() -> i32) -> io::Result<i32> {
    loop {
        let result = call();
        if result >= 0 {
            return Ok(result);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}
pub(crate) const CREATE_OPEN_ATTEMPTS: usize = 5;

/// Retry transient ENOENT from concurrent O_CREAT calls, bounded so a removed
/// parent or genuinely absent path remains an error.
pub(crate) fn retry_create_open<T>(mut open: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut attempt = 1;
    loop {
        match open() {
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && attempt < CREATE_OPEN_ATTEMPTS =>
            {
                attempt += 1;
            }
            result => return result,
        }
    }
}

fn open_at(directory: i32, path: &OsStr, flags: i32, mode: u32) -> io::Result<File> {
    let path = string(path)?;
    // On macOS/APFS, concurrent openat(O_CREAT) calls for one new name can
    // return ENOENT to a loser after another caller has created the entry.
    // Retry that transient result at the shared creation boundary; a missing
    // parent still returns ENOENT after the bounded attempts.
    let mut open = || {
        retry(|| {
            // SAFETY: the borrowed directory descriptor and NUL-terminated path
            // stay live through openat, which retains neither pointer.
            unsafe {
                libc::openat(
                    directory,
                    path.as_ptr(),
                    flags | libc::O_CLOEXEC,
                    mode as libc::c_uint,
                )
            }
        })
    };
    let fd = if flags & libc::O_CREAT != 0 {
        retry_create_open(&mut open)
    } else {
        open()
    }
    .map_err(|error| classify_open_error(directory, &path, flags, error))?;
    // SAFETY: the loop exits only after openat successfully returned a fresh fd.
    // No other owner exists; File closes it once on Drop.
    Ok(unsafe { File::from_raw_fd(fd) })
}
fn classify_open_error(directory: i32, path: &CString, flags: i32, error: io::Error) -> io::Error {
    // Linux reports ENOTDIR for O_DIRECTORY|O_NOFOLLOW on a link, Darwin
    // ELOOP. Inspect the final entry without following it and canonicalise
    // only a positively identified symlink. Classification grants no access
    // and the entry may still change after this observation.
    if flags & libc::O_NOFOLLOW != 0
        && matches!(error.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP))
    {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: live directory/name and correctly aligned output. Read the
        // output only after success; no ownership or pointers escape.
        if unsafe {
            libc::fstatat(
                directory,
                path.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
        {
            // SAFETY: successful fstatat initialised stat.
            if unsafe { stat.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFLNK {
                return io::Error::from_raw_os_error(libc::ELOOP);
            }
        }
    }
    error
}
pub fn open_anchor(path: &Path) -> io::Result<File> {
    // Trailing / asks the kernel to follow a symlink as a directory even with
    // O_NOFOLLOW. Remove separators first while preserving the root path.
    let mut bytes = path.as_os_str().as_bytes();
    while bytes.len() > 1 && bytes.last() == Some(&b'/') {
        bytes = &bytes[..bytes.len() - 1];
    }
    open_directory_at(libc::AT_FDCWD, OsStr::from_bytes(bytes), libc::O_NOFOLLOW)
}
pub fn open_directory(dir: &File, name: &OsStr, follow: bool) -> io::Result<File> {
    open_directory_at(
        dir.as_raw_fd(),
        name,
        if follow { 0 } else { libc::O_NOFOLLOW },
    )
}
/// A macOS sandbox may grant a confined lane exact files inside a directory
/// without listing it. Such a directory still opens for search, which permits
/// fstat and *at operations but no listing, so it confers no added access.
fn open_directory_at(directory: i32, path: &OsStr, flags: i32) -> io::Result<File> {
    let result = open_at(
        directory,
        path,
        libc::O_RDONLY | libc::O_DIRECTORY | flags,
        0,
    );
    #[cfg(target_os = "macos")]
    if result
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(libc::EPERM))
    {
        return open_at(directory, path, libc::O_SEARCH | flags, 0);
    }
    result
}
pub fn open_lock(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir.as_raw_fd(),
        name,
        libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0o600,
    )
}
pub fn open_lock_existing(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir.as_raw_fd(),
        name,
        libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
}
pub fn open_read(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir.as_raw_fd(),
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
}
pub fn open_read_follow(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_NONBLOCK, 0)
}
pub fn open_source(path: &Path) -> io::Result<File> {
    open_at(
        libc::AT_FDCWD,
        path.as_os_str(),
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
}
pub fn create_new(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir.as_raw_fd(),
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    )
}
pub fn open_append_at(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir.as_raw_fd(),
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0o600,
    )
}
pub fn metadata_at(dir: &File, name: &OsStr, follow: bool) -> io::Result<Metadata> {
    let name = string(name)?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: dir is borrowed and live, name is NUL-terminated, and stat has
    // the required size/alignment. fstatat initialises it only on success;
    // no ownership or pointers escape. Concurrent queries are independent.
    status(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW },
        )
    })?;
    // SAFETY: successful fstatat above initialised every field of stat.
    let stat = unsafe { stat.assume_init() };
    #[cfg(target_os = "macos")]
    let ns = stat.st_mtime_nsec;
    #[cfg(target_os = "linux")]
    let ns = stat.st_mtime_nsec;
    #[allow(clippy::unnecessary_cast)] // libc field widths differ across OSes.
    Ok(Metadata {
        kind: match stat.st_mode & libc::S_IFMT {
            libc::S_IFREG => FileKind::Regular,
            libc::S_IFDIR => FileKind::Directory,
            libc::S_IFLNK => FileKind::Symlink,
            _ => FileKind::Other,
        },
        device: stat.st_dev as u64,
        inode: stat.st_ino as u64,
        links: stat.st_nlink as u64,
        size: stat.st_size.max(0) as u64,
        allocated: (stat.st_blocks.max(0) as u64).saturating_mul(512),
        modified_ns: i128::from(stat.st_mtime) * 1_000_000_000 + i128::from(ns),
        changed_ns: i128::from(stat.st_ctime) * 1_000_000_000 + i128::from(stat.st_ctime_nsec),
        uid: stat.st_uid,
        mode: stat.st_mode as u32,
    })
}

/// Change permissions on a directory entry relative to a held parent. The
/// caller must first inspect the entry without following links. Platforms with
/// `AT_SYMLINK_NOFOLLOW` reject links instead of changing their targets.
pub fn chmod_at(dir: &File, name: &OsStr, mode: u32) -> io::Result<()> {
    let name = string(name)?;
    // SAFETY: dir is borrowed and live, the name is NUL-terminated, and the
    // operation is anchored to dir. AT_SYMLINK_NOFOLLOW prevents link targets
    // from receiving the permission change.
    status(unsafe {
        libc::fchmodat(
            dir.as_raw_fd(),
            name.as_ptr(),
            mode as libc::mode_t,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
}
/// APFS exclusive allocation. Unsupported filesystems omit this attribute.
#[cfg(target_os = "macos")]
pub fn private_size_at(dir: &File, name: &OsStr) -> io::Result<Option<u64>> {
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 8;
    const FSOPT_ATTR_CMN_EXTENDED: libc::c_ulong = 0x20;
    const FSOPT_NOFOLLOW: libc::c_ulong = 1;
    // Darwin extended common attributes occupy forkattr in struct attrlist.
    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }
    unsafe extern "C" {
        fn getattrlistat(
            fd: libc::c_int,
            path: *const libc::c_char,
            attrs: *mut AttrList,
            buffer: *mut libc::c_void,
            size: libc::size_t,
            options: libc::c_ulong,
        ) -> libc::c_int;
    }
    let name = string(name)?;
    let mut attrs = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: ATTR_CMNEXT_PRIVATESIZE,
    };
    let mut buffer = [0_u8; 32];
    // SAFETY: borrowed fd, live NUL-terminated name and correctly sized writable
    // attrlist/buffer survive the call. No pointer escapes or ownership changes.
    // Queries are independent and errno is thread local. Flags are
    // FSOPT_ATTR_CMN_EXTENDED | FSOPT_NOFOLLOW, so final links are not followed.
    let result = retry(|| unsafe {
        getattrlistat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut attrs,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            FSOPT_ATTR_CMN_EXTENDED | FSOPT_NOFOLLOW,
        )
    });
    match result {
        Ok(_) => decode_private_size(&buffer),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOTSUP | libc::EINVAL | libc::ENOSYS)
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(any(target_os = "macos", test))]
fn decode_private_size(buffer: &[u8; 32]) -> io::Result<Option<u64>> {
    // Darwin attribute replies use four-byte packing. Parse native bytes rather
    // than imposing Rust's alignment on the returned attribute_set_t and u64.
    let length = u32::from_ne_bytes(buffer[0..4].try_into().map_err(io::Error::other)?);
    if length < 24 || length > buffer.len() as u32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid attribute reply length",
        ));
    }
    let returned = u32::from_ne_bytes(buffer[20..24].try_into().map_err(io::Error::other)?);
    if returned & 8 == 0 {
        return Ok(None);
    }
    if length < 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated private size",
        ));
    }
    let bytes = i64::from_ne_bytes(buffer[24..32].try_into().map_err(io::Error::other)?);
    u64::try_from(bytes)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative private size"))
}

#[cfg(not(target_os = "macos"))]
pub fn private_size_at(_dir: &File, _name: &OsStr) -> io::Result<Option<u64>> {
    Ok(None)
}

#[cfg(test)]
mod private_size_tests {
    use super::*;
    #[test]
    fn returned_attributes_control_private_size() -> io::Result<()> {
        let mut reply = [0_u8; 32];
        reply[..4].copy_from_slice(&32_u32.to_ne_bytes());
        reply[24..32].copy_from_slice(&42_u64.to_ne_bytes());
        assert_eq!(decode_private_size(&reply)?, None);
        reply[20..24].copy_from_slice(&8_u32.to_ne_bytes());
        assert_eq!(decode_private_size(&reply)?, Some(42));
        reply[..4].copy_from_slice(&24_u32.to_ne_bytes());
        assert!(decode_private_size(&reply).is_err());
        reply[..4].copy_from_slice(&32_u32.to_ne_bytes());
        reply[24..32].copy_from_slice(&(-1_i64).to_ne_bytes());
        assert!(decode_private_size(&reply).is_err());
        Ok(())
    }
}

pub fn mkdir(dir: &File, name: &OsStr, mode: u32) -> io::Result<()> {
    let name = string(name)?;
    // SAFETY: borrowed fd and NUL-terminated name stay live; mkdirat retains
    // neither, transfers no ownership, and reports thread-local errno.
    retry(|| unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) })
        .map(|_| ())
}
#[cfg(target_os = "macos")]
pub fn clone_file(source: &File, dir: &File, name: &OsStr) -> io::Result<()> {
    let name = string(name)?;
    // SAFETY: both descriptors and the NUL-terminated name remain live for
    // the call. fclonefileat retains no pointers and refuses an existing name.
    retry(|| unsafe { libc::fclonefileat(source.as_raw_fd(), dir.as_raw_fd(), name.as_ptr(), 0) })
        .map(|_| ())
}
/// Copy-on-write clone of a regular file into a new entry, by the `FICLONE`
/// ioctl (btrfs, XFS with reflink, and similar). It never copies bytes: on a
/// filesystem without reflink the ioctl fails and so does this, leaving no
/// entry behind. The new file keeps the source's permission bits.
#[cfg(target_os = "linux")]
pub fn clone_file(source: &File, dir: &File, name: &OsStr) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    /// `_IOW(0x94, 9, int)`, the request that makes `libc::ioctl` share extents.
    const FICLONE: libc::c_ulong = 0x4004_9409;
    let mode = source.metadata()?.permissions().mode() & 0o7777;
    let created = create_new(dir, name)?;
    // SAFETY: both descriptors are live for the call; FICLONE takes the source
    // descriptor by value and retains nothing.
    let cloned =
        retry(|| unsafe { libc::ioctl(created.as_raw_fd(), FICLONE as _, source.as_raw_fd()) })
            .map(|_| ())
            .and_then(|()| created.set_permissions(std::fs::Permissions::from_mode(mode)));
    if let Err(error) = cloned {
        drop(created);
        let _ = unlink(dir, name, false);
        return Err(error);
    }
    Ok(())
}
pub fn unlink(dir: &File, name: &OsStr, directory: bool) -> io::Result<()> {
    let name = string(name)?;
    // SAFETY: live borrowed fd/name; unlinkat acts on the directory entry, never
    // follows a final symlink, retains no memory and reports errno on failure.
    retry(|| unsafe {
        libc::unlinkat(
            dir.as_raw_fd(),
            name.as_ptr(),
            if directory { libc::AT_REMOVEDIR } else { 0 },
        )
    })
    .map(|_| ())
}
pub enum Rename {
    Replace,
    NoReplace,
}
pub fn rename(
    from: &File,
    source: &OsStr,
    to: &File,
    destination: &OsStr,
    mode: Rename,
) -> io::Result<()> {
    let source = string(source)?;
    let destination = string(destination)?;
    retry(|| match mode {
        Rename::Replace => {
            // SAFETY: both fds are borrowed from live owners and both paths are
            // live NUL-terminated components. renameat retains no pointers and
            // atomically changes the directory entry.
            unsafe {
                libc::renameat(
                    from.as_raw_fd(),
                    source.as_ptr(),
                    to.as_raw_fd(),
                    destination.as_ptr(),
                )
            }
        }
        #[cfg(target_os = "linux")]
        Rename::NoReplace => {
            // SAFETY: both fds are borrowed from live owners and both paths are
            // live NUL-terminated components. renameat2 retains no pointers
            // and atomically refuses an existing destination.
            unsafe {
                libc::renameat2(
                    from.as_raw_fd(),
                    source.as_ptr(),
                    to.as_raw_fd(),
                    destination.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            }
        }
        #[cfg(target_os = "macos")]
        Rename::NoReplace => {
            // SAFETY: both fds are borrowed from live owners and both paths are
            // live NUL-terminated components. renameatx_np retains no pointers
            // and atomically refuses an existing destination.
            unsafe {
                libc::renameatx_np(
                    from.as_raw_fd(),
                    source.as_ptr(),
                    to.as_raw_fd(),
                    destination.as_ptr(),
                    libc::RENAME_EXCL,
                )
            }
        }
    })
    .map(|_| ())
}
pub fn symlink(target: &Path, dir: &File, name: &OsStr) -> io::Result<()> {
    let target = string(target.as_os_str())?;
    let name = string(name)?;
    // SAFETY: strings and borrowed descriptor remain live; symlinkat copies
    // target bytes, retains no pointers and reports thread-local errno.
    status(unsafe { libc::symlinkat(target.as_ptr(), dir.as_raw_fd(), name.as_ptr()) })
}
pub fn entropy<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    // SAFETY: exclusive writable buffer is live and below getentropy's 256-byte
    // bound. It retains no pointer; concurrent calls share no Rust state.
    status(unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) })?;
    Ok(bytes)
}
/// A position that survives reopening an unchanged directory. Darwin's libc
/// telldir cookies belong to one DIR stream, so retain the kernel block and
/// record offset instead. Linux exposes a persistent kernel cookie directly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DirectoryPosition {
    pub block: i64,
    pub offset: u64,
}

#[cfg(target_os = "macos")]
pub struct Entries {
    file: File,
    buffer: [u8; 4096],
    length: usize,
    offset: usize,
    block: i64,
    finished: bool,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    // Darwin's 64-bit directory syscall, also used by libc readdir. The public
    // getdirentries symbol is the obsolete 32-bit-inode interface.
    fn __getdirentries64(
        fd: libc::c_int,
        buffer: *mut u8,
        length: usize,
        base: *mut libc::off_t,
    ) -> libc::ssize_t;
}

#[cfg(target_os = "macos")]
impl Entries {
    fn fill(&mut self) -> io::Result<()> {
        let mut base = 0;
        // SAFETY: file owns a live directory fd; buffer and base are writable
        // for the declared lengths. The syscall retains neither pointer.
        let count = unsafe {
            __getdirentries64(
                self.file.as_raw_fd(),
                self.buffer.as_mut_ptr(),
                self.buffer.len(),
                &mut base,
            )
        };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        self.block = base;
        self.length = count as usize;
        self.offset = 0;
        self.finished = count == 0;
        Ok(())
    }

    pub fn position(&mut self) -> io::Result<DirectoryPosition> {
        Ok(DirectoryPosition {
            block: self.block,
            offset: self.offset as u64,
        })
    }

    pub fn seek(&mut self, position: DirectoryPosition) -> io::Result<()> {
        let offset = usize::try_from(position.offset)
            .map_err(|_| io::Error::other("invalid directory record offset"))?;
        if position.block < 0 || offset > self.buffer.len() {
            return Err(io::Error::other("invalid directory position"));
        }
        // SAFETY: file owns a live fd. lseek changes only this iterator's
        // independent descriptor and retains no pointers.
        if unsafe { libc::lseek(self.file.as_raw_fd(), position.block, libc::SEEK_SET) } < 0 {
            return Err(io::Error::last_os_error());
        }
        self.fill()?;
        if offset > self.length {
            return Err(io::Error::other("directory position changed"));
        }
        // Verify a record boundary instead of accepting an offset into a name.
        while self.offset < offset {
            self.record()?;
        }
        if self.offset != offset {
            return Err(io::Error::other("invalid directory record boundary"));
        }
        Ok(())
    }

    fn record(&mut self) -> io::Result<OsString> {
        let remaining = &self.buffer[self.offset..self.length];
        if remaining.len() < 22 {
            return Err(io::Error::other("truncated directory record"));
        }
        let length = usize::from(u16::from_ne_bytes([remaining[16], remaining[17]]));
        let name_length = usize::from(u16::from_ne_bytes([remaining[18], remaining[19]]));
        if length < 22
            || length > remaining.len()
            || name_length >= length - 21
            || remaining[21 + name_length] != 0
        {
            return Err(io::Error::other("invalid directory record"));
        }
        let name = OsString::from_vec(remaining[21..21 + name_length].to_vec());
        self.offset += length;
        Ok(name)
    }
}

#[cfg(target_os = "macos")]
impl Iterator for Entries {
    type Item = io::Result<OsString>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.finished {
                return None;
            }
            if self.offset == self.length {
                if let Err(error) = self.fill() {
                    self.finished = true;
                    return Some(Err(error));
                }
                if self.finished {
                    return None;
                }
            }
            match self.record() {
                Ok(name) if name == "." || name == ".." => continue,
                Ok(name) => return Some(Ok(name)),
                Err(error) => {
                    self.finished = true;
                    return Some(Err(error));
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub fn entries(dir: &File) -> io::Result<Entries> {
    let file = open_at(
        dir.as_raw_fd(),
        OsStr::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    )?;
    Ok(Entries {
        file,
        buffer: [0; 4096],
        length: 0,
        offset: 0,
        block: 0,
        finished: false,
    })
}

#[cfg(target_os = "linux")]
pub struct Entries {
    stream: *mut libc::DIR,
    finished: bool,
}
#[cfg(target_os = "linux")]
impl Entries {
    /// Return the opaque position of the next directory entry. The cookie can
    /// be reused with `seek` while the directory identity and contents remain
    /// unchanged.
    pub fn position(&mut self) -> io::Result<DirectoryPosition> {
        // SAFETY: the iterator uniquely owns this live DIR stream.
        let position = unsafe { libc::telldir(self.stream) };
        if position < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(DirectoryPosition {
                block: position as i64,
                offset: 0,
            })
        }
    }

    /// Resume this directory stream from an opaque cookie returned by
    /// `position`. The caller must validate directory identity and mtime.
    pub fn seek(&mut self, position: DirectoryPosition) -> io::Result<()> {
        let position = libc::c_long::try_from(position.block)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid directory cookie"))?;
        // SAFETY: the iterator uniquely owns this live DIR stream. `seekdir`
        // retains no pointers and the cookie came from this filesystem's
        // `telldir` implementation.
        unsafe { libc::seekdir(self.stream, position) };
        self.finished = false;
        Ok(())
    }
}
#[cfg(target_os = "linux")]
impl Drop for Entries {
    fn drop(&mut self) {
        // SAFETY: fdopendir transferred unique ownership to this iterator.
        // Each readdir borrow ends before next()/Drop; no stream is shared.
        // closedir frees the stream and closes its owned descriptor once.
        unsafe { libc::closedir(self.stream) };
    }
}
#[cfg(target_os = "linux")]
impl Iterator for Entries {
    type Item = io::Result<OsString>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        loop {
            // SAFETY: returns this thread's live errno slot, which is read and
            // written only during this call to next().
            #[cfg(target_os = "macos")]
            let errno = unsafe { libc::__error() };
            #[cfg(target_os = "linux")]
            // SAFETY: returns this thread's live errno slot for this call.
            let errno = unsafe { libc::__errno_location() };
            // SAFETY: errno is the current thread's live errno slot.
            unsafe { *errno = 0 };
            // SAFETY: &mut self gives exclusive access to the owned stream;
            // readdir's returned entry is borrowed until the next call.
            let entry = unsafe { libc::readdir(self.stream) };
            if entry.is_null() {
                self.finished = true;
                // SAFETY: errno remains the current thread's live errno slot.
                return if unsafe { *errno } == 0 {
                    None
                } else {
                    Some(Err(io::Error::last_os_error()))
                };
            }
            // SAFETY: entry is non-null and valid until the next readdir call;
            // d_name is the directory record's NUL-terminated byte array.
            let name_ptr = unsafe { (*entry).d_name.as_ptr() };
            // SAFETY: name_ptr points to the NUL-terminated d_name field of
            // this live directory entry; bytes are copied before next().
            let name = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
            if name != b"." && name != b".." {
                return Some(Ok(OsString::from_vec(name.to_vec())));
            }
        }
    }
}
#[cfg(target_os = "linux")]
pub fn entries(dir: &File) -> io::Result<Entries> {
    // openat(.) gives an independent offset; dup would share enumeration state.
    let fresh = open_at(
        dir.as_raw_fd(),
        OsStr::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    )?;
    // SAFETY: fresh owns a live directory fd; fdopendir transfers ownership only
    // on success. No pointer is shared with another iterator or thread.
    let stream = unsafe { libc::fdopendir(fresh.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    let _ = fresh.into_raw_fd(); // closedir owns its descriptor now.
    Ok(Entries {
        stream,
        finished: false,
    })
}

/// Called only after fstat has verified a regular file; FIFOs are refused first.
pub fn clear_nonblocking(file: &File) -> io::Result<()> {
    // SAFETY: borrowed live fd; fcntl retains no pointers or ownership. The file
    // has not escaped yet, so flags cannot race another user of this description.
    let flags = retry(|| unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) })?;
    // SAFETY: same live fd, preserving all status flags other than O_NONBLOCK.
    retry(|| unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) })
        .map(|_| ())
}

pub fn open_append(path: &Path, mode: u32) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    // O_NONBLOCK prevents a FIFO open from waiting before regular-file refusal.
    std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(mode)
        .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
}
pub fn open_following(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
}
pub fn try_flock(file: &File, mode: crate::fs::LockMode) -> io::Result<()> {
    let op = match mode {
        crate::fs::LockMode::Shared => libc::LOCK_SH,
        crate::fs::LockMode::Exclusive => libc::LOCK_EX,
    } | libc::LOCK_NB;
    // SAFETY: file owns a live descriptor throughout this single nonblocking
    // flock call. It changes only that open file description's advisory lock,
    // retains no pointers and transfers no ownership. EINTR is returned so the
    // safe owner can retry within its WaitBudget.
    status(unsafe { libc::flock(file.as_raw_fd(), op) })
}
/// Whether the descriptor closes on exec, so no child can inherit it.
pub fn is_cloexec(file: &File) -> bool {
    // SAFETY: borrowed live fd; F_GETFD reads its descriptor flags only.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
    flags >= 0 && flags & libc::FD_CLOEXEC != 0
}
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid reads only the calling process's effective UID and has no
    // pointer, ownership, lifetime or concurrency requirements.
    unsafe { libc::geteuid() }
}

pub fn wait(duration: std::time::Duration) {
    std::thread::sleep(duration);
}

/// Read a link's native bytes without following the target. The explicit cap
/// refuses truncation, including an entry that grows during inspection.
pub fn read_link(directory: &File, name: &OsStr) -> io::Result<std::path::PathBuf> {
    let name = string(name)?;
    let mut bytes = vec![0u8; 65_537];
    // SAFETY: directory is borrowed and live, name is NUL-terminated and bytes
    // is writable for its full length. No pointers or ownership escape; the
    // syscall is independent of concurrent readers and errno is thread-local.
    let count = unsafe {
        libc::readlinkat(
            directory.as_raw_fd(),
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let count =
        usize::try_from(count).map_err(|_| io::Error::from_raw_os_error(libc::EOVERFLOW))?;
    if count >= bytes.len() {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    bytes.truncate(count);
    Ok(OsString::from_vec(bytes).into())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    pub fn mkfifo(path: &Path) -> io::Result<()> {
        let path = string(path.as_os_str())?;
        // SAFETY: owned NUL-terminated path lives through mkfifo, which retains
        // no pointer and creates no owning descriptor. Errors use thread errno.
        status(unsafe { libc::mkfifo(path.as_ptr(), 0o600) })
    }
    pub fn is_nonblocking(file: &File) -> bool {
        // SAFETY: read-only fcntl on a live borrowed fd, no ownership transfer.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        flags & libc::O_NONBLOCK != 0
    }
    #[test]
    fn retry_repeats_only_interrupted_calls() {
        let mut calls = 0;
        let result = retry(|| {
            calls += 1;
            if calls == 1 {
                // SAFETY: platform accessor returns this thread's live errno
                // slot; no pointer escapes or aliases another thread.
                #[cfg(target_os = "macos")]
                let slot = unsafe { libc::__error() };
                #[cfg(target_os = "linux")]
                // SAFETY: returns this thread's live errno slot for this call.
                let slot = unsafe { libc::__errno_location() };
                // SAFETY: slot is the live thread-local errno location above.
                unsafe { *slot = libc::EINTR };
                -1
            } else {
                7
            }
        })
        .unwrap();
        assert_eq!(result, 7);
        assert_eq!(calls, 2);
        let mut calls = 0;
        let error = retry(|| {
            calls += 1;
            // SAFETY: platform accessor returns this thread's live errno
            // slot; no pointer escapes or aliases another thread.
            #[cfg(target_os = "macos")]
            let slot = unsafe { libc::__error() };
            #[cfg(target_os = "linux")]
            // SAFETY: returns this thread's live errno slot for this call.
            let slot = unsafe { libc::__errno_location() };
            // SAFETY: slot is the live thread-local errno location above.
            unsafe { *slot = libc::EACCES };
            -1
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
    }
    #[test]
    fn anchors_opened_directories_and_files_are_all_cloexec() {
        let temp = tempfile::tempdir().unwrap();
        let anchor = open_anchor(temp.path()).unwrap();
        mkdir(&anchor, OsStr::new("child"), 0o700).unwrap();
        let child = open_directory(&anchor, OsStr::new("child"), false).unwrap();
        let new = create_new(&child, OsStr::new("file")).unwrap();
        let read = open_read(&child, OsStr::new("file")).unwrap();
        let source = open_source(&temp.path().join("child/file")).unwrap();
        for file in [&anchor, &child, &new, &read, &source] {
            // SAFETY: file owns a live descriptor and remains borrowed through
            // this read-only fcntl; no ownership transfers or concurrent close.
            let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0);
            assert_ne!(flags & libc::FD_CLOEXEC, 0);
        }
    }
}

pub fn current_path(file: &File) -> io::Result<std::path::PathBuf> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "macos")]
    {
        let mut bytes = [0_u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes at most PATH_MAX bytes to this buffer.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, bytes.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let length = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        Ok(std::path::PathBuf::from(OsStr::from_bytes(
            &bytes[..length],
        )))
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }
}

#[cfg(test)]
mod durability_tests {
    use super::*;

    #[test]
    fn only_the_exact_relaxed_value_relaxes_durability() {
        assert!(is_relaxed(Some(OsStr::new("relaxed"))));
        for value in [None, Some(""), Some("full"), Some("Relaxed"), Some("1")] {
            assert!(!is_relaxed(value.map(OsStr::new)));
        }
    }
}
