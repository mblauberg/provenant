//! One-shot native index updates. Git's own lock excludes host staging from
//! the snapshot through the branch CAS. Only the successful CAS may install
//! that snapshot. After a crash an old index and a staged undo are identical.
use super::*;
use provenant_os::fs::FileHandle;
use std::{
    io::Write,
    os::unix::fs::PermissionsExt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const LIMIT: u64 = 64 * 1024 * 1024;
const INDEX_LOCK: &str = "index.lock";
const LOCK_NOTICE: &str = "Git index.lock is present. Wait for its owner to finish or confirm the lock is stale before clearing it";

pub(crate) struct IndexUpdate {
    directory: Directory,
    lock: FileHandle,
}

impl IndexUpdate {
    /// Git writes the merge to an isolated copy. It cannot use index.lock
    /// itself as scratch because read-tree replaces its output by rename.
    pub(crate) fn prepare(
        directory: Directory,
        previous: GitOid,
        target: GitOid,
        merge: impl FnOnce(&Path, &[&str]) -> Result<()>,
    ) -> Result<Self> {
        let mut update = Self {
            lock: directory.create_new(OsStr::new(INDEX_LOCK))?,
            directory,
        };
        let directory = &update.directory;
        provenant_confinement::worktrees::check_git_operation_terminal(directory, None)?;
        let metadata = directory.metadata_at(OsStr::new("index"), false)?;
        let original = directory.read_stable(OsStr::new("index"), LIMIT)?;
        let name = provenant_os::fs::temporary_name()?;
        let mut scratch = directory.create_new(&name)?;
        let result = (|| -> Result<()> {
            scratch.write_all(&original)?;
            drop(scratch);
            drop(original);
            let copied = std::fs::File::open(directory.current_path()?.join(&name))?;
            copied.set_permissions(std::fs::Permissions::from_mode(metadata.mode & 0o7777))?;
            copied.set_times(
                std::fs::FileTimes::new().set_modified(system_time_from_ns(metadata.modified_ns)?),
            )?;
            merge(
                &directory.current_path()?.join(&name),
                &[
                    "-c",
                    "core.splitIndex=false",
                    "read-tree",
                    "-i",
                    "-m",
                    &previous.to_string(),
                    &target.to_string(),
                ],
            )?;
            update
                .lock
                .write_all(&directory.read_stable(&name, LIMIT)?)?;
            update
                .lock
                .handoff_file()
                .set_permissions(std::fs::Permissions::from_mode(metadata.mode & 0o7777))?;
            update.lock.handoff_file().set_times(
                std::fs::FileTimes::new().set_modified(system_time_from_ns(metadata.modified_ns)?),
            )?;
            update.lock.sync()?;
            Ok(())
        })();
        directory.unlink(&name)?;
        result?;
        Ok(update)
    }

    pub(crate) fn install(self) -> Result<()> {
        self.directory
            .publish_git_ref_lock(OsStr::new("index"), &self.lock)?;
        Ok(())
    }
}

fn system_time_from_ns(nanoseconds: i128) -> Result<SystemTime> {
    let magnitude = nanoseconds.unsigned_abs();
    let duration = Duration::new(
        (magnitude / 1_000_000_000)
            .try_into()
            .map_err(|_| RunError::Validation("index timestamp is out of range"))?,
        (magnitude % 1_000_000_000) as u32,
    );
    if nanoseconds < 0 {
        UNIX_EPOCH
            .checked_sub(duration)
            .ok_or(RunError::Validation("index timestamp is out of range"))
    } else {
        UNIX_EPOCH
            .checked_add(duration)
            .ok_or(RunError::Validation("index timestamp is out of range"))
    }
}

impl Drop for IndexUpdate {
    fn drop(&mut self) {
        // Identity-checked, so even a new lock after our rename is safe.
        let _ = self
            .directory
            .discard_git_ref_lock(OsStr::new("index"), &self.lock);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct IndexOutOfSync {
    pub followed: Option<GitOid>,
    pub target: Option<GitOid>,
    pub paths: Vec<String>,
    pub reason: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IndexSync {
    Synced,
    Deferred,
    OutOfSync(IndexOutOfSync),
}

pub(crate) fn publish_checkout(
    git: &Path,
    repo: &VerifiedRepo,
    publication: BranchPublication<'_>,
    advance: bool,
    checkpoint: impl FnOnce(GitOid) -> Result<()>,
) -> Result<(Published, IndexSync)> {
    let mut prepared = None;
    let published = publish_branch(git, repo, publication, |previous, target| {
        checkpoint(target)?;
        if advance {
            prepared = Some(prepare(git, repo, previous, target));
        }
        Ok(())
    })?;
    let sync = if advance {
        finish(git, repo, &published, prepared)
    } else {
        IndexSync::Deferred
    };
    Ok((published, sync))
}

fn prepare(
    git: &Path,
    repo: &VerifiedRepo,
    previous: GitOid,
    target: GitOid,
) -> Result<IndexUpdate> {
    IndexUpdate::prepare(
        repo.private_dir().try_clone()?,
        previous,
        target,
        |copy, command| {
            execute_bounded(
                git,
                repo.private_git_dir(),
                repo.root_path(),
                &args(command),
                None,
                Execution {
                    index_file: Some(copy),
                    ..Execution::default()
                },
            )?;
            Ok(())
        },
    )
}

fn finish(
    git: &Path,
    repo: &VerifiedRepo,
    published: &Published,
    prepared: Option<Result<IndexUpdate>>,
) -> IndexSync {
    let target = published.tip.to_string();
    let run = |arguments: &[&str]| {
        execute(
            git,
            repo.private_git_dir(),
            repo.root_path(),
            &args(arguments),
            None,
        )
    };
    let differences = || -> Result<Vec<String>> {
        let meta = repo.private_dir().metadata_at(OsStr::new("index"), false)?;
        if meta.kind != FileKind::Regular || meta.size > LIMIT {
            return Err(RunError::Validation(
                "native index is not a bounded regular file",
            ));
        }
        Ok(run(&[
            "diff-index",
            "--cached",
            "--name-only",
            "--no-renames",
            "-z",
            &target,
            "--",
        ])?
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
    };
    // No ref move, including resume, means no authority to install anything.
    let failure = match prepared {
        Some(update) => {
            let result = update.and_then(|update| {
                let head = run(&["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"])?;
                if head.strip_suffix(b"\n") != Some(target.as_bytes()) {
                    return Err(RunError::Validation(
                        "checkout HEAD moved before native index advance",
                    ));
                }
                update.install()
            });
            match result {
                Ok(()) => return IndexSync::Synced,
                Err(error) => Some(error),
            }
        }
        None => None,
    };
    // A killed publisher can leave Git’s lock behind. On resume its owner
    // cannot be proven, even if the bytes match the planned tree.
    let lock = repo
        .private_dir()
        .metadata_at(OsStr::new(INDEX_LOCK), false);
    let paths = differences();
    let reason = match (lock, failure, &paths) {
        (Ok(_), _, _) => LOCK_NOTICE.into(),
        (Err(error), _, _) if !error.is_not_found() => error.to_string(),
        (_, Some(error), _) => error.to_string(),
        (_, None, Err(error)) => error.to_string(),
        (_, None, Ok(paths)) if paths.is_empty() => return IndexSync::Synced,
        _ => "index differs from the published tip and may contain host staging".into(),
    };
    IndexSync::OutOfSync(IndexOutOfSync {
        followed: (published.previous != published.tip).then_some(published.previous),
        target: Some(published.tip),
        paths: paths.unwrap_or_default(),
        reason,
    })
}
