//! Whether the host holds every Git object a writer's private view holds.
//!
//! The invariant is that deleting scratch never deletes a Git object the host
//! lacks, and the only objects scratch can hold are in the view's own store.
//! Objects a ref or a stash names that are not in that store are in the host (or
//! nowhere), so no deletion loses them, and no ref, stash or reachability rule is
//! needed. A view is held when:
//!
//! 1. its identities match the sealed binding and no Git operation is open,
//!    where a leftover `index.lock` counts as one;
//! 2. every object in its own store (loose by name, packed from each pack's
//!    index, never through its alternates) is in the host, asked in one
//!    `cat-file --batch-check`; a pack without an index is not held;
//! 3. each index equals the settled head's tree, and none is split;
//! 4. the host does not borrow objects from the run store.
//!
//! A view that is readable but cannot be proved (over a read limit, odd host
//! alternates, another registration) is not held. The Git calls share the
//! caller's cancellation and what is left of its budget, up to a small ceiling
//! per view. Running out is an error, which keeps the view and retries.
use super::*;
use crate::scratch_proof::Budget;
use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, Instant},
};

/// Most time one view's proof may take, whatever the pass has left.
const VIEW_CEILING: Duration = Duration::from_secs(10);
/// Most objects one view may name before it is not provably held.
const OBJECT_LIMIT: usize = 1_000_000;
/// Largest index or pack index read.
const FILE_LIMIT: u64 = 64 * 1024 * 1024;

/// Whether the host holds everything in the view.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ViewState {
    Held,
    /// The view holds work the host lacks, or something that might. The string is
    /// the bound candidate directory, whose private Git must stay.
    Unheld(String),
}

/// The host repository's common Git directory, found from the project the
/// sealed request names, never from the lane's view or its alternates.
fn host_git_dir(project: &Path) -> Option<PathBuf> {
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

/// The host's Git, run inside the caller's cancellation and one view's share of
/// its time: what is left runs out into an error, never into "not held".
struct HostGit<'a> {
    git: PathBuf,
    host: &'a Path,
    cwd: &'a Path,
    cancel: &'a provenant_core::CancelToken,
    deadline: Instant,
}

impl HostGit<'_> {
    #[allow(clippy::disallowed_methods)] // Bound the proof in real time.
    fn remaining(&self) -> Result<Duration> {
        if self.cancel.is_cancelled() {
            return Err(RunError::Validation("the proof was cancelled"));
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(RunError::ObjectImportLimit(
                "the proof's time budget ran out before the view was read",
            ))
    }

    fn run(
        &self,
        arguments: &[&str],
        input: Option<&[u8]>,
        index_file: Option<&Path>,
    ) -> Result<Vec<u8>> {
        execute_bounded(
            &self.git,
            self.host,
            self.cwd,
            &args(arguments),
            Some(self.cancel),
            Execution {
                timeout: self.remaining()?,
                input,
                index_file,
                ..Execution::default()
            },
        )
    }
}

/// Whether the host holds everything in the view, given the `head` settlement
/// published for it. A view that cannot be read in time is an error, never
/// "not held".
pub(crate) fn view_holds_only(
    attempt: &Directory,
    head: GitOid,
    project: &Path,
    budget: &Budget<'_>,
) -> Result<ViewState> {
    let candidate = super::view::object_binding(attempt)?
        .ok_or(RunError::Validation("the private Git binding is missing"))?
        .candidate;
    let source =
        bound_source(attempt)?.ok_or(RunError::Validation("the private Git binding is missing"))?;
    Ok(if holds(&source, attempt, head, project, budget)? {
        ViewState::Held
    } else {
        ViewState::Unheld(candidate)
    })
}

#[allow(clippy::disallowed_methods)] // Bound the proof in real time.
fn holds(
    source: &ObjectSource,
    attempt: &Directory,
    head: GitOid,
    project: &Path,
    budget: &Budget<'_>,
) -> Result<bool> {
    let host =
        host_git_dir(project).ok_or(RunError::Validation("the host repository cannot be found"))?;
    let git = HostGit {
        git: provenant_os::git::git_executable().ok_or(RunError::GitUnavailable)?,
        host: &host,
        cwd: project,
        cancel: budget.cancel,
        deadline: Instant::now() + budget.remaining.min(VIEW_CEILING),
    };
    git.remaining()?;
    if host_borrows(&host, attempt)? {
        return Ok(false);
    }
    let registration = super::view::registered_directory(source)?;
    // The lane's own registration is the only one read; any other one may hold
    // an index, an operation or work this proof does not look at.
    if let Some(registry) = child(&source.refs, provenant_core::LANE_GIT_WORKTREES_DIR)? {
        for entry in registry.entries()? {
            if entry? != OsStr::new(provenant_core::LANE_GIT_REGISTRATION) {
                return Ok(false);
            }
        }
    }
    let roots: Vec<&Directory> = std::iter::once(&source.refs)
        .chain(registration.as_ref())
        .collect();
    if incomplete_git_operation(source, None)?.is_some() {
        return Ok(false);
    }
    for root in &roots {
        match root.metadata_at(OsStr::new("index.lock"), false) {
            Ok(_) => return Ok(false),
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error.into()),
        }
        for entry in root.entries()? {
            if entry?
                .to_str()
                .is_some_and(|name| name.starts_with("sharedindex."))
            {
                return Ok(false);
            }
        }
    }
    let Some(names) = own_objects(source, head, &git)? else {
        return Ok(false);
    };
    if !host_has_all(&git, &names)? {
        return Ok(false);
    }
    indexes_equal_head(&roots, head, &git)
}

/// Whether the host store, through its alternates however nested, is or may be
/// the run store, where the lane's own store would answer for itself. Alternates
/// that cannot be followed safely (quoted, too deep, too many, too large) count
/// as borrowing, so the view is not held; a real I/O error is an error.
fn host_borrows(host: &Path, attempt: &Directory) -> Result<bool> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = attempt.current_path()?;
    let state = path
        .parent()
        .and_then(Path::parent)
        .ok_or(RunError::Validation(
            "the attempt directory has no state root",
        ))?
        .canonicalize()
        .map_err(RunError::Io)?;
    let mut pending = vec![(host.join("objects"), 0_usize)];
    let mut seen = 0;
    while let Some((objects, depth)) = pending.pop() {
        seen += 1;
        if seen > 64 || depth > 8 {
            return Ok(true);
        }
        let objects = match objects.canonicalize() {
            Ok(objects) => objects,
            // Git ignores an alternate that does not exist.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(RunError::Io(error)),
        };
        if depth > 0 && objects.starts_with(&state) {
            return Ok(true);
        }
        let file = objects.join("info/alternates");
        let text = match std::fs::metadata(&file) {
            Ok(metadata) if metadata.len() > 1024 * 1024 => return Ok(true),
            Ok(_) => std::fs::read(&file).map_err(RunError::Io)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(RunError::Io(error)),
        };
        for line in text.split(|byte| *byte == b'\n') {
            match line.first() {
                None | Some(b'#') => {}
                // Git also reads a C-quoted path; it is not followed here.
                Some(b'"') => return Ok(true),
                Some(_) => pending.push((objects.join(OsStr::from_bytes(line)), depth + 1)),
            }
        }
    }
    Ok(false)
}

/// A file's bytes, or `None` over the read limit: readable but not provably held.
fn read_limited(directory: &Directory, name: &OsStr) -> Result<Option<Vec<u8>>> {
    match directory.read_stable(name, FILE_LIMIT) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(provenant_os::fs::FsError::TooLarge { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn is_hex(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether `git-common/objects` is empty or holds only the pointer to the view's
/// own store that preparation writes, byte for byte. Anything else, a changed
/// alternates file or any other entry included, is not held.
fn only_pointer(store: &Directory, source: &ObjectSource) -> Result<bool> {
    let names = store
        .entries()?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let [info] = names.as_slice() else {
        return Ok(names.is_empty());
    };
    let is_kind = |directory: &Directory, name: &OsStr, kind: FileKind| {
        directory
            .metadata_at(name, false)
            .map(|metadata| metadata.kind == kind)
    };
    if info != OsStr::new("info") || !is_kind(store, info, FileKind::Directory)? {
        return Ok(false);
    }
    let info = store.open_verified_directory(info)?;
    let names = info
        .entries()?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let alternates = OsStr::new("alternates");
    if names != [alternates] || !is_kind(&info, alternates, FileKind::Regular)? {
        return Ok(false);
    }
    let expected = super::view::common_alternates(&source.objects.current_path()?);
    Ok(read_limited(&info, alternates)?.is_some_and(|bytes| bytes == expected))
}

/// The name of every object in the view's own store: loose ones by file name,
/// packed ones from each pack's index. Never follows the view's alternates.
/// `None` when the store cannot be listed completely (a pack without an index,
/// or objects where the view's Git does not keep them).
fn own_objects(
    source: &ObjectSource,
    head: GitOid,
    git: &HostGit<'_>,
) -> Result<Option<Vec<String>>> {
    let width = head.to_string().len();
    // A lane Git that ignored its object directory writes here instead.
    if let Some(stray) = child(&source.refs, "objects")?
        && !only_pointer(&stray, source)?
    {
        return Ok(None);
    }
    let mut names = Vec::new();
    // Past the object limit the view is readable but not provably held: not held.
    let mut add = |name: String| {
        names.push(name);
        names.len() <= OBJECT_LIMIT
    };
    for entry in source.objects.entries()? {
        let entry = entry?;
        let Some(fan) = entry
            .to_str()
            .filter(|name| name.len() == 2 && is_hex(name))
        else {
            continue;
        };
        git.remaining()?;
        let Some(directory) = child(&source.objects, fan)? else {
            continue;
        };
        for file in directory.entries()? {
            if let Some(rest) = file?
                .to_str()
                .filter(|rest| rest.len() == width - 2 && is_hex(rest))
                && !add(format!("{fan}{rest}"))
            {
                return Ok(None);
            }
        }
    }
    if let Some(pack) = child(&source.objects, "pack")? {
        let (mut packs, mut indexes) = (BTreeSet::new(), BTreeSet::new());
        for entry in pack.entries()? {
            let entry = entry?;
            let Some(name) = entry.to_str() else { continue };
            if let Some(stem) = name.strip_suffix(".pack") {
                packs.insert(stem.to_owned());
            } else if let Some(stem) = name.strip_suffix(".idx") {
                indexes.insert(stem.to_owned());
            }
        }
        if !packs.is_subset(&indexes) {
            return Ok(None);
        }
        let mut show: Vec<&str> = vec!["show-index"];
        if width == 64 {
            show.push("--object-format=sha256");
        }
        for stem in &indexes {
            let Some(bytes) = read_limited(&pack, OsStr::new(&format!("{stem}.idx")))? else {
                return Ok(None);
            };
            let listing = git.run(&show, Some(&bytes), None)?;
            for line in listing.split(|byte| *byte == b'\n') {
                let line = std::str::from_utf8(line).map_err(|_| {
                    RunError::Validation("a pack index lists an object that is not text")
                })?;
                if let Some(name) = line.split_whitespace().nth(1)
                    && !add(name.to_owned())
                {
                    return Ok(None);
                }
            }
        }
    }
    names.sort();
    names.dedup();
    Ok(Some(names))
}

/// Whether the host has every named object, in one `cat-file --batch-check`.
fn host_has_all(git: &HostGit<'_>, names: &[String]) -> Result<bool> {
    if names.is_empty() {
        return Ok(true);
    }
    let mut input = names.join("\n").into_bytes();
    input.push(b'\n');
    let output = git.run(&["cat-file", "--batch-check"], Some(&input), None)?;
    let lines = output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if lines.len() != names.len() {
        return Err(RunError::Validation(
            "the host answered for a different number of objects than were asked",
        ));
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
        Err(RunError::Validation(
            "no private temporary directory could be created",
        ))
    }
}

impl Drop for PrivateTemporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether every index equals `head`'s tree. The lane can write an index, so Git
/// reads a copy of it in the host, outside the attempt: a preview of collection
/// writes nothing to it. The common index is required, the registration's is not.
fn indexes_equal_head(roots: &[&Directory], head: GitOid, git: &HostGit<'_>) -> Result<bool> {
    let temporary = PrivateTemporary::new()?;
    let anchor = Directory::open_anchor(&temporary.0)?;
    let head = head.to_string();
    for (number, root) in roots.iter().enumerate() {
        let bytes = match read_limited(root, OsStr::new("index")) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(false),
            Err(RunError::Filesystem(error)) if error.is_not_found() && number > 0 => continue,
            Err(error) => return Err(error),
        };
        let name = format!("index-{number}");
        anchor
            .atomic_write(OsStr::new(&name), ".index-", &bytes, PublishMode::NoReplace)?
            .require_durable()?;
        let copy = temporary.0.join(&name);
        let staged = git.run(
            &[
                "diff-index",
                "--cached",
                "--name-only",
                "--no-renames",
                "-z",
                &head,
                "--",
            ],
            None,
            Some(&copy),
        )?;
        if !staged.is_empty() {
            return Ok(false);
        }
    }
    Ok(true)
}
