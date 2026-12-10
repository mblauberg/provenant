//! What a writer's private Git view holds that the host repository lacks.
//!
//! The lane writes everything in its view, so the view never answers for itself.
//! The host's own object store does: a view is held only when its identities
//! match the sealed binding, no Git operation is under way, the host does not
//! borrow objects from the run store, every ref tip in the view (and the settled
//! head) is an object the host already has with all its trees and files, and
//! each index equals the head's tree. Where HEAD or a branch ends does not
//! matter: every tip must be in the host. Branches are compared by existence in
//! the host store, not by reachability: a squash merge deletes the branch, and
//! scratch is not a backup of what the host later prunes. Nothing here reads the
//! lane's configuration or objects.
use super::*;
use std::path::PathBuf;

/// Entries read from the view's refs and the depth they may nest.
const REF_ENTRY_LIMIT: usize = 200_000;
const REF_DEPTH_LIMIT: usize = 64;
const PACKED_REFS_LIMIT: u64 = 64 * 1024 * 1024;
const REFLOG_LIMIT: u64 = 16 * 1024 * 1024;
const INDEX_LIMIT: u64 = 64 * 1024 * 1024;
/// Shared index files copied for one index.
const SHARED_LIMIT: usize = 8;

/// The host repository's common Git directory, found from the project the
/// sealed request names, never from the lane's view or its alternates.
fn host_git_dir(project: &Path) -> Option<std::path::PathBuf> {
    match provenant_os::git::repository_marker(project) {
        Some(marker) => marker.common_dir,
        None => (project.join("HEAD").is_file() && project.join("objects").is_dir())
            .then(|| project.to_owned()),
    }
}

/// A directory below `parent`, or `None` when it does not exist.
fn child(parent: &Directory, name: &str) -> Result<Option<Directory>> {
    match parent.open_verified_directory(OsStr::new(name)) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Whether the private view holds nothing the host repository lacks, given the
/// `head` settlement published for it. Anything missing that should be there,
/// or that cannot be checked, is an error and never "held". Git processes: one
/// `cat-file --batch-check` for every tip, one `rev-list` to prove the tips
/// complete in the host, then one `diff-index` for each index (the common
/// directory's, and the registration's when it has one).
pub(crate) fn view_holds_only(attempt: &Directory, head: GitOid, project: &Path) -> Result<bool> {
    let source = bound_source(attempt)?.ok_or_else(invalid)?;
    if incomplete_git_operation(&source, None)?.is_some() {
        return Ok(false);
    }
    let host = host_git_dir(project).ok_or_else(invalid)?;
    reject_borrowed_store(&host, attempt)?;
    let registration = super::view::registered_directory(&source)?;
    let mut tips = vec![head.to_string()];
    let mut indexes = Vec::new();
    let mut budget = REF_ENTRY_LIMIT;
    for (root, required) in std::iter::once((&source.refs, true)).chain(
        registration
            .iter()
            .map(|registration| (registration, false)),
    ) {
        // HEAD is a tip too: a detached one names a commit no ref may.
        let name = root.read_stable(OsStr::new("HEAD"), 1024)?;
        let text = std::str::from_utf8(&name).map_err(|_| invalid())?.trim();
        if !text.starts_with("ref:") {
            tips.push(GitOid::parse(text).map_err(|_| invalid())?.to_string());
        }
        match child(root, "refs")? {
            Some(refs) => loose_tips(&refs, 0, &mut budget, &mut tips)?,
            None if required => return Err(invalid()),
            None => {}
        }
        match root.read_stable(OsStr::new("index"), INDEX_LIMIT) {
            Ok(bytes) => indexes.push(ViewIndex {
                directories: [root, &source.refs],
                bytes,
            }),
            Err(error) if error.is_not_found() && !required => {}
            Err(error) => return Err(error.into()),
        }
    }
    packed_tips(&source.refs, &mut tips)?;
    stash_tips(&source.refs, &mut tips)?;
    tips.sort();
    tips.dedup();
    let git = provenant_os::git::git_executable().ok_or(RunError::GitUnavailable)?;
    if !host_has_all(&git, &host, project, &tips)? {
        return Ok(false);
    }
    host_is_complete(&git, &host, project, &tips)?;
    indexes_hold_only(&git, &host, project, &indexes, head)
}

/// An index of the view, and the directories its split part may live in: its own,
/// then the common one.
struct ViewIndex<'a> {
    directories: [&'a Directory; 2],
    bytes: Vec<u8>,
}

/// Objects the host store reaches through its alternates, however nested, must
/// not be the run store: the lane's own store would then answer for itself.
fn reject_borrowed_store(host: &Path, attempt: &Directory) -> Result<()> {
    const DEPTH: usize = 8;
    const STORES: usize = 64;
    const ALTERNATES_LIMIT: u64 = 1024 * 1024;
    let path = attempt.current_path()?;
    let state = path
        .parent()
        .and_then(Path::parent)
        .ok_or_else(invalid)?
        .canonicalize()
        .map_err(RunError::Io)?;
    let mut pending = vec![(host.join("objects"), 0_usize)];
    let mut seen = 0;
    while let Some((objects, depth)) = pending.pop() {
        seen += 1;
        if seen > STORES || depth > DEPTH {
            return Err(invalid());
        }
        let objects = match objects.canonicalize() {
            Ok(objects) => objects,
            // Git ignores an alternate that does not exist.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(RunError::Io(error)),
        };
        if depth > 0 && objects.starts_with(&state) {
            return Err(RunError::Validation(
                "the host object store borrows from the run store",
            ));
        }
        let file = objects.join("info/alternates");
        let text = match std::fs::metadata(&file) {
            Ok(metadata) if metadata.len() > ALTERNATES_LIMIT => return Err(invalid()),
            Ok(_) => std::fs::read(&file).map_err(RunError::Io)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(RunError::Io(error)),
        };
        for line in text.split(|byte| *byte == b'\n') {
            let line = line.trim_ascii();
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let entry = unquote(line)?;
            pending.push((objects.join(entry), depth + 1));
        }
    }
    Ok(())
}

/// One alternates entry: a plain path, or the C-quoted form Git also reads.
fn unquote(line: &[u8]) -> Result<std::ffi::OsString> {
    use std::os::unix::ffi::OsStringExt as _;
    let Some(inner) = line.strip_prefix(b"\"") else {
        return Ok(std::ffi::OsString::from_vec(line.to_vec()));
    };
    let inner = inner.strip_suffix(b"\"").ok_or_else(invalid)?;
    let mut bytes = Vec::with_capacity(inner.len());
    let mut rest = inner.iter().copied();
    while let Some(byte) = rest.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        match rest.next().ok_or_else(invalid)? {
            b'n' => bytes.push(b'\n'),
            b't' => bytes.push(b'\t'),
            escaped @ (b'\\' | b'"') => bytes.push(escaped),
            digit @ b'0'..=b'3' => {
                let mut value = u32::from(digit - b'0');
                for _ in 0..2 {
                    let digit = rest.next().ok_or_else(invalid)?;
                    if !(b'0'..=b'7').contains(&digit) {
                        return Err(invalid());
                    }
                    value = value * 8 + u32::from(digit - b'0');
                }
                bytes.push(u8::try_from(value).map_err(|_| invalid())?);
            }
            _ => return Err(invalid()),
        }
    }
    Ok(std::ffi::OsString::from_vec(bytes))
}

/// Every tip's commits, trees and files are in the host, whether or not a host
/// ref reaches them. One Git process; `--quiet` keeps a large walk inside the
/// output limit, and an incomplete tip fails it. Reachability is not required.
fn host_is_complete(git: &Path, host: &Path, cwd: &Path, tips: &[String]) -> Result<()> {
    let mut input = tips.join("\n").into_bytes();
    input.push(b'\n');
    execute_bounded(
        git,
        host,
        cwd,
        &args(&[
            "rev-list",
            "--quiet",
            "--objects",
            "--missing=error",
            "--stdin",
            "--not",
            "--all",
        ]),
        None,
        Execution {
            input: Some(&input),
            ..Execution::default()
        },
    )?;
    Ok(())
}

fn loose_tips(
    directory: &Directory,
    depth: usize,
    budget: &mut usize,
    tips: &mut Vec<String>,
) -> Result<()> {
    if depth > REF_DEPTH_LIMIT {
        return Err(invalid());
    }
    for entry in directory.entries()? {
        let name = entry?;
        *budget = budget.checked_sub(1).ok_or_else(invalid)?;
        match directory.metadata_at(&name, false)?.kind {
            FileKind::Directory => loose_tips(
                &directory.open_verified_directory(&name)?,
                depth + 1,
                budget,
                tips,
            )?,
            FileKind::Regular => tips.extend(ref_tip(&directory.read_stable(&name, 256)?)?),
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

/// The object a ref names; a symbolic ref names another ref that is read itself.
fn ref_tip(bytes: &[u8]) -> Result<Option<String>> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?.trim();
    if text.starts_with("ref:") {
        return Ok(None);
    }
    Ok(Some(
        GitOid::parse(text).map_err(|_| invalid())?.to_string(),
    ))
}

fn packed_tips(refs: &Directory, tips: &mut Vec<String>) -> Result<()> {
    let packed = match refs.read_stable(OsStr::new("packed-refs"), PACKED_REFS_LIMIT) {
        Ok(packed) => packed,
        Err(error) if error.is_not_found() => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for line in packed.split(|byte| *byte == b'\n') {
        // Header lines, then `<oid> <name>`, and `^<oid>` for a peeled tag.
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let text = std::str::from_utf8(line).map_err(|_| invalid())?;
        let oid = match text.strip_prefix('^') {
            Some(peeled) => peeled,
            None => text.split(' ').next().unwrap_or_default(),
        };
        tips.push(GitOid::parse(oid).map_err(|_| invalid())?.to_string());
    }
    Ok(())
}

/// Every entry of the stash reflog: an older stash entry is work too.
fn stash_tips(refs: &Directory, tips: &mut Vec<String>) -> Result<()> {
    let log = || -> provenant_os::fs::Result<Vec<u8>> {
        let logs = refs.open_verified_directory(OsStr::new("logs"))?;
        let logs = logs.open_verified_directory(OsStr::new("refs"))?;
        logs.read_stable(OsStr::new("stash"), REFLOG_LIMIT)
    };
    let log = match log() {
        Ok(log) => log,
        Err(error) if error.is_not_found() => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for line in log
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let text = std::str::from_utf8(line).map_err(|_| invalid())?;
        let new = text.split(' ').nth(1).ok_or_else(invalid)?;
        let oid = GitOid::parse(new).map_err(|_| invalid())?.to_string();
        if oid.bytes().any(|digit| digit != b'0') {
            tips.push(oid);
        }
    }
    Ok(())
}

/// Whether the host object store has every object, in one Git process.
fn host_has_all(git: &Path, host: &Path, cwd: &Path, tips: &[String]) -> Result<bool> {
    let mut input = tips.join("\n").into_bytes();
    input.push(b'\n');
    let output = execute_bounded(
        git,
        host,
        cwd,
        &args(&["cat-file", "--batch-check"]),
        None,
        Execution {
            input: Some(&input),
            ..Execution::default()
        },
    )?;
    let lines = output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if lines.len() != tips.len() {
        return Err(invalid());
    }
    Ok(lines.iter().all(|line| !line.ends_with(b" missing")))
}

/// The shared parts a split index may name. Git reports the name only after it
/// has read the shared part, so the `link` extension is read here instead: its
/// signature, a size, then the object id of the shared index. A path that merely
/// contains `link` yields a name no file has, which is skipped.
fn shared_parts(index: &[u8], width: usize) -> Result<Vec<String>> {
    const CANDIDATES: usize = 100_000;
    let mut names = std::collections::BTreeSet::new();
    for at in 0..index.len().saturating_sub(8 + width) {
        if &index[at..at + 4] != b"link" {
            continue;
        }
        let size = u32::from_be_bytes([index[at + 4], index[at + 5], index[at + 6], index[at + 7]]);
        let end = at + 8 + width;
        if usize::try_from(size).is_ok_and(|size| size >= width && at + 8 + size <= index.len()) {
            let name = format!("sharedindex.{}", provenant_core::hex(&index[at + 8..end]));
            names.insert(super::view::shared_index_name(&name)?.to_owned());
        }
        if names.len() > CANDIDATES {
            return Err(invalid());
        }
    }
    Ok(names.into_iter().collect())
}

/// An owner-only Git directory outside every attempt, removed when dropped. It
/// holds nothing of the lane's but index copies, and borrows the host's objects,
/// so Git can read a split index and compare it with the host's trees without
/// the lane's configuration or objects. A kill leaves it in the system temporary
/// directory, which the operating system empties; nothing under the run store or
/// an attempt ever holds it.
struct PrivateGit(PathBuf);

impl PrivateGit {
    fn new(head: GitOid) -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        let parent = std::env::temp_dir().canonicalize().map_err(RunError::Io)?;
        for _ in 0..8 {
            let name = provenant_os::fs::temporary_name()?;
            let path = parent.join(format!("provenant-index{}", name.to_string_lossy()));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    // From here Drop removes it, whatever fails.
                    let git = Self(path);
                    git.populate(head)?;
                    return Ok(git);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(RunError::Io(error)),
            }
        }
        Err(invalid())
    }

    /// The least Git accepts as a repository: a HEAD, empty `objects` and
    /// `refs`, and the object format the settled head uses.
    fn populate(&self, head: GitOid) -> Result<()> {
        for directory in ["objects", "refs"] {
            std::fs::create_dir(self.0.join(directory)).map_err(RunError::Io)?;
        }
        std::fs::write(self.0.join("HEAD"), "ref: refs/heads/main\n").map_err(RunError::Io)?;
        let config = if head.to_string().len() == 64 {
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"
        } else {
            "[core]\n\trepositoryformatversion = 0\n"
        };
        std::fs::write(self.0.join("config"), config).map_err(RunError::Io)
    }
}

impl Drop for PrivateGit {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether every index matches `head`. The lane can write an index, so Git
/// reads a copy of it in a private Git directory whose objects are the host's,
/// and compares object ids against the head's tree there. A split index brings
/// its shared part along, under the name its `link` extension gives. The copies live
/// outside the attempt, so a preview of collection writes nothing to it.
fn indexes_hold_only(
    git: &Path,
    host: &Path,
    cwd: &Path,
    indexes: &[ViewIndex<'_>],
    head: GitOid,
) -> Result<bool> {
    let private = PrivateGit::new(head)?;
    let anchor = Directory::open_anchor(&private.0)?;
    let objects = host.join("objects");
    let run = |arguments: &[OsString], copy: &Path| {
        execute_bounded(
            git,
            &private.0,
            cwd,
            arguments,
            None,
            Execution {
                index_file: Some(copy),
                alternate_directory: Some(&objects),
                ..Execution::default()
            },
        )
    };
    for (number, index) in indexes.iter().enumerate() {
        let name = format!("index-{number}");
        anchor
            .atomic_write(
                OsStr::new(&name),
                ".index-",
                &index.bytes,
                PublishMode::NoReplace,
            )?
            .require_durable()?;
        let copy = private.0.join(&name);
        let mut present = 0;
        for shared in shared_parts(&index.bytes, head.to_string().len() / 2)? {
            for directory in index.directories {
                match directory.read_stable(OsStr::new(&shared), INDEX_LIMIT) {
                    Ok(bytes) => {
                        present += 1;
                        if present > SHARED_LIMIT {
                            return Err(invalid());
                        }
                        anchor
                            .atomic_write(
                                OsStr::new(&shared),
                                ".index-",
                                &bytes,
                                PublishMode::Replace,
                            )?
                            .require_durable()?;
                        break;
                    }
                    // Not a split index after all, or Git refuses it below.
                    Err(error) if error.is_not_found() => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        let staged = run(
            &args(&[
                "diff-index",
                "--cached",
                "--name-only",
                "--no-renames",
                "-z",
                &head.to_string(),
                "--",
            ]),
            &copy,
        )?;
        if !staged.is_empty() {
            return Ok(false);
        }
    }
    Ok(true)
}
