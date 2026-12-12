use super::{UncommittedWork, WriterLaunch, budget, error, runtime, uncommitted_reason};
use crate::{Result, RunError};
use provenant_core::{CancelToken, GitOid};
use provenant_os::{exec::SystemExecutor, fs::Directory};
use provenant_records::custody::Scope;
use std::{collections::HashSet, ffi::OsStr, path::Path};

impl WriterLaunch {
    /// A diagnostic naming the edits a writer left uncommitted, or `None` when
    /// its tree is clean. A commit does not clean the tree. Call it after
    /// `terminal` succeeds.
    pub(crate) fn uncommitted(
        &self,
        review_exempt: &provenant_confinement::review_exempt::ReviewExempt,
        state: &Path,
        custody: &provenant_supervisor::custody::Recovery,
        cancel: &CancelToken,
    ) -> Result<Option<UncommittedWork>> {
        let base = custody
            .writer_base(
                self.worktree.repo().root_dir(),
                self.worktree.repo().private_dir(),
                self.branch.as_str(),
            )
            .map_err(error(
                "read writer custody base",
                Some(self.worktree.path()),
            ))?;
        let utility = runtime(state)?;
        let executor =
            SystemExecutor::new(1).map_err(error("initialise writer system executor", None))?;
        let git = provenant_confinement::Git::new(
            &executor,
            self.worktree.repo(),
            &utility,
            budget()?,
            cancel,
        );
        let repo = self.worktree.repo();
        let git_path = utility.git_program_path();
        let paths = checkout_changes(
            repo.private_dir(),
            cancel,
            || {
                let tip = crate::objects::resolve_ref(git_path, repo, self.branch.as_str())?;
                use crate::objects::{Execution, execute_bounded, with_clean_view};
                let alternate = repo.common_git_dir().join("objects");
                with_clean_view(git_path, repo, tip, Some(cancel), |_, view| {
                    execute_bounded(
                        git_path,
                        view,
                        repo.root_path(),
                        &["read-tree".into(), tip.to_string().into()],
                        Some(cancel),
                        Execution {
                            alternate_directory: Some(&alternate),
                            ..Execution::default()
                        },
                    )?;
                    git.uncommitted_since_in_index(base, tip, review_exempt, &view.join("index"))
                        .map_err(error(
                            "read writer worktree changes",
                            Some(self.worktree.path()),
                        ))
                })
                .map(|paths| (tip, paths))
            },
            |tip| self.sibling_clean_committed_paths(state, custody.scope(), tip),
        )?;
        Ok(uncommitted_reason(&paths))
    }
}

const CHECKOUT_LOCK: &str = "provenant-settlement.lock";

/// Publication and census take the same lock. A publisher may complete between
/// two censuses, never between the pinned read and attribution within one.
pub(super) fn lock_checkout(
    directory: &Directory,
    cancel: &CancelToken,
) -> Result<provenant_os::fs::LockGuard> {
    use provenant_core::Clock;
    let clock = provenant_os::clock::SystemClock::new();
    let budget = provenant_core::WaitBudget::cli(clock.mono_now(), 30)
        .map_err(|_| RunError::Validation("checkout settlement wait budget"))?;
    Ok(directory.lock(
        OsStr::new(CHECKOUT_LOCK),
        provenant_os::fs::LockMode::Exclusive,
        budget,
        cancel,
        &clock,
    )?)
}

fn checkout_changes(
    directory: &Directory,
    cancel: &CancelToken,
    observe: impl FnOnce() -> Result<(GitOid, Vec<Vec<u8>>)>,
    siblings: impl FnOnce(GitOid) -> Result<HashSet<Vec<u8>>>,
) -> Result<Vec<Vec<u8>>> {
    let _checkout = lock_checkout(directory, cancel)?;
    let (tip, mut paths) = observe()?;
    if !paths.is_empty() {
        let committed = siblings(tip)?;
        paths.retain(|path| !committed.contains(path));
    }
    Ok(paths)
}

impl WriterLaunch {
    /// A released reservation cannot invalidate a different sibling's proof.
    /// Already published work is accounted for by the pinned checkout tree.
    fn sibling_clean_committed_paths(
        &self,
        state: &Path,
        current_scope: Scope,
        checkout: GitOid,
    ) -> Result<HashSet<Vec<u8>>> {
        let Some((slot, _)) = &self.custody else {
            return Ok(HashSet::new());
        };
        let listing = provenant_supervisor::custody::list_writer_reservations_in_slot(slot)
            .map_err(|error| RunError::Io(std::io::Error::other(error.to_string())))?;
        if !listing
            .reservations
            .iter()
            .any(|r| r.scope == current_scope)
        {
            return Ok(HashSet::new());
        }
        let state = Directory::open_anchor(state)?;
        let attempts = state.open_verified_directory(OsStr::new("attempts"))?;
        let git = provenant_os::git::git_executable().ok_or(RunError::GitUnavailable)?;
        let repo = self.worktree.repo();
        let branch = self.branch.as_str();
        Ok(committed_by_siblings(listing.reservations, |reservation| {
            if reservation.scope == current_scope || reservation.branch.as_deref() != Some(branch) {
                return None;
            }
            let attempt = attempts
                .open_verified_directory(OsStr::new(&reservation.scope.attempt.to_string()))
                .ok()?;
            let base = || {
                reservation
                    .writer_base(slot, repo.root_dir(), repo.private_dir(), branch)
                    .ok()
                    .flatten()
            };
            let before = base()?;
            let source = crate::objects::bound_source(&attempt).ok()??;
            let tip = crate::objects::private_tip(&source, branch).ok()?;
            if tip == before || crate::objects::is_ancestor(&git, repo, tip, checkout) {
                return None;
            }
            let index = || {
                source
                    .refs
                    .read_stable(OsStr::new("index"), 64 * 1024 * 1024)
                    .ok()
            };
            let original = index()?;
            let (mut paths, dirty) = self.commit_diff_paths(before, tip, Some(&source)).ok()?;
            if crate::objects::private_tip(&source, branch).ok()? != tip
                || base()? != before
                || index()? != original
            {
                return None;
            }
            let rebound = crate::objects::bound_source(&attempt).ok()??;
            if !source
                .refs
                .metadata()
                .ok()?
                .same_identity(&rebound.refs.metadata().ok()?)
                || !source
                    .objects
                    .metadata()
                    .ok()?
                    .same_identity(&rebound.objects.metadata().ok()?)
            {
                return None;
            }
            let dirty: HashSet<_> = dirty.into_iter().collect();
            paths.retain(|path| !dirty.contains(path));
            Some(paths)
        }))
    }
}

/// Evidence is scoped to a reservation. A publisher may release its slot
/// without moving the tip again while a third writer remains private.
fn committed_by_siblings<T>(
    reservations: impl IntoIterator<Item = T>,
    evidence: impl FnMut(T) -> Option<Vec<Vec<u8>>>,
) -> HashSet<Vec<u8>> {
    reservations
        .into_iter()
        .filter_map(evidence)
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use provenant_os::fs::{FsError, LockMode};

    #[test]
    // Spec: docs/specs/run.md#lane-git-and-import
    fn shared_worktree_excludes_publication_through_the_last_sibling_observation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = Directory::open_anchor(root.path())?;
        let other = Directory::open_anchor(root.path())?;
        let cancel = CancelToken::new();
        let probe = || other.try_lock(OsStr::new(CHECKOUT_LOCK), LockMode::Exclusive);
        let blocked = || assert!(matches!(probe(), Err(FsError::LockTimeout { .. })));
        let tip = GitOid::parse(&"1".repeat(40)).unwrap();
        for with_edit in [false, true] {
            for third in [false, true] {
                // Publication first, release before listing, release after
                // listing, or publication queued behind the census. In the
                // middle two cases HEAD never moves during attribution.
                for phase in ["published", "released", "releasing", "queued"] {
                    let dirty = checkout_changes(
                        &dir,
                        &cancel,
                        || {
                            blocked();
                            let mut paths = Vec::new();
                            if phase == "queued" {
                                paths.push(b"writer-b".to_vec());
                            }
                            if third {
                                paths.push(b"writer-c".to_vec());
                            }
                            if with_edit {
                                paths.push(b"edit".to_vec());
                            }
                            Ok((tip, paths))
                        },
                        |observed| {
                            assert_eq!(observed, tip);
                            blocked();
                            let mut reservations = vec![];
                            if phase != "released" {
                                reservations.push("writer-b");
                            }
                            if third {
                                reservations.push("writer-c");
                            }
                            Ok(committed_by_siblings(reservations, |name| {
                                blocked();
                                if name == "writer-b" && phase != "queued" {
                                    // Missing proof for B must not discard C.
                                    return None;
                                }
                                Some(vec![name.as_bytes().to_vec()])
                            }))
                        },
                    )?;
                    let expected: Vec<_> =
                        with_edit.then(|| b"edit".to_vec()).into_iter().collect();
                    assert_eq!(dirty, expected, "{phase}, third writer {third}");
                    drop(probe()?);
                }
            }
        }
        Ok(())
    }
}
