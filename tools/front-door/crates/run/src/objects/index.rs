//! One-shot native index updates. Git's own lock excludes host staging from
//! the snapshot through the branch CAS. Only the successful CAS may install
//! that snapshot. After a crash an old index and a staged undo are identical.
use super::*;
use provenant_os::fs::FileHandle;
use std::io::Write;

const LIMIT: u64 = 64 * 1024 * 1024;
pub(crate) const NATIVE_INDEX_REMEDY: &str = "git reset -q";

pub(crate) struct IndexUpdate<'a> {
    directory: &'a Directory,
    lock: FileHandle,
}

impl<'a> IndexUpdate<'a> {
    /// Git writes the merge to an isolated copy. It cannot use index.lock
    /// itself as scratch because read-tree replaces its output by rename.
    pub(crate) fn prepare(
        directory: &'a Directory,
        merge: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Self> {
        let mut update = Self {
            directory,
            lock: directory.create_new(OsStr::new("index.lock"))?,
        };
        let original = directory.read_stable(OsStr::new("index"), LIMIT)?;
        let name = provenant_os::fs::temporary_name()?;
        let mut scratch = directory.create_new(&name)?;
        let result = (|| -> Result<()> {
            scratch.write_all(&original)?;
            drop(scratch);
            merge(&directory.current_path()?.join(&name))?;
            update
                .lock
                .write_all(&directory.read_stable(&name, LIMIT)?)?;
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

impl Drop for IndexUpdate<'_> {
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

fn prepare<'a>(
    git: &Path,
    repo: &'a VerifiedRepo,
    previous: GitOid,
    target: GitOid,
) -> Result<IndexUpdate<'a>> {
    IndexUpdate::prepare(repo.private_dir(), |copy| {
        if provenant_confinement::worktrees::incomplete_git_operation(repo.private_dir(), None)?
            .is_some()
        {
            return Err(RunError::Validation("unfinished Git operation"));
        }
        execute_bounded(
            git,
            repo.private_git_dir(),
            repo.root_path(),
            &args(&[
                "read-tree",
                "-i",
                "-m",
                &previous.to_string(),
                &target.to_string(),
            ]),
            None,
            Execution {
                index_file: Some(copy),
                ..Execution::default()
            },
        )?;
        Ok(())
    })
}

fn finish(
    git: &Path,
    repo: &VerifiedRepo,
    published: &Published,
    prepared: Option<Result<IndexUpdate<'_>>>,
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
    let result = (|| -> Result<()> {
        if let Some(update) = prepared {
            let update = update?;
            let head = run(&["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"])?;
            if head.strip_suffix(b"\n") != Some(target.as_bytes()) {
                return Err(RunError::Validation(
                    "checkout HEAD moved before native index advance",
                ));
            }
            return update.install();
        }
        // No ref move, including resume. There is no authority to write.
        run(&["diff-index", "--cached", "--quiet", &target, "--"])?;
        Ok(())
    })();
    match result {
        Ok(()) => IndexSync::Synced,
        Err(error) => {
            let paths = run(&[
                "diff-index",
                "--cached",
                "--name-only",
                "--no-renames",
                "-z",
                &target,
                "--",
            ])
            .unwrap_or_default()
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect();
            IndexSync::OutOfSync(IndexOutOfSync {
                followed: Some(published.previous),
                target: Some(published.tip),
                paths,
                reason: error.to_string(),
            })
        }
    }
}
