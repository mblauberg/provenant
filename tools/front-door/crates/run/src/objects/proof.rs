//! What a writer's private Git view holds that the host repository lacks.
//!
//! The lane writes everything in its view, so the view never answers for itself.
//! The host's own object store does: a view is held only when its identities
//! match the sealed binding, no Git operation is under way, every ref tip in it
//! (and the settled head) is an object the host already has, and each index
//! equals the head's tree. Where HEAD or a branch ends does not matter: every tip
//! must be in the host. Branches are compared by existence in the host store, not
//! by reachability: a squash merge deletes the branch, and scratch is not a
//! backup of what the host later prunes.
use super::*;
use std::path::PathBuf;

/// Entries read from the view's refs and the depth they may nest.
const REF_ENTRY_LIMIT: usize = 200_000;
const REF_DEPTH_LIMIT: usize = 64;
const PACKED_REFS_LIMIT: u64 = 64 * 1024 * 1024;
const REFLOG_LIMIT: u64 = 16 * 1024 * 1024;
const INDEX_LIMIT: u64 = 64 * 1024 * 1024;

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
/// or unreadable, is an error and never "held". Two or three Git processes
/// run: one `cat-file --batch-check` for every tip, then one `diff-index` for
/// each index (the common directory's, and the registration's when it has one).
pub(crate) fn view_holds_only(attempt: &Directory, head: GitOid, project: &Path) -> Result<bool> {
    let source = bound_source(attempt)?.ok_or_else(invalid)?;
    if incomplete_git_operation(&source, None)?.is_some() {
        return Ok(false);
    }
    let host = host_git_dir(project).ok_or_else(invalid)?;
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
            Ok(index) => indexes.push(index),
            Err(error) if error.is_not_found() && !required => {}
            Err(error) => return Err(error.into()),
        }
    }
    packed_tips(&source.refs, &mut tips)?;
    stash_tips(&source.refs, &mut tips)?;
    tips.sort();
    tips.dedup();
    let git = provenant_os::git::git_executable().ok_or(RunError::GitUnavailable)?;
    Ok(host_has_all(&git, &host, project, &tips)?
        && indexes_hold_only(&git, &host, project, &indexes, head)?)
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

/// An owner-only directory outside every attempt, removed when dropped. A
/// kill leaves it in the system temporary directory, which the operating system
/// empties; nothing under the run store or an attempt ever holds it.
struct PrivateTemporary(PathBuf);

impl PrivateTemporary {
    fn new() -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        let parent = std::env::temp_dir().canonicalize().map_err(RunError::Io)?;
        for _ in 0..8 {
            let name = provenant_os::fs::temporary_name()?;
            let path = parent.join(format!("provenant-index{}", name.to_string_lossy()));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(RunError::Io(error)),
            }
        }
        Err(invalid())
    }
}

impl Drop for PrivateTemporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether every index matches `head`. The lane can write an index, so Git
/// reads a copy of it and compares object ids against the head's tree in the host
/// store: the lane's objects and configuration are never read. The copies live
/// outside the attempt, so a preview of collection writes nothing to it.
fn indexes_hold_only(
    git: &Path,
    host: &Path,
    cwd: &Path,
    indexes: &[Vec<u8>],
    head: GitOid,
) -> Result<bool> {
    let temporary = PrivateTemporary::new()?;
    let anchor = Directory::open_anchor(&temporary.0)?;
    for (number, index) in indexes.iter().enumerate() {
        let name = format!("index-{number}");
        anchor
            .atomic_write(OsStr::new(&name), ".index-", index, PublishMode::NoReplace)?
            .require_durable()?;
        let copy = temporary.0.join(&name);
        let staged = execute_bounded(
            git,
            host,
            cwd,
            &args(&[
                "diff-index",
                "--cached",
                "--name-only",
                "--no-renames",
                "-z",
                &head.to_string(),
                "--",
            ]),
            None,
            Execution {
                index_file: Some(&copy),
                ..Execution::default()
            },
        )?;
        if !staged.is_empty() {
            return Ok(false);
        }
    }
    Ok(true)
}
