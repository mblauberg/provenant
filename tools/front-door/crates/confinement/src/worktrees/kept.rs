//! What clean-up keeps whatever its landing proof says: paths that
//! `gc.projects.keep_paths` names, checkouts with submodules, and checkouts that
//! someone may still be using.
//! Spec: docs/specs/disk.md#scratch-and-cache-custody

use super::gc::{PreviewWalk, SelectedRetirement, entry_names_until, latest_git_activity};
use super::{
    CollectionMode, ForgeObservation, GitRead, GitRefName, GitWorktree, WorktreeContext,
    WorktreeError, WorktreeGcPolicy, WorktreeInfo, WorktreeOrigin, exit_code, load_owner,
    matches_pattern, owner, run_git, trim_ascii, verify_removal_submodules,
};
use crate::repo::VerifiedWorktree;
use provenant_core::CancelToken;
use provenant_os::fs::{Directory, FileKind, FsError};
use provenant_records::custody::{LandingPredicate, RemovalUncertainty};
use std::path::Path;

pub(super) const KEPT: &str = "excluded by gc.projects.keep_paths";

/// Why a checkout outside the caller's scope is only listed.
pub(super) const OUTSIDE_PROVENANT: &str = "made outside Provenant; this pass only lists it";

/// Why a collector must keep a whole checkout, before it retires anything. An
/// error means that this could not be settled, so it keeps the checkout too.
pub(super) fn checkout(
    context: &WorktreeContext<'_>,
    worktree: &VerifiedWorktree,
    patterns: &[String],
    cancel: &CancelToken,
) -> Result<Option<&'static str>, WorktreeError> {
    let repo = worktree.repo();
    if keeps(
        patterns,
        repo.root_dir(),
        repo.root_path(),
        Path::new(""),
        &mut || cancel.is_cancelled(),
    )? {
        return Ok(Some(KEPT));
    }
    // Git removes such a checkout only when told to skip its own final check.
    Ok(
        (!verify_removal_submodules(context, repo, cancel)?.is_empty()).then_some(
            "has submodules; remove it with `provenant worktree remove` when nobody needs it",
        ),
    )
}

fn made_for_a_lane(worktree: &VerifiedWorktree) -> Result<bool, WorktreeError> {
    Ok(load_owner(worktree)?.is_some_and(|owner| owner.origin == WorktreeOrigin::Lane))
}

/// Whether Provenant wrote a record of making this checkout. Its path and its
/// name say nothing.
pub(super) fn made_by_provenant(worktree: &VerifiedWorktree) -> Result<bool, WorktreeError> {
    Ok(made_for_a_lane(worktree)? || owner::was_created(worktree)?)
}

/// Why a clean checkout may still be in use. Work that has not landed waits for
/// its pull request to close. Any checkout waits until its tree and its branch
/// have been quiet for `gc.idle`, except a lane's own once its work has landed.
/// A person who asks for checkouts made outside Provenant to go as well needs
/// neither for work that another ref holds.
#[allow(clippy::too_many_arguments)] // One question about one candidate.
pub(super) fn in_use(
    context: &WorktreeContext<'_>,
    lane: &WorktreeInfo,
    worktree: &VerifiedWorktree,
    action: &SelectedRetirement,
    forge: &ForgeObservation,
    policy: &WorktreeGcPolicy<'_>,
    walk: &PreviewWalk,
    cancel: &CancelToken,
) -> Result<Option<(Option<RemovalUncertainty>, String)>, WorktreeError> {
    let (state, landed) = match action {
        // The caller has just landed this branch.
        SelectedRetirement::Subsumed(_) if policy.mode == CollectionMode::LandingCleanup => {
            return Ok(None);
        }
        SelectedRetirement::Subsumed(proof) if proof.predicate == LandingPredicate::Landed => {
            ("landed", true)
        }
        SelectedRetirement::Subsumed(_) => ("held by another ref, not landed", false),
        SelectedRetirement::Idle => ("not subsumed", false),
    };
    if matches!(action, SelectedRetirement::Subsumed(_)) && !made_by_provenant(worktree)? {
        return Ok(None);
    }
    let finished = match forge {
        ForgeObservation::Open { .. } => false,
        ForgeObservation::Absent => true,
        ForgeObservation::Closed { head } => landed || *head == lane.head,
        ForgeObservation::Merged { .. } | ForgeObservation::Unknown(_) => landed,
    };
    if !finished {
        let cause = match forge {
            ForgeObservation::Unknown(_) => RemovalUncertainty::OfflineForge,
            _ => RemovalUncertainty::UnprovenLanding,
        };
        return Ok(Some((Some(cause), format!("{state}; forge: {forge:?}"))));
    }
    if landed && made_for_a_lane(worktree)? {
        return Ok(None);
    }
    let committed = run_git(
        context,
        context.repo,
        GitRead::CommitTime { tip: lane.head },
        cancel,
    )?;
    if exit_code(&committed)? != 0 {
        return Err(WorktreeError::InvalidOutput);
    }
    let committed: i64 = std::str::from_utf8(trim_ascii(&committed.stdout.bytes))
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or(WorktreeError::InvalidOutput)?;
    let branch = lane
        .branch
        .as_deref()
        .map(GitRefName::new)
        .transpose()
        .map_err(|_| WorktreeError::InvalidOutput)?;
    let newest = walk
        .newest(worktree.repo().root_dir(), 0, false)?
        .max(latest_git_activity(
            worktree.repo(),
            branch.as_ref(),
            i128::from(committed) * 1_000_000_000,
        )?);
    Ok((newest >= policy.written_before_ns)
        .then(|| (None, format!("{state}; recent work retained"))))
}

/// What to do about a Git lock that nothing could still hold: no run record,
/// writer lease or process in the tree, and no live process that the lock's
/// reason names. Clean-up never unlocks, because anyone may lock a worktree by
/// hand.
pub(super) fn stale_git_lock(
    context: &WorktreeContext<'_>,
    entry: &GitWorktree,
    lane: &WorktreeInfo,
    policy: &WorktreeGcPolicy<'_>,
    dry: bool,
) -> Option<String> {
    if !entry.locked {
        return None;
    }
    let named_process_lives = entry.lock_reason.as_deref().is_some_and(|reason| {
        let words = reason.split(|letter: char| !letter.is_ascii_alphanumeric());
        words
            .filter_map(|word| word.parse::<i64>().ok())
            .filter(|pid| *pid > 1)
            .any(|pid| {
                !matches!(
                    provenant_os::pid::process_state(pid),
                    Ok(provenant_os::pid::ProcessState::Gone)
                        | Err(provenant_os::pid::PidError::NumberOutOfRange { .. })
                )
            })
    });
    let stale = !named_process_lives
        && (policy.no_live_lanes)(&lane.path)
        && super::cache_writer_probe(context.project_state, &lane.path).is_ok()
        && super::gc::census_free(context, &lane.path, !dry).is_ok();
    stale.then(|| {
        format!(
            "Git lock has no live holder (reason: {}); if nobody needs it, run `git worktree unlock {}`",
            entry.lock_reason.as_deref().unwrap_or("none given"),
            provenant_os::shell::quote(&lane.path.to_string_lossy()),
        )
    })
}

/// Whether a pattern names `relative` itself, written from `root` or in full.
pub(super) fn names(patterns: &[String], root: &Path, relative: &Path) -> bool {
    // Joining an empty path would add a slash that no pattern expects.
    let full = if relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    patterns.iter().any(|pattern| {
        matches_pattern(&relative.to_string_lossy(), pattern)
            || matches_pattern(&full.to_string_lossy(), pattern)
    })
}

/// Whether a pattern names `relative` or anything below it. Deleting a
/// directory deletes what is inside, so a kept descendant keeps every parent.
/// A tree that cannot be read to the end is an error, which callers must treat
/// as kept.
pub(super) fn keeps(
    patterns: &[String],
    directory: &Directory,
    root: &Path,
    relative: &Path,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<bool, FsError> {
    Ok(names(patterns, root, relative)
        || below(patterns, directory, root, relative, 0, &mut 0, should_stop)?)
}

/// Most entries read while looking for a kept path below one directory.
const ENTRIES: usize = 1_000_000;

fn below(
    patterns: &[String],
    directory: &Directory,
    root: &Path,
    relative: &Path,
    depth: usize,
    read: &mut usize,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<bool, FsError> {
    if !patterns
        .iter()
        .any(|pattern| may_name_below(pattern, root, relative))
    {
        return Ok(false);
    }
    if depth >= 64 {
        return Err(FsError::EntryLimit { limit: 64 });
    }
    for name in entry_names_until(directory, 100_000, should_stop)? {
        *read += 1;
        if *read > ENTRIES {
            return Err(FsError::EntryLimit { limit: ENTRIES });
        }
        let path = relative.join(&name);
        if names(patterns, root, &path)
            || directory.metadata_at(&name, false)?.kind == FileKind::Directory
                && below(
                    patterns,
                    &directory.open_verified_directory(&name)?,
                    root,
                    &path,
                    depth + 1,
                    read,
                    should_stop,
                )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the text before a pattern's `*` leaves room for a match below
/// `relative`, so a pattern for one place does not read every tree.
fn may_name_below(pattern: &str, root: &Path, relative: &Path) -> bool {
    let (prefix, open) = pattern
        .split_once('*')
        .map_or((pattern, false), |(prefix, _)| (prefix, true));
    let below = |path: &Path| {
        let mut text = path.to_string_lossy().into_owned();
        if !text.is_empty() {
            text.push('/');
        }
        prefix.starts_with(&text) || (open && text.starts_with(prefix))
    };
    below(relative) || below(&root.join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(patterns: &[&str]) -> bool {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("target/debug/saved")).unwrap();
        std::fs::write(root.join("target/debug/saved/trace.log"), "x").unwrap();
        let patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| pattern.replace("ROOT", &root.to_string_lossy()))
            .collect();
        let target = Directory::open_anchor(&root.join("target")).unwrap();
        keeps(&patterns, &target, &root, Path::new("target"), &mut || {
            false
        })
        .unwrap()
    }

    #[test]
    fn a_kept_descendant_keeps_its_parents_however_the_pattern_is_written() {
        for pattern in [
            "target",
            "target/debug/saved",
            "target/debug/saved/*",
            "*.log",
            "ROOT/target/debug/saved/trace.log",
            "ROOT/target/debug/*",
        ] {
            assert!(kept(&[pattern]), "{pattern}");
        }
        for pattern in [
            "other/*",
            "target/release",
            "*.txt",
            "ROOT/target/release/*",
        ] {
            assert!(!kept(&[pattern]), "{pattern}");
        }
    }

    #[test]
    fn a_tree_that_cannot_be_read_to_the_end_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), "x").unwrap();
        let root = Directory::open_anchor(temp.path()).unwrap();
        keeps(
            &["*.log".into()],
            &root,
            temp.path(),
            Path::new(""),
            &mut || true,
        )
        .unwrap_err();
    }
}
