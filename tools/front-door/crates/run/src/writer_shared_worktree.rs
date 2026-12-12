use super::{UncommittedWork, WriterLaunch, budget, error, runtime, uncommitted_reason};
use crate::{Result, RunError};
use provenant_core::CancelToken;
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
        let paths = git.uncommitted_since(base, review_exempt).map_err(error(
            "read writer uncommitted changes",
            Some(self.worktree.path()),
        ))?;
        if paths.is_empty() {
            return Ok(None);
        }
        let sibling_paths = self
            .sibling_clean_committed_paths(state, custody.scope())
            .unwrap_or_default();
        if !paths.iter().any(|path| sibling_paths.contains(path)) {
            return Ok(uncommitted_reason(&paths));
        }
        let current_paths = git.uncommitted_since(base, review_exempt).map_err(error(
            "recheck writer uncommitted changes",
            Some(self.worktree.path()),
        ))?;
        if current_paths != paths {
            return Ok(uncommitted_reason(&current_paths));
        }
        let verified_sibling_paths = self
            .sibling_clean_committed_paths(state, custody.scope())
            .unwrap_or_default();
        if verified_sibling_paths != sibling_paths {
            return Ok(uncommitted_reason(&current_paths));
        }
        let paths: Vec<_> = current_paths
            .into_iter()
            .filter(|path| !sibling_paths.contains(path))
            .collect();
        Ok(uncommitted_reason(&paths))
    }
}
impl WriterLaunch {
    /// Paths another reserved writer committed and still leaves clean in the
    /// shared checkout. Any incomplete evidence disables attribution entirely.
    pub(super) fn sibling_clean_committed_paths(
        &self,
        state: &Path,
        current_scope: Scope,
    ) -> Result<HashSet<Vec<u8>>> {
        let Some((slot, _)) = &self.custody else {
            return Ok(HashSet::new());
        };
        let listing = provenant_supervisor::custody::list_writer_reservations_in_slot(slot)
            .map_err(|error| RunError::Io(std::io::Error::other(error.to_string())))?;
        if !listing.issues.is_empty()
            || !listing
                .reservations
                .iter()
                .any(|reservation| reservation.scope == current_scope)
        {
            return Ok(HashSet::new());
        }

        let state = Directory::open_anchor(state)?;
        let attempts = state.open_verified_directory(OsStr::new("attempts"))?;
        let mut committed_clean = HashSet::new();
        let mut siblings = Vec::new();
        for reservation in listing
            .reservations
            .iter()
            .filter(|reservation| reservation.scope != current_scope)
        {
            let Some(branch) = reservation.branch.as_deref() else {
                return Ok(HashSet::new());
            };
            if branch != self.branch.as_str() {
                return Ok(HashSet::new());
            }
            let attempt_name = reservation.scope.attempt.to_string();
            let Ok(attempt) = attempts.open_verified_directory(OsStr::new(&attempt_name)) else {
                return Ok(HashSet::new());
            };
            let Ok(Some(base)) = reservation.writer_base(
                slot,
                self.worktree.repo().root_dir(),
                self.worktree.repo().private_dir(),
                branch,
            ) else {
                return Ok(HashSet::new());
            };
            let Ok(Some(source)) = crate::objects::bound_source(&attempt) else {
                return Ok(HashSet::new());
            };
            let Ok(tip_before) = crate::objects::private_tip(&source, branch) else {
                return Ok(HashSet::new());
            };
            let Ok(index_before) = source
                .refs
                .read_stable(OsStr::new("index"), 64 * 1024 * 1024)
            else {
                return Ok(HashSet::new());
            };
            let Ok((paths, dirty)) = self.commit_diff_paths(base, tip_before, Some(&source)) else {
                return Ok(HashSet::new());
            };
            let Ok((paths_again, dirty_again)) =
                self.commit_diff_paths(base, tip_before, Some(&source))
            else {
                return Ok(HashSet::new());
            };
            let Ok(tip_after) = crate::objects::private_tip(&source, branch) else {
                return Ok(HashSet::new());
            };
            let Ok(index_after) = source
                .refs
                .read_stable(OsStr::new("index"), 64 * 1024 * 1024)
            else {
                return Ok(HashSet::new());
            };
            let Ok(Some(base_after)) = reservation.writer_base(
                slot,
                self.worktree.repo().root_dir(),
                self.worktree.repo().private_dir(),
                branch,
            ) else {
                return Ok(HashSet::new());
            };
            let Ok(Some(source_after)) = crate::objects::bound_source(&attempt) else {
                return Ok(HashSet::new());
            };
            let Ok(refs_before) = source.refs.metadata() else {
                return Ok(HashSet::new());
            };
            let Ok(objects_before) = source.objects.metadata() else {
                return Ok(HashSet::new());
            };
            let Ok(refs_after) = source_after.refs.metadata() else {
                return Ok(HashSet::new());
            };
            let Ok(objects_after) = source_after.objects.metadata() else {
                return Ok(HashSet::new());
            };
            if tip_before != tip_after
                || base != base_after
                || index_before != index_after
                || paths != paths_again
                || dirty != dirty_again
                || !refs_before.same_identity(&refs_after)
                || !objects_before.same_identity(&objects_after)
            {
                return Ok(HashSet::new());
            }
            let dirty: HashSet<_> = dirty.into_iter().collect();
            committed_clean.extend(paths.into_iter().filter(|path| !dirty.contains(path)));
            siblings.push((
                reservation.scope,
                branch.to_owned(),
                reservation.reservation.clone(),
            ));
        }

        let final_listing =
            provenant_supervisor::custody::list_writer_reservations_in_slot(slot)
                .map_err(|error| RunError::Io(std::io::Error::other(error.to_string())))?;
        if !final_listing.issues.is_empty()
            || !final_listing
                .reservations
                .iter()
                .any(|reservation| reservation.scope == current_scope)
            || siblings.iter().any(|(scope, branch, path)| {
                !final_listing.reservations.iter().any(|reservation| {
                    reservation.scope == *scope
                        && reservation.branch.as_deref() == Some(branch)
                        && reservation.reservation == *path
                })
            })
        {
            return Ok(HashSet::new());
        }
        Ok(committed_clean)
    }
}
